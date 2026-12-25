// SPDX-License-Identifier: MIT
//! RPM packages (T-6.1.6): the files a package installs, as they are under
//! `/`.
//!
//! A package is a *lead* (96 bytes nothing uses any more), the signature,
//! the header (name, scripts, file list: tables of tagged values) and the
//! payload, a cpio stream (`cpio.rs`) that is mostly compressed. Of the
//! header only what the payload needs is read. The payload is indexed and
//! read where it is, by the tar code and with its seek index
//! ([`crate::tar`]): like a compressed tar it is decompressed once to be
//! listed, and held against the header's digest of it; the header against
//! the one in the signature. (Before rpm 4.14 there were none.) Who signed
//! a package is not looked at.
//!
//! Hostile input: the tables' sizes are checked against the package and
//! capped before anything is read; every offset and count in them, the
//! signature's too, against the table; the payload is `cpio.rs`'s and the index's business.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, Result, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::{BlockingSource, CancelToken, MountSource};
use sha2::{Digest, Sha256};

use crate::cpio::{Listed, Walk, longest_name};
use crate::format::{ArchiveFormat, ParseMode, Probe};
use crate::index::{ArchiveIndex, FileMember, IndexBuilder};
use crate::limits::ArchiveLimits;
use crate::member::display_raw;
use crate::raw::{self, be32, fatal};
use crate::registry::has_extension;
use crate::tar::{Awaited, Codec, SeekShared, TarData, TarFormat, TarState, Window, Windowed};

const LEAD: u64 = 96;
const LEAD_MAGIC: &[u8] = &[0xed, 0xab, 0xee, 0xdb];
const TABLE_MAGIC: &[u8] = &[0x8e, 0xad, 0xe8, 0x01];

/// The most values a table may have, and the most bytes of them: what rpm
/// itself accepts for the first; packages with a million files stay well
/// below the second.
const MAX_VALUES: u32 = 65_535;
const MAX_TABLE: u32 = 256 << 20;
/// The most bytes of file names in it, and of folder names.
const MAX_NAMES: u32 = 64 << 20;

mod tag {
    /// In the signature: the header's SHA-256.
    pub const HEADER_DIGEST: u32 = 273;
    pub const FILE_SIZES: u32 = 1028;
    pub const FILE_MODES: u32 = 1030;
    pub const FILE_TIMES: u32 = 1034;
    pub const FILE_FLAGS: u32 = 1037;
    pub const FILE_DEVICES: u32 = 1095;
    pub const FILE_INODES: u32 = 1096;
    pub const DIR_INDEXES: u32 = 1116;
    pub const BASE_NAMES: u32 = 1117;
    pub const DIR_NAMES: u32 = 1118;
    pub const PAYLOAD_FORMAT: u32 = 1124;
    pub const PAYLOAD_COMPRESSOR: u32 = 1125;
    pub const LONG_FILE_SIZES: u32 = 5008;
    pub const PAYLOAD_DIGEST: u32 = 5092;
    pub const PAYLOAD_DIGEST_KIND: u32 = 5093;
}

/// A file that is not in the payload.
const GHOST: u32 = 1 << 6;

/// What a file of the header's list takes besides its name: here, while the
/// list is read (numbers, places, links), and in the walk over the payload.
const MEMORY_PER_FILE: usize = size_of::<Listed>() + 200;

/// OpenPGP's number for SHA-256, which is what rpm writes.
const SHA_256: u64 = 8;

/// A payload that is hashed while it is read.
struct Hashed<R> {
    inner: R,
    pos: u64,
    /// Everything up to here is in the hash.
    done: u64,
    hash: Sha256,
}

impl<R: Read> Read for Hashed<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let got = self.inner.read(buf)?;
        let from = self.pos;
        self.pos += got as u64;
        if from <= self.done && self.pos > self.done {
            self.hash.update(&buf[(self.done - from) as usize..got]);
            self.done = self.pos;
        }
        Ok(got)
    }
}

impl<R: Awaited> Awaited for Hashed<R> {
    fn abandoned(&self) -> Box<dyn Fn() -> bool + Send + Sync> {
        self.inner.abandoned()
    }
}

impl<R: Seek> Seek for Hashed<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pos = self.inner.seek(to)?;
        Ok(self.pos)
    }
}

impl<R: Read + Seek> Hashed<R> {
    fn new(inner: R) -> Self {
        Hashed {
            inner,
            pos: 0,
            done: 0,
            hash: Sha256::new(),
        }
    }

    /// Whether it all, after reading what was skipped, has this hash, in
    /// hexadecimal.
    fn is(mut self, digest: &[u8], cancel: &CancelToken) -> Result<bool> {
        self.seek(SeekFrom::Start(self.done))
            .map_err(BlockingSource::io_error)?;
        let mut buf = vec![0; 256 * 1024];
        loop {
            cancel.check()?;
            match self.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(BlockingSource::io_error(e)),
            }
        }
        let hash = self.hash.finalize();
        let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        Ok(hash.as_bytes().eq_ignore_ascii_case(digest))
    }
}

/// The RPM package format.
#[derive(Debug, Clone, Copy, Default)]
pub struct RpmFormat {
    /// How the payload is read.
    pub tar: TarFormat,
}

fn corrupt(at: u64, what: &str) -> Box<VfsError> {
    raw::corrupt("package", at, what)
}

fn read_at(input: &mut BlockingSource, at: u64, len: usize) -> Result<Vec<u8>> {
    let mut v = vec![0; len];
    input
        .seek(SeekFrom::Start(at))
        .and_then(|_| input.read_exact(&mut v))
        .map_err(BlockingSource::io_error)?;
    Ok(v)
}

/// Texts of a table.
struct Texts {
    at: u64,
    len: usize,
    count: usize,
}

/// A table of tagged values: where each is, not what.
struct Table {
    /// Tag: offset in the values, count.
    values: HashMap<u32, (u32, u32)>,
    /// Where the table is, and the values in it.
    start: u64,
    at: u64,
    len: u32,
}

impl Table {
    /// The table at `at` of a package of `size` bytes.
    fn read(input: &mut BlockingSource, at: u64, size: u64) -> Result<Table> {
        let short = || corrupt(at, "the package ends in its header");
        if size.saturating_sub(at) < 16 {
            return Err(short());
        }
        let h = read_at(input, at, 16)?;
        if &h[..4] != TABLE_MAGIC {
            return Err(corrupt(at, "a header was expected here"));
        }
        let (count, len) = (be32(&h, 8), be32(&h, 12));
        if count > MAX_VALUES || len > MAX_TABLE {
            return Err(corrupt(at, "its header is too large"));
        }
        let values_at = at + 16 + 16 * u64::from(count);
        if values_at + u64::from(len) > size {
            return Err(short());
        }
        let index = read_at(input, at + 16, 16 * count as usize)?;
        let mut values = HashMap::with_capacity(count as usize);
        for e in index.chunks_exact(16) {
            let (tag, kind, offset, n) = (be32(e, 0), be32(e, 4), be32(e, 8), be32(e, 12));
            // The least bytes a value of each type has: none, characters,
            // numbers, a text's NUL, bytes, texts' NULs.
            let least = match kind {
                0 => 0,
                1 | 2 | 6..=9 => 1,
                3 => 2,
                4 => 4,
                5 => 8,
                _ => return Err(corrupt(at, "a value of its header is of an unknown type")),
            };
            if u64::from(offset) + least * u64::from(n) > u64::from(len) {
                return Err(corrupt(at, "a value of its header is out of bounds"));
            }
            values.insert(tag, (offset, n));
        }
        Ok(Table {
            values,
            start: at,
            at: values_at,
            len,
        })
    }

    fn end(&self) -> u64 {
        self.at + u64::from(self.len)
    }

    /// A short text.
    fn text(&self, input: &mut BlockingSource, tag: u32) -> Result<Option<Vec<u8>>> {
        let Some(&(offset, _)) = self.values.get(&tag) else {
            return Ok(None);
        };
        let left = self.len.saturating_sub(offset).min(128) as usize;
        let mut v = read_at(input, self.at + u64::from(offset.min(self.len)), left)?;
        v.truncate(v.iter().position(|&b| b == 0).unwrap_or(v.len()));
        Ok(Some(v))
    }

    fn damaged(&self) -> Box<VfsError> {
        corrupt(self.at, "its list of files is damaged")
    }

    /// `count` numbers of `width` bytes.
    fn numbers(
        &self,
        input: &mut BlockingSource,
        tag: u32,
        width: usize,
        count: usize,
    ) -> Result<Vec<u64>> {
        let &(offset, n) = self.values.get(&tag).ok_or_else(|| self.damaged())?;
        let len = count * width;
        if n as usize != count || u64::from(offset) + len as u64 > u64::from(self.len) {
            return Err(self.damaged());
        }
        let bytes = read_at(input, self.at + u64::from(offset), len)?;
        let number = |b: &[u8]| b.iter().fold(0, |n, &b| n << 8 | u64::from(b));
        Ok(bytes.chunks_exact(width).map(number).collect())
    }

    /// Where the texts of a tag are, each with a NUL.
    fn texts(&self, tag: u32, limits: &ArchiveLimits) -> Result<Texts> {
        let &(offset, n) = self.values.get(&tag).ok_or_else(|| self.damaged())?;
        if u64::from(n) > limits.max_members {
            return Err(limits.over_members());
        }
        // They end where the next values start.
        let next = self.values.values().map(|v| v.0).filter(|&o| o > offset);
        let end = next.min().unwrap_or(self.len).min(self.len);
        let len = end.checked_sub(offset).ok_or_else(|| self.damaged())?;
        if len > MAX_NAMES {
            return Err(corrupt(self.at, "its list of files is too large"));
        }
        if n > len {
            return Err(self.damaged());
        }
        Ok(Texts {
            at: self.at + u64::from(offset),
            len: len as usize,
            count: n as usize,
        })
    }

    /// The files the header lists. If they are `needed`, for a payload that
    /// does not describe them itself, all about them must be there. Charges
    /// `out` for them.
    fn files(
        &self,
        input: &mut BlockingSource,
        out: &mut IndexBuilder<TarData>,
        needed: bool,
    ) -> Result<Vec<Listed>> {
        let limits = &out.limits().clone();
        let bad = || self.damaged();
        let mut read = |texts: &Texts| -> Result<(Vec<u8>, Vec<Range<usize>>)> {
            let bytes = read_at(input, texts.at, texts.len)?;
            let mut all = Vec::with_capacity(texts.count);
            let mut at = 0;
            for _ in 0..texts.count {
                let end = bytes[at..].iter().position(|&b| b == 0).ok_or_else(bad)?;
                all.push(at..at + end);
                at += end + 1;
            }
            Ok((bytes, all))
        };
        let names = self.texts(tag::BASE_NAMES, limits)?;
        let dirs = self.texts(tag::DIR_NAMES, limits)?;
        let count = names.count;
        let held = (names.len
            + dirs.len
            + dirs.count * size_of::<Range<usize>>()
            + count * MEMORY_PER_FILE) as u64;
        out.hold(held)?;
        let (base_names, names) = read(&names)?;
        let (dir_names, dirs) = read(&dirs)?;
        let mut numbers = |tag, width| self.numbers(input, tag, width, count);
        let dir_of = numbers(tag::DIR_INDEXES, 4)?;
        let sizes = match self.values.contains_key(&tag::LONG_FILE_SIZES) {
            true => numbers(tag::LONG_FILE_SIZES, 8)?,
            false => numbers(tag::FILE_SIZES, 4)?,
        };
        let modes = numbers(tag::FILE_MODES, 2)?;
        // Not every program that makes packages writes these.
        let mut others = |tag, width| match needed || self.values.contains_key(&tag) {
            true => numbers(tag, width),
            false => Ok(vec![0; count]),
        };
        let times = others(tag::FILE_TIMES, 4)?;
        let flags = others(tag::FILE_FLAGS, 4)?;
        let devices = others(tag::FILE_DEVICES, 4)?;
        let inodes = others(tag::FILE_INODES, 4)?;
        // Only regular files of the payload are links of each other.
        let inode = |i: usize| {
            let linked = modes[i] & 0o170_000 == 0o100_000 && flags[i] as u32 & GHOST == 0;
            linked.then_some((devices[i] as u32, inodes[i] as u32))
        };
        let mut last: HashMap<(u32, u32), (usize, usize)> = HashMap::new();
        for id in (0..count).filter_map(|i| Some((i, inode(i)?))) {
            let entry = last.entry(id.1).or_default();
            *entry = (id.0, entry.1 + 1);
        }
        let mut bytes = 0u64;
        for (dir, name) in dir_of.iter().zip(&names) {
            let len = dirs.get(*dir as usize).ok_or_else(bad)?.len() + name.len();
            bytes += len as u64;
            // Each may be copied for an entry of the payload.
            if len > longest_name(limits) || bytes > limits.max_name_bytes {
                return Err(bad());
            }
        }
        // A folder's name may be short in the header and in many files' here.
        out.hold(held + bytes)?;
        let files = (0..count)
            .map(|i| {
                let dir = &dir_names[dirs[dir_of[i] as usize].clone()];
                let name = &base_names[names[i].clone()];
                // Absolute there, relative in the other form. (Those of a source
                // package are in no folder in both.)
                let root: &[u8] = if dir.starts_with(b"/") { b"." } else { b"" };
                let name = [root, dir, name].concat();
                let links = inode(i).map(|id| (id, last[&id])).filter(|l| l.1.1 > 1);
                Listed {
                    name,
                    size: sizes[i],
                    mode: modes[i] as u32,
                    mtime: times[i] as i64,
                    inode: links.map(|(id, _)| id),
                    data_elsewhere: links.is_some_and(|(_, (last, _))| last != i),
                    ghost: flags[i] as u32 & GHOST != 0,
                }
            })
            .collect();
        Ok(files)
    }
}

#[async_trait]
impl ArchiveFormat for RpmFormat {
    type Locator = TarData;
    type MountState = TarState;

    fn scheme(&self) -> &'static str {
        "rpm"
    }

    fn describe(&self) -> &'static str {
        "RPM package"
    }

    fn is_encrypted(&self, _data: &TarData) -> bool {
        false
    }

    fn probe_len(&self) -> usize {
        LEAD_MAGIC.len()
    }

    fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe {
        if head.starts_with(LEAD_MAGIC) {
            Probe::Magic
        } else if has_extension(file_name, &["rpm"]) {
            Probe::Extension
        } else {
            Probe::No
        }
    }

    fn parse_mode(&self) -> ParseMode {
        ParseMode::Blocking
    }

    fn parse_blocking(
        &self,
        src: &MountSource,
        input: &mut BlockingSource,
        out: &mut IndexBuilder<TarData>,
    ) -> Result<()> {
        if src.size < LEAD || read_at(input, 0, 4)? != LEAD_MAGIC {
            return Err(corrupt(0, "not an RPM package"));
        }
        let signature = Table::read(input, LEAD, src.size)?;
        let header = Table::read(input, signature.end().next_multiple_of(8), src.size)?;
        // Before anything else in it is believed.
        if let Some(digest) = signature.text(input, tag::HEADER_DIGEST)? {
            let all = Window {
                base: header.start,
                len: header.end() - header.start,
                stream: 0,
            };
            let r = Windowed::new(&mut *input, all).map_err(BlockingSource::io_error)?;
            if !Hashed::new(r).is(&digest, &src.options.cancel)? {
                let why = "its header is damaged (wrong checksum)";
                return Err(corrupt(header.start, why));
            }
        }
        if let Some(format) = header.text(input, tag::PAYLOAD_FORMAT)?
            && format != b"cpio"
        {
            // `drpm`: the difference between two packages.
            let format = display_raw(&format);
            return Err(fatal(format!(
                "its files are packed as \u{201c}{format}\u{201d}, which Duet can\u{2019}t read"
            )));
        }
        let base = header.end();
        let window = Window {
            base,
            len: src.size - base,
            stream: 0,
        };
        let head = read_at(
            input,
            base,
            window.len.min(Codec::MAGIC_LEN as u64) as usize,
        )?;
        if Codec::detect(&head) == Codec::Plain && !head.starts_with(b"0707") {
            let by = header.text(input, tag::PAYLOAD_COMPRESSOR)?;
            // Old packages have it in LZMA, the one before xz.
            return Err(match by {
                Some(by) if by == b"lzma" => fatal(
                    "its files are compressed with lzma, which Duet can\u{2019}t read".to_owned(),
                ),
                _ => corrupt(base, "its files are missing or damaged"),
            });
        }
        // Every package with a stripped payload has the first; those of
        // before 2000, and those without files, have neither.
        let needed = header.values.contains_key(&tag::LONG_FILE_SIZES);
        let listed = match needed || header.values.contains_key(&tag::BASE_NAMES) {
            true => header.files(input, out, needed)?,
            false => Vec::new(),
        };
        let held = out.held();
        let digest = header.text(input, tag::PAYLOAD_DIGEST)?;
        let digest = match header.values.contains_key(&tag::PAYLOAD_DIGEST_KIND) {
            true => {
                let kind = header.numbers(input, tag::PAYLOAD_DIGEST_KIND, 4, 1)?;
                digest.filter(|_| kind == [SHA_256])
            }
            false => digest,
        };
        let r = Windowed::new(&mut *input, window).map_err(BlockingSource::io_error)?;
        let mut r = Hashed::new(r);
        let shared = Arc::new(SeekShared::within(window));
        self.tar
            .index_with(src, &mut r, window.len, &shared, &mut |input, plain| {
                let mut walk = Walk {
                    input,
                    out,
                    seek: shared.clone(),
                    plain,
                    stored: window.len,
                    cancel: &src.options.cancel,
                    listed: &listed,
                    held,
                    pos: 0,
                };
                walk.run()?;
                Ok(walk.pos)
            })?;
        // What the pass over an uncompressed payload skipped is read for
        // this, too: no more than unpacking a compressed one takes.
        if let Some(digest) = digest
            && !r.is(&digest, &src.options.cancel)?
        {
            return Err(corrupt(base, "its files are damaged (wrong checksum)"));
        }
        Ok(())
    }

    fn locator_bytes(&self, index: &ArchiveIndex<TarData>) -> u64 {
        self.tar.locator_bytes(index)
    }

    fn mount_state(&self, src: &MountSource, index: &ArchiveIndex<TarData>) -> Result<TarState> {
        self.tar.mount_state(src, index)
    }

    fn member_caps(&self, parent: Caps) -> Caps {
        self.tar.member_caps(parent)
    }

    fn member_caps_for(&self, parent: Caps, data: &TarData) -> Caps {
        self.tar.member_caps_for(parent, data)
    }

    async fn open_member(
        &self,
        src: &MountSource,
        state: &TarState,
        member: FileMember<'_, TarData>,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        self.tar.open_member(src, state, member).await
    }

    fn locality(&self, data: &TarData) -> Option<u64> {
        Some(data.offset)
    }
}
