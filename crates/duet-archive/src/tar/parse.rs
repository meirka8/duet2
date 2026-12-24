// SPDX-License-Identifier: MIT
//! The tar member walk: headers in, [`IndexBuilder`] calls out.
//!
//! Runs on the blocking pool over the decompressed stream (or the plain
//! container, where data is skipped by seeking). Hostile input handled
//! here, each a `Fatal` error naming the offset: a short header, a checksum
//! mismatch, a malformed number, a size that overflows or (plain archives)
//! runs past the container, a stream that ends inside a member, PAX headers
//! over [`MAX_PAX`] bytes, malformed PAX records, more than
//! [`MAX_EXTENSIONS`] extension headers before one member, malformed or
//! oversized sparse maps, multi-volume continuations. GNU long names over
//! [`long_name_cap`] bytes are not read: the member is rejected as too
//! long. Everything else -- names, link targets, limits, the tree -- goes
//! through the builder.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::sync::Arc;

use duet_types::{EntryKind, ErrorKind, Result, Timestamp, VfsError};

use super::TarData;
use super::codec::SeekShared;
use super::header::{self, BLOCK, Header, Pax};
use crate::index::{IndexBuilder, MemberMeta, RawKind, RawMember};
use crate::limits::{ArchiveLimits, ratio_exceeded};
use crate::member::{MemberPath, RejectReason};

/// The largest PAX extended header (`x` or `g`) read into memory.
pub const MAX_PAX: u64 = 1 << 20;

/// Extension headers (`L`, `K`, `x`, `g` in a row) allowed before a member.
pub const MAX_EXTENSIONS: u32 = 16;

/// Sparse entries (all members together) kept in one index: 1 000 000, at
/// 24 bytes each 24 MB (see `ArchiveLimits`).
pub const MAX_SPARSE_TOTAL: usize = 1_000_000;

/// GNU sparse extension blocks after one `S` header.
const MAX_SPARSE_EXTENSIONS: usize = 65_536 / 21 + 1;

/// The longest GNU long name or link read: what `MemberPath` would
/// examine at all (4 × `max_path_len`).
pub fn long_name_cap(limits: &ArchiveLimits) -> u64 {
    (limits.max_path_len as u64)
        .saturating_mul(4)
        .saturating_add(1)
}

/// The decompressed tar stream as the walker reads it.
pub trait TarInput {
    /// Fills `buf` completely, or less at the end of the stream; returns
    /// the bytes read.
    fn read_full(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    /// Skips `n` bytes; returns how many there were.
    fn skip(&mut self, n: u64) -> io::Result<u64>;
    /// For a decompressed stream, how much of the container has been
    /// read so far.
    fn compressed_pos(&self) -> Option<u64> {
        None
    }
}

fn fatal(at: u64, msg: impl std::fmt::Display) -> Box<VfsError> {
    Box::new(VfsError::new(
        ErrorKind::Fatal,
        format!("corrupt tar archive at offset {at}: {msg}"),
    ))
}

fn io_fatal(at: u64, e: io::Error) -> Box<VfsError> {
    if e.get_ref()
        .is_some_and(|inner| inner.is::<duet_vfs::mount::Cancelled>())
    {
        return duet_vfs::mount::BlockingSource::io_error(e);
    }
    fatal(at, e)
}

/// A path's identity for hard-link lookups: two independently keyed
/// hashes of its normalised components (a collision needs both to
/// collide; the keys are random per parse, so it cannot be crafted).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PathKey(u64, u64);

struct Keys(RandomState, RandomState);

impl Keys {
    fn key(&self, path: &MemberPath) -> PathKey {
        PathKey(
            self.0.hash_one(path.components()),
            self.1.hash_one(path.components()),
        )
    }
}

/// What the walker learnt before the member header it applies to.
#[derive(Default)]
struct Pending {
    long_name: Option<LongName>,
    long_link: Option<LongName>,
    pax: Option<Pax>,
    extensions: u32,
}

enum LongName {
    Name(Vec<u8>),
    /// Longer than [`long_name_cap`]: not read.
    TooLong(u64),
}

/// The walk's state that outlives one member.
pub struct Walk<'a> {
    pub input: &'a mut dyn TarInput,
    pub out: &'a mut IndexBuilder<TarData>,
    pub seek: Arc<SeekShared>,
    /// The plain container's size (data must fit in it); `None` for a
    /// decompressed stream.
    pub container: Option<u64>,
    /// The compressed container's size, for the streaming ratio check.
    pub container_size: u64,
    pub cancel: &'a duet_vfs::mount::CancelToken,
    pos: u64,
    global: Pax,
    links: HashMap<PathKey, (u64, TarData)>,
    keys: Keys,
    sparse_total: usize,
}

impl<'a> Walk<'a> {
    pub fn new(
        input: &'a mut dyn TarInput,
        out: &'a mut IndexBuilder<TarData>,
        seek: Arc<SeekShared>,
        container: Option<u64>,
        container_size: u64,
        cancel: &'a duet_vfs::mount::CancelToken,
    ) -> Self {
        Walk {
            input,
            out,
            seek,
            container,
            container_size,
            cancel,
            pos: 0,
            global: Pax::default(),
            links: HashMap::new(),
            keys: Keys(RandomState::new(), RandomState::new()),
            sparse_total: 0,
        }
    }

    /// Bytes of the tar stream consumed.
    pub fn pos(&self) -> u64 {
        self.pos
    }

    fn read_block(&mut self, block: &mut [u8; BLOCK]) -> Result<usize> {
        let at = self.pos;
        let n = self.input.read_full(block).map_err(|e| io_fatal(at, e))?;
        self.pos += n as u64;
        Ok(n)
    }

    /// Reads `n` (≤ a cap the caller checked) bytes of data and the padding
    /// after them.
    fn read_data(&mut self, n: u64) -> Result<Vec<u8>> {
        let at = self.pos;
        let len = usize::try_from(n).map_err(|_| fatal(at, "an extension header is too large"))?;
        let mut v = vec![0u8; len];
        let got = self.input.read_full(&mut v).map_err(|e| io_fatal(at, e))?;
        self.pos += got as u64;
        if got < len {
            return Err(fatal(at, "the archive ends inside an extension header"));
        }
        self.skip_padding(n)?;
        Ok(v)
    }

    fn skip_exact(&mut self, n: u64) -> Result<()> {
        let at = self.pos;
        // In slices, so a huge member in a compressed stream is cancellable
        // and the ratio check runs while it is skipped.
        let mut left = n;
        while left > 0 {
            self.cancel.check()?;
            let step = left.min(64 << 20);
            let got = self.input.skip(step).map_err(|e| io_fatal(at, e))?;
            self.pos += got;
            if got < step {
                return Err(fatal(
                    at,
                    format!("the archive ends inside a member ({n} bytes declared)"),
                ));
            }
            left -= step;
            self.check_ratio()?;
        }
        Ok(())
    }

    fn skip_padding(&mut self, n: u64) -> Result<()> {
        let pad = header::padded(n).map_or(0, |p| p - n);
        let at = self.pos;
        let got = self.input.skip(pad).map_err(|e| io_fatal(at, e))?;
        self.pos += got;
        // A missing final pad (the stream ends right after the data) is
        // tolerated: nothing follows it.
        Ok(())
    }

    /// A compressed stream that expands beyond the ratio limit is a bomb,
    /// whatever its headers say.
    fn check_ratio(&self) -> Result<()> {
        let limits = self.out.limits();
        // Against the compressed bytes actually read, not the container's
        // size: junk after the stream must not buy a bomb more room.
        let read = self
            .input
            .compressed_pos()
            .map_or(self.container_size, |p| p.min(self.container_size));
        if self.container.is_none() && ratio_exceeded(limits, self.pos, read) {
            return Err(Box::new(VfsError::new(
                ErrorKind::Fatal,
                format!(
                    "the archive's first {read} compressed bytes expand to more than {} bytes, \
                     over {}:1 (archive limit max_ratio): refusing a possible decompression bomb",
                    self.pos, limits.max_ratio
                ),
            )));
        }
        Ok(())
    }

    /// Walks every member; returns at the end-of-archive marker or the end
    /// of the stream.
    pub fn run(&mut self) -> Result<()> {
        let mut pending = Pending::default();
        loop {
            self.cancel.check()?;
            self.check_ratio()?;
            let at = self.pos;
            let mut block = [0u8; BLOCK];
            let n = self.read_block(&mut block)?;
            if n == 0 {
                if pending.extensions > 0 {
                    return Err(fatal(at, "the archive ends after an extension header"));
                }
                // No end-of-archive marker: tolerated, as GNU tar does.
                return Ok(());
            }
            if n < BLOCK {
                return Err(fatal(at, "the archive ends inside a header"));
            }
            if header::is_zero(&block) {
                if pending.extensions > 0 {
                    return Err(fatal(at, "an extension header is followed by the end"));
                }
                return Ok(());
            }
            let h = header::parse(&block).map_err(|e| fatal(at, e))?;
            match h.typeflag {
                b'L' | b'K' | b'x' | b'g' => {
                    pending.extensions += 1;
                    if pending.extensions > MAX_EXTENSIONS {
                        return Err(fatal(
                            at,
                            format!("more than {MAX_EXTENSIONS} extension headers in a row"),
                        ));
                    }
                    self.extension(&h, &mut pending, at)?;
                    continue;
                }
                _ => {}
            }
            let p = std::mem::take(&mut pending);
            self.member(h, p, at)?;
        }
    }

    fn extension(&mut self, h: &Header, pending: &mut Pending, at: u64) -> Result<()> {
        let size = h.size;
        match h.typeflag {
            b'L' | b'K' => {
                let cap = long_name_cap(self.out.limits());
                let value = if size > cap {
                    self.skip_exact(size)?;
                    self.skip_padding(size)?;
                    LongName::TooLong(size)
                } else {
                    let mut v = self.read_data(size)?;
                    while v.last() == Some(&0) {
                        v.pop();
                    }
                    LongName::Name(v)
                };
                if h.typeflag == b'L' {
                    pending.long_name = Some(value);
                } else {
                    pending.long_link = Some(value);
                }
            }
            _ => {
                if size > MAX_PAX {
                    return Err(fatal(
                        at,
                        format!("a PAX header of {size} bytes (more than {MAX_PAX})"),
                    ));
                }
                let data = self.read_data(size)?;
                if h.typeflag == b'g' {
                    // Global records: only times and ids are applied to
                    // later members; a global path, link or size would
                    // rename or resize every member and is ignored.
                    let mut g = Pax::default();
                    header::parse_pax(&data, &mut g).map_err(|e| fatal(at, e))?;
                    self.global.mtime = g.mtime.or(self.global.mtime);
                    self.global.uid = g.uid.or(self.global.uid);
                    self.global.gid = g.gid.or(self.global.gid);
                    self.out.count_member()?;
                } else {
                    let pax = pending.pax.get_or_insert_with(Pax::default);
                    header::parse_pax(&data, pax).map_err(|e| fatal(at, e))?;
                }
            }
        }
        Ok(())
    }

    fn member(&mut self, h: Header, p: Pending, at: u64) -> Result<()> {
        let pax = p.pax.unwrap_or_default();
        let stored = pax.size.unwrap_or(h.size);
        let meta = MemberMeta {
            modified: pax.mtime.or(self.global.mtime).or(Some(Timestamp {
                secs: h.mtime,
                nanos: 0,
            })),
            mode: Some(h.mode),
            uid: pax.uid.or(self.global.uid).or(Some(h.uid)),
            gid: pax.gid.or(self.global.gid).or(Some(h.gid)),
        };
        // Old-GNU sparse extension blocks sit between header and data.
        let mut gnu_map = Vec::new();
        if let Some(s) = &h.gnu_sparse {
            gnu_map.extend_from_slice(&s.entries);
            let mut more = s.extended;
            let mut blocks = 0;
            while more {
                blocks += 1;
                if blocks > MAX_SPARSE_EXTENSIONS {
                    return Err(fatal(at, "too many sparse extension blocks"));
                }
                let bat = self.pos;
                let mut b = [0u8; BLOCK];
                if self.read_block(&mut b)? < BLOCK {
                    return Err(fatal(bat, "the archive ends inside a sparse header"));
                }
                more = header::sparse_extension(&b, &mut gnu_map).map_err(|e| fatal(bat, e))?;
            }
        }
        let data_at = self.pos;
        // Rounding up to a block must not overflow.
        header::padded(stored)
            .ok_or_else(|| fatal(at, format!("a member declares {stored} bytes")))?;
        if let Some(size) = self.container
            && data_at.checked_add(stored).is_none_or(|e| e > size)
        {
            return Err(fatal(
                at,
                format!(
                    "a member declares {stored} bytes but only {} remain in the archive",
                    size.saturating_sub(data_at)
                ),
            ));
        }
        let mut name: Option<Vec<u8>> = None;
        let mut too_long: Option<u64> = None;
        match p.long_name {
            Some(LongName::Name(n)) => name = Some(n),
            Some(LongName::TooLong(len)) => too_long = Some(len),
            None => {}
        }
        if name.is_none() && too_long.is_none() {
            name = pax.path.clone();
        }
        let sparse_name = pax.sparse.name.clone();
        let name = sparse_name.or(name).unwrap_or_else(|| h.name.clone());
        let (link, link_too_long) = match p.long_link {
            Some(LongName::Name(l)) => (l, false),
            Some(LongName::TooLong(_)) => (Vec::new(), true),
            None => (
                pax.linkpath.clone().unwrap_or_else(|| h.linkname.clone()),
                false,
            ),
        };
        let mut consumed = 0u64;
        let result = (|| -> Result<()> {
            if let Some(len) = too_long {
                let max = self.out.limits().max_path_len;
                return self.out.reject(
                    &name,
                    RejectReason::PathTooLongAtLeast {
                        len: usize::try_from(len).unwrap_or(usize::MAX),
                        max,
                    },
                );
            }
            match h.typeflag {
                b'1' => self.hard_link(&name, &link, link_too_long, meta),
                b'2' => {
                    if link_too_long {
                        return self.out.reject(&name, RejectReason::BadLinkTarget);
                    }
                    self.out.add(RawMember {
                        name: &name,
                        kind: RawKind::Symlink { target: link },
                        meta,
                    })
                }
                b'3' | b'4' | b'6' => self.out.add(RawMember {
                    name: &name,
                    kind: RawKind::Special(match h.typeflag {
                        b'3' => EntryKind::CharDevice,
                        b'4' => EntryKind::BlockDevice,
                        _ => EntryKind::Fifo,
                    }),
                    meta,
                }),
                b'5' | b'D' => self.out.add(RawMember {
                    name: &name,
                    kind: RawKind::Dir,
                    meta,
                }),
                b'V' => self.out.count_member(),
                b'M' => Err(fatal(
                    at,
                    "a multi-volume continuation member (multi-volume archives are not supported)",
                )),
                b'S' => {
                    let real = h.gnu_sparse.as_ref().map_or(stored, |s| s.real_size);
                    self.sparse_file(&name, &gnu_map, real, stored, data_at, meta, at)
                }
                _ if pax.sparse.is_sparse() => {
                    self.pax_sparse(&name, &pax, stored, data_at, meta, at, &mut consumed)
                }
                // Regular files, contiguous files, and unknown types (read
                // as regular files, as POSIX asks).
                _ => self.file(&name, stored, data_at, meta),
            }
        })();
        result?;
        // The data (what of it a sparse 1.0 map did not already consume),
        // then its padding.
        self.skip_exact(stored - consumed)?;
        self.skip_padding(stored)
    }

    /// Reads the rest of the stream (after the end-of-archive marker),
    /// under the same ratio and cancellation checks.
    pub fn drain(&mut self) -> Result<()> {
        loop {
            self.cancel.check()?;
            let at = self.pos;
            let step = 64 << 20;
            let got = self.input.skip(step).map_err(|e| io_fatal(at, e))?;
            self.pos += got;
            self.check_ratio()?;
            if got < step {
                return Ok(());
            }
        }
    }

    fn file(&mut self, name: &[u8], size: u64, at: u64, meta: MemberMeta) -> Result<()> {
        let data = TarData {
            offset: at,
            sparse: None,
            seek: self.seek.clone(),
        };
        self.remember(name, size, &data);
        self.out.add(RawMember {
            name,
            kind: RawKind::File {
                size,
                compressed: None,
                data,
            },
            meta,
        })
    }

    /// Records a file for later hard links to it.
    fn remember(&mut self, name: &[u8], size: u64, data: &TarData) {
        let names = *self.out.name_options();
        if let Ok(p) = MemberPath::parse(name, &names, self.out.limits()) {
            let key = self.keys.key(&p);
            self.links.insert(key, (size, data.clone()));
        }
    }

    /// A hard link: a second name for an earlier file member (later ones,
    /// directories and links cannot be targets). The new name is an
    /// ordinary file member reading the same bytes.
    fn hard_link(
        &mut self,
        name: &[u8],
        target: &[u8],
        too_long: bool,
        meta: MemberMeta,
    ) -> Result<()> {
        let found = if too_long {
            None
        } else {
            MemberPath::parse(target, self.out.name_options(), self.out.limits())
                .ok()
                .and_then(|p| self.links.get(&self.keys.key(&p)).cloned())
        };
        match found {
            Some((size, data)) => {
                self.remember(name, size, &data);
                self.out.add(RawMember {
                    name,
                    kind: RawKind::File {
                        size,
                        compressed: None,
                        data,
                    },
                    meta,
                })
            }
            None => self.out.reject(name, RejectReason::BadLinkTarget),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn sparse_file(
        &mut self,
        name: &[u8],
        map: &[(u64, u64)],
        real: u64,
        stored: u64,
        data_at: u64,
        meta: MemberMeta,
        at: u64,
    ) -> Result<()> {
        if map.len() > header::MAX_SPARSE_ENTRIES {
            return Err(fatal(at, "a sparse map with too many entries"));
        }
        let chunks = header::sparse_chunks(map, real, stored).map_err(|e| fatal(at, e))?;
        self.sparse_total += chunks.len();
        if self.sparse_total > MAX_SPARSE_TOTAL {
            return Err(fatal(
                at,
                format!("more than {MAX_SPARSE_TOTAL} sparse entries in the archive"),
            ));
        }
        let data = TarData {
            offset: data_at,
            sparse: Some(Arc::from(chunks)),
            seek: self.seek.clone(),
        };
        self.remember(name, real, &data);
        self.out.add(RawMember {
            name,
            kind: RawKind::File {
                size: real,
                // The ratio check sees a sparse file's holes as expansion.
                compressed: Some(stored.max(1)),
                data,
            },
            meta,
        })
    }

    /// A GNU sparse file in PAX form: 0.0/0.1 carry the map in records,
    /// 1.0 at the start of the data.
    #[allow(clippy::too_many_arguments)]
    fn pax_sparse(
        &mut self,
        name: &[u8],
        pax: &Pax,
        stored: u64,
        data_at: u64,
        meta: MemberMeta,
        at: u64,
        consumed: &mut u64,
    ) -> Result<()> {
        let s = &pax.sparse;
        let real = s
            .real_size
            .ok_or_else(|| fatal(at, "a sparse member without its real size"))?;
        if s.major == Some(1) {
            if s.minor != Some(0) {
                return Err(fatal(at, "an unknown GNU sparse format version"));
            }
            let (map, map_bytes) = self.sparse_map_1_0(stored, at)?;
            *consumed = map_bytes;
            return self.sparse_file(
                name,
                &map,
                real,
                stored - map_bytes,
                data_at + map_bytes,
                meta,
                at,
            );
        }
        if s.major.is_some_and(|m| m != 0) {
            return Err(fatal(at, "an unknown GNU sparse format version"));
        }
        self.sparse_file(name, &s.map, real, stored, data_at, meta, at)
    }

    /// Reads a 1.0 map (decimal numbers, one per line: the count, then
    /// offset/size pairs), padded to a block; returns it and its padded
    /// length.
    fn sparse_map_1_0(&mut self, stored: u64, at: u64) -> Result<(Vec<(u64, u64)>, u64)> {
        let mut block = [0u8; BLOCK];
        let mut have = 0usize;
        let mut used = 0usize;
        let mut taken = 0u64;
        let mut line = Vec::new();
        let mut next_number = |w: &mut Self, block: &mut [u8; BLOCK]| -> Result<u64> {
            line.clear();
            loop {
                if used == have {
                    if taken + BLOCK as u64 > stored {
                        return Err(fatal(at, "a sparse map runs past the member"));
                    }
                    if w.read_block(block)? < BLOCK {
                        return Err(fatal(at, "the archive ends inside a sparse map"));
                    }
                    taken += BLOCK as u64;
                    have = BLOCK;
                    used = 0;
                }
                let c = block[used];
                used += 1;
                if c == b'\n' {
                    break;
                }
                if line.len() >= 20 {
                    return Err(fatal(at, "a number in a sparse map is too long"));
                }
                line.push(c);
            }
            let s = std::str::from_utf8(&line).ok();
            s.and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(|| fatal(at, "a malformed number in a sparse map"))
        };
        let count = next_number(self, &mut block)?;
        if count > header::MAX_SPARSE_ENTRIES as u64 {
            return Err(fatal(at, "a sparse map with too many entries"));
        }
        let mut map = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let off = next_number(self, &mut block)?;
            let len = next_number(self, &mut block)?;
            map.push((off, len));
        }
        Ok((map, taken))
    }
}
