// SPDX-License-Identifier: MIT
//! Member streams: `AsyncRead + AsyncSeek` over a block's [`Worker`]s.
//!
//! The counterpart of `tar/stream.rs`, without its checkpoints: a block has
//! none. A read runs on the blocking pool, takes the stream's worker or the
//! mount's best idle one, and hands the worker back when the member is
//! done. A member read again, or backwards, is kept in the mount's spill
//! files (`solid/spill.rs`) as it is unpacked. One that a password protects,
//! be it by the archive's encrypted names or as part of an encrypted
//! archive further out, is not: it is unpacked again instead, once per
//! [`BEHIND`] bytes when read backwards.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::{self, SeekFrom};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};

use duet_types::{ErrorKind, VfsError};
use duet_vfs::mount::MountSource;
use sevenz_rust2::Password;
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use super::worker::{Counters, Failure, Pool, Start, Worker};
use super::{FileInfo, Info};
use crate::io::seek_target;
use crate::solid::budget::{MemBudget, abandoned};
use crate::solid::source::vfs_to_io;
use crate::solid::spill::{MemberSpill, MemberSpills};
use crate::zip::WrongPasswordOrDamaged;
use crate::zip::crypto::UsedSecret;

/// Bytes per blocking-pool round trip.
const CHUNK: usize = 256 * 1024;

/// Bytes fetched from before the wanted ones when a stream without a spill
/// goes back. Its block is unpacked from the start then, so they cost
/// nothing, and the next steps back find them in the buffer.
const BEHIND: usize = 768 * 1024;

/// The password a member is read with.
#[derive(Clone)]
pub(super) struct Key {
    pub(super) password: Password,
    pub(super) used: Arc<UsedSecret>,
    /// Blocks in which a file came out with the right checksum: there, a
    /// wrong one means damage, not a wrong password.
    pub(super) proven: Arc<Mutex<HashSet<usize>>>,
}

impl Key {
    pub(super) fn proven_in(&self, block: usize) -> bool {
        self.proven
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&block)
    }
}

/// What every stream of one mount shares.
pub(super) struct Shared {
    pub(super) pool: Pool,
    pub(super) budget: Arc<MemBudget>,
    pub(super) spills: MemberSpills,
    pub(super) counters: Arc<Counters>,
    /// How far each damaged block can be unpacked: every file behind that
    /// would cost a pass only to fail again. Not kept for encrypted ones,
    /// where another password may do better.
    pub(super) damaged: Mutex<HashMap<usize, (u64, &'static str)>>,
}

/// What the streams of one open share.
pub(super) struct Ctx {
    pub(super) src: MountSource,
    pub(super) info: Arc<Info>,
    pub(super) shared: Arc<Shared>,
    pub(super) handle: Handle,
    pub(super) key: Option<Key>,
}

fn damaged(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the archive is damaged: {what}"),
    )
}

impl Ctx {
    /// Whether a password protects what is read, here or further out:
    /// then none of it goes to the disk.
    fn confidential(&self) -> bool {
        self.key.is_some() || self.src.confidential || self.info.names_encrypted
    }

    /// Reads `buf.len()` bytes at `at` in `block` with `worker`, or a
    /// better one. Blocking.
    pub(super) fn read_block(
        &self,
        worker: &mut Option<Worker>,
        block: usize,
        at: u64,
        len: usize,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<u8>, Failure> {
        if self.key.is_none()
            && let Some((good, what)) = self.damaged().get(&block).copied()
            && at.saturating_add(len as u64) > good
        {
            return Err(Failure::Damaged { what, at: None });
        }
        let serial = self.key.as_ref().map_or(0, |k| k.used.serial);
        let start = Start {
            src: &self.src,
            info: &self.info,
            budget: &self.shared.budget,
            counters: &self.shared.counters,
            handle: &self.handle,
            password: self.key.as_ref().map(|k| &k.password),
            serial,
        };
        loop {
            let mut w = match worker.take() {
                Some(w) if w.can_reach(block, serial, at) => w,
                other => {
                    if let Some(w) = other {
                        self.shared.pool.release(w);
                    }
                    self.shared
                        .pool
                        .acquire(&start, block, at)
                        .map_err(Failure::Io)?
                }
            };
            let was_used = w.was_used();
            match w.read(at, vec![0; len], cancel) {
                Ok(data) => {
                    *worker = Some(w);
                    return Ok(data);
                }
                // It had ended by itself. The next is a new one sooner or
                // later: the pool runs out of old ones.
                Err(Failure::Gone) if was_used => {}
                Err(Failure::Cancelled) => {
                    self.shared.pool.release(w);
                    return Err(Failure::Cancelled);
                }
                Err(Failure::Damaged { what, at }) => {
                    match at {
                        Some(good) if self.key.is_none() => {
                            self.damaged().entry(block).or_insert((good, what));
                        }
                        // One file's checksum: the files after it are
                        // still there to be read.
                        None => self.shared.pool.release(w),
                        _ => {}
                    }
                    return Err(Failure::Damaged { what, at });
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn damaged(&self) -> std::sync::MutexGuard<'_, HashMap<usize, (u64, &'static str)>> {
        self.shared
            .damaged
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// The error a reader of a file in `block` gets.
    fn error(&self, f: Failure, block: usize) -> io::Error {
        match f {
            Failure::Cancelled => abandoned(),
            Failure::Io(e) => e,
            Failure::Refused(m) => vfs_to_io(Box::new(VfsError::new(ErrorKind::Fatal, m))),
            Failure::Gone => io::Error::other("the 7z decoder stopped unexpectedly"),
            Failure::Damaged { what, .. } => match &self.key {
                Some(key) if !key.proven_in(block) => {
                    tracing::debug!(
                        "an encrypted 7z member failed its integrity check; password dropped"
                    );
                    key.used.source.reject(&key.used.mount, key.used.serial);
                    io::Error::new(io::ErrorKind::InvalidData, WrongPasswordOrDamaged)
                }
                _ => damaged(what),
            },
        }
    }

    /// A file was read to its end and is right.
    pub(super) fn proven(&self, file: &FileInfo, block: usize) {
        if let Some(key) = &self.key
            && file.crc.is_some()
        {
            key.proven
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(block);
        }
    }
}

/// A stream's member spill, once looked up.
#[derive(Clone)]
enum Slot {
    Unknown,
    None,
    Some(Arc<MemberSpill>),
}

struct Fetched {
    worker: Option<Worker>,
    slot: Slot,
    data: Vec<u8>,
    start: u64,
}

/// One member's bytes.
pub(super) struct MemberStream {
    ctx: Arc<Ctx>,
    /// The member's number in the archive.
    file: usize,
    block: usize,
    size: u64,
    pos: u64,
    buf: Vec<u8>,
    /// Member offset of `buf[0]`.
    buf_start: u64,
    worker: Option<Worker>,
    slot: Slot,
    task: Option<JoinHandle<io::Result<Fetched>>>,
    cancel: Arc<AtomicBool>,
    /// A seek went back: the member is being read again (spill it).
    backward: bool,
    /// What was read last failed; so does everything after.
    failed: bool,
}

impl MemberStream {
    pub(super) fn new(ctx: Arc<Ctx>, file: usize, block: usize) -> Self {
        let size = ctx.info.files[file].size;
        MemberStream {
            ctx,
            file,
            block,
            size,
            pos: 0,
            buf: Vec::new(),
            buf_start: 0,
            worker: None,
            slot: Slot::Unknown,
            task: None,
            cancel: Arc::default(),
            backward: false,
            failed: false,
        }
    }

    fn start_fetch(&mut self) {
        let job = Job {
            ctx: self.ctx.clone(),
            worker: self.worker.take(),
            slot: self.slot.clone(),
            file: self.file,
            block: self.block,
            size: self.size,
            pos: self.pos,
            n: (self.size - self.pos).min(CHUNK as u64) as usize,
            cancel: self.cancel.clone(),
            backward: self.backward,
            stepping_back: self.pos < self.buf_start,
        };
        self.task = Some(self.ctx.handle.spawn_blocking(move || job.run()));
    }
}

/// One fetch, run on the blocking pool.
struct Job {
    ctx: Arc<Ctx>,
    worker: Option<Worker>,
    slot: Slot,
    file: usize,
    block: usize,
    size: u64,
    pos: u64,
    n: usize,
    cancel: Arc<AtomicBool>,
    backward: bool,
    /// It reads from before what it read last.
    stepping_back: bool,
}

impl Job {
    /// Reads `[at, at + n)` of the member from its block.
    fn read(&mut self, at: u64, n: usize) -> io::Result<Vec<u8>> {
        let file = &self.ctx.info.files[self.file];
        let data = self
            .ctx
            .read_block(
                &mut self.worker,
                self.block,
                file.offset + at,
                n,
                &self.cancel,
            )
            .map_err(|f| self.ctx.error(f, self.block))?;
        if at + n as u64 == self.size {
            self.ctx.proven(file, self.block);
            // Done with it: the next member's reader can have it now, not
            // only when this stream is dropped.
            if let Some(w) = self.worker.take() {
                self.ctx.shared.pool.release(w);
            }
        }
        Ok(data)
    }

    fn run(mut self) -> io::Result<Fetched> {
        if matches!(self.slot, Slot::Unknown) {
            self.slot = self.lookup_spill();
        }
        // One that broke (a failed write) is not used again.
        if let Slot::Some(sp) = &self.slot
            && !sp.usable()
        {
            self.slot = Slot::None;
        }
        let data = match self.slot.clone() {
            Slot::Some(sp) => self.through_spill(&sp)?,
            _ => {
                if self.stepping_back {
                    let behind = self.pos.min(BEHIND as u64);
                    self.pos -= behind;
                    self.n += behind as usize;
                }
                self.read(self.pos, self.n)?
            }
        };
        // The stream was dropped meanwhile: its worker is another's now.
        if self.cancel.load(Ordering::Relaxed)
            && let Some(w) = self.worker.take()
        {
            self.ctx.shared.pool.release(w);
        }
        Ok(Fetched {
            worker: self.worker,
            slot: self.slot,
            data,
            start: self.pos,
        })
    }

    fn lookup_spill(&self) -> Slot {
        let spills = &self.ctx.shared.spills;
        if self.ctx.confidential() || !spills.eligible(self.size) {
            return Slot::None;
        }
        // A forward read of everything spills nothing.
        let again = spills.note_read(self.file as u64);
        if !(again || self.backward) {
            return Slot::None;
        }
        match spills.get_or_create(self.file as u64, self.size) {
            Some(s) => Slot::Some(s),
            None => Slot::None,
        }
    }

    /// Serves the fetch from the member's spill, unpacking into it from
    /// where it ends if need be.
    fn through_spill(&mut self, sp: &MemberSpill) -> io::Result<Vec<u8>> {
        let (pos, end) = (self.pos, self.pos + self.n as u64);
        let mut data = vec![0u8; self.n];
        let mut filled = sp.filled();
        if pos < filled {
            let n = (filled.min(end) - pos) as usize;
            sp.read(pos, &mut data[..n])?;
        }
        while filled < end {
            let n = (end - filled).min(CHUNK as u64) as usize;
            let chunk = self.read(filled, n)?;
            sp.write(filled, &chunk);
            let (lo, hi) = (filled.max(pos), filled + n as u64);
            if hi > lo {
                data[(lo - pos) as usize..(hi - pos) as usize]
                    .copy_from_slice(&chunk[(lo - filled) as usize..]);
            }
            filled = hi;
        }
        Ok(data)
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
            if let Some(task) = this.task.as_mut() {
                let joined = ready!(Pin::new(task).poll(cx));
                this.task = None;
                let fetched = joined
                    .map_err(|e| io::Error::other(format!("archive read task failed: {e}")))
                    .flatten();
                let fetched = match fetched {
                    Ok(f) => f,
                    Err(e) => {
                        // Once its password is dropped or its data known to
                        // be bad, a stream gives nothing more.
                        this.failed = e.kind() == io::ErrorKind::InvalidData;
                        return Poll::Ready(Err(e));
                    }
                };
                this.worker = fetched.worker;
                this.slot = fetched.slot;
                this.buf = fetched.data;
                this.buf_start = fetched.start;
                continue;
            }
            if this.failed {
                return Poll::Ready(Err(damaged("this file failed its check")));
            }
            this.start_fetch();
        }
    }
}

impl AsyncSeek for MemberStream {
    fn start_seek(self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        let target = seek_target(position, this.pos, this.size)?;
        // Nothing moves until the next read.
        if target < this.pos && !this.backward {
            this.backward = true;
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
        // A read in flight stops at its next check.
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker.take() {
            self.ctx.shared.pool.release(w);
        }
    }
}
