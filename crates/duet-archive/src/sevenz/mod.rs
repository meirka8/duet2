// SPDX-License-Identifier: MIT
//! 7z archives, read only (T-6.1.5, FR-VFS-02).
//!
//! The headers and the codecs are `sevenz-rust2`'s; everything that decides
//! what an archive may cost, what its names become and who gets its
//! password is here. (The scheme is `sevenz:`, as a URI scheme starts with
//! a letter.)
//!
//! # Indexing
//!
//! A 7z has its directory at the end, compressed as a whole, so listing it
//! decodes only that. The one exception are symbolic links, whose targets
//! are file contents: they are unpacked while indexing as far as
//! [`LINK_BUDGET`] goes, and counted as hidden beyond it, or when they are
//! encrypted (an index never holds what a password protects, unless all of
//! it does).
//!
//! # Reading
//!
//! Files lie one after another in *blocks* that can only be unpacked from
//! their start; a solid archive has few, large ones. [`worker`] keeps
//! decoders where they stopped, so reading the files in archive order
//! (`read_locality`) is one pass over each block. Members of uncompressed,
//! unencrypted blocks are read in place (`CHEAP_SEEK`); every other seek
//! back unpacks the block again, or reads the mount's spill files.
//! Every file is checked against its CRC-32 before its last bytes are
//! handed out, wherever the reader seeked.
//!
//! # Passwords
//!
//! 7zAES has no password check: a wrong one yields noise. Before the first
//! file is read with a new password, it is tried on the file that takes the
//! least unpacking, up to [`PASSWORD_TRIAL`] bytes: a mismatch there is
//! `BadPassword`. Without such a file the verdict comes with the checksum
//! at the end, as [`WrongPasswordOrDamaged`](crate::zip::WrongPasswordOrDamaged),
//! and the password is dropped. Nothing is tried while listing. An archive
//! whose *names* are encrypted needs its password to be mounted
//! (`NeedsPassword`, with the path of the mount to set it for); its index
//! is confidential and not kept after the mount.
//!
//! # Hostile input
//!
//! Refused for the whole archive: headers that need more memory than
//! [`header_limit`]; more members, names, bytes or expansion than
//! [`ArchiveLimits`] (each block's ratio is checked by itself too); sizes
//! that disagree; data past the end of the file. A block that takes more
//! than [`MAX_BLOCK_MEMORY`] to decode, or a method Duet has no decoder for
//! (Deflate, Deflate64, Brotli, LZ4), is refused when a file in it is
//! opened. Decoder memory is charged to a budget per mount before it is
//! allocated.
//!
//! Not supported: split archives (`.7z.001`), self-extracting ones, and
//! archives with a name that is not valid UTF-16 (refused as a whole by the
//! header parser).

mod block;
mod source;
mod stream;
mod worker;

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use duet_types::{Caps, EntryKind, ErrorKind, Result, Timestamp, UnixPathBuf, VPath, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::{BlockingSource, MountSource, Secret};
use sevenz_rust2::{Archive, BlockDecoder, Error, Password};
use tokio::runtime::Handle;
use zeroize::Zeroizing;

pub use block::MAX_BLOCK_MEMORY;
pub use worker::{MIN_CHARGE, POOL_SIZE};

use crate::container::open_container;
use crate::format::{ArchiveFormat, ParseMode, Probe, user_path};
use crate::index::{ArchiveIndex, FileMember, IndexBuilder, MemberMeta, RawKind, RawMember};
use crate::io::RangeReader;
use crate::limits::{ArchiveLimits, ratio_exceeded};
use crate::member::{NameEncoding, NameOptions, RejectReason};
use crate::registry::has_extension;
use crate::solid::budget::{MOUNT_DECODER_MEMORY, MemBudget};
use crate::solid::spill::{MemberSpills, SpillConfig};
use crate::zip::crypto::{Body, UsedSecret};
use crate::zip::stream::StoredMember;
use crate::zip::{MAX_ATTEMPTS, ask};
use block::{BlockInfo, SIGNATURE_HEADER};
use source::{ContainerError, Windowed};
use stream::{Ctx, Key, MemberStream, Shared};
use worker::{Failure, Pool};

/// File name extensions of the format.
pub const EXTENSIONS: &[&str] = &["7z"];

const MAGIC: &[u8] = b"7z\xbc\xaf\x27\x1c";

/// The most that is unpacked to check a password before a file is read.
pub const PASSWORD_TRIAL: u64 = 16 << 20;

/// The most that is unpacked (and allocated for it, all in all) to learn
/// where symbolic links point.
pub const LINK_BUDGET: u64 = 256 << 20;

/// Unpacked per step of a password trial.
const TRIAL_STEP: usize = 256 * 1024;

/// The 7z format.
#[derive(Debug, Clone, Copy)]
pub struct SevenZFormat {
    /// The caps of the mount's spill files (there is no tail ring).
    pub spill: SpillConfig,
    /// Decoder memory one mount's reads may hold at once.
    pub decoder_memory: u64,
}

impl Default for SevenZFormat {
    fn default() -> Self {
        SevenZFormat {
            spill: SpillConfig {
                tail: 0,
                // Even a small file can cost a pass over a large block.
                min_member: 1,
                ..SpillConfig::DEFAULT
            },
            decoder_memory: MOUNT_DECODER_MEMORY,
        }
    }
}

/// One entry of the archive.
#[derive(Debug, Clone, Copy)]
struct FileInfo {
    /// Offset in its unpacked block.
    offset: u64,
    /// 0 for one without data.
    size: u64,
    crc: Option<u32>,
    /// `None` for one without data.
    block: Option<u32>,
}

/// What reading any member takes; shared by all locators of an index.
struct Info {
    /// The names are taken out (the index has them), and the checksums
    /// marked absent: the decoder would end a whole block at the first
    /// mismatch, so [`worker`] compares them itself, file by file.
    archive: Archive,
    blocks: Vec<BlockInfo>,
    files: Vec<FileInfo>,
    /// The encrypted file with a checksum that takes the least unpacking.
    trial: Option<usize>,
}

/// Where a 7z member is.
#[derive(Clone)]
pub struct SevenZData {
    info: Arc<Info>,
    file: u32,
}

impl std::fmt::Debug for SevenZData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SevenZData")
            .field("file", &self.file)
            .field("block", &self.file().block)
            .finish()
    }
}

impl SevenZData {
    fn file(&self) -> &FileInfo {
        &self.info.files[self.file as usize]
    }

    fn block(&self) -> Option<&BlockInfo> {
        Some(&self.info.blocks[self.file().block? as usize])
    }
}

/// A mount's decoders, their memory, its spill files, and the password last
/// found good.
pub struct SevenZState {
    shared: Arc<Shared>,
    /// Held while a password is tried, so that files opened together try
    /// it once.
    key: Arc<tokio::sync::Mutex<Option<Key>>>,
}

impl Default for SevenZState {
    fn default() -> Self {
        SevenZState::new(
            MOUNT_DECODER_MEMORY,
            MemberSpills::new(None, SpillConfig::OFF),
        )
    }
}

impl SevenZState {
    fn new(decoder_memory: u64, spills: MemberSpills) -> Self {
        let shared = Arc::new(Shared {
            pool: Pool::default(),
            budget: Arc::new(MemBudget::new(decoder_memory)),
            spills,
            counters: Arc::default(),
            damaged: Mutex::default(),
        });
        let weak = Arc::downgrade(&shared);
        shared
            .budget
            .set_reclaimer(move || weak.upgrade().is_some_and(|s| s.pool.evict_one()));
        SevenZState {
            shared,
            key: Arc::default(),
        }
    }

    /// Bytes unpacked by the mount's reads so far, wanted or passed over.
    pub fn decoded_bytes(&self) -> u64 {
        self.shared.counters.decoded.load(Ordering::Relaxed)
    }

    /// Decoders started so far.
    pub fn decoders_started(&self) -> u64 {
        self.shared.counters.started.load(Ordering::Relaxed)
    }

    /// Tells how many decoder threads there are, also once the mount is
    /// gone.
    pub fn live_decoders(&self) -> impl Fn() -> usize + Send + Sync + 'static {
        let counters = self.shared.counters.clone();
        move || counters.live.load(Ordering::SeqCst)
    }

    pub fn idle_decoders(&self) -> usize {
        self.shared.pool.len()
    }

    pub fn decoder_memory(&self) -> &MemBudget {
        &self.shared.budget
    }

    /// Member spill files held.
    pub fn spill_files(&self) -> usize {
        self.shared.spills.files()
    }
}

fn fatal(message: impl Into<String>) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Fatal, message.into()))
}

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

/// The password as 7z hashes it; `None` for one that cannot be right.
fn utf16(secret: &Secret) -> Option<Password> {
    let text = std::str::from_utf8(secret.expose()).ok()?;
    // The capacity is never outgrown, so no copy is left behind.
    let mut bytes = Zeroizing::new(Vec::with_capacity(text.len() * 2));
    let mut unit = [0u16; 2];
    for c in text.chars() {
        for u in c.encode_utf16(&mut unit) {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
    }
    (!bytes.is_empty()).then(|| Password::from_raw(&bytes))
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
fn data_end(input: &mut impl Read, src: &MountSource) -> Result<u64> {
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
enum Kind {
    File,
    Dir,
    Link,
    Special(EntryKind),
}

/// An entry's kind and Unix mode.
fn kind_of(e: &sevenz_rust2::ArchiveEntry) -> (Kind, Option<u32>) {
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
fn timestamp(t: u64) -> Option<Timestamp> {
    const PER_SEC: u64 = 10_000_000;
    const TO_1970: i64 = 11_644_473_600;
    if t == 0 {
        return None;
    }
    let secs = i64::try_from(t / PER_SEC).ok()? - TO_1970;
    Some(Timestamp::new(secs, (t % PER_SEC) as u32 * 100))
}

/// Lays the archive out: every block's needs, every file's place.
fn lay_out(archive: &mut Archive, data_end: u64, limits: &ArchiveLimits) -> Result<Info> {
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
    })
}

/// The targets of the links among `links` (file numbers, ascending) that
/// can be had within [`LINK_BUDGET`].
fn read_links<R: Read + std::io::Seek>(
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
fn read_archive<R: Read + std::io::Seek>(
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
            Err(e @ (Error::MaxMemLimited { .. } | Error::Unsupported(_))) => {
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

/// Sets a flag when dropped: ends a password trial whose caller is gone.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl SevenZFormat {
    /// The file to try a password on before reading from `block`: one of
    /// its own if that is cheap (blocks may have different passwords), else
    /// the archive's cheapest.
    fn trial_for(info: &Info, block: usize) -> Option<usize> {
        let cheap = |&f: &usize| {
            let f = &info.files[f];
            f.offset + f.size <= PASSWORD_TRIAL
        };
        let first = info.archive.stream_map.block_first_file_index[block];
        info.files[first..]
            .iter()
            .take_while(|f| f.offset <= PASSWORD_TRIAL)
            .take_while(|f| f.block.is_none_or(|b| b as usize == block))
            .position(|f| f.crc.is_some() && f.size > 0)
            .map(|i| first + i)
            .filter(cheap)
            .or_else(|| info.trial.filter(cheap))
    }

    /// Unpacks file `trial` with the context's password. Blocking.
    fn try_password(ctx: &Ctx, trial: usize, cancel: &Arc<AtomicBool>) -> Result<bool> {
        let file = ctx.info.files[trial];
        let block = file.block.unwrap_or(0) as usize;
        let mut worker = None;
        let mut done = 0;
        while done < file.size {
            let n = (file.size - done).min(TRIAL_STEP as u64) as usize;
            match ctx.read_block(&mut worker, block, file.offset + done, n, cancel) {
                Ok(_) => done += n as u64,
                Err(Failure::Damaged { .. }) => return Ok(false),
                Err(Failure::Io(e)) => return Err(Box::new(VfsError::from_io(e))),
                Err(Failure::Cancelled) => return Err(fatal("the read was abandoned")),
                Err(Failure::Refused(m)) => return Err(fatal(m)),
                Err(Failure::Gone) => {
                    return Err(fatal("the 7z decoder stopped unexpectedly"));
                }
            }
        }
        ctx.proven(&file, block);
        if let Some(w) = worker {
            ctx.shared.pool.release(w);
        }
        Ok(true)
    }

    /// The password for reading from `block`, tried out if that is cheap.
    async fn unlock(
        src: &MountSource,
        state: &SevenZState,
        info: &Arc<Info>,
        block: usize,
    ) -> Result<Key> {
        let needs = || {
            Box::new(VfsError::new(
                ErrorKind::NeedsPassword,
                "this 7z member is protected by AES-256 encryption",
            ))
        };
        let source = src.options.secrets.clone().ok_or_else(needs)?;
        let mut known = state.key.lock().await;
        for attempt in 0..MAX_ATTEMPTS {
            let Some(secret) = ask(src, attempt).await else {
                if attempt == 0 {
                    // Forgotten since: no copy is kept here either.
                    *known = None;
                    return Err(needs());
                }
                break;
            };
            if let Some(key) = known.as_ref().filter(|k| k.used.serial == secret.serial()) {
                return Ok(key.clone());
            }
            let Some(password) = utf16(&secret) else {
                continue;
            };
            let key = Key {
                password,
                used: Arc::new(UsedSecret {
                    source: source.clone(),
                    mount: src.id.clone(),
                    serial: secret.serial(),
                }),
                proven: Arc::default(),
            };
            drop(secret);
            if let Some(trial) = Self::trial_for(info, block) {
                let ctx = Ctx {
                    src: src.clone(),
                    info: info.clone(),
                    shared: state.shared.clone(),
                    handle: Handle::current(),
                    key: Some(key.clone()),
                };
                let guard = CancelOnDrop(Arc::default());
                let cancel = guard.0.clone();
                let good = ctx
                    .handle
                    .clone()
                    .spawn_blocking(move || Self::try_password(&ctx, trial, &cancel))
                    .await
                    .map_err(|e| fatal(format!("checking the password failed: {e}")))??;
                drop(guard);
                if !good {
                    continue;
                }
            }
            *known = Some(key.clone());
            return Ok(key);
        }
        Err(Box::new(VfsError::new(
            ErrorKind::BadPassword,
            "the password does not open this 7z member",
        )))
    }
}

#[async_trait]
impl ArchiveFormat for SevenZFormat {
    type Locator = SevenZData;
    type MountState = SevenZState;

    fn scheme(&self) -> &'static str {
        "sevenz"
    }

    fn describe(&self) -> &'static str {
        "7z archive"
    }

    fn probe_len(&self) -> usize {
        MAGIC.len()
    }

    fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe {
        if head.starts_with(MAGIC) {
            Probe::Magic
        } else if has_extension(file_name, EXTENSIONS) {
            Probe::Extension
        } else {
            Probe::No
        }
    }

    fn name_options(&self) -> NameOptions {
        // Names are UTF-16 with `/` between components on every system.
        NameOptions {
            encoding: NameEncoding::Utf8,
            backslash_is_separator: false,
        }
    }

    fn parse_mode(&self) -> ParseMode {
        ParseMode::Blocking
    }

    fn parse_blocking(
        &self,
        src: &MountSource,
        input: &mut BlockingSource,
        out: &mut IndexBuilder<SevenZData>,
    ) -> Result<()> {
        let limits = *out.limits();
        let failed = ContainerError::default();
        let mut input = Windowed::new(input, src.size, failed.clone());
        let data_end = data_end(&mut input, src).map_err(|e| match failed.take() {
            Some(e) => BlockingSource::io_error(e),
            None => e,
        })?;
        let (mut archive, names_encrypted) = read_archive(&mut input, &failed, src, &limits)?;
        if names_encrypted {
            out.mark_confidential();
        }
        if archive.files.len() as u64 > limits.max_members
            || archive.files.len() > u32::MAX as usize
        {
            return Err(limits.over_members());
        }
        let mut info = lay_out(&mut archive, data_end, &limits)?;
        let links: Vec<usize> = (0..info.files.len())
            .filter(|&i| kind_of(&info.archive.files[i]).0 == Kind::Link)
            .collect();
        let mut targets = read_links(&info, &links, &mut input, &failed, limits.max_path_len)?;
        let names: Vec<String> = info
            .archive
            .files
            .iter_mut()
            .map(|f| std::mem::take(&mut f.name))
            .collect();
        let info = Arc::new(info);
        for (i, name) in names.into_iter().enumerate() {
            if i % 1024 == 0 {
                src.options.cancel.check()?;
            }
            let e = &info.archive.files[i];
            if e.is_anti_item {
                out.reject(name.as_bytes(), RejectReason::DeleteMarker)?;
                continue;
            }
            let (kind, mode) = kind_of(e);
            let kind = match kind {
                Kind::File => RawKind::File {
                    size: info.files[i].size,
                    // Known per block only, and checked there.
                    compressed: None,
                    data: SevenZData {
                        info: info.clone(),
                        file: i as u32,
                    },
                },
                Kind::Dir => RawKind::Dir,
                // An empty target is refused as `BadLinkTarget`.
                Kind::Link => RawKind::Symlink {
                    target: targets.remove(&i).unwrap_or_default(),
                },
                Kind::Special(k) => RawKind::Special(k),
            };
            out.add(RawMember {
                name: name.as_bytes(),
                kind,
                meta: MemberMeta {
                    modified: e
                        .has_last_modified_date
                        .then(|| timestamp(e.last_modified_date.into()))
                        .flatten(),
                    mode: mode.map(|m| m & 0o7777),
                    uid: None,
                    gid: None,
                },
            })?;
        }
        Ok(())
    }

    fn locator_bytes(&self, index: &ArchiveIndex<SevenZData>) -> u64 {
        // One table, shared by all members.
        let info = (0..index.node_count())
            .filter_map(|i| u32::try_from(i).ok())
            .find_map(|id| index.file(id))
            .map(|f| &f.data.info);
        info.map_or(0, |i| {
            let a = &i.archive;
            let blocks: usize = a
                .blocks
                .iter()
                .map(|b| {
                    size_of_val(b)
                        + b.coders
                            .iter()
                            .map(|c| size_of_val(c) + c.properties().len() + 16)
                            .sum::<usize>()
                })
                .sum();
            (blocks
                // Per file: the entry, its block, and the sizes and
                // checksums the parser keeps.
                + a.files.capacity() * (size_of::<sevenz_rust2::ArchiveEntry>() + 32)
                + a.pack_sizes().len() * 24
                + i.blocks.capacity() * size_of::<BlockInfo>()
                + i.files.capacity() * size_of::<FileInfo>()) as u64
        })
    }

    fn mount_state(
        &self,
        src: &MountSource,
        _index: &ArchiveIndex<SevenZData>,
    ) -> Result<SevenZState> {
        Ok(SevenZState::new(
            self.decoder_memory,
            MemberSpills::new(src.options.scratch.clone(), self.spill),
        ))
    }

    fn member_caps(&self, parent: Caps) -> Caps {
        parent & Caps::RANDOM_READ
    }

    fn member_caps_for(&self, parent: Caps, data: &SevenZData) -> Caps {
        if data.block().is_none_or(|b| b.stored_at.is_some()) {
            parent & (Caps::RANDOM_READ | Caps::CHEAP_SEEK)
        } else {
            parent & Caps::RANDOM_READ
        }
    }

    fn is_encrypted(&self, data: &SevenZData) -> bool {
        data.block().is_some_and(|b| b.encrypted)
    }

    async fn open_member(
        &self,
        src: &MountSource,
        state: &SevenZState,
        member: FileMember<'_, SevenZData>,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        let info = &member.data.info;
        let file = member.data.file();
        let (Some(index), Some(block)) = (file.block, member.data.block()) else {
            return Ok(Box::new(Cursor::new(Vec::new())));
        };
        if file.size == 0 {
            return Ok(Box::new(Cursor::new(Vec::new())));
        }
        // What no password can help with is said before asking for one.
        block.check()?;
        if let Some(at) = block.stored_at {
            if block.packed != block.unpacked {
                return Err(fatal("the archive is damaged: sizes disagree"));
            }
            let raw = RangeReader::new(open_container(src).await?, at + file.offset, file.size)
                .await
                .map_err(|e| Box::new(VfsError::from_io(e)))?;
            return Ok(Box::new(StoredMember::new(Body::Plain(raw), file.crc)));
        }
        let index = index as usize;
        let key = if block.encrypted {
            Some(Self::unlock(src, state, info, index).await?)
        } else {
            None
        };
        let ctx = Arc::new(Ctx {
            src: src.clone(),
            info: info.clone(),
            shared: state.shared.clone(),
            handle: Handle::current(),
            key,
        });
        Ok(Box::new(MemberStream::new(
            ctx,
            member.data.file as usize,
            index,
        )))
    }

    fn locality(&self, data: &SevenZData) -> Option<u64> {
        // Files are numbered in the order they lie in the blocks.
        Some(u64::from(data.file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_passwords_convert() {
        // 2023-11-14T22:13:20Z.
        let t = (1_700_000_000u64 + 11_644_473_600) * 10_000_000 + 1_234_567;
        assert_eq!(
            timestamp(t),
            Some(Timestamp::new(1_700_000_000, 123_456_700))
        );
        assert_eq!(timestamp(0), None);
        assert!(timestamp(u64::MAX).is_some());

        let p = utf16(&Secret::from_slice("a\u{e9}\u{1f600}".as_bytes())).unwrap();
        assert_eq!(p.as_slice(), [0x61, 0, 0xe9, 0, 0x3d, 0xd8, 0x00, 0xde]);
        assert!(utf16(&Secret::from_slice(b"")).is_none());
        assert!(utf16(&Secret::from_slice(b"\xff")).is_none());
    }
}
