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
//! and the password is dropped. An encrypted file without a checksum is
//! only read once another one in its block has proven the password, and
//! refused where that is not to be had: it could be noise. Nothing is tried
//! while listing. An archive whose *names* are encrypted needs its password
//! to be mounted (`NeedsPassword`, with the path of the mount to set it
//! for); its index is confidential and not kept after the mount.
//!
//! # Hostile input
//!
//! Refused for the whole archive: headers that need more memory than
//! [`header_limit`]; more members, names, bytes or expansion than
//! [`ArchiveLimits`] (each block's ratio is checked by itself too); sizes
//! that disagree; data past the end of the file. A block that takes more
//! than [`MAX_BLOCK_MEMORY`] to decode, more than [`MAX_CODERS`] methods in
//! a row, data compressed twice, several keys made from one password, or a
//! method Duet has no decoder for (Deflate, Deflate64, Brotli, LZ4), is
//! refused when a file in it is opened, and the same holds for the packed
//! table of contents. Memory is charged before it is allocated: a decoder's
//! to the mount's budget and the program's, the parsed headers' to the
//! program's (`solid/budget.rs`).
//!
//! An open that nobody waits for ends within 64 KiB of unpacked data: Duet
//! unpacks the packed table and the links itself, since the parser would
//! only notice at its next read of the file. A read nobody waits for ends
//! the same way, or, while its decoder gives nothing out, after some 1 MiB
//! of the file ([`worker`]). Making a key from the password takes seconds
//! at the highest work factor with the longest password
//! ([`LONGEST_PASSWORD`]). Nobody waits for one that is not wanted any more,
//! but the work itself runs to its end, on a thread of its own ([`key`]).
//! So does parsing a table once it is unpacked, which a look at large ones
//! beforehand keeps short ([`table`]).
//!
//! Not supported: split archives (`.7z.001`), self-extracting ones, and
//! archives with a name that is not valid UTF-16 (refused as a whole by the
//! header parser).

mod block;
mod key;
mod parse;
mod password;
mod source;
mod stream;
mod table;
mod worker;

use std::io::Cursor;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, Result, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::{BlockingSource, MountSource};
use sevenz_rust2::Archive;
use tokio::runtime::Handle;

pub use block::{MAX_BLOCK_MEMORY, MAX_CODERS};
pub use parse::{LINK_BUDGET, header_limit};
pub use password::{LONGEST_PASSWORD, PASSWORD_TRIAL};
pub use worker::{MIN_CHARGE, POOL_SIZE};

use crate::container::open_container;
use crate::format::{ArchiveFormat, ParseMode, Probe};
use crate::index::{ArchiveIndex, FileMember, IndexBuilder, MemberMeta, RawKind, RawMember};
use crate::io::RangeReader;
use crate::member::{NameEncoding, NameOptions, RejectReason};
use crate::registry::has_extension;
use crate::solid::budget::{MOUNT_DECODER_MEMORY, MemBudget};
use crate::solid::spill::{MemberSpills, SpillConfig};
use crate::solid::stream::MemberStream;
use crate::zip::crypto::Body;
use crate::zip::stream::StoredMember;
use block::BlockInfo;
use parse::{Kind, Opening, kind_of, lay_out, locate, read_archive, read_links, timestamp};
use source::{ContainerError, Windowed};
use stream::{Ctx, Key, Member, Shared};
use worker::Pool;

/// File name extensions of the format.
pub const EXTENSIONS: &[&str] = &["7z"];

const MAGIC: &[u8] = b"7z\xbc\xaf\x27\x1c";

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
    /// The table of contents needed a password, so everything in the
    /// archive is confidential, unencrypted blocks included.
    names_encrypted: bool,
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
            MemBudget::for_mount(MOUNT_DECODER_MEMORY, false),
            MemberSpills::new(None, SpillConfig::OFF),
        )
    }
}

impl SevenZState {
    fn new(budget: Arc<MemBudget>, spills: MemberSpills) -> Self {
        let shared = Arc::new(Shared {
            pool: Pool::default(),
            budget,
            spills,
            counters: Arc::default(),
            damaged: Mutex::default(),
        });
        let weak = Arc::downgrade(&shared);
        shared
            .budget
            .set_reclaimer(move |which| weak.upgrade().is_some_and(|s| s.pool.evict_one(which)));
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

    /// Test hook: what the budget does when it needs room.
    #[doc(hidden)]
    pub fn evict_one(&self, which: &dyn Fn(u64) -> bool) -> bool {
        self.shared.pool.evict_one(which)
    }

    /// Member spill files held.
    pub fn spill_files(&self) -> usize {
        self.shared.spills.files()
    }
}

fn fatal(message: impl Into<String>) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Fatal, message.into()))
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
        let cancelled = input.cancel_probe();
        let mut input = Windowed::new(input, src.size, failed.clone());
        let contents = locate(&mut input, src).map_err(|e| match failed.take() {
            Some(e) => BlockingSource::io_error(e),
            None => e,
        })?;
        let mut open = Opening {
            src,
            input: &mut input,
            failed: &failed,
            limits,
            budget: MemBudget::for_mount(self.decoder_memory, src.options.background),
            cancelled: &cancelled,
        };
        let (mut archive, names_encrypted) = read_archive(&mut open, &contents, out)?;
        if names_encrypted {
            out.mark_confidential();
        }
        if archive.files.len() as u64 > limits.max_members
            || archive.files.len() > u32::MAX as usize
        {
            return Err(limits.over_members());
        }
        let mut info = lay_out(&mut archive, names_encrypted, contents.at, &limits)?;
        let links: Vec<usize> = (0..info.files.len())
            .filter(|&i| kind_of(&info.archive.files[i]).0 == Kind::Link)
            .collect();
        let mut targets = read_links(&mut open, &info, &links)?;
        let names: Vec<String> = info
            .archive
            .files
            .iter_mut()
            .map(|f| std::mem::take(&mut f.name))
            .collect();
        let info = Arc::new(info);
        for (i, name) in names.into_iter().enumerate() {
            if i % 1024 == 0 && cancelled() {
                return Err(BlockingSource::cancelled_error());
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
            MemBudget::for_mount(self.decoder_memory, src.options.background),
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
        let index = index as usize;
        if file.size == 0 {
            return Ok(Box::new(Cursor::new(Vec::new())));
        }
        // What no password can help with is said before asking for one.
        block.check()?;
        if block.encrypted && file.crc.is_none() && Self::own_trial(info, index).is_none() {
            return Err(fatal(
                "the archive has no checksum for this file, so Duet can\u{2019}t tell whether a \
                 password is right or its contents are noise",
            ));
        }
        if let Some(at) = block.stored_at {
            if block.packed != block.unpacked {
                return Err(fatal("the archive is damaged: sizes disagree"));
            }
            let raw = RangeReader::new(open_container(src).await?, at + file.offset, file.size)
                .await
                .map_err(|e| Box::new(VfsError::from_io(e)))?;
            return Ok(Box::new(StoredMember::new(Body::Plain(raw), file.crc)));
        }
        let key = if block.encrypted {
            Some(Self::unlock(src, state, info, index, file.crc.is_none()).await?)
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
        Ok(Box::new(MemberStream::new(Member {
            ctx,
            file: member.data.file as usize,
            block: index,
        })))
    }

    fn locality(&self, data: &SevenZData) -> Option<u64> {
        // Files are numbered in the order they lie in the blocks.
        Some(u64::from(data.file))
    }
}
