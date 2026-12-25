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
//! listed.
//!
//! Hostile input: the tables' sizes are checked against the package and
//! capped before anything is read; every offset and count in them against
//! the table; the payload is `cpio.rs`'s and the index's business.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, Result, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::{BlockingSource, MountSource};

use crate::cpio::{Listed, Walk};
use crate::format::{ArchiveFormat, ParseMode, Probe};
use crate::index::{ArchiveIndex, FileMember, IndexBuilder};
use crate::member::display_raw;
use crate::raw::{self, be32, fatal};
use crate::registry::has_extension;
use crate::tar::{Codec, SeekShared, TarData, TarFormat, TarState, Window, Windowed};

const LEAD: u64 = 96;
const LEAD_MAGIC: &[u8] = &[0xed, 0xab, 0xee, 0xdb];
const TABLE_MAGIC: &[u8] = &[0x8e, 0xad, 0xe8, 0x01];

/// The most values a table may have, and the most bytes of them: what rpm
/// itself accepts for the first; packages with a million files stay well
/// below the second.
const MAX_VALUES: u32 = 65_535;
const MAX_TABLE: u32 = 256 << 20;
/// The most of it read for a package with a stripped payload.
const MAX_FILE_LIST: u32 = 64 << 20;

mod tag {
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
}

/// A file that is not in the payload.
const GHOST: u32 = 1 << 6;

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

/// A table of tagged values: where each is, not what.
struct Table {
    /// Tag: offset in the values, count.
    values: HashMap<u32, (u32, u32)>,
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
        let values = index
            .chunks_exact(16)
            .map(|e| (be32(e, 0), (be32(e, 8), be32(e, 12))))
            .collect();
        Ok(Table {
            values,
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
        let left = self.len.saturating_sub(offset).min(32) as usize;
        let mut v = read_at(input, self.at + u64::from(offset.min(self.len)), left)?;
        v.truncate(v.iter().position(|&b| b == 0).unwrap_or(v.len()));
        Ok(Some(v))
    }

    /// The files the header lists, for a payload that does not describe
    /// them itself.
    fn files(
        &self,
        input: &mut BlockingSource,
        limits: &crate::ArchiveLimits,
    ) -> Result<Vec<Listed>> {
        if self.len > MAX_FILE_LIST {
            return Err(corrupt(self.at, "its list of files is too large"));
        }
        let store = read_at(input, self.at, self.len as usize)?;
        let bad = || corrupt(self.at, "its list of files is damaged");
        let place = |tag: u32| self.values.get(&tag).copied().ok_or_else(bad);
        // `count` numbers of `width` bytes.
        let numbers = |tag: u32, width: usize, count: usize| -> Result<Vec<u64>> {
            let (offset, n) = place(tag)?;
            let bytes = store
                .get(offset as usize..)
                .filter(|_| n as usize == count)
                .and_then(|s| s.get(..count * width))
                .ok_or_else(bad)?;
            let number = |b: &[u8]| b.iter().fold(0, |n, &b| n << 8 | u64::from(b));
            Ok(bytes.chunks_exact(width).map(number).collect())
        };
        // `count` texts, each with a NUL.
        let texts = |tag: u32| -> Result<Vec<&[u8]>> {
            let (offset, n) = place(tag)?;
            let mut rest = store.get(offset as usize..).ok_or_else(bad)?;
            if n as usize > rest.len() {
                return Err(bad());
            }
            let mut all = Vec::with_capacity(n as usize);
            for _ in 0..n {
                let end = rest.iter().position(|&b| b == 0).ok_or_else(bad)?;
                all.push(&rest[..end]);
                rest = &rest[end + 1..];
            }
            Ok(all)
        };
        let names = texts(tag::BASE_NAMES)?;
        let count = names.len();
        if count as u64 > limits.max_members {
            return Err(limits.over_members());
        }
        let dirs = texts(tag::DIR_NAMES)?;
        let dir_of = numbers(tag::DIR_INDEXES, 4, count)?;
        let sizes = match self.values.contains_key(&tag::LONG_FILE_SIZES) {
            true => numbers(tag::LONG_FILE_SIZES, 8, count)?,
            false => numbers(tag::FILE_SIZES, 4, count)?,
        };
        let modes = numbers(tag::FILE_MODES, 2, count)?;
        let times = numbers(tag::FILE_TIMES, 4, count)?;
        let flags = numbers(tag::FILE_FLAGS, 4, count)?;
        let devices = numbers(tag::FILE_DEVICES, 4, count)?;
        let inodes = numbers(tag::FILE_INODES, 4, count)?;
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
        (0..count)
            .map(|i| {
                let dir = dirs.get(dir_of[i] as usize).ok_or_else(bad)?;
                bytes += (dir.len() + names[i].len()) as u64;
                if bytes > limits.max_name_bytes {
                    return Err(bad());
                }
                // Absolute there, relative in the other form.
                let name = [b".", *dir, names[i]].concat();
                let links = inode(i).map(|id| (id, last[&id])).filter(|l| l.1.1 > 1);
                Ok(Listed {
                    name,
                    size: sizes[i],
                    mode: modes[i] as u32,
                    mtime: times[i] as i64,
                    inode: links.map(|(id, _)| id),
                    data_elsewhere: links.is_some_and(|(_, (last, _))| last != i),
                })
            })
            .collect()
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
        // Every package with a stripped payload has these.
        let listed = match header.values.contains_key(&tag::LONG_FILE_SIZES) {
            true => header.files(input, out.limits())?,
            false => Vec::new(),
        };
        let mut r = Windowed::new(&mut *input, window).map_err(BlockingSource::io_error)?;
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
                    pos: 0,
                };
                walk.run()?;
                Ok(walk.pos)
            })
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
