// SPDX-License-Identifier: MIT
//! Decoders that stay where they stopped.
//!
//! `sevenz-rust2` hands out a block's members through a callback, borrowing
//! everything it needs, so a decoder that outlives one read needs a thread
//! of its own. A [`Worker`] is that thread, for one block: it answers one
//! [`Request`] at a time and otherwise waits inside the callback, holding
//! the decoder, the container's reader and its share of the mount's decoder
//! memory. Reading a solid block's members in their order is one pass over
//! the block, however many streams that takes.
//!
//! **Lifetime.** A worker belongs to the stream that reads with it or to the
//! mount's [`Pool`], and ends when that drops it: dropping waits for the
//! thread, which is at rest by then, so once a mount is gone nothing of it
//! holds the container open. It also ends by itself at the end of its
//! block, after an error, and after [`IDLE`] in the pool.
//!
//! **Number.** Every worker is charged at least [`MIN_CHARGE`] of the
//! mount's budget, which bounds how many there are.
//!
//! **Cancelling** a request leaves the worker usable: it stops within
//! [`CANCEL_GRAIN`] bytes and knows where it is. Only one whose decoder gives
//! nothing out for [`GRACE`] reads of the container is ended instead.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use duet_vfs::mount::MountSource;
use sevenz_rust2::{BlockDecoder, Error};
use tokio::runtime::Handle;

use super::Info;
use super::key::KeyedPassword;
use super::source::{ContainerError, Windowed};
use crate::solid::budget::MemBudget;
use crate::solid::source::{Attended, CANCEL_GRAIN, Caller, SyncSource};

/// Workers kept in the pool. A copy reads a few members at once, each of
/// which leaves one behind.
pub const POOL_SIZE: usize = 8;

/// The least a worker is charged, so [`crate::tar::MOUNT_DECODER_MEMORY`]
/// allows 16.
pub const MIN_CHARGE: u64 = 32 << 20;

/// Reads of the container (128 KiB each, or less) a cancelled request may
/// still take without any output: what the largest block of any method (bzip2:
/// 900 kB) needs, so that a cancelled reader does not cost the next one the
/// decoder.
const GRACE: u32 = 8;

/// How long a worker nobody uses keeps its memory.
const IDLE: Duration = Duration::from_secs(60);

/// Why a request was not answered with data.
#[derive(Debug)]
pub(super) enum Failure {
    /// The request was cancelled. The worker is still good, or has ended by
    /// itself as an idle one does.
    Cancelled,
    /// The container could not be read, or there is no decoder memory.
    Io(io::Error),
    /// The data is not what the archive says it is. `at`: how far into the
    /// block decoding got, unless it was a member's checksum.
    Damaged { what: &'static str, at: Option<u64> },
    /// The decoder will not do it.
    Refused(String),
    /// The thread has ended: it was idle for long, or panicked.
    Gone,
}

struct Request {
    /// Offset in the unpacked block, at or after the worker's position.
    at: u64,
    /// Filled by the worker; its length says how much is wanted. It lies
    /// within one member.
    buf: Vec<u8>,
    cancel: Arc<AtomicBool>,
}

enum Message {
    Read(Request),
    /// Into the pool: from here [`IDLE`] counts.
    Rest,
}

struct Reply {
    /// Where the worker is now.
    pos: u64,
    result: Result<Vec<u8>, Failure>,
}

/// What the workers of one mount count.
#[derive(Debug, Default)]
pub(super) struct Counters {
    pub(super) live: AtomicUsize,
    pub(super) started: AtomicU64,
    /// Bytes unpacked, wanted or not.
    pub(super) decoded: AtomicU64,
}

/// What a new worker starts from.
pub(super) struct Start<'a> {
    pub(super) src: &'a MountSource,
    pub(super) info: &'a Arc<Info>,
    pub(super) budget: &'a Arc<MemBudget>,
    pub(super) counters: &'a Arc<Counters>,
    pub(super) handle: &'a Handle,
    pub(super) password: Option<&'a KeyedPassword>,
    /// The password's serial number, 0 for none.
    pub(super) serial: u64,
}

pub(super) struct Worker {
    block: usize,
    serial: u64,
    pos: u64,
    end: u64,
    /// What it charged.
    memory: u64,
    /// It has answered before (so it may have ended since).
    used: bool,
    to: Option<Sender<Message>>,
    from: Receiver<Reply>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn start(s: &Start<'_>, block: usize) -> io::Result<Worker> {
        let (to, requests) = channel();
        let (replies, from) = channel();
        let info = s.info.clone();
        let end = info.blocks[block].unpacked;
        let memory = info.blocks[block].memory.max(MIN_CHARGE);
        let run = Run {
            src: s.src.clone(),
            info,
            block,
            memory,
            caller: Caller::default(),
            budget: s.budget.clone(),
            counters: s.counters.clone(),
            password: s.password.cloned().unwrap_or_default(),
            requests,
            replies,
        };
        let handle = s.handle.clone();
        s.counters.live.fetch_add(1, Ordering::SeqCst);
        s.counters.started.fetch_add(1, Ordering::Relaxed);
        let live = Live(s.counters.clone());
        let thread = std::thread::Builder::new()
            .name("duet-7z".into())
            .spawn(move || {
                let _live = live;
                let _entered = handle.enter();
                run.run(&handle);
            })?;
        Ok(Worker {
            block,
            serial: s.serial,
            pos: 0,
            end,
            memory,
            used: false,
            to: Some(to),
            from,
            thread: Some(thread),
        })
    }

    pub(super) fn can_reach(&self, block: usize, serial: u64, at: u64) -> bool {
        self.block == block && self.serial == serial && self.pos <= at && at < self.end
    }

    /// Whether [`Failure::Gone`] may just mean it was idle for too long.
    pub(super) fn was_used(&self) -> bool {
        self.used
    }

    /// Fills `buf` from offset `at` of the block. Blocking.
    pub(super) fn read(
        &mut self,
        at: u64,
        buf: Vec<u8>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<u8>, Failure> {
        let request = Request {
            at,
            buf,
            cancel: cancel.clone(),
        };
        let sent = self
            .to
            .as_ref()
            .is_some_and(|to| to.send(Message::Read(request)).is_ok());
        if !sent {
            return Err(Failure::Gone);
        }
        let reply = self.from.recv().map_err(|_| Failure::Gone)?;
        self.pos = reply.pos;
        self.used = true;
        reply.result
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // No request is under way (`read` waits for the answer), so the
        // thread is waiting for one or about to end.
        self.to = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Counts a thread as live until it ends, however it does.
struct Live(Arc<Counters>);

impl Drop for Live {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The thread's side.
struct Run {
    src: MountSource,
    info: Arc<Info>,
    block: usize,
    memory: u64,
    /// Whose request is worked on.
    caller: Caller,
    budget: Arc<MemBudget>,
    counters: Arc<Counters>,
    password: KeyedPassword,
    requests: Receiver<Message>,
    replies: Sender<Reply>,
}

fn io_failure(e: io::Error) -> Failure {
    Failure::Io(e)
}

impl Run {
    fn run(self, handle: &Handle) {
        let Some(first) = next(&self.requests) else {
            return;
        };
        let info = self.info.clone();
        let block = &info.blocks[self.block];
        let replies = self.replies.clone();
        let refuse = |failure| {
            let _ = replies.send(Reply {
                pos: 0,
                result: Err(failure),
            });
        };
        self.caller.set(&first.cancel);
        // Before the memory is taken: it can last, and wait for others.
        if !block.prepare_key(&self.password, &|| cancelled(&first)) {
            return refuse(Failure::Cancelled);
        }
        let _charge = match self.budget.charge(self.memory, Some(&|| cancelled(&first))) {
            Ok(c) => c,
            Err(_) if first.cancel.load(Ordering::Relaxed) => return refuse(Failure::Cancelled),
            Err(e) => return refuse(io_failure(e)),
        };
        let container = match SyncSource::open(handle, &self.src) {
            Ok(c) => c,
            Err(e) => return refuse(io_failure(e)),
        };
        let failed = ContainerError::default();
        let container = Attended::new(container, self.caller.clone(), GRACE);
        let mut source = Windowed::new(container, self.src.size, failed.clone());
        let password = self.password.clone();
        let mut serve = Serve {
            file: info.archive.stream_map.block_first_file_index[self.block],
            pos: 0,
            pending: Some(first),
            run: self,
        };
        let ended = BlockDecoder::new_with_memory_limit(
            1,
            block.limit_kb(),
            serve.run.block,
            &info.archive,
            &password,
            &mut source,
        )
        .for_each_entries(&mut |_, data| serve.member(data));
        // Whoever still waits is told why.
        if let Some(r) = serve.pending.take() {
            let failure = match (failed.take(), ended) {
                // It may be why the container was not read on.
                _ if cancelled(&r) => Failure::Cancelled,
                (Some(e), _) => io_failure(e),
                (None, Err(e)) => failure_of(e, serve.pos),
                (None, Ok(_)) => Failure::Damaged {
                    what: "it ends before this file does",
                    at: Some(serve.pos),
                },
            };
            refuse(failure);
        }
    }
}

/// The next request; `None` when the worker is to end.
fn next(requests: &Receiver<Message>) -> Option<Request> {
    let mut resting = false;
    loop {
        let message = if resting {
            match requests.recv_timeout(IDLE) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return None,
            }
        } else {
            requests.recv().ok()?
        };
        match message {
            Message::Read(r) => return Some(r),
            Message::Rest => resting = true,
        }
    }
}

/// What a decoder error means. Its own text is not passed on: some of it
/// repeats bytes of the archive.
pub(super) fn failure_of(e: Error, at: u64) -> Failure {
    match e {
        Error::MaxMemLimited { actaul_kb, .. } => Failure::Refused(format!(
            "unpacking it takes {} MiB of memory, more than the archive\u{2019}s header says",
            actaul_kb >> 10
        )),
        Error::UnsupportedCompressionMethod(_)
        | Error::Unsupported(_)
        | Error::ExternalUnsupported => {
            Failure::Refused("it uses a feature of 7z Duet doesn\u{2019}t support".into())
        }
        Error::ChecksumVerificationFailed => Failure::Damaged {
            what: "its checksum does not match",
            at: Some(at),
        },
        _ => Failure::Damaged {
            what: "it cannot be unpacked",
            at: Some(at),
        },
    }
}

/// The answering of requests from inside the decoder's callback.
struct Serve {
    run: Run,
    /// The next member's number.
    file: usize,
    /// Bytes of the block unpacked.
    pos: u64,
    /// The request being worked on. Still here when the decoder ends:
    /// [`Run::run`] answers it.
    pending: Option<Request>,
}

fn cancelled(r: &Request) -> bool {
    r.cancel.load(Ordering::Relaxed)
}

impl Serve {
    fn answer(&mut self, result: Result<Vec<u8>, Failure>) {
        self.pending = None;
        // Nobody listening: the next `next` returns `None`.
        let _ = self.run.replies.send(Reply {
            pos: self.pos,
            result,
        });
    }

    /// Called with each member's data in turn. `Ok(false)` ends the worker.
    fn member(&mut self, data: &mut dyn Read) -> Result<bool, Error> {
        let info = self.run.info.clone();
        let file = &info.files[self.file];
        self.file += 1;
        if file.size == 0 {
            return Ok(true);
        }
        let end = file.offset + file.size;
        let last = end == info.blocks[self.run.block].unpacked;
        let mut crc = crc32fast::Hasher::new();
        let mut scratch = Vec::new();
        'request: loop {
            let mut request = match self.pending.take() {
                Some(r) => r,
                None => match next(&self.run.requests) {
                    Some(r) => r,
                    None => return Ok(false),
                },
            };
            self.run.caller.set(&request.cancel);
            let at = request.at;
            let mut buf = std::mem::take(&mut request.buf);
            self.pending = Some(request);
            let within = at
                .checked_add(buf.len() as u64)
                .is_some_and(|e| e <= end || at >= end);
            if at < self.pos || !within {
                self.answer(Err(Failure::Io(io::Error::other(
                    "internal error: a 7z decoder was asked for data it cannot reach",
                ))));
                continue;
            }
            // Up to the wanted bytes, or past this member.
            let to = at.min(end);
            while self.pos < to {
                if self.given_up() {
                    self.answer(Err(Failure::Cancelled));
                    continue 'request;
                }
                scratch.resize(CANCEL_GRAIN, 0);
                let n = (to - self.pos).min(CANCEL_GRAIN as u64) as usize;
                self.step(data, &mut scratch[..n], &mut crc)?;
            }
            if at >= end {
                if let Some(r) = &mut self.pending {
                    r.buf = buf;
                }
                return Ok(true);
            }
            let mut done = 0;
            while done < buf.len() {
                if self.given_up() {
                    self.answer(Err(Failure::Cancelled));
                    continue 'request;
                }
                let n = (buf.len() - done).min(CANCEL_GRAIN);
                self.step(data, &mut buf[done..done + n], &mut crc)?;
                done += n;
            }
            if self.pos < end {
                self.answer(Ok(buf));
                continue;
            }
            // The member's last bytes are handed out only if all of it is
            // right. After the block's last member the decoder has a say
            // too: more data than declared, or an error it held back.
            if last && data.read(&mut [0u8; 1])? != 0 {
                return Err(io::Error::from(io::ErrorKind::InvalidData).into());
            }
            let sum = std::mem::take(&mut crc).finalize();
            self.answer(match file.crc {
                Some(want) if want != sum => Err(Failure::Damaged {
                    what: "its checksum does not match",
                    at: None,
                }),
                _ => Ok(buf),
            });
            if last {
                return Ok(true);
            }
        }
    }

    /// Whether the request was cancelled; asked every [`CANCEL_GRAIN`].
    fn given_up(&self) -> bool {
        self.run.caller.looked();
        self.pending.as_ref().is_some_and(cancelled)
    }

    /// Unpacks exactly `out.len()` bytes.
    fn step(
        &mut self,
        data: &mut dyn Read,
        out: &mut [u8],
        crc: &mut crc32fast::Hasher,
    ) -> Result<(), Error> {
        let mut done = 0;
        while done < out.len() {
            let n = match data.read(&mut out[done..]) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            crc.update(&out[done..done + n]);
            done += n;
            self.pos += n as u64;
            self.run
                .counters
                .decoded
                .fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// The idle workers of one mount.
#[derive(Default)]
pub(super) struct Pool {
    idle: Mutex<VecDeque<Worker>>,
}

impl Pool {
    fn idle(&self) -> std::sync::MutexGuard<'_, VecDeque<Worker>> {
        self.idle.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The idle worker nearest before `at`, else a new one. Blocking.
    pub(super) fn acquire(&self, s: &Start<'_>, block: usize, at: u64) -> io::Result<Worker> {
        let taken = {
            let mut idle = self.idle();
            let best = (0..idle.len())
                .filter(|&i| idle[i].can_reach(block, s.serial, at))
                .max_by_key(|&i| idle[i].pos);
            best.and_then(|i| idle.remove(i))
        };
        match taken {
            Some(w) => {
                // Opening the container checks it is still the one indexed.
                drop(SyncSource::open(s.handle, s.src)?);
                Ok(w)
            }
            None => Worker::start(s, block),
        }
    }

    /// Keeps `w` for the next read, unless its block is at its end.
    pub(super) fn release(&self, w: Worker) {
        let rests = w.pos < w.end
            && w.to
                .as_ref()
                .is_some_and(|to| to.send(Message::Rest).is_ok());
        if !rests {
            return;
        }
        let evicted = {
            let mut idle = self.idle();
            idle.push_back(w);
            (idle.len() > POOL_SIZE).then(|| idle.pop_front()).flatten()
        };
        // Outside the lock: it waits for the thread.
        drop(evicted);
    }

    /// Ends the oldest idle worker with a charge `which` picks; `false` if
    /// there is none.
    pub(super) fn evict_one(&self, which: &dyn Fn(u64) -> bool) -> bool {
        let oldest = {
            let mut idle = self.idle();
            let i = idle.iter().position(|w| which(w.memory));
            i.and_then(|i| idle.remove(i))
        };
        oldest.is_some()
    }

    pub(super) fn len(&self) -> usize {
        self.idle().len()
    }
}
