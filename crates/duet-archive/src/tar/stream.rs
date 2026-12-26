// SPDX-License-Identifier: MIT
//! Member streams of compressed (and sparse) tar archives.
//!
//! A [`MemberStream`] is an `AsyncRead + AsyncSeek` of one member. Its bytes
//! come from the archive's tail ring or the member's spill (`solid/spill.rs`) when
//! they hold them, else from a [`Positioned`] decoder -- a codec decoder
//! over the container plus the decompressed offset it has reached --
//! driven chunk by chunk on the runtime's blocking pool (the codecs are
//! synchronous).
//!
//! # Sharing decoders safely
//!
//! A mount keeps a small [`Pool`] of idle decoders. A stream *takes* one
//! out of the pool (the one furthest along that is still at or before the
//! offset it needs, if that beats the nearest checkpoint), owns it while it
//! reads, and puts it back when dropped. A decoder is therefore never used
//! by two streams at once, and its position travels with it: a stream
//! always checks `pos` before it reads, and moves forward to its own offset
//! (or starts a new decoder at a checkpoint) when it is elsewhere. Two
//! members read concurrently each get their own decoder; members read one
//! after another in `read_locality` order reuse one, which keeps reading a
//! whole solid archive O(n).
//!
//! # Memory and abandonment
//!
//! Decoders charge their dictionary or window to the mount's
//! [`MemBudget`] before allocating it, so concurrent reads of an archive
//! with huge dictionaries queue instead of exhausting memory; decoders over
//! [`POOL_MAX_MEMORY`] are not kept idle. A dropped stream sets its cancel
//! flag: the read in flight stops within [`CANCEL_GRAIN`] bytes, and its
//! decoder (and the container descriptor it holds) is dropped.

use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, SeekFrom};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use duet_vfs::mount::{MountSource, Waiting, set_out};
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use super::codec::{self, Codec, Decode, SeekShared, Source, Windowed};
use super::header::Chunk;
use crate::io::seek_target;
use crate::solid::BEHIND;
use crate::solid::budget::{MemBudget, abandoned};
use crate::solid::source::{Attended, CANCEL_GRAIN, Caller, SyncSource};
use crate::solid::spill::{MemberSpill, MemberSpills};

fn cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

/// A decoder and the decompressed offset it is at.
pub struct Positioned {
    dec: Box<dyn Decode>,
    pos: u64,
    /// The decompressed stream's length (never decoded past).
    end: u64,
    shared: Arc<SeekShared>,
    counts: bool,
    caller: Caller,
}

impl Positioned {
    /// A decoder at the checkpoint nearest before `target`, for a reader
    /// that is gone once `cancel` is set.
    pub fn open(
        shared: &Arc<SeekShared>,
        src: &MountSource,
        handle: &Handle,
        target: u64,
        budget: Option<Arc<MemBudget>>,
        cancel: &Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let index = shared
            .index()
            .ok_or_else(|| io::Error::other("the archive's seek index is not built yet"))?;
        let cp = index.checkpoint_for(target);
        let caller = Caller::default();
        caller.set(cancel);
        // One who gives up loses the decoder anyway: no grace.
        let whole = Attended::new(SyncSource::open(handle, src)?, caller.clone(), 0);
        let source: Box<dyn Source> = match shared.window() {
            Some(w) => Box::new(Windowed::new(whole, w)?),
            None => Box::new(whole),
        };
        let dec = codec::reader(index, cp, source, budget, caller.clone())?;
        shared.count_opened();
        Ok(Positioned {
            dec,
            pos: cp.out,
            end: index.total_out,
            shared: shared.clone(),
            counts: index.codec != Codec::Plain,
            caller,
        })
    }

    pub fn pos(&self) -> u64 {
        self.pos
    }

    /// Decoder memory held.
    pub fn memory(&self) -> u64 {
        self.dec.memory()
    }

    fn eof() -> io::Error {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the archive ends inside this member (truncated or changed since it was opened)",
        )
    }

    /// Decodes at least one byte into `out` (non-empty), never past the
    /// end of the stream.
    fn read_some(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let left = self.end.saturating_sub(self.pos);
        let n = usize::try_from(left).unwrap_or(usize::MAX).min(out.len());
        if n == 0 {
            // At the end with bytes still wanted: never a silent 0 that a
            // caller's loop would spin on.
            return Err(Self::eof());
        }
        let got = self.dec.decode(&mut out[..n])?;
        if got == 0 {
            return Err(Self::eof());
        }
        self.pos += got as u64;
        if self.counts {
            self.shared.count_decoded(got as u64);
        }
        Ok(got)
    }

    /// Moves to `target`: by seeking if the codec can, else forward (a
    /// decoder is only handed a `target` at or after its `pos`).
    fn advance_to(&mut self, target: u64, cancel: &AtomicBool) -> io::Result<()> {
        if target > self.end {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "member data lies past the end of the archive",
            ));
        }
        if target != self.pos
            && let Some(r) = self.dec.seek_to(target)
        {
            r?;
            self.pos = target;
            return Ok(());
        }
        if target < self.pos {
            return Err(io::Error::other(
                "internal error: a decoder was asked to move backwards",
            ));
        }
        let mut scratch = vec![0u8; CANCEL_GRAIN];
        while self.pos < target {
            if cancelled(cancel) {
                return Err(abandoned());
            }
            let want = usize::try_from(target - self.pos)
                .unwrap_or(usize::MAX)
                .min(scratch.len());
            self.read_some(&mut scratch[..want])?;
        }
        Ok(())
    }

    /// Reads exactly `out.len()` bytes at `target`.
    fn read_at(&mut self, target: u64, out: &mut [u8], cancel: &Arc<AtomicBool>) -> io::Result<()> {
        self.caller.set(cancel);
        if target
            .checked_add(out.len() as u64)
            .is_none_or(|e| e > self.end)
        {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "member data lies past the end of the archive",
            ));
        }
        self.advance_to(target, cancel)?;
        let mut done = 0;
        while done < out.len() {
            if cancelled(cancel) {
                return Err(abandoned());
            }
            let to = (done + CANCEL_GRAIN).min(out.len());
            done += self.read_some(&mut out[done..to])?;
        }
        Ok(())
    }
}

/// Idle decoders kept per mount.
pub const POOL_SIZE: usize = 4;

/// Decoders holding more memory than this are dropped, not kept idle.
pub const POOL_MAX_MEMORY: u64 = 64 << 20;

/// Idle decoders of one mount (see the module docs).
#[derive(Default)]
pub struct Pool {
    idle: Mutex<VecDeque<Positioned>>,
    evicted: AtomicU64,
}

impl Pool {
    /// Takes the idle decoder best placed to read at `target` -- at or
    /// before it, and about as close as the checkpoint a new one would
    /// start from (`worth_continuing`) -- or starts a new one. A taken
    /// decoder's container is checked to be the indexed file again.
    pub fn acquire(
        &self,
        ctx: &Ctx,
        target: u64,
        cancel: &Arc<AtomicBool>,
    ) -> io::Result<Positioned> {
        let taken = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            let best = idle
                .iter()
                .enumerate()
                // A mount may have several streams (`.deb`).
                .filter(|(_, d)| Arc::ptr_eq(&d.shared, &ctx.shared))
                .filter(|(_, d)| worth_continuing(&ctx.shared, d, target))
                .max_by_key(|(_, d)| d.pos)
                .map(|(i, _)| i);
            best.and_then(|i| idle.remove(i))
        };
        match taken {
            Some(d) => {
                // Opening the container runs the framework's identity
                // check; a decoder kept from before a change is dropped.
                drop(SyncSource::open(&ctx.handle, &ctx.src)?);
                Ok(d)
            }
            None => Positioned::open(
                &ctx.shared,
                &ctx.src,
                &ctx.handle,
                target,
                Some(ctx.budget.clone()),
                cancel,
            ),
        }
    }

    /// Returns a decoder for reuse (the oldest idle one goes if full; one
    /// holding over [`POOL_MAX_MEMORY`] is dropped).
    pub fn release(&self, d: Positioned) {
        if d.memory() > POOL_MAX_MEMORY {
            return;
        }
        let evicted = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            idle.push_back(d);
            if idle.len() > POOL_SIZE {
                idle.pop_front()
            } else {
                None
            }
        };
        if evicted.is_some() {
            self.evicted.fetch_add(1, Ordering::Relaxed);
        }
        // The evicted decoder (and the container reader it holds) is
        // dropped outside the lock.
        drop(evicted);
    }

    pub fn idle(&self) -> usize {
        self.idle.lock().map(|i| i.len()).unwrap_or(0)
    }

    /// Drops the oldest idle decoder that holds an amount of memory `which`
    /// picks; `false` if there is none.
    pub fn evict_one(&self, which: &dyn Fn(u64) -> bool) -> bool {
        let d = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            let i = idle.iter().position(|d| which(d.memory()));
            i.and_then(|i| idle.remove(i))
        };
        d.is_some()
    }

    /// Idle decoders evicted because the pool was full.
    pub fn evictions(&self) -> u64 {
        self.evicted.load(Ordering::Relaxed)
    }
}

/// What every stream of one mount shares.
pub struct Ctx {
    pub src: MountSource,
    pub shared: Arc<SeekShared>,
    pub pool: Arc<Pool>,
    pub budget: Arc<MemBudget>,
    pub spills: Arc<MemberSpills>,
    pub handle: Handle,
}

/// Bytes decoded per blocking-pool round trip.
const CHUNK: usize = 256 * 1024;

/// What a member's bytes are: one stretch of the stream, or a sparse map.
#[derive(Clone)]
pub enum Layout {
    Contiguous,
    Sparse(Arc<[Chunk]>),
}

/// A stream's member spill, once looked up.
#[derive(Clone)]
enum Slot {
    Unknown,
    None,
    Some(Arc<MemberSpill>),
}

struct Fetched {
    dec: Option<Positioned>,
    slot: Slot,
    data: Vec<u8>,
    start: u64,
}

/// One member's bytes, decoded on the blocking pool.
pub struct MemberStream {
    ctx: Arc<Ctx>,
    /// Where the member's data starts in the decompressed stream.
    base: u64,
    size: u64,
    layout: Layout,
    pos: u64,
    buf: Vec<u8>,
    /// Member offset of `buf[0]`.
    buf_start: u64,
    dec: Option<Positioned>,
    slot: Slot,
    /// Counted once the stream is dropped, if its read does not end.
    task: Option<(JoinHandle<io::Result<Fetched>>, Waiting)>,
    cancel: Arc<AtomicBool>,
    /// A seek went back: the member is being read again (spill it).
    backward: bool,
}

impl MemberStream {
    pub fn new(ctx: Arc<Ctx>, base: u64, size: u64, layout: Layout) -> Self {
        MemberStream {
            ctx,
            base,
            size,
            layout,
            pos: 0,
            buf: Vec::new(),
            buf_start: 0,
            dec: None,
            slot: Slot::Unknown,
            task: None,
            cancel: Arc::new(AtomicBool::new(false)),
            backward: false,
        }
    }

    /// The stored range for member offset `pos`: `Ok((stream offset,
    /// len))` for data, `Err(len)` for a hole of `len` zero bytes.
    fn locate(&self, pos: u64) -> Result<(u64, u64), u64> {
        let end = self.size;
        match &self.layout {
            Layout::Contiguous => Ok((self.base + pos, end - pos)),
            Layout::Sparse(chunks) => {
                let i = chunks.partition_point(|c| c.logical + c.len <= pos);
                match chunks.get(i) {
                    Some(c) if c.logical <= pos => Ok((
                        self.base + c.stored + (pos - c.logical),
                        c.logical + c.len - pos,
                    )),
                    Some(c) => Err(c.logical - pos),
                    None => Err(end - pos),
                }
            }
        }
    }

    fn start_fetch(&mut self) -> io::Result<()> {
        let want = (self.size - self.pos).min(CHUNK as u64);
        match self.locate(self.pos) {
            Err(hole) => {
                // A hole: zeros, no I/O.
                let n = hole.min(want) as usize;
                self.buf.clear();
                self.buf.resize(n, 0);
                self.buf_start = self.pos;
            }
            Ok((at, len)) => {
                let (waiting, working) = set_out()?;
                let job = Job {
                    ctx: self.ctx.clone(),
                    dec: self.dec.take(),
                    slot: self.slot.clone(),
                    contiguous: matches!(self.layout, Layout::Contiguous),
                    base: self.base,
                    size: self.size,
                    pos: self.pos,
                    at,
                    n: len.min(want) as usize,
                    data: std::mem::take(&mut self.buf),
                    cancel: self.cancel.clone(),
                    backward: self.backward,
                    stepping_back: self.pos < self.buf_start,
                };
                let task = self.ctx.handle.spawn_blocking(move || {
                    let _working = working;
                    job.run()
                });
                self.task = Some((task, waiting));
            }
        }
        Ok(())
    }
}

/// Decompressed bytes a new decoder is worth: opening the container and
/// starting at a checkpoint is not free, so a decoder this much further
/// from `target` than the checkpoint is still continued.
const REUSE_SLACK: u64 = 256 * 1024;

/// Whether moving `d` forward to `target` is no more work than starting a
/// new decoder at the checkpoint before `target`.
fn worth_continuing(shared: &SeekShared, d: &Positioned, target: u64) -> bool {
    let Some(i) = shared.index() else {
        return false;
    };
    if i.codec == Codec::Plain {
        // Seeking is free either way.
        return true;
    }
    let floor = i.checkpoint_for(target).out;
    d.pos() <= target && target - d.pos() <= (target - floor).saturating_add(REUSE_SLACK)
}

/// One fetch, run on the blocking pool.
struct Job {
    ctx: Arc<Ctx>,
    dec: Option<Positioned>,
    slot: Slot,
    contiguous: bool,
    base: u64,
    size: u64,
    /// Member offset and stream offset of the wanted bytes, and how many.
    pos: u64,
    at: u64,
    n: usize,
    data: Vec<u8>,
    cancel: Arc<AtomicBool>,
    backward: bool,
    /// It reads from before what it read last.
    stepping_back: bool,
}

impl Job {
    /// The stream's decoder if it suits `target`, else one from the pool.
    fn decoder(&mut self, target: u64) -> io::Result<Positioned> {
        let usable = self
            .dec
            .as_ref()
            .is_some_and(|d| worth_continuing(&self.ctx.shared, d, target));
        match self.dec.take() {
            Some(d) if usable => Ok(d),
            other => {
                if let Some(d) = other {
                    self.ctx.pool.release(d);
                }
                self.ctx.pool.acquire(&self.ctx, target, &self.cancel)
            }
        }
    }

    fn run(mut self) -> io::Result<Fetched> {
        let mut data = std::mem::take(&mut self.data);
        data.clear();
        data.resize(self.n, 0);
        let shared = self.ctx.shared.clone();
        // The tail ring (solid streams).
        if let Some(ring) = shared.ring()
            && ring.covers(self.at, self.n as u64)
            // (Else from the archive after all.)
            && ring.read(self.at, &mut data)
        {
            return Ok(self.done(None, data));
        }
        if matches!(self.slot, Slot::Unknown) {
            self.slot = self.lookup_spill();
        }
        // A spill that broke (a failed write) is not used again: the read
        // goes on from the decoder, not from the start of the stream.
        if let Slot::Some(sp) = &self.slot
            && !sp.usable()
        {
            self.slot = Slot::None;
        }
        if let Slot::Some(sp) = self.slot.clone() {
            return self.serve_from_spill(&sp, data);
        }
        if self.stepping_back && self.contiguous && self.solid() {
            let behind = self.pos.min(BEHIND as u64);
            self.pos -= behind;
            self.at -= behind;
            self.n += behind as usize;
            data.resize(self.n, 0);
        }
        let mut d = self.decoder(self.at)?;
        // On error (or abandonment) the decoder's position is unknown: it
        // is dropped here, with the container descriptor it holds.
        d.read_at(self.at, &mut data, &self.cancel)?;
        Ok(self.done(Some(d), data))
    }

    fn done(mut self, dec: Option<Positioned>, data: Vec<u8>) -> Fetched {
        let dec = dec.or(self.dec.take());
        Fetched {
            dec,
            slot: self.slot,
            data,
            start: self.pos,
        }
    }

    /// Whether the stream can only be decoded from its start.
    fn solid(&self) -> bool {
        let index = self.ctx.shared.index();
        index.is_some_and(|i| i.codec != Codec::Plain && i.points.len() == 1)
    }

    /// The member's spill, for a contiguous member of a solid stream that
    /// the ring does not hold whole.
    fn lookup_spill(&self) -> Slot {
        let in_ring = self
            .ctx
            .shared
            .ring()
            .is_some_and(|r| r.covers(self.base, self.size));
        // Nothing a password protects goes to the disk.
        if !self.solid()
            || !self.contiguous
            || self.ctx.src.confidential
            || in_ring
            || !self.ctx.spills.eligible(self.size)
        {
            return Slot::None;
        }
        // Only a member read again -- after a backward seek, or by a later
        // stream -- is spilled: a forward read of everything spills nothing.
        let key = self.ctx.shared.member_key(self.base);
        let again = self.ctx.spills.note_read(key);
        if !(again || self.backward) {
            return Slot::None;
        }
        match self.ctx.spills.get_or_create(key, self.size) {
            Some(s) => Slot::Some(s),
            None => Slot::None,
        }
    }

    /// Serves `[pos, pos + n)` from the member's spill, decoding (and
    /// spilling) from where the spill ends first if need be.
    fn serve_from_spill(mut self, sp: &MemberSpill, mut data: Vec<u8>) -> io::Result<Fetched> {
        let (pos, end) = (self.pos, self.pos + self.n as u64);
        let mut filled = sp.filled();
        let there = (filled.min(end).saturating_sub(pos)) as usize;
        if there > 0 && !sp.read(pos, &mut data[..there]) {
            // From the archive after all.
            self.slot = Slot::None;
            self.data = data;
            return self.run();
        }
        if end <= filled {
            return Ok(self.done(None, data));
        }
        let mut d = self.decoder(self.base + filled)?;
        let mut chunk = vec![0u8; CHUNK];
        while filled < end {
            let k = (end - filled).min(CHUNK as u64) as usize;
            d.read_at(self.base + filled, &mut chunk[..k], &self.cancel)?;
            sp.write(filled, &chunk[..k]);
            let (lo, hi) = (filled.max(pos), filled + k as u64);
            if hi > lo {
                data[(lo - pos) as usize..(hi - pos) as usize]
                    .copy_from_slice(&chunk[(lo - filled) as usize..(hi - filled) as usize]);
            }
            filled += k as u64;
        }
        Ok(self.done(Some(d), data))
    }
}

impl AsyncRead for MemberStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.pos >= this.size || out.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            let buf_end = this.buf_start + this.buf.len() as u64;
            if this.pos >= this.buf_start && this.pos < buf_end {
                let from = (this.pos - this.buf_start) as usize;
                let n = (this.buf.len() - from).min(out.remaining());
                out.put_slice(&this.buf[from..from + n]);
                this.pos += n as u64;
                return Poll::Ready(Ok(()));
            }
            if let Some((task, _)) = this.task.as_mut() {
                let joined = match Pin::new(task).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(j) => j,
                };
                this.task = None;
                let fetched = joined
                    .map_err(|e| io::Error::other(format!("archive read task failed: {e}")))??;
                this.dec = fetched.dec;
                this.slot = fetched.slot;
                this.buf = fetched.data;
                this.buf_start = fetched.start;
                continue;
            }
            this.start_fetch()?;
        }
    }
}

impl AsyncSeek for MemberStream {
    fn start_seek(self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        let target = seek_target(position, this.pos, this.size)?;
        // Nothing moves until the next read: it fetches from wherever
        // `pos` is then (the buffer and any read in flight are tagged
        // with the offset they hold).
        if target < this.pos && !this.backward {
            this.backward = true;
            // Look for (or make) a spill again on the next fetch.
            if matches!(this.slot, Slot::None) {
                this.slot = Slot::Unknown;
            }
        }
        this.pos = target;
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Ok(self.pos))
    }
}

impl Drop for MemberStream {
    fn drop(&mut self) {
        // A read in flight stops at its next check and drops its decoder.
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(d) = self.dec.take() {
            self.ctx.pool.release(d);
        }
    }
}
