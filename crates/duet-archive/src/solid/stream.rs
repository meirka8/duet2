// SPDX-License-Identifier: MIT
//! Member streams: `AsyncRead + AsyncSeek` over something that unpacks a
//! member from its start only ([`Unpack`]: a 7z block's decoder, a program
//! that prints a RAR member).
//!
//! The counterpart of `tar/stream.rs`, without its checkpoints. A read runs
//! on the blocking pool and keeps the worker it used for the next. A member
//! read again, or backwards, is kept in the mount's spill files
//! ([`super::spill`]) as it is unpacked. One whose format gives it none (what
//! a password protects never goes to the disk) is unpacked again instead,
//! once per [`BEHIND`] bytes when read backwards.

use std::future::Future;
use std::io::{self, SeekFrom};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};

use duet_vfs::mount::{Waiting, set_out};
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use super::BEHIND;
use super::spill::{MemberSpill, MemberSpills};
use crate::io::seek_target;

/// Bytes per blocking-pool round trip.
const CHUNK: usize = 256 * 1024;

/// One member, as far as a [`MemberStream`] needs to know it.
pub(crate) trait Unpack: Send + Sync + 'static {
    /// What stays where a read stopped.
    type Worker: Send + Unpin + 'static;

    /// Bytes in the member.
    fn size(&self) -> u64;

    fn handle(&self) -> &Handle;

    /// The spill files it may be kept in, and its number there.
    fn spills(&self) -> Option<(&MemberSpills, u64)>;

    /// Reads `len` bytes at `at`, all of them inside the member, with
    /// `worker` or a better one, which is left there if it can go on. The
    /// member's last bytes only if all of it is what it should be. `gone`
    /// says that nobody waits any more. Blocking.
    fn read(
        &self,
        worker: &mut Option<Self::Worker>,
        at: u64,
        len: usize,
        gone: &Arc<AtomicBool>,
    ) -> io::Result<Vec<u8>>;

    /// `worker` is not needed any more, here.
    fn release(&self, worker: Self::Worker);
}

/// A stream's member spill, once looked up.
#[derive(Clone)]
enum Slot {
    Unknown,
    None,
    Some(Arc<MemberSpill>),
}

type Fetching<W> = JoinHandle<io::Result<Fetched<W>>>;

struct Fetched<W> {
    worker: Option<W>,
    slot: Slot,
    data: Vec<u8>,
    start: u64,
}

/// One member's bytes.
pub(crate) struct MemberStream<U: Unpack> {
    member: Arc<U>,
    size: u64,
    pos: u64,
    buf: Vec<u8>,
    /// Member offset of `buf[0]`.
    buf_start: u64,
    worker: Option<U::Worker>,
    slot: Slot,
    /// Counted once the stream is dropped, if its read does not end.
    task: Option<(Fetching<U::Worker>, Waiting)>,
    cancel: Arc<AtomicBool>,
    /// A seek went back: the member is being read again (spill it).
    backward: bool,
    /// What was read last failed; so does everything after.
    failed: bool,
}

impl<U: Unpack> MemberStream<U> {
    pub(crate) fn new(member: U) -> Self {
        MemberStream {
            size: member.size(),
            member: Arc::new(member),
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

    fn start_fetch(&mut self) -> io::Result<()> {
        let (waiting, working) = set_out()?;
        let job = Job {
            member: self.member.clone(),
            worker: self.worker.take(),
            slot: self.slot.clone(),
            size: self.size,
            pos: self.pos,
            n: (self.size - self.pos).min(CHUNK as u64) as usize,
            cancel: self.cancel.clone(),
            backward: self.backward,
            stepping_back: self.pos < self.buf_start,
        };
        let task = self.member.handle().spawn_blocking(move || {
            let _working = working;
            job.run()
        });
        self.task = Some((task, waiting));
        Ok(())
    }
}

/// One fetch, run on the blocking pool.
struct Job<U: Unpack> {
    member: Arc<U>,
    worker: Option<U::Worker>,
    slot: Slot,
    size: u64,
    pos: u64,
    n: usize,
    cancel: Arc<AtomicBool>,
    backward: bool,
    /// It reads from before what it read last.
    stepping_back: bool,
}

impl<U: Unpack> Job<U> {
    fn read(&mut self, at: u64, n: usize) -> io::Result<Vec<u8>> {
        self.member.read(&mut self.worker, at, n, &self.cancel)
    }

    fn run(mut self) -> io::Result<Fetched<U::Worker>> {
        if matches!(self.slot, Slot::Unknown) {
            self.slot = self.lookup_spill();
        }
        // One that broke (a failed write) is not used again.
        if let Slot::Some(sp) = &self.slot
            && !sp.usable()
        {
            self.slot = Slot::None;
        }
        let spilled = match self.slot.clone() {
            Slot::Some(sp) => self.through_spill(&sp)?,
            _ => None,
        };
        let data = match spilled {
            Some(data) => data,
            None => {
                self.slot = Slot::None;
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
            self.member.release(w);
        }
        Ok(Fetched {
            worker: self.worker,
            slot: self.slot,
            data,
            start: self.pos,
        })
    }

    fn lookup_spill(&self) -> Slot {
        let Some((spills, key)) = self.member.spills() else {
            return Slot::None;
        };
        if !spills.eligible(self.size) {
            return Slot::None;
        }
        // A forward read of everything spills nothing.
        let again = spills.note_read(key);
        if !(again || self.backward) {
            return Slot::None;
        }
        match spills.get_or_create(key, self.size) {
            Some(s) => Slot::Some(s),
            None => Slot::None,
        }
    }

    /// Serves the fetch from the member's spill, unpacking into it from
    /// where it ends if need be. `None`: it cannot be read back.
    fn through_spill(&mut self, sp: &MemberSpill) -> io::Result<Option<Vec<u8>>> {
        let (pos, end) = (self.pos, self.pos + self.n as u64);
        let mut data = vec![0u8; self.n];
        let mut filled = sp.filled();
        if pos < filled {
            let n = (filled.min(end) - pos) as usize;
            if !sp.read(pos, &mut data[..n]) {
                return Ok(None);
            }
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
        Ok(Some(data))
    }
}

impl<U: Unpack> AsyncRead for MemberStream<U> {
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
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the archive is damaged: this file failed its check",
                )));
            }
            this.start_fetch()?;
        }
    }
}

impl<U: Unpack> AsyncSeek for MemberStream<U> {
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

impl<U: Unpack> Drop for MemberStream<U> {
    fn drop(&mut self) {
        // A read in flight stops at its next check.
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker.take() {
            self.member.release(w);
        }
    }
}
