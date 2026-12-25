// SPDX-License-Identifier: MIT
//! The tar family: `.tar`, `.tar.gz`/`.tgz`, `.tar.bz2`/`.tbz2`,
//! `.tar.xz`/`.txz`, `.tar.zst`/`.tzst` (T-6.1.4, FR-VFS-02).
//!
//! One scheme, `tar:`, for every variant: the codec is found by the
//! container's magic bytes when it is mounted (a `.tgz` that is really a
//! plain tar opens as one).
//!
//! # Indexing
//!
//! A tar has no directory: its headers are interleaved with the data, so
//! listing it means walking the whole stream once. That walk runs on the
//! runtime's blocking pool ([`ParseMode::Blocking`]), cancellable through
//! the open's token, while the caller (the UI) awaits the mount on the
//! core runtime; the listing is available as soon as the walk ends. A
//! plain tar's data is skipped by seeking; a compressed one is
//! decompressed in full -- the only way to find its headers -- and while
//! it is, the codec records checkpoints into a seek index (see
//! [`codec`]). The walk also enforces the ratio limit on the decompressed
//! bytes as they come, so a bomb is refused early, whatever its headers
//! declare.
//!
//! # Reading
//!
//! - Plain tar, regular members: a [`crate::io::RangeReader`] over the
//!   container (`RANDOM_READ | CHEAP_SEEK`).
//! - Compressed members, and sparse members of either: a
//!   [`stream::MemberStream`] decoding on the blocking pool from the best
//!   idle decoder of the mount or from the nearest checkpoint
//!   (`RANDOM_READ`; a seek re-decompresses from a checkpoint, so no
//!   `CHEAP_SEEK`).
//!
//! The seek index lives in every member's locator (one shared `Arc`), so
//! the mount table's index cache keeps it across teardown with the rest of
//! the index: re-entering an archive neither re-walks nor re-indexes it.
//! It is not written to disk.
//!
//! # Tree
//!
//! Hard links are second names for an earlier file member (the new node
//! reads the same bytes); a hard link to anything else, or to a later
//! member, is rejected (`BadLinkTarget`). Symlinks, directories, devices
//! and FIFOs go to the builder, which applies the framework's tree policy
//! (later duplicates win, as `tar x` leaves them).

// With every codec feature off only the plain codec is left.
#[cfg_attr(
    not(any(
        feature = "tar-gz",
        feature = "tar-bz2",
        feature = "tar-xz",
        feature = "tar-zstd"
    )),
    allow(dead_code)
)]
mod codec;
mod header;
mod parse;
mod stream;

#[cfg(feature = "tar-bz2")]
mod bz2;
#[cfg(feature = "tar-gz")]
mod gz;
#[cfg(feature = "tar-xz")]
mod xz;
#[cfg(feature = "tar-zstd")]
mod zst;

use std::collections::HashSet;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, Result, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::{BlockingSource, MountSource};
use tokio::runtime::Handle;

pub(crate) use codec::{Awaited, Decode, Window, Windowed};
pub use codec::{Checkpoint, Codec, Restart, SeekIndex, SeekShared};
#[cfg(feature = "cab")]
pub(crate) use codec::{InBuf, corrupt};
pub use header::{Chunk, MAX_SPARSE_ENTRIES};
pub use parse::{MAX_EXTENSIONS, MAX_PAX, MAX_SPARSE_TOTAL};
pub use stream::{POOL_MAX_MEMORY, POOL_SIZE};

use crate::solid::budget::NoMemory;
pub use crate::solid::budget::{MOUNT_DECODER_MEMORY, MemBudget};
pub use crate::solid::spill::{RING_START, SpillConfig, TailRing};

use crate::container::open_container;
use crate::format::{ArchiveFormat, ParseMode, Probe};
use crate::index::{ArchiveIndex, FileMember, IndexBuilder, NodeId};
use crate::io::RangeReader;
use crate::registry::has_extension;
use crate::solid::spill::{MemberSpills, RingWriter};
use codec::Recorder;
pub(crate) use parse::TarInput;
use parse::Walk;
use stream::{Ctx, Layout, MemberStream, Pool};

/// Every file name extension the family uses.
pub const EXTENSIONS: &[&str] = &[
    "tar", "tar.gz", "tgz", "taz", "tar.bz2", "tbz", "tbz2", "tb2", "tar.xz", "txz", "tar.zst",
    "tzst", "tar.zstd",
];

/// Where a tar member's bytes are.
#[derive(Clone)]
pub struct TarData {
    /// Offset of the member's data in the (decompressed) tar stream.
    pub offset: u64,
    /// A sparse member's map; `None` for contiguous data.
    pub sparse: Option<Arc<[Chunk]>>,
    /// The archive's seek index, shared by all its members.
    pub seek: Arc<SeekShared>,
}

impl std::fmt::Debug for TarData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TarData")
            .field("offset", &self.offset)
            .field("sparse", &self.sparse.as_ref().map(|s| s.len()))
            .finish()
    }
}

/// A mount's decoder pool, decoder memory budget and member spills (see
/// `stream.rs`, `solid/spill.rs`): built empty (no I/O), filled by member reads.
pub struct TarState {
    pool: Arc<Pool>,
    budget: Arc<MemBudget>,
    spills: Arc<MemberSpills>,
}

impl Default for TarState {
    fn default() -> Self {
        TarState::new(
            MemBudget::for_mount(MOUNT_DECODER_MEMORY, false),
            MemberSpills::new(None, SpillConfig::OFF),
        )
    }
}

impl TarState {
    fn new(budget: Arc<MemBudget>, spills: MemberSpills) -> Self {
        let pool = Arc::new(Pool::default());
        let weak = Arc::downgrade(&pool);
        budget.set_reclaimer(move |which| weak.upgrade().is_some_and(|p| p.evict_one(which)));
        TarState {
            pool,
            budget,
            spills: Arc::new(spills),
        }
    }

    /// Idle decoders kept for reuse right now.
    pub fn idle_decoders(&self) -> usize {
        self.pool.idle()
    }

    /// Idle decoders dropped because the pool was full.
    pub fn pool_evictions(&self) -> u64 {
        self.pool.evictions()
    }

    /// The mount's decoder memory budget.
    pub fn decoder_memory(&self) -> &MemBudget {
        &self.budget
    }

    /// Bytes of member spills held.
    pub fn spilled_bytes(&self) -> u64 {
        self.spills.used()
    }

    /// Member spill files held.
    pub fn spill_files(&self) -> usize {
        self.spills.files()
    }

    /// Test hook: what the budget does when it needs room.
    #[doc(hidden)]
    pub fn evict_one(&self, which: &dyn Fn(u64) -> bool) -> bool {
        self.pool.evict_one(which)
    }

    /// Test hook: makes member spill writes fail (as a full disk).
    #[doc(hidden)]
    pub fn fail_spill_writes(&self, on: bool) {
        self.spills.fail_writes(on);
    }
}

/// The tar family.
#[derive(Debug, Clone, Copy)]
pub struct TarFormat {
    /// The spill cache's caps (solid streams only).
    pub spill: SpillConfig,
    /// Decoder memory (dictionaries, windows) one mount's reads may hold
    /// at once.
    pub decoder_memory: u64,
}

impl Default for TarFormat {
    fn default() -> Self {
        TarFormat {
            spill: SpillConfig::DEFAULT,
            decoder_memory: MOUNT_DECODER_MEMORY,
        }
    }
}

/// Bytes of a decompressed head the probe examines.
const PROBE_LEN: usize = 32 * 1024;

fn looks_like_tar(block: &[u8]) -> bool {
    let Ok(b) = <&[u8; header::BLOCK]>::try_from(block) else {
        return false;
    };
    !header::is_zero(b) && header::checksum_ok(b).is_ok()
}

/// The plain container, data skipped by seeking.
struct PlainInput<R> {
    r: BufReader<R>,
    pos: u64,
    size: u64,
}

impl<R: Read + Seek> TarInput for PlainInput<R> {
    fn read_full(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = read_full(&mut self.r, buf)?;
        self.pos += n as u64;
        Ok(n)
    }

    fn skip(&mut self, n: u64) -> io::Result<u64> {
        // The walker checked member sizes against the container; past its
        // end there is nothing to skip. A relative seek within the buffer
        // keeps it (small members cost no extra read).
        let n = n.min(self.size.saturating_sub(self.pos));
        let d = i64::try_from(n)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "skip overflows"))?;
        self.r.seek_relative(d)?;
        self.pos += n;
        Ok(n)
    }
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match r.read(&mut buf[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// A decompressed stream, teed into the tail ring when there is one.
struct DecodedInput<'a> {
    dec: Box<dyn Decode + 'a>,
    scratch: Vec<u8>,
    pos: u64,
    ring: Option<RingWriter>,
}

impl DecodedInput<'_> {
    fn decode(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.dec.decode(buf)?;
        if let Some(r) = &mut self.ring {
            r.feed(self.pos, &buf[..n]);
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl TarInput for DecodedInput<'_> {
    fn compressed_pos(&self) -> Option<u64> {
        Some(self.dec.input_pos())
    }

    fn read_full(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut done = 0;
        while done < buf.len() {
            let n = self.decode(&mut buf[done..])?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(done)
    }

    fn skip(&mut self, n: u64) -> io::Result<u64> {
        if self.scratch.is_empty() {
            self.scratch = vec![0u8; 256 * 1024];
        }
        let mut left = n;
        while left > 0 {
            let want = usize::try_from(left)
                .unwrap_or(usize::MAX)
                .min(self.scratch.len());
            let mut scratch = std::mem::take(&mut self.scratch);
            let got = self.decode(&mut scratch[..want]);
            self.scratch = scratch;
            let got = got?;
            if got == 0 {
                break;
            }
            left -= got as u64;
        }
        Ok(n - left)
    }
}

fn codec_error(codec: Codec, e: io::Error) -> Box<VfsError> {
    if e.get_ref()
        .is_some_and(|inner| inner.is::<duet_vfs::mount::Cancelled>())
    {
        return BlockingSource::io_error(e);
    }
    if NoMemory::is(&e) {
        return Box::new(VfsError::from_io(e));
    }
    Box::new(VfsError::new(
        ErrorKind::Fatal,
        format!("cannot read the {} stream: {e}", codec.name()),
    ))
}

/// See [`TarFormat::index_with`].
type Walker<'a> = dyn FnMut(&mut dyn TarInput, Option<u64>) -> Result<u64> + 'a;

impl TarFormat {
    /// Indexes the tar, compressed or not, that is all of `input`: `size`
    /// bytes of the container. Also for the tars other formats contain;
    /// `shared` says where in the container theirs is.
    pub(crate) fn index(
        &self,
        src: &MountSource,
        input: &mut (impl Read + Seek + Send + Awaited),
        size: u64,
        out: &mut IndexBuilder<TarData>,
        shared: &Arc<SeekShared>,
    ) -> Result<()> {
        self.index_with(src, input, size, shared, &mut |input, container| {
            let cancel = &src.options.cancel;
            let mut walk = Walk::new(input, out, shared.clone(), container, size, cancel);
            walk.run()?;
            if container.is_none() {
                walk.drain()?;
            }
            Ok(walk.pos())
        })
    }

    /// [`Self::index`] for any stream of members. `walk` gets the stream
    /// and, if it is not compressed, its size; it reads a compressed one to
    /// the end, which verifies the last frame's or member's check and lets
    /// the seek index cover it all, and returns how long it was.
    pub(crate) fn index_with(
        &self,
        src: &MountSource,
        input: &mut (impl Read + Seek + Send + Awaited),
        size: u64,
        shared: &SeekShared,
        walk: &mut Walker<'_>,
    ) -> Result<()> {
        let mut magic = [0u8; Codec::MAGIC_LEN];
        let n = read_full(input, &mut magic).map_err(BlockingSource::io_error)?;
        input
            .seek(SeekFrom::Start(0))
            .map_err(BlockingSource::io_error)?;
        match Codec::detect(&magic[..n]) {
            Codec::Plain => {
                let mut r = PlainInput {
                    r: BufReader::with_capacity(64 * 1024, input),
                    pos: 0,
                    size,
                };
                walk(&mut r, Some(size))?;
                shared.set(Recorder::default().finish(Codec::Plain, size));
                Ok(())
            }
            c => self.walk_compressed(c, src, input, shared, walk),
        }
    }

    fn walk_compressed(
        &self,
        codec: Codec,
        src: &MountSource,
        input: &mut (impl Read + Send + Awaited),
        shared: &SeekShared,
        walk: &mut Walker<'_>,
    ) -> Result<()> {
        let mut rec = Recorder::default();
        // Reading the list takes the same dictionaries as reading members.
        let budget = MemBudget::for_mount(self.decoder_memory, src.options.background);
        budget.set_cancelled(input.abandoned());
        let ring = match &src.options.scratch {
            // Nothing a password protects goes to the disk.
            Some(space) if self.spill.tail > 0 && !src.confidential => Some(RingWriter::new(
                space.clone(),
                self.spill.tail,
                rec.accepted.clone(),
            )),
            _ => None,
        };
        let (total, ring) = {
            let dec = codec::indexer(codec, &mut *input, &mut rec, Some(budget))
                .map_err(|e| codec_error(codec, e))?;
            let mut di = DecodedInput {
                dec,
                scratch: Vec::new(),
                pos: 0,
                ring,
            };
            let total = walk(&mut di, None)?;
            (total, di.ring.take())
        };
        let index = rec.finish(codec, total);
        if index.points.len() == 1
            && let Some(ring) = ring.and_then(RingWriter::finish)
        {
            tracing::debug!(range = ?ring.range(), "tar tail ring kept");
            shared.set_ring(ring);
        }
        tracing::debug!(
            codec = codec.name(),
            checkpoints = index.points.len(),
            windows = index.window_bytes(),
            total_out = total,
            "tar seek index built"
        );
        shared.set(index);
        Ok(())
    }
}

#[async_trait]
impl ArchiveFormat for TarFormat {
    type Locator = TarData;
    type MountState = TarState;

    fn scheme(&self) -> &'static str {
        "tar"
    }

    fn is_encrypted(&self, _data: &Self::Locator) -> bool {
        false
    }

    fn describe(&self) -> &'static str {
        "tar archive"
    }

    fn locator_bytes(&self, index: &ArchiveIndex<TarData>) -> u64 {
        let files = || (0..index.node_count() as NodeId).filter_map(|id| index.file(id));
        let sparse: usize = files()
            .filter_map(|f| f.data.sparse.as_deref())
            .map(std::mem::size_of_val)
            .sum();
        // One seek index, shared by all members of a stream (a `.deb` has
        // a few streams, a cabinet up to 65535).
        let mut seen: HashSet<*const SeekShared> = HashSet::new();
        let seek: usize = files()
            .filter(|f| seen.insert(Arc::as_ptr(&f.data.seek)))
            .filter_map(|f| f.data.seek.index())
            .map(|s| s.window_bytes() + s.points.capacity() * size_of::<codec::Checkpoint>())
            .map(|n| n + size_of::<SeekShared>())
            .sum();
        (sparse + seek) as u64
    }

    fn probe_len(&self) -> usize {
        PROBE_LEN
    }

    fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe {
        let codec = Codec::detect(head);
        if let Some(first) = codec::head_bytes(codec, head, header::BLOCK)
            && looks_like_tar(&first)
        {
            return Probe::Magic;
        }
        if has_extension(file_name, EXTENSIONS) {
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
        out: &mut IndexBuilder<Self::Locator>,
    ) -> Result<()> {
        let shared = Arc::new(SeekShared::default());
        self.index(src, input, src.size, out, &shared)
    }

    fn member_caps(&self, parent: Caps) -> Caps {
        // What every member can do whatever the codec: seek, by
        // re-decompressing from a checkpoint if need be. Plain members
        // claim `CHEAP_SEEK` too, per member (`member_caps_for`).
        parent & Caps::RANDOM_READ
    }

    fn member_caps_for(&self, parent: Caps, data: &Self::Locator) -> Caps {
        let plain = data.seek.index().is_some_and(|i| i.codec == Codec::Plain);
        if plain {
            parent & (Caps::RANDOM_READ | Caps::CHEAP_SEEK)
        } else {
            parent & Caps::RANDOM_READ
        }
    }

    async fn open_member(
        &self,
        src: &MountSource,
        state: &Self::MountState,
        member: FileMember<'_, Self::Locator>,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        let d = member.data;
        let index = d.seek.index().ok_or_else(|| {
            Box::new(VfsError::new(
                ErrorKind::Fatal,
                "the archive's seek index is incomplete",
            ))
        })?;
        if index.codec == Codec::Plain && d.sparse.is_none() {
            let inner = open_container(src).await?;
            let base = d.seek.window().map_or(0, |w| w.base);
            let r = RangeReader::new(inner, base.saturating_add(d.offset), member.size)
                .await
                .map_err(|e| Box::new(VfsError::from_io(e)))?;
            return Ok(Box::new(r));
        }
        let layout = match &d.sparse {
            Some(chunks) => Layout::Sparse(chunks.clone()),
            None => Layout::Contiguous,
        };
        let ctx = Arc::new(Ctx {
            src: src.clone(),
            shared: d.seek.clone(),
            pool: state.pool.clone(),
            budget: state.budget.clone(),
            spills: state.spills.clone(),
            handle: Handle::current(),
        });
        Ok(Box::new(MemberStream::new(
            ctx,
            d.offset,
            member.size,
            layout,
        )))
    }

    fn mount_state(
        &self,
        src: &MountSource,
        _index: &ArchiveIndex<Self::Locator>,
    ) -> Result<Self::MountState> {
        Ok(TarState::new(
            MemBudget::for_mount(self.decoder_memory, src.options.background),
            MemberSpills::new(src.options.scratch.clone(), self.spill),
        ))
    }

    fn locality(&self, data: &Self::Locator) -> Option<u64> {
        Some(data.offset)
    }
}

/// The seek index of `index` (any file member's; they share it).
pub fn seek_index_of(index: &ArchiveIndex<TarData>) -> Option<Arc<SeekShared>> {
    (0..index.node_count())
        .filter_map(|i| u32::try_from(i).ok())
        .find_map(|id| index.file(id).map(|f| f.data.seek.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lack_of_memory_keeps_its_kind() {
        let e = || io::Error::new(io::ErrorKind::OutOfMemory, NoMemory("close one".into()));
        let damage = || io::Error::new(io::ErrorKind::InvalidData, "bad");
        for (none, bad) in [
            (
                codec_error(Codec::Plain, e()),
                codec_error(Codec::Plain, damage()),
            ),
            (parse::io_fatal(7, e()), parse::io_fatal(7, damage())),
        ] {
            assert_eq!(
                (none.kind(), none.message()),
                (ErrorKind::Memory, "close one")
            );
            assert_eq!(bad.kind(), ErrorKind::Fatal);
        }
    }
}
