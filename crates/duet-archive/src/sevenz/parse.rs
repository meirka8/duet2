// SPDX-License-Identifier: MIT
//! Reading a 7z's table of contents: with a password if it needs one, its
//! sizes and places checked, link targets unpacked.

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;

use duet_types::{EntryKind, ErrorKind, Result, Timestamp, UnixPathBuf, VPath, VfsError};
use duet_vfs::mount::{BlockingSource, MountSource};
use sevenz_rust2::{Archive, BlockDecoder, Error, Password};
use tokio::runtime::Handle;

use super::block::{BlockInfo, SIGNATURE_HEADER};
use super::key::KeyedPassword;
use super::password::utf16;
use super::source::{ContainerError, Windowed};
use super::table::is_sound;
use super::{FileInfo, Info, MAGIC, fatal};
use crate::format::user_path;
use crate::index::IndexBuilder;
use crate::limits::{ArchiveLimits, ratio_exceeded};
use crate::solid::budget::MemBudget;
use crate::solid::source::CANCEL_GRAIN;
use crate::zip::{MAX_ATTEMPTS, ask};

/// The most that is unpacked (and allocated for it, all in all) to learn
/// where symbolic links point; what every coder puts out counts.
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

/// Bytes at the end of the file searched for a table of contents whose
/// place was never noted (as `sevenz-rust2` does).
const SEARCHED: u64 = 512;

pub(super) const HEADER: u8 = 0x01;
pub(super) const MAIN_STREAMS: u8 = 0x04;
pub(super) const FILES: u8 = 0x05;
pub(super) const PACK_INFO: u8 = 0x06;
pub(super) const SUB_STREAMS: u8 = 0x08;
const ENCODED_HEADER: u8 = 0x17;

/// The most a *packed* table's own description may take: some 50 bytes for
/// 7-Zip.
const MAX_DESCRIPTION: u64 = 64 << 10;

/// Where the table of contents is.
#[derive(Debug, Clone, Copy)]
pub(super) struct Contents {
    /// The file's first bytes.
    head: [u8; HEAD],
    /// Its place; the packed data has to end here.
    pub(super) at: u64,
    len: u64,
    /// Its checksum. `None` for one that had to be searched for.
    crc: Option<u32>,
    /// It is itself packed.
    packed: bool,
}

/// Finds the table of contents. Checks what the parser would report as mere
/// damage: the end of the archive, where that table is, is not in this file.
pub(super) fn locate(input: &mut (impl Read + Seek), src: &MountSource) -> Result<Contents> {
    let io = |e| Box::new(VfsError::from_io(e));
    let mut head = [0u8; HEAD];
    let read = input.read_exact(&mut head);
    if read.is_err() || !head.starts_with(MAGIC) {
        return match read {
            Err(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => Err(io(e)),
            _ => Err(fatal("it is not a 7z archive")),
        };
    }
    let word = |at: usize| u64::from_le_bytes(head[at..at + 8].try_into().expect("8 bytes"));
    let (offset, len) = (word(12), word(20));
    let start = SIGNATURE_HEADER.checked_add(offset);
    let end = start.and_then(|s| s.checked_add(len));
    let (Some(at), Some(_)) = (start, end.filter(|&e| e <= src.size)) else {
        return Err(incomplete(src));
    };
    let mut found = Contents {
        head,
        at,
        len,
        crc: Some(u32::from_le_bytes(head[28..].try_into().expect("4 bytes"))),
        packed: false,
    };
    if head[8..].iter().all(|&b| b == 0) {
        // The program that wrote it did not get to note the place.
        let n = (src.size - SIGNATURE_HEADER).min(SEARCHED);
        let mut last = vec![0u8; n as usize];
        input.seek(SeekFrom::Start(src.size - n)).map_err(io)?;
        input.read_exact(&mut last).map_err(io)?;
        let i = last
            .windows(2)
            .rposition(|w| matches!(w, [ENCODED_HEADER, PACK_INFO] | [HEADER, MAIN_STREAMS]))
            .filter(|_| last.last() == Some(&0))
            .ok_or_else(|| incomplete(src))?;
        found.at = src.size - n + i as u64;
        found.len = n - i as u64;
        found.crc = None;
    }
    if found.len > 0 {
        let mut first = [0u8];
        input.seek(SeekFrom::Start(found.at)).map_err(io)?;
        input.read_exact(&mut first).map_err(io)?;
        found.packed = first[0] == ENCODED_HEADER;
    }
    Ok(found)
}

fn incomplete(src: &MountSource) -> Box<VfsError> {
    let shown = user_path(src);
    let first_part = shown
        .inner()
        .file_name()
        .is_some_and(|n| n.ends_with(".001"));
    fatal(if first_part {
        "it is the first part of a split archive, which Duet can\u{2019}t open. Join the parts \
         into one file first"
    } else {
        "its end is missing. It may be an incomplete download, or one part of a split archive"
    })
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

/// The packed data has to end before `data_end`.
fn check_place(archive: &Archive, data_end: u64) -> Result<()> {
    let end = archive
        .pack_sizes()
        .iter()
        .try_fold(archive.pack_pos(), |sum, n| sum.checked_add(*n))
        .and_then(|e| e.checked_add(SIGNATURE_HEADER));
    if end.is_none_or(|e| e > data_end) {
        return Err(fatal(
            "its table of contents is damaged: data runs past its end",
        ));
    }
    Ok(())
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
    check_place(archive, data_end)?;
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

/// The container while it is being opened, and what that may take.
pub(super) struct Opening<'a, R> {
    pub(super) src: &'a MountSource,
    pub(super) input: &'a mut Windowed<R>,
    pub(super) failed: &'a ContainerError,
    pub(super) limits: ArchiveLimits,
    /// For decoder memory.
    pub(super) budget: Arc<MemBudget>,
    /// Nobody waits for the open any more.
    pub(super) cancelled: &'a dyn Fn() -> bool,
}

/// Why something was not unpacked.
enum Stop {
    /// It is damaged, or the password is wrong.
    Bad,
    /// The open ends here.
    Open(Box<VfsError>),
}

impl<R: Read + Seek> Opening<'_, R> {
    /// Unpacks block `index`, giving `each` its files in turn. `each` has to
    /// read them to their end with [`fill`], unless it returns `false`: a
    /// small block can unpack to a lot without a read of the container, and
    /// the decoder itself never asks whether to go on.
    fn unpack(
        &mut self,
        archive: &Archive,
        index: usize,
        block: &BlockInfo,
        password: &KeyedPassword,
        mut each: impl FnMut(&mut dyn Read) -> Result<bool, Stop>,
    ) -> Result<(), Stop> {
        // Before the memory is taken: it can last, and wait for others.
        if !block.prepare_key(password, self.cancelled) {
            return Err(Stop::Open(BlockingSource::cancelled_error()));
        }
        let charge = self.budget.charge(block.memory, Some(self.cancelled));
        let _charge = charge.map_err(|e| {
            Stop::Open(if (self.cancelled)() {
                BlockingSource::cancelled_error()
            } else {
                Box::new(VfsError::from_io(e))
            })
        })?;
        let mut stop = None;
        let done = BlockDecoder::new_with_memory_limit(
            1,
            block.limit_kb(),
            index,
            archive,
            password,
            self.input,
        )
        .for_each_entries(&mut |_, data| {
            each(data).map_err(|s| {
                stop = Some(s);
                Error::Other("stopped".into())
            })
        });
        // The container's own trouble comes first: it looks like damage.
        if let Some(e) = self.failed.take() {
            return Err(Stop::Open(BlockingSource::io_error(e)));
        }
        match (stop, done) {
            (Some(s), _) => Err(s),
            (None, Ok(_)) => Ok(()),
            (None, Err(e)) => {
                tracing::debug!(block = index, ?e, "7z block not unpacked");
                Err(Stop::Bad)
            }
        }
    }
}

/// Fills `out` in steps, asking `cancelled` before each.
fn fill(data: &mut dyn Read, out: &mut [u8], cancelled: &dyn Fn() -> bool) -> Result<(), Stop> {
    for part in out.chunks_mut(CANCEL_GRAIN) {
        if cancelled() {
            return Err(Stop::Open(BlockingSource::cancelled_error()));
        }
        data.read_exact(part).map_err(|_| Stop::Bad)?;
    }
    Ok(())
}

/// The targets of the links among `links` (file numbers, ascending) that
/// can be had within [`LINK_BUDGET`].
pub(super) fn read_links<R: Read + Seek>(
    open: &mut Opening<'_, R>,
    info: &Info,
    links: &[usize],
) -> Result<HashMap<usize, Vec<u8>>> {
    let mut targets = HashMap::new();
    let mut budget = LINK_BUDGET;
    let mut left = links;
    let mut scratch = Vec::new();
    let (max_len, cancelled) = (open.limits.max_path_len as u64, open.cancelled);
    while let Some(&first) = left.first() {
        if cancelled() {
            return Err(BlockingSource::cancelled_error());
        }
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
        let cost = |f: usize| {
            let f = &info.files[f];
            b.work(f.offset.saturating_add(f.size))
                .saturating_add(b.memory)
        };
        // Those behind the budget's end stay unread, and so do those too
        // long for a path.
        let wanted: HashSet<usize> = here
            .iter()
            .copied()
            .filter(|&f| info.files[f].size <= max_len && cost(f) <= budget)
            .collect();
        let Some(&last) = wanted.iter().max() else {
            continue;
        };
        budget -= cost(last);
        let mut file = info.archive.stream_map.block_first_file_index[index];
        let done = open.unpack(&info.archive, index, b, &KeyedPassword::default(), |data| {
            let this = file;
            file += 1;
            let f = &info.files[this];
            if wanted.contains(&this) {
                let mut target = vec![0u8; f.size as usize];
                fill(data, &mut target, cancelled)?;
                if f.crc.is_none_or(|c| c == crc32fast::hash(&target)) {
                    targets.insert(this, target);
                }
            } else {
                scratch.resize(CANCEL_GRAIN, 0);
                let mut size = f.size;
                while size > 0 {
                    let n = size.min(CANCEL_GRAIN as u64);
                    fill(data, &mut scratch[..n as usize], cancelled)?;
                    size -= n;
                }
            }
            Ok(this < last)
        });
        match done {
            // Damage in one block hides its links, not the archive.
            Ok(()) | Err(Stop::Bad) => {}
            Err(Stop::Open(e)) => return Err(e),
        }
    }
    Ok(targets)
}

/// Parses `table`, which has [`HEAD`] bytes of space in front. The parser is
/// given a little memory first and more if it asks, so that what is charged
/// for it (on top of the table) is about what it takes.
fn parse<L>(
    mut table: Vec<u8>,
    head: &[u8],
    limits: &ArchiveLimits,
    out: &mut IndexBuilder<L>,
) -> Result<std::result::Result<Archive, Error>> {
    if !is_sound(&table[HEAD..]) {
        return Ok(Err(Error::Other("unsound table".into())));
    }
    set_head(head, &mut table);
    let most = header_limit(limits);
    let len = table.len() as u64;
    let mut memory = len.saturating_mul(4).clamp(4 << 20, most);
    loop {
        out.hold(len.saturating_add(memory))?;
        let kb = usize::try_from(memory >> 10).unwrap_or(usize::MAX >> 10);
        let mut from = Cursor::new(&table);
        match Archive::read_with_memory_limit(&mut from, &Password::empty(), kb) {
            Err(Error::MaxMemLimited { .. }) if memory < most => {
                memory = memory.saturating_mul(2).min(most);
            }
            other => return Ok(other),
        }
    }
}

/// An archive of one file that says to be 16 bytes of AES and nothing else,
/// with these properties of the coder.
pub(super) fn empty_archive_of(aes: &[u8]) -> Option<Archive> {
    const SIZE: u8 = 16;
    let mut all = vec![0u8; HEAD];
    all.extend([HEADER, MAIN_STREAMS]);
    // One packed stream, at 0, and its size.
    all.extend([6, 0, 1, 9, SIZE, 0]);
    // One block, described here, of one method with properties.
    all.extend([7, 11, 1, 0, 1, 0x20 | 4]);
    all.extend(sevenz_rust2::EncoderMethod::ID_AES256_SHA256);
    all.push(u8::try_from(aes.len()).ok().filter(|n| *n < 0x80)?);
    all.extend(aes);
    // What it unpacks to.
    all.extend([12, SIZE, 0]);
    all.extend([SUB_STREAMS, 0]);
    all.extend([0, FILES, 1, 0, 0]);
    set_head(&HEAD_OF_7Z, &mut all);
    Archive::read_with_memory_limit(&mut Cursor::new(all), &Password::empty(), 4 << 10).ok()
}

/// How a 7z starts: the signature, and the version 7-Zip writes.
const HEAD_OF_7Z: [u8; 8] = [b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c, 0, 4];

/// A packed table of contents: an archive of a single file, that table.
struct PackedContents {
    archive: Archive,
    block: BlockInfo,
    /// It has a checksum, so what was unpacked is known to be right.
    checked: bool,
}

impl PackedContents {
    /// `description` is what lies at the table's place, `head` the file's
    /// first bytes.
    fn read(description: &[u8], head: &[u8]) -> std::result::Result<Self, Error> {
        let damaged = || Error::Other("bad packed header".into());
        // Its streams are described as an archive's are, except that the
        // list of files in them may be left out: they become the streams of
        // an archive with one nameless file, for the parser and the decoder
        // that read any other.
        let streams = description
            .strip_prefix(&[ENCODED_HEADER])
            .and_then(|s| s.strip_suffix(&[0]))
            .ok_or_else(damaged)?;
        let read = |sub_streams: &[u8]| {
            let mut all = vec![0u8; HEAD];
            all.extend([HEADER, MAIN_STREAMS]);
            all.extend(streams);
            all.extend(sub_streams);
            // End of the streams; one file, no properties; the end.
            all.extend([0, FILES, 1, 0, 0]);
            set_head(head, &mut all);
            Archive::read_with_memory_limit(&mut Cursor::new(all), &Password::empty(), 4 << 10)
        };
        let archive = match read(&[]) {
            Err(Error::Other(_)) => read(&[SUB_STREAMS, 0])?,
            other => other?,
        };
        let ([block], [file]) = (&archive.blocks[..], &archive.files[..]) else {
            return Err(damaged());
        };
        if !file.has_stream || file.size != block.get_unpack_size() {
            return Err(damaged());
        }
        Ok(PackedContents {
            block: BlockInfo::of(&archive, 0, block),
            checked: file.has_crc || block.has_crc,
            archive,
        })
    }

    /// Unpacks the table, behind the space for an archive's first bytes.
    fn unpack<R: Read + Seek, L>(
        &self,
        open: &mut Opening<'_, R>,
        password: &KeyedPassword,
        out: &mut IndexBuilder<L>,
    ) -> Result<Vec<u8>, Stop> {
        let cancelled = open.cancelled;
        let mut table = Vec::new();
        open.unpack(&self.archive, 0, &self.block, password, |data| {
            table = read_table(data, self.block.unpacked, cancelled, out)?;
            // The end, where the checksum is compared.
            match data.read(&mut [0u8]) {
                Ok(0) => Ok(true),
                _ => Err(Stop::Bad),
            }
        })?;
        Ok(table)
    }
}

/// Reads a table of contents of `len` bytes, behind the space for an
/// archive's first bytes.
fn read_table<L>(
    data: &mut dyn Read,
    len: u64,
    cancelled: &dyn Fn() -> bool,
    out: &mut IndexBuilder<L>,
) -> Result<Vec<u8>, Stop> {
    let size = len as usize + HEAD;
    let mut buf = vec![0u8; HEAD];
    while buf.len() < size {
        let (at, n) = (buf.len(), CANCEL_GRAIN.min(size - buf.len()));
        if at + n > buf.capacity() {
            // Grown as the data comes: how much is only claimed. Both
            // copies count while it moves.
            let capacity = (buf.capacity() * 2).clamp(at + n, size);
            out.hold((at + capacity) as u64).map_err(Stop::Open)?;
            buf.try_reserve_exact(capacity - at).map_err(|_| {
                Stop::Open(Box::new(VfsError::new(
                    ErrorKind::Memory,
                    "there is not enough memory for its table of contents",
                )))
            })?;
        }
        buf.resize(at + n, 0);
        fill(data, &mut buf[at..], cancelled)?;
    }
    Ok(buf)
}

/// The length of an archive's first bytes.
const HEAD: usize = SIGNATURE_HEADER as usize;

/// Makes `all` an archive without data: from [`HEAD`] on it is a table of
/// contents, and gets the first bytes to go with it. The format's version is
/// that in `head`.
fn set_head(head: &[u8], all: &mut [u8]) {
    let (first, contents) = all.split_at_mut(HEAD);
    first[..8].copy_from_slice(&head[..8]);
    first[12..20].fill(0);
    first[20..28].copy_from_slice(&(contents.len() as u64).to_le_bytes());
    first[28..].copy_from_slice(&crc32fast::hash(contents).to_le_bytes());
    let crc = crc32fast::hash(&first[12..]);
    first[8..12].copy_from_slice(&crc.to_le_bytes());
}

/// Reads the table of contents, with a password if it needs one; whether it
/// did. What the parser takes stays charged to `out`.
pub(super) fn read_archive<R: Read + Seek, L>(
    open: &mut Opening<'_, R>,
    contents: &Contents,
    out: &mut IndexBuilder<L>,
) -> Result<(Archive, bool)> {
    let limits = open.limits;
    let too_large = || {
        let (max_kb, actaul_kb) = (0, 0);
        header_error(&Error::MaxMemLimited { max_kb, actaul_kb }, &limits)
    };
    if contents.len > header_limit(&limits) {
        return Err(too_large());
    }
    let damaged = || fatal("its table of contents is damaged");
    let head = &contents.head;
    let noted = crc32fast::hash(&head[12..]).to_le_bytes() == head[8..12];
    if contents.crc.is_some() && !noted {
        return Err(damaged());
    }
    let wrong_sum = |b: &[u8]| contents.crc.is_some_and(|c| c != crc32fast::hash(b));
    if !contents.packed {
        let table = match open.input.seek(SeekFrom::Start(contents.at)) {
            Ok(_) => read_table(open.input, contents.len, open.cancelled, out),
            Err(_) => Err(Stop::Bad),
        };
        if let Some(e) = open.failed.take() {
            return Err(BlockingSource::io_error(e));
        }
        let table = match table {
            Ok(t) if !wrong_sum(&t[HEAD..]) => t,
            Ok(_) | Err(Stop::Bad) => return Err(damaged()),
            Err(Stop::Open(e)) => return Err(e),
        };
        let archive = parse(table, head, &limits, out)?.map_err(|e| header_error(&e, &limits))?;
        return Ok((archive, false));
    }
    if contents.len > MAX_DESCRIPTION {
        return Err(damaged());
    }
    let mut description = vec![0u8; contents.len as usize];
    let read = open
        .input
        .seek(SeekFrom::Start(contents.at))
        .and_then(|_| open.input.read_exact(&mut description));
    if let Err(e) = read {
        return Err(BlockingSource::io_error(open.failed.take().unwrap_or(e)));
    }
    if wrong_sum(&description) {
        return Err(damaged());
    }
    let packed = PackedContents::read(&description, head).map_err(|e| header_error(&e, &limits))?;
    // All of this stands in the open: no password would help.
    packed.block.check()?;
    check_place(&packed.archive, contents.at)?;
    if packed.block.unpacked.max(packed.block.memory) > header_limit(&limits) {
        return Err(too_large());
    }
    let src = open.src;
    // Unpacks and parses it. `Bad`: the password is wrong, if there is one.
    let mut read = |password: &KeyedPassword| -> Result<Archive, Stop> {
        let table = packed.unpack(open, password, out)?;
        if table.get(HEAD) != Some(&HEADER) {
            return Err(Stop::Bad);
        }
        match parse(table, head, &limits, out).map_err(Stop::Open)? {
            Ok(a) => Ok(a),
            // Without a checksum, a wrong password's noise got this far,
            // whatever it was then taken for.
            Err(_) if packed.block.encrypted && !packed.checked => Err(Stop::Bad),
            Err(e) => Err(Stop::Open(header_error(&e, &limits))),
        }
    };
    if !packed.block.encrypted {
        return match read(&KeyedPassword::default()) {
            Ok(a) => Ok((a, false)),
            Err(Stop::Bad) => Err(damaged()),
            Err(Stop::Open(e)) => Err(e),
        };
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
        if let Some(password) = utf16(&secret) {
            match read(&password) {
                Ok(a) => return Ok((a, true)),
                Err(Stop::Open(e)) => return Err(e),
                Err(Stop::Bad) => {}
            }
        }
        // The next open asks for another, instead of trying this again.
        if let Some(s) = &src.options.secrets {
            s.reject(&src.id, secret.serial());
        }
    }
    // The table's description passed its checksum before the password came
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
    use std::cell::Cell;
    use std::io::Write;

    use duet_types::MountId;
    use duet_vfs::memfs::MemFs;
    use duet_vfs::mount::MountOptions;

    use super::*;
    use crate::member::NameOptions;

    const MIB: usize = 1 << 20;

    /// An archive of LZMA2 under seven Delta filters, unpacking to `size`
    /// zeros: as its table of contents, or as a block in front of a link.
    fn chain(size: usize, table: bool) -> Vec<u8> {
        let mut o = lzma_rust2::Lzma2Options::with_preset(0);
        o.lzma_options.dict_size = 1 << 16;
        let mut w = lzma_rust2::Lzma2Writer::new(Vec::new(), o);
        w.write_all(&vec![0; size]).unwrap();
        let packed = w.finish().unwrap();
        let num = |n: usize| [&[0xff][..], &(n as u64).to_le_bytes()].concat();
        let mut s = [&[6, 0, 1, 9][..], &num(packed.len()), &[0, 7, 11, 1, 0, 8]].concat();
        s.extend([0x21, 3, 1, 0].repeat(7));
        s.extend([0x21, 0x21, 1, 8]);
        s.extend((0..7).flat_map(|i| [i, i + 1]));
        s.push(12);
        s.extend(num(size).repeat(8));
        s.push(0);
        let contents = if table {
            [&[0x17][..], &s, &[0]].concat()
        } else {
            // Two files, the second of 4 bytes and a link.
            s.extend([8, 13, 2, 9]);
            s.extend(num(size - 4));
            s.extend([0, 0, 5, 2, 0x15, 10, 1, 0]);
            s.extend(
                [0u32, S_IFLNK << 16 | UNIX_MODE]
                    .map(u32::to_le_bytes)
                    .concat(),
            );
            s.extend([0, 0]);
            [&[1, 4][..], &s].concat()
        };
        let mut all = vec![0u8; HEAD];
        all.extend(&contents);
        set_head(&[MAGIC, &[0, 4]].concat(), &mut all);
        all[12..20].copy_from_slice(&(packed.len() as u64).to_le_bytes());
        let crc = crc32fast::hash(&all[12..32]);
        all[8..12].copy_from_slice(&crc.to_le_bytes());
        all.splice(HEAD..HEAD, packed);
        all
    }

    /// Opens `bytes`, cancelled when that was asked for the `after`th time.
    /// The outcome, and how often it was asked.
    fn open_cancelled(bytes: &[u8], after: usize) -> (Result<usize>, usize) {
        let src = MountSource {
            id: MountId::local(),
            fs: Arc::new(MemFs::new()),
            path: VPath::local(UnixPathBuf::root()),
            size: bytes.len() as u64,
            spilled: false,
            confidential: false,
            options: MountOptions::default(),
        };
        let failed = ContainerError::default();
        let mut input = Windowed::new(Cursor::new(bytes), src.size, failed.clone());
        let contents = locate(&mut input, &src).unwrap();
        let asked = Cell::new(0);
        let mut open = Opening {
            src: &src,
            input: &mut input,
            failed: &failed,
            limits: ArchiveLimits::DEFAULT,
            budget: MemBudget::new(1 << 30),
            cancelled: &|| {
                asked.set(asked.get() + 1);
                asked.get() >= after
            },
        };
        let mut out: IndexBuilder<()> =
            IndexBuilder::new(ArchiveLimits::DEFAULT, NameOptions::UNIX, src.size);
        let links = read_archive(&mut open, &contents, &mut out).and_then(|(mut a, _)| {
            let info = lay_out(&mut a, false, contents.at, &ArchiveLimits::DEFAULT)?;
            Ok(read_links(&mut open, &info, &[1])?.len())
        });
        (links, asked.get())
    }

    /// The container is read once at the start; what comes out of it has to
    /// be stopped by itself.
    #[test]
    fn a_cancelled_open_stops_while_it_unpacks() {
        for table in [true, false] {
            let bytes = chain(20 * MIB, table);
            assert!(bytes.len() < 20_000);
            let (r, asked) = open_cancelled(&bytes, 10);
            assert_eq!(r.unwrap_err().kind(), ErrorKind::Retryable, "{table}");
            assert!(asked <= 11, "{table}: {asked}");
        }
        // Left alone, the link is read, and the table is found to be none.
        let (r, asked) = open_cancelled(&chain(20 * MIB, false), usize::MAX);
        assert_eq!(r.unwrap(), 1);
        assert!(asked >= 20 * MIB / CANCEL_GRAIN);
        let (r, _) = open_cancelled(&chain(MIB, true), usize::MAX);
        assert!(r.unwrap_err().message().contains("damaged"));
    }

    /// A key can take a minute, and wait for others before: the memory for
    /// the decoder is charged only once it is there.
    #[test]
    fn no_memory_is_held_while_a_key_is_made() {
        use sevenz_rust2::encoder_options::AesEncoderOptions;
        use sevenz_rust2::{ArchiveEntry, ArchiveWriter, Password};
        let mut w = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
        let mut aes = AesEncoderOptions::new(Password::new("right"));
        aes.num_cycles_power = 24;
        w.set_content_methods(vec![aes.into()]);
        w.set_encrypt_header(false);
        let data = Cursor::new(vec![1; 100]);
        w.push_archive_entry(ArchiveEntry::new_file("f"), Some(data))
            .unwrap();
        let bytes = w.finish().unwrap().into_inner();

        let src = MountSource {
            id: MountId::local(),
            fs: Arc::new(MemFs::new()),
            path: VPath::local(UnixPathBuf::root()),
            size: bytes.len() as u64,
            spilled: false,
            confidential: false,
            options: MountOptions::default(),
        };
        let failed = ContainerError::default();
        let mut input = Windowed::new(Cursor::new(&bytes[..]), src.size, failed.clone());
        let contents = locate(&mut input, &src).unwrap();
        let budget = MemBudget::new(1 << 30);
        let (armed, asked) = (Cell::new(false), Cell::new(0));
        let mut open = Opening {
            src: &src,
            input: &mut input,
            failed: &failed,
            limits: ArchiveLimits::DEFAULT,
            budget: budget.clone(),
            cancelled: &|| {
                if armed.get() {
                    assert_eq!(budget.used(), 0);
                    asked.set(asked.get() + 1);
                }
                asked.get() > 5
            },
        };
        let mut out: IndexBuilder<()> =
            IndexBuilder::new(ArchiveLimits::DEFAULT, NameOptions::UNIX, src.size);
        let (mut a, _) = read_archive(&mut open, &contents, &mut out).unwrap();
        let info = lay_out(&mut a, false, contents.at, &ArchiveLimits::DEFAULT).unwrap();
        armed.set(true);
        let password = Password::new(&"w".repeat(512)).into();
        let unpacked = open.unpack(&info.archive, 0, &info.blocks[0], &password, |_| Ok(false));
        assert!(matches!(unpacked, Err(Stop::Open(_))));
        assert_eq!(asked.get(), 6);
    }

    /// 40 MiB through eight coders are more than the 256 allowed.
    #[test]
    fn links_cost_every_coder() {
        let (r, asked) = open_cancelled(&chain(40 * MIB, false), usize::MAX);
        assert_eq!(r.unwrap(), 0);
        assert!(asked < 5, "nothing was unpacked: {asked}");
    }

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
