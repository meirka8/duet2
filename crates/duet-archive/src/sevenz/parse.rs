// SPDX-License-Identifier: MIT
//! Reading a 7z's table of contents: with a password if it needs one, its
//! sizes and places checked, link targets unpacked.

use std::collections::{HashMap, HashSet};
use std::io::Read;

use duet_types::{EntryKind, ErrorKind, Result, Timestamp, UnixPathBuf, VPath, VfsError};
use duet_vfs::mount::{BlockingSource, MountSource};
use sevenz_rust2::{Archive, BlockDecoder, Error, Password};
use tokio::runtime::Handle;

use super::block::{BlockInfo, SIGNATURE_HEADER};
use super::password::utf16;
use super::source::{ContainerError, Windowed};
use super::{FileInfo, Info, MAGIC, fatal};
use crate::format::user_path;
use crate::limits::{ArchiveLimits, ratio_exceeded};
use crate::zip::{MAX_ATTEMPTS, ask};

/// The most that is unpacked (and allocated for it, all in all) to learn
/// where symbolic links point.
pub const LINK_BUDGET: u64 = 256 << 20;

/// Memory the headers may take while they are parsed: in proportion to the
/// members allowed.
pub fn header_limit(limits: &ArchiveLimits) -> u64 {
    (32u64 << 20).saturating_add(limits.max_members.saturating_mul(512))
}

/// The archive's own mount, for which the user has to enter a password when
/// opening it failed for the want of one.
fn mount_root(src: &MountSource) -> VPath {
    VPath::new(src.id.clone(), UnixPathBuf::root())
}

/// What the header parser's error means for the archive.
fn header_error(e: &Error, limits: &ArchiveLimits) -> Box<VfsError> {
    fatal(match e {
        Error::MaxMemLimited { .. } => format!(
            "its table of contents takes more than {} MiB of memory",
            header_limit(limits) >> 20
        ),
        Error::UnsupportedVersion { major, minor } => {
            format!("its format version is {major}.{minor}, which is not supported")
        }
        Error::UnsupportedCompressionMethod(_)
        | Error::Unsupported(_)
        | Error::ExternalUnsupported => {
            "its table of contents uses a feature of 7z Duet doesn\u{2019}t support".into()
        }
        _ => "its table of contents is damaged".into(),
    })
}

/// Where the packed data has to end: at the table of contents. Checks what
/// the parser would report as mere damage: the end of the archive, where
/// that table is, is not in this file.
pub(super) fn data_end(input: &mut impl Read, src: &MountSource) -> Result<u64> {
    let mut head = [0u8; SIGNATURE_HEADER as usize];
    let read = input.read_exact(&mut head);
    if read.is_err() || !head.starts_with(MAGIC) {
        return match read {
            Err(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => {
                Err(Box::new(VfsError::from_io(e)))
            }
            _ => Err(fatal("it is not a 7z archive")),
        };
    }
    let word = |at: usize| u64::from_le_bytes(head[at..at + 8].try_into().expect("8 bytes"));
    let (offset, len) = (word(12), word(20));
    let start = SIGNATURE_HEADER.checked_add(offset);
    let end = start.and_then(|s| s.checked_add(len));
    if let (Some(start), Some(end)) = (start, end)
        && end <= src.size
    {
        // Without a place noted, the parser looks for the table itself.
        return Ok(if len == 0 { src.size } else { start });
    }
    let shown = user_path(src);
    let first_part = shown
        .inner()
        .file_name()
        .is_some_and(|n| n.ends_with(".001"));
    Err(fatal(if first_part {
        "it is the first part of a split archive, which Duet can\u{2019}t open. Join the parts \
         into one file first"
    } else {
        "its end is missing. It may be an incomplete download, or one part of a split archive"
    }))
}

const S_IFMT: u32 = 0o170_000;
const S_IFSOCK: u32 = 0o140_000;
const S_IFLNK: u32 = 0o120_000;
const S_IFBLK: u32 = 0o060_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFCHR: u32 = 0o020_000;
const S_IFIFO: u32 = 0o010_000;

/// The attribute bit that says a Unix mode is in the high half.
const UNIX_MODE: u32 = 0x8000;
const WINDOWS_DIRECTORY: u32 = 0x10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    File,
    Dir,
    Link,
    Special(EntryKind),
}

/// An entry's kind and Unix mode.
pub(super) fn kind_of(e: &sevenz_rust2::ArchiveEntry) -> (Kind, Option<u32>) {
    let attributes = if e.has_windows_attributes {
        e.windows_attributes
    } else {
        0
    };
    let mode = (attributes & UNIX_MODE != 0).then_some(attributes >> 16);
    let kind = match mode.map(|m| m & S_IFMT) {
        Some(S_IFLNK) => Kind::Link,
        _ if e.has_stream => Kind::File,
        Some(S_IFDIR) => Kind::Dir,
        Some(S_IFIFO) => Kind::Special(EntryKind::Fifo),
        Some(S_IFCHR) => Kind::Special(EntryKind::CharDevice),
        Some(S_IFBLK) => Kind::Special(EntryKind::BlockDevice),
        Some(S_IFSOCK) => Kind::Special(EntryKind::Socket),
        _ if e.is_directory || attributes & WINDOWS_DIRECTORY != 0 => Kind::Dir,
        _ => Kind::File,
    };
    (kind, mode)
}

/// A Windows file time (100 ns since 1601).
pub(super) fn timestamp(t: u64) -> Option<Timestamp> {
    const PER_SEC: u64 = 10_000_000;
    const TO_1970: i64 = 11_644_473_600;
    if t == 0 {
        return None;
    }
    let secs = i64::try_from(t / PER_SEC).ok()? - TO_1970;
    Some(Timestamp::new(secs, (t % PER_SEC) as u32 * 100))
}

/// Lays the archive out: every block's needs, every file's place.
pub(super) fn lay_out(
    archive: &mut Archive,
    names_encrypted: bool,
    data_end: u64,
    limits: &ArchiveLimits,
) -> Result<Info> {
    let disagree = || fatal("its table of contents is damaged: sizes disagree");
    let blocks: Vec<BlockInfo> = archive
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| BlockInfo::of(archive, i, b))
        .collect();
    let packed = archive
        .pack_sizes()
        .iter()
        .try_fold(archive.pack_pos(), |sum, n| sum.checked_add(*n))
        .and_then(|e| e.checked_add(SIGNATURE_HEADER));
    if packed.is_none_or(|e| e > data_end) {
        return Err(fatal(
            "its table of contents is damaged: data runs past its end",
        ));
    }
    for b in &blocks {
        if ratio_exceeded(limits, b.unpacked, b.packed) {
            return Err(limits.over_ratio());
        }
    }
    let mut filled = vec![0u64; blocks.len()];
    let mut files = Vec::with_capacity(archive.files.len());
    let mut trial: Option<usize> = None;
    for (i, e) in archive.files.iter_mut().enumerate() {
        let mut f = FileInfo {
            offset: 0,
            size: 0,
            crc: None,
            block: None,
        };
        if e.has_stream {
            let b = archive
                .stream_map
                .file_block_index
                .get(i)
                .copied()
                .flatten()
                .filter(|&b| b < blocks.len())
                .ok_or_else(disagree)?;
            f.offset = filled[b];
            f.size = e.size;
            f.crc = e.has_crc.then_some(e.crc as u32);
            f.block = Some(u32::try_from(b).map_err(|_| disagree())?);
            filled[b] = filled[b].checked_add(e.size).ok_or_else(disagree)?;
            if blocks[b].encrypted
                && f.crc.is_some()
                && f.size > 0
                && trial.is_none_or(|t| {
                    let t: &FileInfo = &files[t];
                    f.offset + f.size < t.offset + t.size
                })
            {
                trial = Some(i);
            }
        }
        e.has_crc = false;
        files.push(f);
    }
    // The decoder insists on it too, but only at a block's end.
    if blocks.iter().zip(&filled).any(|(b, &n)| b.unpacked != n) {
        return Err(disagree());
    }
    Ok(Info {
        archive: std::mem::take(archive),
        blocks,
        files,
        trial,
        names_encrypted,
    })
}

/// The targets of the links among `links` (file numbers, ascending) that
/// can be had within [`LINK_BUDGET`].
pub(super) fn read_links<R: Read + std::io::Seek>(
    info: &Info,
    links: &[usize],
    source: &mut Windowed<R>,
    failed: &ContainerError,
    max_len: usize,
) -> Result<HashMap<usize, Vec<u8>>> {
    let mut targets = HashMap::new();
    let mut budget = LINK_BUDGET;
    let mut left = links;
    while let Some(&first) = left.first() {
        let block = info.files[first].block;
        let n = left.partition_point(|&f| info.files[f].block <= block);
        let (here, rest) = left.split_at(n);
        left = rest;
        let Some(index) = block.map(|b| b as usize) else {
            continue;
        };
        let b = &info.blocks[index];
        if b.encrypted || b.check().is_err() {
            continue;
        }
        // Those behind the budget's end stay unread, and so do those too
        // long for a path.
        let wanted: HashSet<usize> = here
            .iter()
            .copied()
            .filter(|&f| {
                let f = &info.files[f];
                f.size <= max_len as u64
                    && f.offset.saturating_add(f.size).saturating_add(b.memory) <= budget
            })
            .collect();
        let Some(&last) = wanted.iter().max() else {
            continue;
        };
        budget -= info.files[last].offset + info.files[last].size + b.memory;
        let mut file = info.archive.stream_map.block_first_file_index[index];
        let password = Password::empty();
        let done = BlockDecoder::new_with_memory_limit(
            1,
            b.limit_kb(),
            index,
            &info.archive,
            &password,
            source,
        )
        .for_each_entries(&mut |_, data| {
            let this = file;
            file += 1;
            if wanted.contains(&this) {
                let f = &info.files[this];
                let mut target = vec![0u8; f.size as usize];
                data.read_exact(&mut target)?;
                if f.crc.is_none_or(|c| c == crc32fast::hash(&target)) {
                    targets.insert(this, target);
                }
            }
            Ok(this < last)
        });
        if let Some(e) = failed.take() {
            return Err(BlockingSource::io_error(e));
        }
        if let Err(e) = done {
            // Damage in one block hides its links, not the archive.
            tracing::debug!(block = index, ?e, "7z links not read");
        }
    }
    Ok(targets)
}

/// Reads the table of contents, with a password if it needs one; whether it
/// did.
pub(super) fn read_archive<R: Read + std::io::Seek>(
    input: &mut Windowed<R>,
    failed: &ContainerError,
    src: &MountSource,
    limits: &ArchiveLimits,
) -> Result<(Archive, bool)> {
    let limit_kb = usize::try_from(header_limit(limits) >> 10).unwrap_or(usize::MAX >> 10);
    let mut read = |password: &Password| {
        let r = Archive::read_with_memory_limit(input, password, limit_kb);
        match failed.take() {
            Some(e) => Err(BlockingSource::io_error(e)),
            None => Ok(r),
        }
    };
    match read(&Password::empty())? {
        Ok(a) => return Ok((a, false)),
        Err(Error::PasswordRequired) => {}
        Err(e) => return Err(header_error(&e, limits)),
    }
    let handle = Handle::current();
    for attempt in 0..MAX_ATTEMPTS {
        src.options.cancel.check()?;
        let Some(secret) = handle.block_on(ask(src, attempt)) else {
            if attempt > 0 {
                break;
            }
            return Err(Box::new(
                VfsError::new(
                    ErrorKind::NeedsPassword,
                    "the file names in this 7z archive are encrypted",
                )
                .with_path(mount_root(src)),
            ));
        };
        let Some(password) = utf16(&secret) else {
            continue;
        };
        match read(&password)? {
            Ok(a) => return Ok((a, true)),
            // Not the password's doing: how the table is packed stands in
            // the open.
            Err(
                e @ (Error::MaxMemLimited { .. }
                | Error::Unsupported(_)
                | Error::UnsupportedCompressionMethod(_)),
            ) => {
                return Err(header_error(&e, limits));
            }
            Err(_) => {}
        }
    }
    // The header's own bytes passed their checksum before the password came
    // in, so damage is unlikely.
    Err(Box::new(
        VfsError::new(
            ErrorKind::BadPassword,
            "the password does not open this 7z archive",
        )
        .with_path(mount_root(src)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_convert() {
        // 2023-11-14T22:13:20Z.
        let t = (1_700_000_000u64 + 11_644_473_600) * 10_000_000 + 1_234_567;
        assert_eq!(
            timestamp(t),
            Some(Timestamp::new(1_700_000_000, 123_456_700))
        );
        assert_eq!(timestamp(0), None);
        assert!(timestamp(u64::MAX).is_some());
    }
}
