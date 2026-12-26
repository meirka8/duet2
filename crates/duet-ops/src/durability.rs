// SPDX-License-Identifier: MIT
//! Batched durability: [`SyncWindow`], the group-commit coordinator behind
//! [`crate::Durability::Batched`] (FR-OPS-07; `docs/crash-safety.md`).
//!
//! A copy is not reported done until its content and the directory entry
//! naming it would survive a power cut. One `fsync` per file buys that at
//! 50-115 ms a file on a rotating disk (`documentation/G3-gate-report.md`);
//! one `syncfs` for a few hundred files buys it at about the price of one.
//! This module is the second, shaped like the journal's own group commit
//! (`executor::JournalHandle`): copy tasks *park* a request -- "make this
//! staged file durable", "make this file's final name durable" -- and
//! wait; a dedicated thread collects the requests into a window, makes the
//! whole window durable at once, and answers every waiter with the same
//! result.
//!
//! # When a window is flushed
//!
//! Whichever comes first:
//!
//! - it holds [`WINDOW_MAX_FILES`] staged files or [`WINDOW_MAX_BYTES`] of
//!   staged data (so an idle coordinator does not hold a fast copy back
//!   for the whole deadline);
//! - [`WINDOW_MAX_WAIT`] has passed since its first request (bounding how
//!   long a copy waits, and -- the deadlock argument -- making the flush
//!   independent of every other task: a copy held up by a conflict prompt
//!   the user has not answered, by a pause, or by a slow source never
//!   holds up the copies already waiting);
//! - every copy of the batch that is still running is waiting in it (the
//!   batch is *drained*: nothing more can arrive until somebody is
//!   answered, so waiting longer is pure latency).
//!
//! The third rule needs to know who could still arrive, which is why a
//! batch's copy tasks [`SyncWindow::join`] up front, before any of them
//! has a slot to run in, and why each [`Participant`] says when it leaves.
//!
//! The limits decide when a coordinator that is *waiting* for requests
//! stops waiting. They do not split requests that are already queued:
//! everything that arrived while the previous flush ran goes into the next
//! one, however many (group commit). A flush costs a filesystem commit
//! whatever its size, and `syncfs` writes back everything dirty on the
//! filesystem anyway -- the copies' data and any other program's -- so a
//! window cut into limit-sized pieces would only queue the rest behind
//! extra commits. This is what keeps the cost down when one flush is slow:
//! on a disk another program is filling with dirty data, a `syncfs` can
//! take seconds, and the copies staged meanwhile then share the next one
//! instead of paying one slow flush per 256 files.
//!
//! # How a window is made durable
//!
//! The requests are grouped by filesystem (`st_dev` of their directories,
//! so a mount point inside the destination is flushed too), and each group
//! is made durable in one of two ways:
//!
//! - **Whole-filesystem flush, then a per-file check.** One
//!   [`FileSystem::sync_fs`] (`syncfs`) writes back and commits everything,
//!   which makes every directory entry durable. It does *not* settle each
//!   file's content on its own: `syncfs` reports a writeback error once,
//!   to whoever asks first, so an earlier window's flush or another
//!   program's `sync -f` can have taken the error that belongs to one of
//!   this window's files (`ext4` and XFS mark the failed pages clean, so
//!   nothing retries them). So each staged file is then asked itself --
//!   `fdatasync` on the descriptor the copy task opened right after
//!   writing it ([`FileSystem::sync_handle`]), which reports the file's
//!   own error to every descriptor open when it happened. After the flush
//!   that check costs little; it is what each file's answer is. The flush
//!   is an accelerator, the check is the proof.
//! - **Window-scoped flush.** Writeback of the window's files is started,
//!   each is `fdatasync`'d, [`PER_PATH_PARALLELISM`] at a time, and each
//!   *distinct* directory the window renamed into is `fsync`'d once, with
//!   the folders above it the job made; where a directory entry holds a
//!   file's size (FAT, exFAT) the renamed files are `fsync`'d first. Used
//!   when the backend has no whole-filesystem flush for that filesystem
//!   ([`SyncFsOutcome::Unsupported`]: every non-local backend; `LocalFs` on
//!   a filesystem whose `syncfs` it does not trust, or on a kernel older
//!   than 5.8), and whenever a `syncfs` would cost more than the window:
//!
//!   - `syncfs` writes back every program's dirty data on the filesystem.
//!     When the backend reports more unflushed data than
//!     max(8 x the window's bytes, [`BUSY_FLOOR_BYTES`]), the group skips
//!     it.
//!   - A `syncfs` runs on a helper thread with a budget of
//!     max([`SYNCFS_BUDGET_FLOOR`], the window's bytes at
//!     [`SYNCFS_BUDGET_RATE`]). If it overruns, the window goes on with a
//!     window-scoped flush; the `syncfs` is left to finish on its own, and
//!     no second one is started on that filesystem until it has. The next
//!     window after that tries `syncfs` again.
//!
//! A failed whole-filesystem flush fails every request in its group: it
//! says *some* writeback failed, not which. A failed per-file check fails
//! that file. Either way the copy task removes its staged file and goes
//! through the executor's ordinary error handling (`ENOSPC` pauses the
//! job, the rest fail the step), and no `Completion { Succeeded }` is
//! journaled for it. An unrelated program's unreported writeback error on
//! the same filesystem can therefore fail a window of Duet's: safe, but
//! the error names Duet's files.
//!
//! # One flush of a drive at a time
//!
//! A job can have two windows ([`crate::groups`]), and several jobs run at once.
//! Where the kernel tells of a failed write once, to whoever flushes next, two
//! windows flushing one drive together hide it from each other: the one that
//! hears of it fails, and the other's files are called done although their
//! entries were what could not be written. So there
//! ([`FileSystem::journal_is_certain`] is false) one window flushes a drive at a
//! time in this process ([`drives::flush_turn`]), and a request is only answered
//! "durable" if no write to the drive was noted as failed since its copy began
//! ([`Participant::began`]), whatever its own flush said. Only a window's own
//! thread takes the turn, and that of the flush at the end of a job, for one drive
//! at a time, and it waits for nothing but the drive while it has it.
//!
//! What flushes file by file (a move) takes no turn: its copies would wait for each
//! other. Instead everybody who was told "yes" waits, before believing it, until
//! the flushes that ran beside its own have answered ([`drives::others_done`]). So
//! does a window, also for its own `syncfs` that took longer than its budget: that
//! one can be the one that is told.
//!
//! # Folders, links and moves
//!
//! The second model here is [`Folders`], with [`settle`] and
//! [`settle_entries`]: what puts the *names* of a job on disk that no window
//! covers, folder by folder or drive by drive, and what every removal waits for.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use duet_types::{ErrorKind, Result, VPath, VfsError};
use duet_vfs::{FileSystem, SyncFsOutcome, SyncHandle};
use tokio::sync::oneshot;

use crate::disk_progress::DiskProgress;
use crate::drives::{self, Moment};
use crate::executor::{ControlState, ExecutionControl};

/// A window is flushed once it holds this many staged files ...
///
/// The plan was 256 files and 100 ms. Measured on a rotating disk
/// (`docs/perf-baseline.md`), every window costs a pass over the disk and
/// a journal commit, and a copy that stages ~2000 small files a second
/// cut its 10 000 files into some thirty windows that way; 4096 and
/// 400 ms brought it within the target (unsynced + one `syncfs` + 20%)
/// at no cost on NVMe. The drained rule still flushes the tail at once.
pub(crate) const WINDOW_MAX_FILES: usize = 4096;
/// ... or this much staged file content ...
pub(crate) const WINDOW_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// ... or once its first request has waited this long.
pub(crate) const WINDOW_MAX_WAIT: Duration = Duration::from_millis(400);
/// How many per-file and per-directory flushes run at once. After a
/// `syncfs` each per-file check is cheap but still costs a disk cache
/// flush on `ext4`; many at once let the block layer merge those.
pub(crate) const PER_PATH_PARALLELISM: usize = 64;
/// A `syncfs` may take at least this long before the window stops
/// waiting for it ...
pub(crate) const SYNCFS_BUDGET_FLOOR: Duration = Duration::from_secs(2);
/// ... or as long as writing the window's own bytes at this rate takes.
pub(crate) const SYNCFS_BUDGET_RATE: u64 = 50 * 1000 * 1000;
/// `syncfs` is skipped while the backend holds more unflushed data than
/// this, or than 8 times the window's own bytes.
pub(crate) const BUSY_FLOOR_BYTES: u64 = 256 * 1024 * 1024;

/// The thresholds above, as one value, so tests can shrink them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub max_files: usize,
    pub max_bytes: u64,
    pub max_wait: Duration,
    pub budget_floor: Duration,
    pub budget_rate: u64,
    pub busy_floor: u64,
}

impl Limits {
    pub(crate) const DEFAULT: Limits = Limits {
        max_files: WINDOW_MAX_FILES,
        max_bytes: WINDOW_MAX_BYTES,
        max_wait: WINDOW_MAX_WAIT,
        budget_floor: SYNCFS_BUDGET_FLOOR,
        budget_rate: SYNCFS_BUDGET_RATE,
        busy_floor: BUSY_FLOOR_BYTES,
    };
}

/// What a copy task asks to have made durable.
#[derive(Debug, Clone)]
pub(crate) enum SyncTarget {
    /// A staged file's content.
    Data(VPath),
    /// A copy under its final name.
    Entry(Published),
}

/// A copy that has just been renamed into place.
#[derive(Debug, Clone)]
pub(crate) struct Published {
    pub at: VPath,
    /// Its size: whether there is anything to read back.
    pub size: u64,
    /// The folders above it the job may have made ([`folders_above`]).
    pub folders: Vec<VPath>,
    /// Which of them the run has flushed already.
    pub known: Arc<Folders>,
}

impl SyncTarget {
    fn path(&self) -> &VPath {
        match self {
            SyncTarget::Data(path) => path,
            SyncTarget::Entry(published) => &published.at,
        }
    }

    /// The directory whose filesystem has to be flushed.
    fn dir(&self) -> VPath {
        self.path().parent().unwrap_or_else(|| self.path().clone())
    }
}

/// See [`SyncWindow::spawn_beside`].
pub(crate) type Begins = Box<dyn Fn() + Send + Sync>;

enum Message {
    /// Participants `first .. first + count` exist and are running.
    Join { first: u64, count: u64 },
    /// Participant `id` waits for `target` to be durable.
    Park {
        id: u64,
        target: SyncTarget,
        bytes: u64,
        handle: Option<Box<dyn SyncHandle>>,
        /// A staged file that wanted a handle and got none (the backend's
        /// cap on open handles is reached).
        starved: bool,
        /// When it began to be written.
        since: Moment,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Participant `id` is finished and will not park again.
    Leave { id: u64 },
    /// Flush what is waiting without waiting for more (the job paused).
    FlushSoon,
    /// Flush once so many wait: more will not come before that.
    FlushAt(usize),
}

/// Handle to one job's group-commit coordinator. Cheap to clone; the
/// coordinator thread ends once every handle and every [`Participant`] is
/// gone.
#[derive(Clone)]
pub(crate) struct SyncWindow {
    tx: std_mpsc::Sender<Message>,
    next_id: Arc<AtomicU64>,
    flushing: Arc<AtomicU64>,
    disk: Arc<DiskProgress>,
}

impl SyncWindow {
    /// Starts a coordinator for `fs`. Must be called from inside a Tokio
    /// runtime, whose handle the coordinator uses to call the backend.
    /// `None` if its thread cannot be started; the caller then makes each
    /// copy durable on its own (`Durability::PerFile`).
    pub(crate) fn spawn(fs: Arc<dyn FileSystem>) -> Option<SyncWindow> {
        SyncWindow::spawn_with(fs, Limits::DEFAULT)
    }

    /// A window of the same job with other limits, for entries only. `begins` is
    /// called just before each of its flushes.
    pub(crate) fn spawn_beside(
        &self,
        fs: Arc<dyn FileSystem>,
        limits: Limits,
        begins: Begins,
    ) -> Option<SyncWindow> {
        let (flushing, disk) = (Arc::clone(&self.flushing), Arc::default());
        SyncWindow::start(fs, limits, flushing, disk, Some(begins))
    }

    pub(crate) fn spawn_with(fs: Arc<dyn FileSystem>, limits: Limits) -> Option<SyncWindow> {
        let disk = Arc::new(DiskProgress::default());
        DiskProgress::spawn_sampler(&disk, Arc::clone(&fs));
        SyncWindow::start(fs, limits, Arc::default(), disk, None)
    }

    fn start(
        fs: Arc<dyn FileSystem>,
        limits: Limits,
        flushing: Arc<AtomicU64>,
        disk: Arc<DiskProgress>,
        begins: Option<Begins>,
    ) -> Option<SyncWindow> {
        let handle = tokio::runtime::Handle::current();
        let (tx, rx) = std_mpsc::channel();
        // A thread of its own, not a task: the flush deadline must fire
        // even when every runtime worker is blocked -- a conflict prompt
        // is answered synchronously on a worker thread -- and the flush
        // itself is a blocking syscall. Not a `spawn_blocking` thread
        // either: a `syncfs` on a disk busy with another program's writes
        // can take minutes and cannot be interrupted, and the runtime's
        // shutdown (the application quitting) waits for its blocking
        // threads but not for this one.
        let coordinator = Coordinator {
            fs,
            handle: handle.clone(),
            limits,
            members: HashMap::new(),
            unparked: 0,
            window: Vec::new(),
            files: 0,
            bytes: 0,
            opened: None,
            no_whole_flush: HashSet::new(),
            flushes: 0,
            flush_soon: false,
            flush_at: None,
            begins,
            starved: false,
            devices: HashMap::new(),
            flushing: Arc::clone(&flushing),
            disk: Arc::clone(&disk),
            next_track: 0,
        };
        // Detached: it ends once every sender is gone.
        std::thread::Builder::new()
            .name("duet-sync-window".into())
            .spawn(move || coordinator.run(rx))
            .ok()?;
        Some(SyncWindow {
            tx,
            next_id: Arc::new(AtomicU64::new(0)),
            flushing,
            disk,
        })
    }

    /// How much of the staged content handed to this window the kernel
    /// has written back (see [`crate::disk_progress`]). For the progress
    /// display only; decides nothing.
    pub(crate) fn disk_progress(&self) -> Arc<DiskProgress> {
        Arc::clone(&self.disk)
    }

    /// Nonzero while the coordinator is making a window durable (its
    /// `syncfs` or per-file syncs are running). For the progress display
    /// only: copies that stop while this is set are waiting for the disk,
    /// not stalled. Decides nothing.
    pub(crate) fn flush_gauge(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.flushing)
    }

    /// Asks for the current window to be flushed without waiting for more
    /// requests: the job has paused, and nothing more will arrive until it
    /// resumes.
    pub(crate) fn flush_soon(&self) {
        // A dead coordinator has nothing waiting to flush.
        let _ = self.tx.send(Message::FlushSoon);
    }

    /// Nobody will park any more before those are answered that make it `count`
    /// waiting.
    pub(crate) fn flush_at(&self, count: usize) {
        let _ = self.tx.send(Message::FlushAt(count));
    }

    /// Registers `count` copy tasks that may park in this window. Done
    /// before the tasks start, so that a task still waiting for a slot to
    /// run in counts as "may still arrive" and the window does not flush
    /// early for want of it.
    pub(crate) fn join(&self, count: usize) -> Vec<Participant> {
        let count = count as u64;
        let first = self.next_id.fetch_add(count, Ordering::Relaxed);
        // A dead coordinator answers every later park with an error, which
        // is where a failure to send here surfaces.
        let _ = self.tx.send(Message::Join { first, count });
        (first..first + count)
            .map(|id| Participant {
                id,
                tx: self.tx.clone(),
                since: Mutex::new(drives::now()),
            })
            .collect()
    }
}

/// One copy task's membership of a [`SyncWindow`]. Dropping it tells the
/// coordinator the task is done.
pub(crate) struct Participant {
    id: u64,
    tx: std_mpsc::Sender<Message>,
    /// See [`Self::began`].
    since: Mutex<Moment>,
}

impl Participant {
    /// What is parked from here on began to be written at `since`: a write to
    /// its drive that failed after that may have been one of its own. (Without
    /// this, when the task joined.)
    pub(crate) fn began(&self, since: Moment) {
        *self.since.lock().unwrap() = since;
    }

    /// Puts `target` into the current window and returns what resolves
    /// once it is durable (`Ok`) or known not to be (`Err`). The request
    /// is queued before this returns, so a crash point right after it
    /// lands with the request in the window. `handle`, for a staged file,
    /// is the descriptor its durability is finally checked through (see
    /// the module doc comment); without one, its path is synced.
    pub(crate) fn park(
        &self,
        target: SyncTarget,
        bytes: u64,
        handle: Option<Box<dyn SyncHandle>>,
    ) -> Durable {
        self.send_park(target, bytes, handle, false)
    }

    /// [`Self::park`] for a staged file whose backend hands out handles
    /// but could not spare one: the window is flushed now, before more
    /// files have to be checked by path (see [`FileSystem::sync_handle`]),
    /// and its handles come free again.
    pub(crate) fn park_without_handle(&self, target: SyncTarget, bytes: u64) -> Durable {
        self.send_park(target, bytes, None, true)
    }

    fn send_park(
        &self,
        target: SyncTarget,
        bytes: u64,
        handle: Option<Box<dyn SyncHandle>>,
        starved: bool,
    ) -> Durable {
        let (reply, rx) = oneshot::channel();
        // A dead coordinator drops the message, and with it the reply
        // channel: the copy is then answered "not made durable".
        let _ = self.tx.send(Message::Park {
            id: self.id,
            target,
            bytes,
            handle,
            starved,
            since: *self.since.lock().unwrap(),
            reply,
        });
        Durable(rx)
    }
}

impl Drop for Participant {
    fn drop(&mut self) {
        let _ = self.tx.send(Message::Leave { id: self.id });
    }
}

/// The answer to one [`Participant::park`].
pub(crate) struct Durable(oneshot::Receiver<Result<()>>);

impl Durable {
    /// Stops listening: the answer, if the window had already sent it, or
    /// `None`. After this the window's send fails, so exactly one side --
    /// the caller when this returns `Some(Ok(()))`, the window otherwise --
    /// takes back a confirmation the on-disk figure already counted.
    pub(crate) fn cancel(&mut self) -> Option<Result<()>> {
        self.0.close();
        self.0.try_recv().ok()
    }
}

impl Future for Durable {
    type Output = Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx).map(|answer| {
            answer.unwrap_or_else(|_| {
                Err(Box::new(VfsError::new(
                    ErrorKind::Fatal,
                    "the sync window stopped before making this copy durable",
                )))
            })
        })
    }
}

struct Waiter {
    id: u64,
    target: SyncTarget,
    bytes: u64,
    handle: Option<Arc<dyn SyncHandle>>,
    /// Its key in the window's [`DiskProgress`], for a staged file.
    track: Option<u64>,
    since: Moment,
    reply: oneshot::Sender<Result<()>>,
}

/// How a group's whole-filesystem flush went.
enum WholeFlush {
    /// Done in budget: entries are durable, content is to be checked.
    Done,
    /// Not done (unsupported, skipped, overran, or flushed a different
    /// filesystem than expected): flush the window's own paths.
    Skipped,
    /// It failed: nothing in the group can be vouched for.
    Failed(Box<VfsError>),
}

/// How the requests of one window are grouped for flushing.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Group {
    Device(u64),
    /// The backend reports no device for this directory (or it could not
    /// be `stat`ed): flushed on its own.
    Dir(VPath),
}

struct Coordinator {
    fs: Arc<dyn FileSystem>,
    handle: tokio::runtime::Handle,
    limits: Limits,
    /// Every joined participant still running, and whether it is parked.
    members: HashMap<u64, bool>,
    /// How many of `members` are not parked.
    unparked: usize,
    window: Vec<Waiter>,
    /// Staged files (`SyncTarget::Data`) in `window`: what the file limit
    /// counts. Directory-entry requests ride along uncounted -- they add
    /// no data to write, only a few metadata blocks.
    files: usize,
    bytes: u64,
    /// When the window's first request arrived.
    opened: Option<Instant>,
    /// Filesystems the backend has no whole flush for: not asked again.
    no_whole_flush: HashSet<Group>,
    /// Windows flushed so far.
    flushes: u64,
    /// Flush the window now (the job paused).
    flush_soon: bool,
    /// Flush it when it holds so many.
    flush_at: Option<usize>,
    /// Called just before each flush ([`SyncWindow::spawn_beside`]).
    begins: Option<Begins>,
    /// The window holds a staged file that got no handle: flush now, so
    /// the handles held by the rest come free.
    starved: bool,
    /// `st_dev` of each directory seen, for grouping.
    devices: HashMap<VPath, Option<u64>>,
    /// Nonzero while a window is being made durable; read by the progress
    /// sampler only (see [`SyncWindow::flush_gauge`]).
    flushing: Arc<AtomicU64>,
    /// Staged files handed to the window, for the on-disk display only
    /// (see [`crate::disk_progress`]).
    disk: Arc<DiskProgress>,
    /// The next key a staged file is tracked under in `disk`.
    next_track: u64,
}

impl Drop for Coordinator {
    /// The window is gone (every handle and participant dropped, or its
    /// thread never started): the on-disk sampler ends now, not at its
    /// next wake-up.
    fn drop(&mut self) {
        self.disk.close();
    }
}

impl Coordinator {
    fn run(mut self, rx: std_mpsc::Receiver<Message>) {
        loop {
            let message = match self.opened {
                None => match rx.recv() {
                    Ok(message) => Some(message),
                    Err(_) => return,
                },
                Some(opened) => {
                    let left =
                        (opened + self.limits.max_wait).saturating_duration_since(Instant::now());
                    match rx.recv_timeout(left) {
                        Ok(message) => Some(message),
                        Err(std_mpsc::RecvTimeoutError::Timeout) => None,
                        // Nobody is left to answer.
                        Err(std_mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            };
            if let Some(message) = message {
                self.receive(message);
                // Everything already queued joins this window -- all of
                // it, see "When a window is flushed" -- before the "is
                // anybody still running" question is asked. Bounded by the
                // deadline, in case requests keep arriving as fast as this
                // loop takes them.
                while !self.overdue() {
                    let Ok(message) = rx.try_recv() else {
                        break;
                    };
                    self.receive(message);
                }
            }
            if self.due() {
                self.flush();
            }
        }
    }

    fn receive(&mut self, message: Message) {
        match message {
            Message::Join { first, count } => {
                for id in first..first + count {
                    self.members.insert(id, false);
                }
                self.unparked += count as usize;
            }
            Message::Park {
                id,
                target,
                bytes,
                handle,
                starved,
                since,
                reply,
            } => {
                self.starved |= starved;
                if let Some(parked) = self.members.get_mut(&id)
                    && !*parked
                {
                    *parked = true;
                    self.unparked -= 1;
                }
                if self.window.is_empty() {
                    self.opened = Some(Instant::now());
                }
                self.bytes = self.bytes.saturating_add(bytes);
                let handle: Option<Arc<dyn SyncHandle>> = handle.map(Arc::from);
                let track = if matches!(target, SyncTarget::Data(_)) {
                    self.files += 1;
                    let key = self.next_track;
                    self.next_track += 1;
                    // Display only: a clone of the handle, kept alive by
                    // the tracker while it is asked.
                    self.disk.track(key, bytes, handle.clone());
                    Some(key)
                } else {
                    None
                };
                self.window.push(Waiter {
                    id,
                    target,
                    bytes,
                    handle,
                    track,
                    since,
                    reply,
                });
            }
            Message::Leave { id } => {
                if let Some(parked) = self.members.remove(&id)
                    && !parked
                {
                    self.unparked -= 1;
                }
            }
            // Only something already waiting is flushed early; a request
            // that arrives later starts an ordinary window.
            Message::FlushSoon => self.flush_soon = !self.window.is_empty(),
            Message::FlushAt(count) => self.flush_at = Some(count),
        }
    }

    fn full(&self) -> bool {
        self.files >= self.limits.max_files
            || self.bytes >= self.limits.max_bytes
            || self.starved
            || self
                .flush_at
                .is_some_and(|count| self.window.len() >= count)
    }

    fn overdue(&self) -> bool {
        self.opened
            .is_some_and(|opened| opened.elapsed() >= self.limits.max_wait)
    }

    fn due(&self) -> bool {
        self.opened.is_some()
            && (self.full() || self.unparked == 0 || self.overdue() || self.flush_soon)
    }

    fn flush(&mut self) {
        self.flush_soon = false;
        self.flush_at = None;
        self.starved = false;
        if self.window.is_empty() {
            return;
        }
        let waiters = std::mem::take(&mut self.window);
        self.bytes = 0;
        self.files = 0;
        self.opened = None;
        // T-10.2.1 point: a window is about to be made durable, keyed by
        // its number in the job (0 for the first).
        match &self.begins {
            Some(begins) => begins(),
            None => duet_vfs::failpoint::hit("sync_window.before_flush", self.flushes),
        }
        self.flushes += 1;
        self.flushing.fetch_add(1, Ordering::Relaxed);
        let results = self.make_durable(&waiters);
        self.flushing.fetch_sub(1, Ordering::Relaxed);
        for (waiter, result) in waiters.into_iter().zip(results) {
            if let Some(parked) = self.members.get_mut(&waiter.id)
                && *parked
            {
                *parked = false;
                self.unparked += 1;
            }
            // Display only, and before the answer goes out: the file is
            // confirmed on disk (or forgotten) by the time its copy moves on.
            let confirmed = waiter
                .track
                .map_or(0, |key| self.disk.settle(key, result.is_ok()));
            // A waiter that stopped listening (its job was cancelled) has
            // already removed its staged file -- and, having closed its end
            // before this answer arrived, will not take the confirmation
            // back itself (`Durable::cancel`), so it goes here.
            if waiter.reply.send(result).is_err() && confirmed > 0 {
                self.disk.retract(confirmed);
            }
        }
    }

    /// One result per waiter, in order.
    fn make_durable(&mut self, waiters: &[Waiter]) -> Vec<Result<()>> {
        let mut groups: Vec<(Group, VPath, Vec<usize>)> = Vec::new();
        for (i, waiter) in waiters.iter().enumerate() {
            let dir = waiter.target.dir();
            let group = match self.device_of(&dir) {
                Some(dev) => Group::Device(dev),
                None => Group::Dir(dir.clone()),
            };
            match groups.iter_mut().find(|(g, _, _)| *g == group) {
                Some((_, _, members)) => members.push(i),
                None => groups.push((group, dir, vec![i])),
            }
        }
        let mut results: Vec<Option<Result<()>>> = waiters.iter().map(|_| None).collect();
        for (group, dir, indices) in groups {
            let bytes = indices.iter().map(|&i| waiters[i].bytes).sum();
            let members: Vec<&Waiter> = indices.iter().map(|&i| &waiters[i]).collect();
            let dev = match &group {
                Group::Device(dev) => Some(*dev),
                Group::Dir(_) => None,
            };
            // Where a failed write is told of only once, to one of those that
            // flush at the same time ("One flush of a drive at a time").
            let turn = (!self.handle.block_on(self.fs.journal_is_certain(&dir)))
                .then(|| drives::flush_turn(dev));
            let _turn = turn
                .as_ref()
                .map(|turn| turn.lock().unwrap_or_else(|e| e.into_inner()));
            let mut flush = self.whole_flush(&group, &dir, bytes);
            // That folder was taken away since, or may not be read: any
            // other of the group leads to the same filesystem.
            let mut others = other_dirs(&members, &dir);
            while matches!(&flush, WholeFlush::Failed(e) if cannot_ask_there(e))
                && let Some(other) = others.next()
            {
                flush = self.whole_flush(&group, &other, bytes);
            }
            let answers = match flush {
                WholeFlush::Failed(e) if cannot_ask_there(&e) => self.flush_paths(&members, true),
                WholeFlush::Done => self.flush_paths(&members, false),
                WholeFlush::Skipped => self.flush_paths(&members, true),
                WholeFlush::Failed(e) => {
                    members.iter().map(|w| Err(failed(&w.target, &e))).collect()
                }
            };
            // The flushes said yes; the filesystem has the last word
            // (`FileSystem::confirm_flushed`).
            let answers = if answers.iter().any(|answer| answer.is_ok())
                && let Err(e) = self.confirm(&dir, &members)
            {
                answers
                    .into_iter()
                    .zip(&members)
                    .map(|(answer, w)| answer.and_then(|()| Err(failed(&w.target, &e))))
                    .collect()
            } else {
                answers
            };
            // Or somebody else heard of it, or is about to.
            if turn.is_some() && answers.iter().any(|answer| answer.is_ok()) {
                self.handle.block_on(drives::others_done(dev));
            }
            let answers = answers.into_iter().zip(&members).map(|(answer, w)| {
                if answer.is_ok() && turn.is_some() && drives::failed_since(dev, w.since) {
                    let e = VfsError::new(ErrorKind::Fatal, drives::FAILED_MEANWHILE);
                    return Err(failed(&w.target, &e));
                }
                answer
            });
            for (i, answer) in indices.into_iter().zip(answers) {
                results[i] = Some(answer);
            }
        }
        results
            .into_iter()
            .map(|r| r.expect("every waiter is in exactly one group"))
            .collect()
    }

    /// Tries one `syncfs` for `group`, within budget -- see the module doc
    /// comment for when it is not tried at all.
    fn whole_flush(&mut self, group: &Group, dir: &VPath, bytes: u64) -> WholeFlush {
        if self.no_whole_flush.contains(group) {
            return WholeFlush::Skipped;
        }
        let without = Duration::from_secs_f64(bytes as f64 / self.limits.budget_rate.max(1) as f64);
        let worth = bytes.saturating_mul(8);
        let Some(budget) = whole_flush_budget(&*self.fs, group, &self.limits, worth, without)
        else {
            return WholeFlush::Skipped;
        };
        let (tx, rx) = std_mpsc::channel();
        // The window may have stopped waiting (overrun).
        let answer = move |outcome| drop(tx.send(outcome));
        let Some(running) = start_sync_fs(&self.fs, &self.handle, dir, answer) else {
            return WholeFlush::Skipped;
        };
        match rx.recv_timeout(budget) {
            Ok(Ok(SyncFsOutcome::Synced { device })) => match (group, device) {
                // The flush went to another filesystem than the one this
                // group was grouped under (a mount changed in between):
                // it proves nothing for the group. Regroup next time.
                (Group::Device(expected), Some(actual)) if *expected != actual => {
                    self.devices.remove(dir);
                    WholeFlush::Skipped
                }
                _ => WholeFlush::Done,
            },
            Ok(Ok(SyncFsOutcome::Unsupported)) => {
                self.no_whole_flush.insert(group.clone());
                WholeFlush::Skipped
            }
            Ok(Err(e)) => WholeFlush::Failed(e),
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                left_running(group, &running);
                WholeFlush::Skipped
            }
            // The helper thread died without answering.
            Err(std_mpsc::RecvTimeoutError::Disconnected) => WholeFlush::Skipped,
        }
    }

    /// `st_dev` of `dir`, following a symlink: a destination folder that
    /// is a link to another disk is on that disk.
    fn device_of(&mut self, dir: &VPath) -> Option<u64> {
        if let Some(dev) = self.devices.get(dir) {
            return *dev;
        }
        let dev = self
            .handle
            .block_on(self.fs.stat(dir, true))
            .ok()
            .and_then(|meta| meta.dev);
        self.devices.insert(dir.clone(), dev);
        dev
    }

    /// Each staged file's own check (`fdatasync` through its handle, or
    /// `sync` of its path), [`PER_PATH_PARALLELISM`] at a time. When the
    /// whole-filesystem flush was skipped (`skipped_whole_flush`), the
    /// files' writeback is started first, all together, and what has been
    /// renamed into place is flushed too: first the published files
    /// themselves, where an entry holds more than a name
    /// ([`FileSystem::entry_is_only_a_name`]), then the folders above them
    /// the job may have made (once per job), then each distinct directory,
    /// once. After a whole-filesystem flush the entries are already
    /// durable.
    fn flush_paths(&self, waiters: &[&Waiter], skipped_whole_flush: bool) -> Vec<Result<()>> {
        let mut dirs: Vec<(VPath, bool)> = Vec::new();
        if skipped_whole_flush {
            for waiter in waiters {
                match &waiter.target {
                    SyncTarget::Data(_) => {
                        if let Some(handle) = &waiter.handle {
                            handle.start_writeback();
                        }
                    }
                    SyncTarget::Entry(_) => {
                        let dir = waiter.target.dir();
                        if !dirs.iter().any(|(d, _)| *d == dir) {
                            let only_a_name =
                                self.handle.block_on(self.fs.entry_is_only_a_name(&dir));
                            dirs.push((dir, only_a_name));
                        }
                    }
                }
            }
        }
        let files = in_parallel(waiters, |waiter| {
            match (&waiter.target, &waiter.handle) {
                (SyncTarget::Data(_), Some(handle)) => handle.sync_data(),
                (SyncTarget::Data(path), None) => self.handle.block_on(self.fs.sync(path)),
                (SyncTarget::Entry(published), _) => {
                    let dir = waiter.target.dir();
                    if dirs
                        .iter()
                        .any(|(d, only_a_name)| *d == dir && !only_a_name)
                    {
                        self.handle.block_on(self.fs.sync(&published.at))
                    } else {
                        Ok(())
                    }
                }
            }
            .map_err(|e| failed(&waiter.target, &e))
        });
        let dir_answers = in_parallel(&dirs, |(dir, _)| self.handle.block_on(self.fs.sync(dir)));
        waiters
            .iter()
            .zip(files)
            .map(|(waiter, answer)| {
                answer?;
                let SyncTarget::Entry(published) = &waiter.target else {
                    return Ok(());
                };
                if !skipped_whole_flush {
                    return Ok(());
                }
                self.handle
                    .block_on(published.known.settle(&*self.fs, &published.folders))
                    .map_err(|e| failed(&waiter.target, &e))?;
                let dir = waiter.target.dir();
                match dirs.iter().zip(&dir_answers).find(|((d, _), _)| *d == dir) {
                    Some((_, Ok(()))) => Ok(()),
                    Some((_, Err(e))) => Err(failed(&waiter.target, e)),
                    None => Err(Box::new(
                        VfsError::new(ErrorKind::Fatal, "the flush did not complete")
                            .with_path(dir),
                    )),
                }
            })
            .collect()
    }

    /// Asks the filesystem of `dir` whether the flushes just made there can
    /// be believed ([`FileSystem::confirm_flushed`]) -- by way of one of
    /// the files flushed, since a filesystem without a journal can only
    /// show that its device is still there by reading one back.
    fn confirm(&self, dir: &VPath, members: &[&Waiter]) -> Result<()> {
        let mut witnesses: Vec<(u64, &VPath)> = members
            .iter()
            .map(|w| match &w.target {
                SyncTarget::Data(path) => (w.bytes, path),
                SyncTarget::Entry(published) => (published.size, &published.at),
            })
            .filter(|(size, _)| *size > 0)
            .collect();
        witnesses.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
        for (_, file) in witnesses {
            match self.handle.block_on(self.fs.confirm_flushed(file)) {
                Ok(()) => return Ok(()),
                // Taken away since (its copy was cancelled, or somebody
                // moved it): it says nothing, the next one may.
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(_)
                    if matches!(
                        self.handle.block_on(self.fs.stat(file, false)),
                        Err(e) if e.kind() == ErrorKind::NotFound
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        // So it is with the folder.
        let mut answer = self.handle.block_on(self.fs.confirm_flushed(dir));
        let mut others = other_dirs(members, dir);
        while matches!(&answer, Err(e) if e.kind() == ErrorKind::NotFound)
            && let Some(other) = others.next()
        {
            answer = self.handle.block_on(self.fs.confirm_flushed(&other));
        }
        answer
    }
}

/// The folders of `members` other than `dir`, each once.
fn other_dirs(members: &[&Waiter], dir: &VPath) -> impl Iterator<Item = VPath> {
    let mut seen = HashSet::from([dir.clone()]);
    members
        .iter()
        .map(|w| w.target.dir())
        .filter(move |other| seen.insert(other.clone()))
}

/// Runs one `sync_fs` for the filesystem of `dir` on a thread of its own,
/// which hands the outcome to `answer`. Returns the flag that is set while
/// it runs; `None` if the thread could not be started.
fn start_sync_fs(
    fs: &Arc<dyn FileSystem>,
    handle: &tokio::runtime::Handle,
    dir: &VPath,
    answer: impl FnOnce(Result<SyncFsOutcome>) + Send + 'static,
) -> Option<Arc<AtomicBool>> {
    let running = Arc::new(AtomicBool::new(true));
    let flush = {
        let (fs, handle, dir, running) = (
            Arc::clone(fs),
            handle.clone(),
            dir.clone(),
            Arc::clone(&running),
        );
        move || {
            let outcome = handle.block_on(fs.sync_fs(&dir));
            running.store(false, Ordering::Release);
            answer(outcome);
        }
    };
    std::thread::Builder::new()
        .name("duet-syncfs".into())
        .spawn(flush)
        .ok()
        .map(|_| running)
}

/// `work` on every item, [`PER_PATH_PARALLELISM`] at a time; the answers in
/// order. One that never came is an error.
fn in_parallel<T: Sync>(items: &[T], work: impl Fn(&T) -> Result<()> + Sync) -> Vec<Result<()>> {
    let next = AtomicU64::new(0);
    let answers: Mutex<Vec<Option<Result<()>>>> = Mutex::new(items.iter().map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..PER_PATH_PARALLELISM.min(items.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                    let Some(item) = items.get(i) else {
                        return;
                    };
                    let answer = work(item);
                    answers.lock().unwrap()[i] = Some(answer);
                }
            });
        }
    });
    answers
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .map(|answer| {
            answer.unwrap_or_else(|| {
                Err(Box::new(VfsError::new(
                    ErrorKind::Fatal,
                    "the flush did not complete",
                )))
            })
        })
        .collect()
}

/// `syncfs` calls that overran their budget and are still running, by
/// backend scheme and filesystem, process-wide: a second job copying to the
/// same filesystem (the queue runs several) must not start another one
/// behind it. Such a call also holds up the process's exit until it
/// returns -- a thread inside `syncfs` cannot be interrupted, and the
/// kernel tears a process down only once every thread has left the
/// kernel -- which on a disk busy with other programs' writes can take
/// as long as writing all of that data back.
static OVERRUN_SYNCFS: Mutex<Option<OverrunMap>> = Mutex::new(None);

/// Filesystem -> "still running". (A device number of a backend that counts its own
/// can be that of a drive here: then each file is flushed by itself, for nothing.
/// The other way round, a job on the router and one on the local backend have to see
/// each other's.)
type OverrunMap = HashMap<Group, Arc<AtomicBool>>;

/// Nobody waits any longer for the `syncfs` that `running` stands for.
fn left_running(on: &Group, running: &Arc<AtomicBool>) {
    OVERRUN_SYNCFS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(on.clone(), Arc::clone(running));
}

/// Whether an overrunning `syncfs` of `on` is still running, forgetting
/// those that have returned.
fn overrun(on: &Group) -> bool {
    let mut map = OVERRUN_SYNCFS.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    map.retain(|_, running| running.load(Ordering::Acquire));
    map.contains_key(on)
}

/// Whether a `syncfs` of `on` is worth starting now, and how long it may be
/// waited for (the module doc comment has the reasons). `None`: one that
/// overran is still running there, or more unflushed data is around than
/// `worth`. `without`: about how long the same takes without it.
fn whole_flush_budget(
    fs: &dyn FileSystem,
    on: &Group,
    limits: &Limits,
    worth: u64,
    without: Duration,
) -> Option<Duration> {
    let busy = fs
        .pending_writeback_bytes()
        .is_some_and(|pending| pending > worth.max(limits.busy_floor));
    (!busy && !overrun(on)).then(|| without.max(limits.budget_floor))
}

/// The error one waiter gets for a failed flush: the flush's kind (so
/// `ENOSPC` still pauses the job), naming the waiter's own path.
fn failed(target: &SyncTarget, e: &VfsError) -> Box<VfsError> {
    let what = match target {
        SyncTarget::Data(_) => "could not be made durable",
        SyncTarget::Entry(_) => "could not have its name made durable",
    };
    Kept::of(e, format!("{} {what}: {e}", target.path())).error(target.path())
}

/// Whether a flush that failed with `e` says anything about the drive, and
/// so about everything else the job wrote there. That an entry is gone, or
/// that another program put one of its own in its place, does not.
fn is_about_the_drive(e: &VfsError) -> bool {
    !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::Conflict)
}

/// Whether a flush of a whole filesystem failed with `e` because of the
/// folder it was asked in: it is gone, or may not be opened. (Or the
/// filesystem is read-only, the same kind: what is asked next says so.)
fn cannot_ask_there(e: &VfsError) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::Permission)
}

/// An error that is kept and given to several.
#[derive(Debug, Clone)]
struct Kept {
    kind: ErrorKind,
    why: String,
    /// The kernel's, if it is known: a quota is told from a full drive by it.
    errno: Option<i32>,
}

impl Kept {
    /// `e`, in other words.
    fn of(e: &VfsError, why: String) -> Kept {
        Kept {
            kind: e.kind(),
            why,
            errno: crate::drives::errno(e),
        }
    }

    fn error(&self, at: &VPath) -> Box<VfsError> {
        let e = VfsError::new(self.kind, self.why.clone()).with_path(at.clone());
        Box::new(match self.errno {
            Some(errno) => e.with_source(std::io::Error::from_raw_os_error(errno)),
            None => e,
        })
    }
}

/// The destination folders of one job run: which are known to be on disk
/// under their own names, and which are known not to be.
///
/// What puts a folder's name on disk is a flush of the folder it is in, so
/// that is what is counted: each is flushed once for all the folders the
/// job had made in it by then, not once for each of them. (The planners
/// walk breadth first, so all folders of a folder are made before anything
/// is copied into one of them, and once is enough.) A flush that failed is
/// remembered: the kernel reports it once, so asking again would be
/// answered "fine".
#[derive(Debug)]
pub(crate) struct Folders {
    /// When this run began: a write to a drive that failed since then, whoever was
    /// told, is one of this run's ([`Folders::failed`]).
    began: drives::Moment,
    /// The folders the plan makes, by the folder they are in.
    planned: HashMap<VPath, Vec<VPath>>,
    /// By folder: the ones in it. Locked across that folder's flush, and no
    /// other's: whoever comes second waits for the first one's answer.
    parents: Mutex<HashMap<VPath, Arc<tokio::sync::Mutex<Flushed>>>>,
    /// By drive, the file with content this run made durable there last:
    /// what a filesystem without a journal is asked to read back when only
    /// names were flushed.
    witnesses: Mutex<HashMap<u64, VPath>>,
    /// The drives (`st_dev`) that failed a flush of this run; `None`: one that
    /// did not say which it is, which can be any.
    failed: Mutex<HashSet<Option<u64>>>,
    /// What [`settle_entries`] found out, by entry: each is flushed once.
    entries: Mutex<HashMap<VPath, Option<Kept>>>,
    /// Held while it does: a second caller then finds the answers.
    settling: tokio::sync::Mutex<()>,
    /// Whether the job was cancelled: then nobody waits for flushes that are not
    /// its own ([`drives::others_done`]).
    control: Option<ExecutionControl>,
    /// How long anybody waits for those, if there is no job yet to be cancelled.
    patience: drives::Patience,
    /// One of the two ended while somebody did: what a flush said is not known.
    given_up: AtomicBool,
}

impl Default for Folders {
    fn default() -> Folders {
        Folders {
            began: drives::now(),
            planned: HashMap::new(),
            parents: Mutex::default(),
            witnesses: Mutex::default(),
            failed: Mutex::default(),
            entries: Mutex::default(),
            settling: tokio::sync::Mutex::default(),
            control: None,
            patience: drives::Patience::default(),
            given_up: AtomicBool::new(false),
        }
    }
}

/// What is known of the folders in one folder.
#[derive(Debug, Default)]
struct Flushed {
    /// On disk under these names.
    named: HashSet<VPath>,
    /// The flush that failed; no folder but those in `named` is on disk.
    failure: Option<Kept>,
}

impl Folders {
    pub(crate) fn of(plan: &crate::plan::Plan) -> Folders {
        let mut planned: HashMap<VPath, Vec<VPath>> = HashMap::new();
        for step in &plan.steps {
            if let crate::step::Step::CreateDir { dest, .. } = step
                && let Some(parent) = dest.parent()
            {
                planned.entry(parent).or_default().push(dest.clone());
            }
        }
        Folders {
            planned,
            ..Folders::default()
        }
    }

    /// For a job that `control` can cancel.
    pub(crate) fn unless_cancelled(mut self, control: &ExecutionControl) -> Folders {
        self.control = Some(control.clone());
        self
    }

    /// For a look at what is there, which nobody can cancel.
    pub(crate) fn with(mut self, patience: drives::Patience) -> Folders {
        self.patience = patience;
        self
    }

    /// [`Folders::given_up`]
    pub(crate) fn was_given_up(&self) -> bool {
        self.given_up.load(Ordering::SeqCst)
    }

    /// [`drives::none_failed_since`]; `None`: cancelled while it waited, or that took
    /// too long.
    pub(crate) async fn nobody_was_told(
        &self,
        fs: &dyn FileSystem,
        at: &VPath,
        since: drives::Moment,
    ) -> Option<Result<()>> {
        let is_cancelled = || {
            let control = self.control.as_ref();
            control.is_some_and(|control| control.state() == ControlState::Cancelled)
        };
        let asked = drives::none_failed_since(fs, at, since, &self.patience);
        let answer = unless_cancelled(&is_cancelled, asked).await.flatten();
        if answer.is_none() {
            self.given_up.store(true, Ordering::SeqCst);
        }
        answer
    }

    /// [`Folders::began`]
    pub(crate) fn began(&self) -> drives::Moment {
        self.began
    }

    /// `Ok` once each of `folders` is on disk under its own name.
    async fn settle(&self, fs: &dyn FileSystem, folders: &[VPath]) -> Result<()> {
        for folder in folders {
            let Some(parent) = folder.parent() else {
                continue;
            };
            let known = Arc::clone(
                self.parents
                    .lock()
                    .unwrap()
                    .entry(parent.clone())
                    .or_default(),
            );
            let mut known = known.lock().await;
            if known.named.contains(folder) {
                continue;
            }
            if known.failure.is_none() {
                match self.flush(fs, folder, &parent).await {
                    Ok(named) => known.named.extend(named),
                    // Nor about the other folders in this one.
                    Err(e) if !is_about_the_drive(&e) => return Err(e),
                    Err(e) => {
                        self.note(fs, &parent, &e).await;
                        known.failure = Some(Kept::of(&e, e.to_string()));
                    }
                }
            }
            if let Some(failure) = &known.failure {
                let why = format!(
                    "the folder {} is not on disk: {}",
                    folder.inner().as_str(),
                    failure.why
                );
                let failure = Kept {
                    why,
                    ..failure.clone()
                };
                return Err(failure.error(folder));
            }
        }
        Ok(())
    }

    /// Flushes `parent`: `folder`'s name in it, and that of every other the
    /// job has made there -- which ones those are is looked up before the
    /// flush. Returns them.
    async fn flush(
        &self,
        fs: &dyn FileSystem,
        folder: &VPath,
        parent: &VPath,
    ) -> Result<Vec<VPath>> {
        let mut named = vec![folder.clone()];
        // Another drive is mounted there: its entry is not the job's.
        if fs.device_of(folder).await? != fs.device_of(parent).await? {
            return Ok(named);
        }
        for other in self.planned.get(parent).into_iter().flatten() {
            if other != folder && fs.stat(other, false).await.is_ok_and(|meta| meta.is_dir()) {
                named.push(other.clone());
            }
        }
        match fs.sync(parent).await {
            // A folder that cannot be opened for reading was there before
            // the job (which could not have listed its counterpart).
            // Or, the same kind, the filesystem became read-only when its
            // journal failed: so it is asked, too.
            Err(e) if e.kind() != ErrorKind::Permission => Err(e),
            _ => {
                // Asked in the folder itself: the one it is in may not be
                // one the user can change.
                self.confirm(fs, folder).await?;
                match self.nobody_was_told(fs, folder, self.began).await {
                    Some(answer) => answer.map(|()| named),
                    // (Of a kind that says nothing about the drive.)
                    None => Err(Box::new(
                        VfsError::new(ErrorKind::Conflict, "the flush was not waited for")
                            .with_path(folder.clone()),
                    )),
                }
            }
        }
    }

    /// Whether a flush of names on `at`'s filesystem can be believed
    /// ([`FileSystem::confirm_flushed`]). It wrote only names, so on a
    /// filesystem without a journal there may be nothing to read back: a
    /// file this run made durable is asked for instead, and once a flush of
    /// this run has failed, that is the answer (a failed write is reported
    /// to one flush, and not to the next).
    async fn confirm(&self, fs: &dyn FileSystem, at: &VPath) -> Result<()> {
        let drive = fs.device_of(at).await?.dev;
        if self.has_failed(drive) {
            return Err(Box::new(
                VfsError::new(ErrorKind::Fatal, "an earlier write to this drive failed")
                    .with_path(at.clone()),
            ));
        }
        let witness = drive.and_then(|dev| self.witnesses.lock().unwrap().get(&dev).cloned());
        if let Some(file) = witness {
            match fs.confirm_flushed(&file).await {
                // Taken away since: it says nothing.
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                answer => return answer,
            }
        }
        fs.confirm_flushed(at).await
    }

    fn has_failed(&self, drive: Option<u64>) -> bool {
        let failed = self.failed.lock().unwrap();
        failed.contains(&None) || failed.contains(&drive) || drive.is_none() && !failed.is_empty()
    }

    /// Whether something new at `at` would likely not be kept, because a flush
    /// of this run has failed on that drive: what is there already must then
    /// not be given up for it.
    pub(crate) async fn is_in_vain(
        &self,
        fs: &dyn FileSystem,
        plan: &crate::plan::Plan,
        at: &VPath,
    ) -> bool {
        if self.failed.lock().unwrap().is_empty() {
            return false;
        }
        let Some(dir) = at.parent() else {
            return false;
        };
        let drive = fs.device_of(&dir).await.ok().and_then(|on| on.dev);
        if !self.has_failed(drive) {
            return false;
        }
        if !fs.entry_is_only_a_name(&dir).await {
            return true;
        }
        // Another flush can succeed there, but not for this run where the name
        // of a folder above is known not to be on disk ([`Folders::settle`]). One
        // whose name no flush of its own has asked for says nothing: a flush of
        // the whole drive has perhaps put it there, and if not, what is at `at`
        // now is lost with the folder just as something new would be.
        let Ok(folders) = folders_above(fs, plan, at).await else {
            return true;
        };
        for folder in folders {
            let known = folder
                .parent()
                .and_then(|parent| self.parents.lock().unwrap().get(&parent).map(Arc::clone));
            if let Some(known) = known {
                let known = known.lock().await;
                if known.failure.is_some() && !known.named.contains(&folder) {
                    return true;
                }
            }
        }
        false
    }

    /// What the flushes of something this run published at `at` said. `on`:
    /// the drive it is on, if it is a file with content.
    pub(crate) async fn published(
        &self,
        fs: &dyn FileSystem,
        at: &VPath,
        on: Option<u64>,
        answer: &Result<()>,
    ) {
        match answer {
            Err(e) => {
                self.note(fs, &at.parent().unwrap_or_else(|| at.clone()), e)
                    .await;
            }
            Ok(()) => {
                if let Some(dev) = on {
                    self.witnesses.lock().unwrap().insert(dev, at.clone());
                }
            }
        }
    }

    /// Remembers a failed flush in the folder `dir` if it was the drive that
    /// failed.
    async fn note(&self, fs: &dyn FileSystem, dir: &VPath, e: &VfsError) {
        if is_about_the_drive(e) {
            let drive = fs.device_of(dir).await.ok().and_then(|on| on.dev);
            self.failed.lock().unwrap().insert(drive);
        }
    }

    /// Whether [`settle_entries`] has an answer for `at` already.
    pub(crate) fn has_settled(&self, at: &VPath) -> bool {
        self.entries.lock().unwrap().contains_key(at)
    }

    /// Whether that answer is that it is on disk.
    pub(crate) fn is_settled(&self, at: &VPath) -> bool {
        matches!(self.entries.lock().unwrap().get(at), Some(None))
    }

    /// The answer it has.
    fn answer(&self, at: &VPath) -> Option<Result<()>> {
        let answer = self.entries.lock().unwrap().get(at)?.clone();
        Some(answer.map_or(Ok(()), |kept| Err(kept.error(at))))
    }

    /// `folder` is on disk under its name.
    async fn is_named(&self, folder: VPath) {
        let Some(parent) = folder.parent() else {
            return;
        };
        let known = Arc::clone(self.parents.lock().unwrap().entry(parent).or_default());
        known.lock().await.named.insert(folder);
    }

    fn keep(&self, at: &VPath, failure: Option<&VfsError>) {
        let kept = failure.map(|e| Kept::of(e, e.message().to_string()));
        self.entries.lock().unwrap().insert(at.clone(), kept);
    }

    pub(crate) fn keep_answer(&self, at: &VPath, answer: &Result<()>) {
        self.keep(at, answer.as_ref().err().map(AsRef::as_ref));
    }
}

/// Makes the entry at `published`, which a step of `plan` has just given
/// that name, durable -- together with every folder from the job's
/// destination down to it: a file safely in a folder whose own entry never
/// reached the disk is as lost as one that did not. (A journalling
/// filesystem commits those with the file; FAT does not.) See [`Folders`]
/// for how often those are flushed.
///
/// `Ok` is the only evidence on which a source may be removed, together with that
/// of [`drives::none_failed_since`], which the caller asks next: it knows when the
/// entry was begun. It rests on [`FileSystem::sync_published`], whose last act is to
/// ask the filesystem whether it still commits anything: that comes after the
/// folders' flushes, and so vouches for them too.
pub(crate) async fn settle(
    fs: &dyn FileSystem,
    plan: &crate::plan::Plan,
    folders: &Folders,
    published: &VPath,
) -> Result<()> {
    folders
        .settle(fs, &folders_above(fs, plan, published).await?)
        .await?;
    fs.sync_published(published).await
}

/// From this many entries on, [`settle_entries`] flushes the drive once
/// instead of each: a few are quicker flushed on their own than by a
/// `syncfs`, which writes back what other programs have written, too.
const TOGETHER_FROM: usize = 8;

/// What one entry's own flush takes, roughly (7 to 27 ms were measured for
/// an empty folder on btrfs): how long one flush for all of them may take
/// before it would have been quicker without.
const FLUSH_OF_ONE: Duration = Duration::from_millis(10);

/// What a drive writes back in about that time.
const WRITEBACK_OF_ONE: u64 = 1024 * 1024;

/// How often a flush of the whole drive is looked away from to see whether
/// the job was cancelled.
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// [`settle`] for entries that have no content to flush first -- links and
/// folders a job made. One answer per entry, in order; an entry that is not
/// there is an error. `None`: `cancelled` said so before all were flushed, or the
/// patience of `folders` ended.
///
/// Many of them are flushed together, with one [`FileSystem::sync_fs`] of
/// the drive they are on ([`flush_together`]; it needs the backend as
/// `shared`). Few, or where that is not to be had, one by one, each folder
/// they are in once, however many there are. What was found out is kept in
/// `folders`, and an entry asked about again is only looked at.
pub(crate) async fn settle_entries(
    fs: &dyn FileSystem,
    shared: Option<&Arc<dyn FileSystem>>,
    plan: &crate::plan::Plan,
    folders: &Folders,
    entries: &[VPath],
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> Option<Vec<Result<()>>> {
    let _turn = folders.settling.lock().await;
    let mut gone: HashMap<&VPath, Box<VfsError>> = HashMap::new();
    let mut open: Vec<(&VPath, duet_types::EntryKind)> = Vec::new();
    for at in entries {
        if cancelled() {
            return None;
        }
        match fs.stat(at, false).await {
            Ok(_) if folders.has_settled(at) => {}
            Ok(meta) => open.push((at, meta.kind)),
            Err(e) => {
                if !folders.has_settled(at) {
                    folders.keep(at, Some(&e));
                }
                gone.insert(at, e);
            }
        }
    }
    if open.len() >= TOGETHER_FROM
        && let Some(shared) = shared
    {
        flush_together(fs, shared, plan, folders, &open, cancelled).await?;
        open.retain(|(at, _)| !folders.has_settled(at));
    }
    settle_one_by_one(fs, plan, folders, &open, cancelled).await?;
    let answers = entries.iter().map(|at| match gone.remove(at) {
        Some(e) => Err(e),
        None => folders.answer(at).unwrap_or_else(|| {
            Err(Box::new(
                VfsError::new(ErrorKind::Fatal, "the flush did not complete").with_path(at.clone()),
            ))
        }),
    });
    Some(answers.collect())
}

/// Flushes each drive that `entries`, and the folders above them the job
/// answers for, have their names on, once, and asks it once whether that
/// can be believed. Entries it could not do this for -- the backend has no
/// such flush, or it took too long -- are left without an answer. `None`:
/// cancelled.
async fn flush_together(
    fs: &dyn FileSystem,
    shared: &Arc<dyn FileSystem>,
    plan: &crate::plan::Plan,
    folders: &Folders,
    entries: &[(&VPath, duet_types::EntryKind)],
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> Option<()> {
    let mut devices: HashMap<VPath, Option<u64>> = HashMap::new();
    // By drive, the folders on it that it can be asked in: those the job
    // wrote into before the ones that were there.
    let mut drives: Vec<(u64, Vec<VPath>)> = Vec::new();
    let mut needs: Vec<(&VPath, Vec<VPath>, Vec<u64>)> = Vec::new();
    'entries: for (at, _) in entries {
        if cancelled() {
            return None;
        }
        let Ok(mut names) = folders_above(fs, plan, at).await else {
            continue;
        };
        names.push((*at).clone());
        let mut on: Vec<u64> = Vec::new();
        for name in names.iter().rev() {
            let Some(parent) = name.parent() else {
                continue;
            };
            for folder in [name, &parent] {
                if !devices.contains_key(folder) {
                    // The folder's own drive, also where it is a link to one.
                    let dev = match fs.stat(folder, folder == &parent).await {
                        Ok(meta) => meta.dev,
                        Err(_) => None,
                    };
                    devices.insert(folder.clone(), dev);
                }
            }
            let (Some(own), Some(dev)) = (devices[name], devices[&parent]) else {
                continue 'entries;
            };
            // Another drive is mounted there: its entry is not the job's.
            if own != dev {
                continue;
            }
            match drives.iter_mut().find(|(d, _)| *d == dev) {
                Some((_, dirs)) if dirs.last() == Some(&parent) => {}
                Some((_, dirs)) => dirs.push(parent),
                None => drives.push((dev, vec![parent])),
            }
            if !on.contains(&dev) {
                on.push(dev);
            }
        }
        needs.push((at, names, on));
    }
    let mut answers: HashMap<u64, Result<()>> = HashMap::new();
    for (dev, dirs) in &drives {
        let answer = match flush_drive(shared, *dev, dirs, entries.len(), cancelled).await? {
            WholeDrive::Skipped => continue,
            WholeDrive::Failed(e) => {
                folders.failed.lock().unwrap().insert(Some(*dev));
                Err(e)
            }
            WholeDrive::Flushed(dir) => match folders.confirm(fs, &dir).await {
                Err(e) if !is_about_the_drive(&e) => continue,
                Err(e) => {
                    folders.failed.lock().unwrap().insert(Some(*dev));
                    Err(e)
                }
                Ok(()) => {
                    let asked = drives::none_failed_in(fs, &dir, folders.began, &folders.patience);
                    let answer = unless_cancelled(cancelled, asked).await.flatten()?;
                    if answer.is_err() {
                        folders.failed.lock().unwrap().insert(Some(*dev));
                    }
                    answer
                }
            },
        };
        answers.insert(*dev, answer);
    }
    for (at, names, on) in needs {
        if let Some(e) = on
            .iter()
            .find_map(|dev| answers.get(dev).and_then(|a| a.as_ref().err()))
        {
            folders.keep(at, Some(e));
        } else if on.iter().all(|dev| answers.contains_key(dev)) {
            for name in names {
                folders.is_named(name).await;
            }
            folders.keep_answer(at, &Ok(()));
        }
    }
    Some(())
}

/// How [`flush_drive`] ended.
enum WholeDrive {
    /// Asked in this folder.
    Flushed(VPath),
    /// Not to be had here, not worth it, or not done in time.
    Skipped,
    Failed(Box<VfsError>),
}

/// One `sync_fs` of the drive `dev`, by way of the first of `dirs` that is
/// still there, for `entries` entries; within the same bounds as a window's
/// (see the module doc comment). `None`: cancelled while it ran; it is left
/// to finish on its own.
async fn flush_drive(
    shared: &Arc<dyn FileSystem>,
    dev: u64,
    dirs: &[VPath],
    entries: usize,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> Option<WholeDrive> {
    let drive = Group::Device(dev);
    let without = FLUSH_OF_ONE * u32::try_from(entries).unwrap_or(u32::MAX);
    let worth = WRITEBACK_OF_ONE * entries as u64;
    let Some(budget) = whole_flush_budget(&**shared, &drive, &Limits::DEFAULT, worth, without)
    else {
        return Some(WholeDrive::Skipped);
    };
    let started = Instant::now();
    for dir in dirs {
        let (tx, mut rx) = oneshot::channel();
        let answer = move |outcome| drop(tx.send(outcome));
        let handle = tokio::runtime::Handle::current();
        let Some(running) = start_sync_fs(shared, &handle, dir, answer) else {
            return Some(WholeDrive::Skipped);
        };
        let outcome = loop {
            tokio::select! {
                outcome = &mut rx => break outcome,
                () = tokio::time::sleep(CANCEL_POLL) => {
                    let stop = cancelled();
                    if stop || started.elapsed() >= budget {
                        left_running(&drive, &running);
                        return (!stop).then_some(WholeDrive::Skipped);
                    }
                }
            }
        };
        match outcome {
            Ok(Ok(SyncFsOutcome::Synced { device })) if device.is_none_or(|d| d == dev) => {
                return Some(WholeDrive::Flushed(dir.clone()));
            }
            // Another drive was mounted there meanwhile, the folder was
            // taken away, or the user may not open it: the next one.
            Ok(Ok(SyncFsOutcome::Synced { .. })) => {}
            Ok(Err(e)) if cannot_ask_there(&e) => {}
            Ok(Err(e)) => return Some(WholeDrive::Failed(e)),
            Ok(Ok(SyncFsOutcome::Unsupported)) | Err(_) => break,
        }
    }
    Some(WholeDrive::Skipped)
}

/// [`settle_entries`] with a flush of its own for each of `entries` that is
/// a folder, and one for each folder they are in.
async fn settle_one_by_one(
    fs: &dyn FileSystem,
    plan: &crate::plan::Plan,
    folders: &Folders,
    entries: &[(&VPath, duet_types::EntryKind)],
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> Option<()> {
    // The entries' own state first, where the folder's flush leaves it out.
    let mut own: Vec<Result<()>> = Vec::with_capacity(entries.len());
    let mut only_a_name: HashMap<VPath, bool> = HashMap::new();
    for (at, kind) in entries {
        if cancelled() {
            return None;
        }
        let Some(parent) = at.parent() else {
            own.push(Ok(()));
            continue;
        };
        if !only_a_name.contains_key(&parent) {
            let answer = fs.entry_is_only_a_name(&parent).await;
            only_a_name.insert(parent.clone(), answer);
        }
        // A folder always: without a journal (ext2) the flush of the one
        // it is in writes its name and not the folder itself. With one
        // that is the same commit, waited for once.
        let answer = if kind.is_dir() || !kind.is_symlink() && !only_a_name[&parent] {
            match fs.sync(at).await {
                // As in `Folders::flush`: a folder that cannot be opened for
                // reading was there before the job, or the filesystem
                // became read-only: it is asked.
                Err(e) if kind.is_dir() && e.kind() == ErrorKind::Permission => {
                    folders.confirm(fs, at).await
                }
                answer => answer,
            }
        } else {
            Ok(())
        };
        // Before any other is asked whether its flush can be believed.
        if let Err(e) = &answer {
            folders
                .note(fs, if kind.is_dir() { at } else { &parent }, e)
                .await;
        }
        own.push(answer);
    }
    // By folder, and by whether it was flushed for the symlinks in it:
    // those can need more (`FileSystem::sync_published`), once for all.
    let mut parents: HashMap<(VPath, bool), Option<Kept>> = HashMap::new();
    for ((at, kind), own) in entries.iter().zip(own) {
        if cancelled() {
            return None;
        }
        let answer = async {
            own?;
            let mut above = folders_above(fs, plan, at).await?;
            let Some(parent) = at.parent() else {
                return Ok(());
            };
            if kind.is_dir() {
                above.push((*at).clone());
                return folders.settle(fs, &above).await;
            }
            folders.settle(fs, &above).await?;
            let key = (parent, kind.is_symlink());
            if !parents.contains_key(&key) {
                let (parent, for_links) = &key;
                let flushed = async {
                    if *for_links {
                        fs.sync_published(at).await?;
                    } else {
                        fs.sync(parent).await?;
                    }
                    folders.confirm(fs, parent).await
                };
                match flushed.await {
                    // Only this one was taken away.
                    Err(e) if *for_links && !is_about_the_drive(&e) => return Err(e),
                    answer => {
                        if let Err(e) = &answer {
                            folders.note(fs, parent, e).await;
                        }
                        let failure = answer.err().map(|e| Kept::of(&e, e.to_string()));
                        parents.insert(key.clone(), failure);
                    }
                }
            }
            match &parents[&key] {
                Some(failure) => Err(failure.error(at)),
                None => Ok(()),
            }
        };
        let mut answer = answer.await;
        if folders.was_given_up() {
            return None;
        }
        if answer.is_ok() {
            let asked = drives::none_failed_since(fs, at, folders.began, &folders.patience);
            answer = unless_cancelled(cancelled, asked).await.flatten()?;
            if let Err(e) = &answer {
                let parent = at.parent().unwrap_or_else(|| (*at).clone());
                folders.note(fs, &parent, e).await;
            }
        }
        folders.keep_answer(at, &answer);
    }
    Some(())
}

/// What `ask` says, which can be given up at any time; `None` if `cancelled` says so
/// first.
pub(crate) async fn unless_cancelled<T>(
    cancelled: &(dyn Fn() -> bool + Send + Sync),
    ask: impl Future<Output = T>,
) -> Option<T> {
    tokio::pin!(ask);
    loop {
        tokio::select! {
            answer = &mut ask => return Some(answer),
            () = tokio::time::sleep(CANCEL_POLL) => {
                if cancelled() {
                    return None;
                }
            }
        }
    }
}

/// The folders that the flushes of the finished copies at `copied` have put
/// on disk with them: nothing more has to be done for those.
pub(crate) async fn folders_with_copies(
    fs: &dyn FileSystem,
    plan: &crate::plan::Plan,
    copied: impl IntoIterator<Item = VPath>,
) -> HashSet<VPath> {
    let mut covered: HashSet<VPath> = HashSet::new();
    let mut asked: HashSet<Option<VPath>> = HashSet::new();
    for at in copied {
        if asked.insert(at.parent()) {
            // Not known: then it is flushed (again).
            covered.extend(folders_above(fs, plan, &at).await.unwrap_or_default());
        }
    }
    covered
}

/// The folders above `published`, outermost first, whose own names the job
/// answers for: from the job's destination folder down. That one is
/// included -- it may have been made a moment before the job. When
/// `published` is below none -- the plan does not say (a journal from
/// before [`crate::Plan::roots`]), or a conflict answer put it elsewhere --
/// every folder above it on its filesystem.
pub(crate) async fn folders_above(
    fs: &dyn FileSystem,
    plan: &crate::plan::Plan,
    published: &VPath,
) -> Result<Vec<VPath>> {
    let root = plan
        .roots
        .iter()
        .filter(|root| root.role == crate::anchor::AnchorRole::Destination)
        .map(|root| &root.path)
        .find(|root| crate::plan::is_within(published, root));
    let mut above = Vec::new();
    let mut next = published.parent();
    while let Some(folder) = next {
        next = folder.parent();
        let Some(parent) = &next else {
            break;
        };
        let last = match root {
            Some(root) if folder == *root => true,
            Some(root) if !crate::plan::is_within(&folder, root) => break,
            Some(_) => false,
            None if fs.device_of(&folder).await? != fs.device_of(parent).await? => break,
            None => false,
        };
        above.push(folder);
        if last {
            break;
        }
    }
    above.reverse();
    Ok(above)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use async_trait::async_trait;
    use duet_types::{Caps, MetaPatch, Metadata, UnixPathBuf};
    use duet_vfs::{
        AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, ListOpts, Mode,
        RemoveKind, RenameFlags, VolumeStats, WriteOpts,
    };
    use futures_util::stream::BoxStream;

    use super::*;

    fn vp(p: &str) -> VPath {
        VPath::local(UnixPathBuf::new(p).unwrap())
    }

    /// Counts flushes; `whole` decides whether it has a whole-filesystem
    /// flush, `fail` makes every flush fail with that kind. `/b/...` and
    /// `.../mnt/...` are on device 2, everything else on device 1 -- of its own:
    /// what is known of a drive is known to all tests of a process.
    #[derive(Default)]
    struct CountingFs {
        own: Own,
        whole: bool,
        /// ... except for this device.
        not_whole_on: Option<u64>,
        fail: Option<ErrorKind>,
        sync_fs_calls: Mutex<Vec<VPath>>,
        sync_calls: AtomicUsize,
        /// While set, a flush does not return.
        hold: Arc<std::sync::atomic::AtomicBool>,
        /// What `pending_writeback_bytes` reports.
        pending: Option<u64>,
        /// The flush reports a device other than the one `stat` gave.
        other_device: bool,
        /// Files whose own check fails although the flush succeeded: their
        /// writeback error went to someone else's flush.
        lost: Vec<VPath>,
        /// Hand out a `SyncHandle` for every file.
        handles: bool,
        handle_syncs: Arc<AtomicUsize>,
        /// Every flush succeeds, and none of it can be believed.
        lying: bool,
        /// Like FAT: an entry holds its file's size.
        like_fat: bool,
        /// While `hold` is set, a `sync` of this path does not return.
        slow: Option<VPath>,
        /// Paths whose `sync` fails.
        broken: Vec<VPath>,
        /// Paths that are not there (any more).
        gone: Mutex<Vec<VPath>>,
        /// Every path `sync`'d and every one asked to confirm.
        synced: Mutex<Vec<VPath>>,
        confirmed: Mutex<Vec<VPath>>,
        /// A failed write only the next flush of device 1 is told of. With it each
        /// takes a moment.
        told_once: Option<AtomicBool>,
        /// How many flushes run at once on each device, and the most there were.
        at_once: [AtomicUsize; 2],
        most: AtomicUsize,
    }

    struct Own(u64);

    impl Default for Own {
        fn default() -> Own {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            Own(NEXT.fetch_add(1, Ordering::Relaxed) * 1000)
        }
    }

    struct CountingHandle {
        path: VPath,
        lost: bool,
        syncs: Arc<AtomicUsize>,
    }

    impl SyncHandle for CountingHandle {
        fn start_writeback(&self) {}
        fn sync_data(&self) -> Result<()> {
            self.syncs.fetch_add(1, Ordering::SeqCst);
            if self.lost {
                return Err(Box::new(
                    VfsError::new(ErrorKind::Fatal, "EIO").with_path(self.path.clone()),
                ));
            }
            Ok(())
        }
    }

    fn device(p: &VPath) -> u64 {
        if p.inner().as_str().starts_with("/b") || p.inner().as_str().contains("/mnt") {
            2
        } else {
            1
        }
    }

    fn unused<T>() -> Result<T> {
        Err(Box::new(VfsError::new(ErrorKind::Fatal, "not used")))
    }

    #[async_trait]
    impl FileSystem for CountingFs {
        fn scheme(&self) -> &'static str {
            "file"
        }
        fn caps(&self) -> Caps {
            Caps::empty()
        }
        fn read_dir(&self, _: &VPath, _: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
            Box::pin(futures_util::stream::empty())
        }
        async fn stat(&self, p: &VPath, _: bool) -> Result<Metadata> {
            self.is_there(p)?;
            let mut meta = Metadata::minimal(duet_types::EntryKind::Directory);
            meta.dev = Some(self.own.0 + device(p));
            Ok(meta)
        }
        async fn volume_stats(&self, _: &VPath) -> Result<VolumeStats> {
            unused()
        }
        async fn open_read(&self, _: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
            unused()
        }
        async fn open_write(&self, _: &VPath, _: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
            unused()
        }
        async fn create_dir(&self, _: &VPath, _: Option<Mode>) -> Result<()> {
            unused()
        }
        async fn remove(&self, _: &VPath, _: RemoveKind) -> Result<()> {
            unused()
        }
        async fn rename(&self, _: &VPath, _: &VPath, _: RenameFlags) -> Result<()> {
            unused()
        }
        async fn link(&self, _: &VPath, _: &VPath) -> Result<()> {
            unused()
        }
        async fn symlink(&self, _: &str, _: &VPath) -> Result<()> {
            unused()
        }
        async fn set_meta(&self, _: &VPath, _: &MetaPatch) -> Result<()> {
            unused()
        }
        fn watch(&self, _: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
            unused()
        }
        async fn server_side_copy(
            &self,
            _: &VPath,
            _: &VPath,
            _: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> Result<CopyOutcome> {
            Ok(CopyOutcome::Unsupported)
        }
        async fn sync(&self, p: &VPath) -> Result<()> {
            self.sync_calls.fetch_add(1, Ordering::SeqCst);
            self.synced.lock().unwrap().push(p.clone());
            self.is_there(p)?;
            self.tells(p)?;
            while self.slow.as_ref() == Some(p) && self.hold.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            match self
                .fail
                .or(self.broken.contains(p).then_some(ErrorKind::Fatal))
            {
                Some(kind) => Err(Box::new(
                    VfsError::new(kind, "flush failed").with_path(p.clone()),
                )),
                None => Ok(()),
            }
        }
        async fn entry_is_only_a_name(&self, _: &VPath) -> bool {
            !self.like_fat
        }
        async fn confirm_flushed(&self, p: &VPath) -> Result<()> {
            self.confirmed.lock().unwrap().push(p.clone());
            self.is_there(p)?;
            if self.lying { unused() } else { Ok(()) }
        }
        async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
            if !self.whole || self.not_whole_on == Some(device(p)) {
                return Ok(SyncFsOutcome::Unsupported);
            }
            self.sync_fs_calls.lock().unwrap().push(p.clone());
            self.is_there(p)?;
            self.tells(p)?;
            while self.hold.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            match self.fail {
                Some(kind) => Err(Box::new(
                    VfsError::new(kind, "flush failed").with_path(p.clone()),
                )),
                None => Ok(SyncFsOutcome::Synced {
                    device: Some(self.own.0 + device(p) + u64::from(self.other_device) * 10),
                }),
            }
        }
        async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn SyncHandle>>> {
            Ok(self.handles.then(|| {
                Box::new(CountingHandle {
                    path: p.clone(),
                    lost: self.lost.contains(p),
                    syncs: Arc::clone(&self.handle_syncs),
                }) as Box<dyn SyncHandle>
            }))
        }
        fn pending_writeback_bytes(&self) -> Option<u64> {
            self.pending
        }
    }

    impl CountingFs {
        /// See `told_once`.
        fn tells(&self, p: &VPath) -> Result<()> {
            let Some(failed) = &self.told_once else {
                return Ok(());
            };
            let on = &self.at_once[device(p) as usize - 1];
            let now = on.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            let is_told = device(p) == 1 && failed.swap(false, Ordering::SeqCst);
            // (It says so later than the others say yes.)
            std::thread::sleep(Duration::from_millis(if is_told { 300 } else { 50 }));
            on.fetch_sub(1, Ordering::SeqCst);
            if is_told { unused() } else { Ok(()) }
        }

        fn is_there(&self, p: &VPath) -> Result<()> {
            if self.gone.lock().unwrap().contains(p) {
                return Err(Box::new(
                    VfsError::new(ErrorKind::NotFound, "gone").with_path(p.clone()),
                ));
            }
            Ok(())
        }
    }

    fn error(kind: ErrorKind) -> Result<()> {
        Err(Box::new(VfsError::new(kind, "injected")))
    }

    fn entry(at: &str) -> SyncTarget {
        SyncTarget::Entry(Published {
            at: vp(at),
            size: 1,
            folders: Vec::new(),
            known: Arc::default(),
        })
    }

    /// What a test parks for a staged file: a handle when the double hands
    /// them out, as the executor does.
    fn staged(fs: &CountingFs, i: usize) -> (SyncTarget, Option<Box<dyn SyncHandle>>) {
        let path = vp(&format!("/a/f{i}"));
        let handle = fs.handles.then(|| {
            Box::new(CountingHandle {
                lost: fs.lost.contains(&path),
                path: path.clone(),
                syncs: Arc::clone(&fs.handle_syncs),
            }) as Box<dyn SyncHandle>
        });
        (SyncTarget::Data(path), handle)
    }

    fn data(i: usize) -> SyncTarget {
        SyncTarget::Data(vp(&format!("/a/f{i}")))
    }

    const LONG: Limits = Limits {
        max_files: 1000,
        max_bytes: u64::MAX,
        max_wait: Duration::from_secs(3600),
        budget_floor: Duration::from_secs(3600),
        budget_rate: 1,
        busy_floor: u64::MAX,
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drained_batch_is_flushed_at_once_with_one_sync_per_filesystem() {
        let fs = Arc::new(CountingFs {
            whole: true,
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
        let members = window.join(3);
        let waits = vec![
            members[0].park(data(0), 10, None),
            members[1].park(SyncTarget::Data(vp("/b/f1")), 10, None),
            members[2].park(entry("/a/published"), 0, None),
        ];
        // The deadline is an hour away: only "everybody is waiting" can
        // have flushed this.
        for wait in waits {
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .expect("a drained window flushes without waiting for its deadline")
                .unwrap();
        }
        let mut calls: Vec<String> = fs
            .sync_fs_calls
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.inner().as_str().to_string())
            .collect();
        // One per device -- the first window's included (no separate
        // probe) -- and then each staged file's own check (by path: this
        // double hands out no handles); the entry needs nothing more.
        calls.sort();
        assert_eq!(calls, vec!["/a", "/b"]);
        assert_eq!(fs.sync_calls.load(Ordering::SeqCst), 2);
    }

    /// Two windows on one drive (of one job or of two), and a failed write that
    /// only one of them is told of: the other's files are not durable either. What
    /// began later is, and so is what is on another drive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn windows_on_one_drive_do_not_hide_a_failed_write_from_each_other() {
        for whole in [true, false] {
            let fs = Arc::new(CountingFs {
                whole,
                told_once: Some(AtomicBool::new(true)),
                ..CountingFs::default()
            });
            let job = || -> Arc<dyn FileSystem> {
                Arc::new(drives::Watched::new(
                    Arc::clone(&fs),
                    Box::new(|_| Box::pin(async { true })),
                    Vec::new(),
                ))
            };
            let windows: Vec<SyncWindow> = (0..4)
                .map(|_| SyncWindow::spawn_with(job(), LONG).unwrap())
                .collect();
            let members: Vec<Participant> = windows
                .iter()
                .map(|window| window.join(1).pop().unwrap())
                .collect();
            let waits: Vec<Durable> = members
                .iter()
                .zip(["/a/1", "/a/2", "/a/3", "/b/4"])
                .map(|(member, at)| member.park(entry(at), 0, None))
                .collect();
            let mut answers = Vec::new();
            for wait in waits {
                let answer = tokio::time::timeout(Duration::from_secs(20), wait);
                answers.push(answer.await.expect("the turn is given on"));
            }
            let durable: Vec<bool> = answers.iter().map(|answer| answer.is_ok()).collect();
            assert_eq!(durable, [false, false, false, true], "{answers:?}");
            assert_eq!(fs.most.load(Ordering::SeqCst), 1, "one at a time");

            // The task was there before, its next copy began after that.
            let later = members[0].park(entry("/a/5"), 0, None);
            assert!(later.await.is_err(), "still the same copy");
            members[0].began(drives::now());
            members[0].park(entry("/a/5"), 0, None).await.unwrap();
        }
    }

    /// Nor does the flush at the end of another job (`drives::cut::write_out`) hide
    /// one from a window: they take turns, and whichever hears of it notes it first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_flush_at_the_end_of_a_job_hides_no_failed_write_from_a_window() {
        let fs = Arc::new(CountingFs {
            whole: true,
            told_once: Some(AtomicBool::new(true)),
            ..CountingFs::default()
        });
        let job = || -> Arc<dyn FileSystem> {
            Arc::new(drives::Watched::new(
                Arc::clone(&fs),
                Box::new(|_| Box::pin(async { true })),
                Vec::new(),
            ))
        };
        let window = SyncWindow::spawn_with(job(), LONG).unwrap();
        let member = window.join(1).pop().unwrap();
        let ends: Vec<_> = (0..3)
            .map(|_| {
                let dev = Some(fs.own.0 + device(&vp("/a")));
                let (fs, runtime) = (job(), tokio::runtime::Handle::current());
                std::thread::spawn(move || drives::cut::write_out(&*fs, &runtime, &vp("/a"), dev))
            })
            .collect();
        let answer = member.park(entry("/a/1"), 0, None);
        let answer = tokio::time::timeout(Duration::from_secs(20), answer);
        let answer = answer.await.expect("the turn is given on");
        assert!(answer.is_err(), "a write failed after the copy began");
        for end in ends {
            tokio::task::spawn_blocking(|| end.join().unwrap())
                .await
                .unwrap();
        }
        assert_eq!(fs.most.load(Ordering::SeqCst), 1, "one at a time");
    }

    /// Nor does the flush of a single file of a move, which takes no turn, nor a
    /// `syncfs` that the window did not wait for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_window_waits_for_the_flushes_beside_its_own() {
        let fs = Arc::new(CountingFs {
            whole: true,
            told_once: Some(AtomicBool::new(true)),
            ..CountingFs::default()
        });
        let job = || -> Arc<dyn FileSystem> {
            Arc::new(drives::Watched::new(
                Arc::clone(&fs),
                Box::new(|_| Box::pin(async { true })),
                Vec::new(),
            ))
        };
        let window = SyncWindow::spawn_with(job(), LONG).unwrap();
        let member = window.join(1).pop().unwrap();
        let (a_move, runtime) = (job(), tokio::runtime::Handle::current());
        let of_a_move =
            std::thread::spawn(move || runtime.block_on(a_move.sync(&vp("/a/moved"))).is_err());
        while fs.told_once.as_ref().unwrap().load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let answer = member.park(entry("/a/1"), 0, None).await;
        assert!(answer.is_err(), "the other had not said so yet");
        assert!(of_a_move.join().unwrap(), "the premise: it was told");
    }

    /// The name of the second folder is known to be on disk by the flush for the first;
    /// its own is flushed beside another that is told of a failed write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_folder_whose_name_is_on_disk_waits_for_the_flushes_beside_its_own() {
        let fs = Arc::new(CountingFs {
            told_once: Some(AtomicBool::new(false)),
            ..CountingFs::default()
        });
        let job = || {
            let tell: drives::Tell = Box::new(|_| Box::pin(async { true }));
            drives::Watched::new(Arc::clone(&fs), tell, Vec::new())
        };
        let (entries, plan) = many(2);
        let folders = Folders::of(&plan);
        let this = job();
        let settle = async |at: &VPath| {
            let at = std::slice::from_ref(at);
            let answers = settle_entries(&this, None, &plan, &folders, at, &|| false).await;
            answers.unwrap().pop().unwrap()
        };
        settle(&entries[0]).await.unwrap();
        fs.told_once.as_ref().unwrap().store(true, Ordering::SeqCst);
        let (other, runtime) = (job(), tokio::runtime::Handle::current());
        let other = std::thread::spawn(move || runtime.block_on(other.sync(&vp("/a/other"))));
        while fs.told_once.as_ref().unwrap().load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(settle(&entries[1]).await.is_err());
        assert!(other.join().unwrap().is_err(), "the premise");
    }

    /// Flushes that succeeded on a filesystem that has given up its journal
    /// vouch for nothing: neither content nor entries are answered durable,
    /// whichever way the window was flushed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_window_flushed_by_a_filesystem_that_gave_up_is_not_durable() {
        for whole in [true, false] {
            let fs = Arc::new(CountingFs {
                whole,
                lying: true,
                ..CountingFs::default()
            });
            let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
            let members = window.join(2);
            let waits = [
                members[0].park(data(0), 1, None),
                members[1].park(entry("/a/published"), 0, None),
            ];
            for wait in waits {
                assert!(wait.await.is_err(), "whole-filesystem flush: {whole}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_member_still_running_holds_the_window_until_its_deadline() {
        let fs = Arc::new(CountingFs {
            whole: true,
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(
            fs.clone(),
            Limits {
                max_wait: Duration::from_millis(300),
                ..LONG
            },
        )
        .unwrap();
        let members = window.join(2);
        let started = Instant::now();
        // Member 1 is still copying (or stuck behind a prompt): the window
        // must not wait for it beyond its deadline -- and must not flush
        // before it either, since member 1 could still arrive.
        members[0].park(data(0), 1, None).await.unwrap();
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(300),
            "flushed after {waited:?}, before its deadline, with a member still running"
        );
        assert!(waited < Duration::from_secs(10));
        drop(members);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_member_leaving_drains_the_window() {
        let fs = Arc::new(CountingFs {
            whole: true,
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
        let mut members = window.join(2);
        let waiting = members[0].park(data(0), 1, None);
        // The other copy finishes without anything to sync (it was
        // skipped on a conflict): the waiter is now alone, and drained.
        drop(members.pop());
        tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the window must flush once the only other member left")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_window_flushes_without_waiting_for_the_rest() {
        let fs = Arc::new(CountingFs {
            whole: true,
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(
            fs.clone(),
            Limits {
                max_files: 2,
                ..LONG
            },
        )
        .unwrap();
        let members = window.join(5);
        let a = members[0].park(data(0), 1, None);
        let b = members[1].park(data(1), 1, None);
        for wait in [a, b] {
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .expect("two requests fill a window of two")
                .unwrap();
        }
        let bytes = Limits {
            max_bytes: 100,
            ..LONG
        };
        let window = SyncWindow::spawn_with(fs.clone(), bytes).unwrap();
        let members = window.join(5);
        tokio::time::timeout(Duration::from_secs(10), members[0].park(data(0), 100, None))
            .await
            .expect("100 bytes fill a window of 100 bytes")
            .unwrap();
    }

    /// Group commit: what queues up while a flush runs is flushed next, in
    /// one go, not cut into limit-sized windows each paying a commit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requests_that_queue_during_a_flush_share_the_next_one() {
        let fs = Arc::new(CountingFs {
            whole: true,
            ..CountingFs::default()
        });
        fs.hold.store(true, Ordering::SeqCst);
        let window = SyncWindow::spawn_with(
            fs.clone(),
            Limits {
                max_files: 2,
                ..LONG
            },
        )
        .unwrap();
        let members = window.join(10);
        let first: Vec<_> = (0..2).map(|i| members[i].park(data(i), 1, None)).collect();
        // The first window (two files) is being flushed, and the flush
        // does not return yet.
        let deadline = Instant::now() + Duration::from_secs(10);
        while fs.sync_fs_calls.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the first window never flushed");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let rest: Vec<_> = (2..10).map(|i| members[i].park(data(i), 1, None)).collect();
        tokio::time::sleep(Duration::from_millis(50)).await;
        fs.hold.store(false, Ordering::SeqCst);
        for wait in first.into_iter().chain(rest) {
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .expect("every request is answered")
                .unwrap();
        }
        // The first window: one flush. The eight that queued meanwhile:
        // one more, not four.
        assert_eq!(fs.sync_fs_calls.lock().unwrap().len(), 2);
    }

    /// A copy cancelled while its window is being flushed stops listening
    /// before the answer: the window, not the copy, takes back the
    /// confirmation it counted, so the on-disk figure never keeps a file
    /// that is removed. Each confirmation is taken back exactly once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_confirmation_nobody_hears_is_taken_back_by_the_window() {
        let fs = Arc::new(CountingFs {
            whole: true,
            ..CountingFs::default()
        });
        fs.hold.store(true, Ordering::SeqCst);
        let window = SyncWindow::spawn_with(
            fs.clone(),
            Limits {
                max_files: 1,
                ..LONG
            },
        )
        .unwrap();
        let disk = window.disk_progress();
        let members = window.join(2);
        let mut cancelled = members[0].park(data(0), 100, None);
        let deadline = Instant::now() + Duration::from_secs(10);
        while fs.sync_fs_calls.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the window never flushed");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // Cancelled mid-flush: no answer yet, so the copy retracts nothing.
        assert!(cancelled.cancel().is_none());
        fs.hold.store(false, Ordering::SeqCst);
        // The coordinator answers in order: once the next file is answered,
        // the first window's answer has been sent to no one.
        tokio::time::timeout(Duration::from_secs(10), members[1].park(data(1), 100, None))
            .await
            .expect("the second file is answered")
            .unwrap();
        assert_eq!(
            disk.confirmed(),
            100,
            "only the file still listening counts"
        );
    }

    /// Cancelled after the answer arrived: the copy hears "durable" from
    /// `cancel` and takes the confirmation back itself; the window sees a
    /// delivered answer and does not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_confirmation_already_delivered_is_left_to_the_copy() {
        let fs = Arc::new(CountingFs {
            whole: true,
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(
            fs.clone(),
            Limits {
                max_files: 1,
                ..LONG
            },
        )
        .unwrap();
        let disk = window.disk_progress();
        let members = window.join(1);
        let mut heard = members[0].park(data(0), 100, None);
        // Wait for the answer itself (sent just after `settle`), then cancel.
        let deadline = Instant::now() + Duration::from_secs(10);
        while heard.0.is_empty() {
            assert!(Instant::now() < deadline, "the answer never arrived");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(matches!(heard.cancel(), Some(Ok(()))));
        // Its window is done; were the window to retract too, it would
        // have done so before this point.
        assert_eq!(disk.confirmed(), 100, "the window retracted nothing");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_flush_fails_every_request_in_the_window_with_its_kind() {
        let fs = Arc::new(CountingFs {
            whole: true,
            fail: Some(ErrorKind::Space),
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
        let members = window.join(3);
        let waits: Vec<_> = (0..3).map(|i| members[i].park(data(i), 1, None)).collect();
        for (i, wait) in waits.into_iter().enumerate() {
            let err = wait
                .await
                .expect_err("nothing in a failed window is durable");
            assert_eq!(err.kind(), ErrorKind::Space);
            assert_eq!(err.path(), Some(&vp(&format!("/a/f{i}"))));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_a_whole_filesystem_flush_each_file_and_each_distinct_directory_is_synced() {
        let fs = Arc::new(CountingFs::default());
        let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
        let members = window.join(40);
        let waits: Vec<_> = (0..40)
            .map(|i| {
                members[i].park(
                    if i % 2 == 0 {
                        data(i)
                    } else {
                        entry("/a/published")
                    },
                    1,
                    None,
                )
            })
            .collect();
        for wait in waits {
            wait.await.unwrap();
        }
        // Twenty files, and the one directory the twenty entries are in.
        assert_eq!(fs.sync_calls.load(Ordering::SeqCst), 21);
        assert!(fs.sync_fs_calls.lock().unwrap().is_empty());

        let failing = Arc::new(CountingFs {
            fail: Some(ErrorKind::Fatal),
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(failing, LONG).unwrap();
        let members = window.join(1);
        assert_eq!(
            members[0].park(data(0), 1, None).await.unwrap_err().kind(),
            ErrorKind::Fatal
        );
    }

    /// Three copies on a drive like FAT that cannot be flushed whole: each
    /// is flushed again under its final name, then the folder the job made
    /// above them and the folder they are in, each once; one of them is
    /// read back; and the one whose flush failed fails, by name, alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn where_an_entry_holds_the_size_each_published_file_is_flushed_and_answers_for_itself() {
        let fs = Arc::new(CountingFs {
            like_fat: true,
            broken: vec![vp("/a/new/f1")],
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
        let members = window.join(3);
        let known = Arc::new(Folders::default());
        let waits: Vec<_> = (0..3u64)
            .map(|i| {
                let target = SyncTarget::Entry(Published {
                    at: vp(&format!("/a/new/f{i}")),
                    size: i,
                    folders: vec![vp("/a/new")],
                    known: Arc::clone(&known),
                });
                members[i as usize].park(target, 0, None)
            })
            .collect();
        let answers = futures_util::future::join_all(waits).await;
        assert!(answers[0].is_ok() && answers[2].is_ok(), "{answers:?}");
        let err = answers[1].as_ref().unwrap_err();
        assert_eq!(err.path(), Some(&vp("/a/new/f1")));

        let synced: Vec<String> = fs
            .synced
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.inner().as_str().to_string())
            .collect();
        let (files, folders) = synced.split_at(3);
        assert!(
            files.iter().all(|p| p.starts_with("/a/new/f")),
            "{synced:?}"
        );
        assert_eq!(folders.iter().filter(|p| *p == "/a").count(), 1);
        assert!(folders.contains(&"/a/new".to_string()), "{synced:?}");
        assert!(folders.len() <= 3, "not once per file: {synced:?}");
        // The largest: an empty one has nothing to read back.
        assert_eq!(
            *fs.confirmed.lock().unwrap(),
            vec![vp("/a/new"), vp("/a/new/f2")]
        );
    }

    /// The folder that links and folders are in is flushed once for all of
    /// them, and one that is not there is an error whatever the flush says.
    #[tokio::test]
    async fn entries_without_content_are_settled_a_folder_at_a_time() {
        let entries: Vec<VPath> = ["/a/1", "/a/2", "/b/1", "/b/2"].map(vp).to_vec();
        let steps = entries.iter().map(|at| crate::Step::CreateDir {
            dest: at.clone(),
            mode: None,
        });
        let plan = crate::Plan::new(steps.collect(), crate::PlanOptions::default());
        let fs = CountingFs {
            broken: vec![vp("/b")],
            ..CountingFs::default()
        };
        let answers = settle_entries(&fs, None, &plan, &Folders::of(&plan), &entries, &|| false)
            .await
            .unwrap();
        let ok: Vec<bool> = answers.iter().map(|a| a.is_ok()).collect();
        assert_eq!(ok, [true, true, false, false]);
        assert_eq!(answers[3].as_ref().unwrap_err().path(), Some(&entries[3]));
        // Each folder itself, for a drive without a journal, then the ones
        // they are in. (The plan has no root: so is every folder above.)
        let synced = fs.synced.lock().unwrap().clone();
        let expected = ["/a/1", "/a/2", "/b/1", "/b/2", "/", "/a", "/b"];
        assert_eq!(synced, expected.map(vp).to_vec());

        let dir = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink("x", dir.path().join("there")).unwrap();
        let entries: Vec<VPath> = ["there", "gone"]
            .map(|name| vp(dir.path().join(name).to_str().unwrap()))
            .to_vec();
        let answers = settle_entries(
            &duet_vfs::LocalFs,
            None,
            &plan,
            &Folders::default(),
            &entries,
            &|| false,
        )
        .await
        .unwrap();
        assert!(answers[0].is_ok(), "{answers:?}");
        assert_eq!(answers[1].as_ref().unwrap_err().kind(), ErrorKind::NotFound);
    }

    /// `/b` is a drive of its own ([`device`]). The job's destination is
    /// flushed into the folder it is in, and every folder below it into
    /// its own. A plan that names no destination above a file (an old
    /// journal, an alternate name elsewhere) has every folder up to the
    /// mount point flushed, and never a mount point's entry in the drive
    /// above.
    #[tokio::test]
    async fn the_folders_above_are_flushed_from_the_root_or_the_mount_point_down() {
        let flushed = async |root: Option<&str>, published: &str| {
            let mut plan = crate::Plan::new(Vec::new(), crate::PlanOptions::default());
            plan.roots = root
                .map(|root| crate::plan::roots_of(&[], Some(&vp(root))))
                .unwrap_or_default();
            let fs = CountingFs::default();
            settle(&fs, &plan, &Folders::default(), &vp(published))
                .await
                .unwrap();
            let synced = fs.synced.lock().unwrap().clone();
            let synced: Vec<String> = synced
                .iter()
                .map(|p| p.inner().as_str().to_string())
                .collect();
            synced.join(" ")
        };
        // The folder each is in; then the entry and its folder.
        let to_the_mount = "/b /b/x /b/x/y/f /b/x/y";
        assert_eq!(flushed(None, "/b/x/y/f").await, to_the_mount);
        assert_eq!(flushed(Some("/a/dest"), "/b/x/y/f").await, to_the_mount);
        assert_eq!(flushed(Some("/b/x"), "/b/x/y/f").await, to_the_mount);
        assert_eq!(
            flushed(Some("/b/x/y"), "/b/x/y/f").await,
            "/b/x /b/x/y/f /b/x/y"
        );
        // The job's destination is above the mount point.
        assert_eq!(flushed(Some("/"), "/b/x/f").await, "/b /b/x/f /b/x");
    }

    /// Many folders in one: that one is flushed once for all that are there,
    /// again for one made later, and never again once it failed.
    #[tokio::test]
    async fn a_folder_is_flushed_once_for_all_the_folders_in_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let at = |name: &str| vp(dir.path().join(name).to_str().unwrap());
        let steps = ["1", "2", "3", "late"].map(|name| crate::Step::CreateDir {
            dest: at(name),
            mode: None,
        });
        let plan = crate::Plan::new(steps.to_vec(), crate::PlanOptions::default());
        let folders = Folders::of(&plan);
        for name in ["1", "2", "3"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let named = folders
            .flush(&duet_vfs::LocalFs, &at("2"), &at("1").parent().unwrap())
            .await
            .unwrap();
        assert_eq!(named, [at("2"), at("1"), at("3")]);

        let mut fs = CountingFs::default();
        for name in ["1", "2", "3", "late"] {
            folders.settle(&fs, &[at(name)]).await.unwrap();
        }
        assert_eq!(fs.synced.lock().unwrap().len(), 1);
        fs.broken = vec![at("1")];
        for name in ["1/a", "1/b"] {
            folders.settle(&fs, &[at(name)]).await.unwrap_err();
        }
        assert_eq!(fs.synced.lock().unwrap().len(), 2);
    }

    /// A folder that was taken away says nothing about the others in the
    /// same folder, nor about the drive.
    #[tokio::test]
    async fn a_folder_taken_away_does_not_cost_the_others() {
        let fs = CountingFs {
            gone: Mutex::new(vec![vp("/a/1")]),
            ..CountingFs::default()
        };
        let folders = Folders::default();
        let gone = folders.settle(&fs, &[vp("/a/1")]).await.unwrap_err();
        assert_eq!(gone.kind(), ErrorKind::NotFound);
        folders
            .settle(&fs, &[vp("/a/2"), vp("/a/2/x")])
            .await
            .unwrap();
    }

    /// The folder of the first file that waits was taken away: the rest of
    /// the window is flushed, and confirmed, by way of another.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_folder_taken_away_does_not_cost_the_window() {
        for (whole, size) in [(true, 1), (true, 0), (false, 1), (false, 0)] {
            let fs = Arc::new(CountingFs {
                whole,
                ..CountingFs::default()
            });
            let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
            // (An empty file is no witness: a folder is asked.)
            let entry = |at: &str| match entry(at) {
                SyncTarget::Entry(published) => SyncTarget::Entry(Published { size, ..published }),
                other => other,
            };
            let files = ["/a/gone/f", "/a/x/f", "/a/y/f"];
            // The first round, for the window to know their drive.
            for round in 0..2 {
                let members = window.join(files.len());
                let waits: Vec<_> = members
                    .iter()
                    .zip(files)
                    .map(|(member, at)| member.park(entry(at), 0, None))
                    .collect();
                let answers = futures_util::future::join_all(waits).await;
                assert!(answers[0].is_ok() || round == 1, "{answers:?}");
                assert!(answers[1].is_ok() && answers[2].is_ok(), "{answers:?}");
                *fs.gone.lock().unwrap() = ["/a/gone", "/a/gone/f"].map(vp).to_vec();
            }
            // With one flush of the drive, none of its own for each.
            assert_eq!(fs.synced.lock().unwrap().is_empty(), whole);
        }
    }

    /// The drive fails the flush of one empty folder and reports it to that
    /// one alone. The next one's succeeds, and says nothing.
    #[tokio::test]
    async fn a_failed_flush_of_one_folder_is_not_forgotten_for_the_next() {
        let fs = CountingFs {
            like_fat: true,
            broken: vec![vp("/a/1")],
            ..CountingFs::default()
        };
        let (_, plan) = many(0);
        let folders = Folders::default();
        for at in ["/a/1", "/a/2"] {
            let answers = settle_entries(&fs, None, &plan, &folders, &[vp(at)], &|| false).await;
            assert!(answers.unwrap()[0].is_err(), "{at}");
        }
        // In one go, whichever is asked about first.
        let both = [vp("/a/2"), vp("/a/1")];
        let folders = Folders::default();
        let answers = settle_entries(&fs, None, &plan, &folders, &both, &|| false).await;
        assert!(answers.unwrap().iter().all(|a| a.is_err()));
    }

    /// A file on another drive, mounted inside the destination, is no
    /// witness for this one.
    #[tokio::test]
    async fn a_witness_speaks_for_its_own_drive_only() {
        let fs = CountingFs {
            like_fat: true,
            ..CountingFs::default()
        };
        let folders = Folders::default();
        folders
            .published(&fs, &vp("/a/file"), Some(fs.own.0 + 1), &Ok(()))
            .await;
        folders
            .published(&fs, &vp("/b/file"), Some(fs.own.0 + 2), &Ok(()))
            .await;
        folders.settle(&fs, &[vp("/a/new")]).await.unwrap();
        folders.settle(&fs, &[vp("/b/x/new")]).await.unwrap();
        assert_eq!(
            *fs.confirmed.lock().unwrap(),
            [vp("/a/file"), vp("/b/file")]
        );
    }

    /// A drive that failed stays failed for the run, and says nothing about
    /// another one -- unless it is not known which it was.
    #[tokio::test]
    async fn a_failed_flush_is_blamed_on_its_own_drive() {
        let fs = CountingFs {
            like_fat: true,
            broken: vec![vp("/a")],
            ..CountingFs::default()
        };
        let folders = Folders::default();
        folders.settle(&fs, &[vp("/a/new")]).await.unwrap_err();
        folders.settle(&fs, &[vp("/b/x/new")]).await.unwrap();
        folders.settle(&fs, &[vp("/c/new")]).await.unwrap_err();
        // The same of a file's own flush.
        let failed = error(ErrorKind::Fatal);
        let folders = Folders::default();
        folders
            .published(&fs, &vp("/b/file"), Some(fs.own.0 + 2), &failed)
            .await;
        folders.settle(&fs, &[vp("/c/new")]).await.unwrap();
        folders.settle(&fs, &[vp("/b/x/new")]).await.unwrap_err();
        // Of one that is gone, so that nobody can say where it was.
        let fs = CountingFs {
            gone: Mutex::new(vec![vp("/b")]),
            ..fs
        };
        let folders = Folders::default();
        folders
            .published(&fs, &vp("/b/file"), Some(fs.own.0 + 2), &failed)
            .await;
        folders.settle(&fs, &[vp("/c/new")]).await.unwrap_err();
    }

    /// `count` folders in `/a`, their plan, and the double as a shared one.
    fn many(count: usize) -> (Vec<VPath>, crate::Plan) {
        let entries: Vec<VPath> = (0..count).map(|i| vp(&format!("/a/{i}"))).collect();
        let steps = entries.iter().map(|at| crate::Step::CreateDir {
            dest: at.clone(),
            mode: None,
        });
        let mut plan = crate::Plan::new(steps.collect(), crate::PlanOptions::default());
        plan.roots = crate::plan::roots_of(&[], Some(&vp("/a")));
        (entries, plan)
    }

    async fn settle_many(
        fs: &Arc<CountingFs>,
        plan: &crate::Plan,
        folders: &Folders,
        entries: &[VPath],
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Option<Vec<Result<()>>> {
        let shared: Arc<dyn FileSystem> = fs.clone();
        settle_entries(&**fs, Some(&shared), plan, folders, entries, cancelled).await
    }

    /// A thousand empty folders are one flush of the drive and one question
    /// whether it can be believed; asked about again, none. One that is
    /// gone is an error of its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn many_folders_are_flushed_with_one_flush_of_the_drive() {
        let (entries, plan) = many(1000);
        let fs = Arc::new(CountingFs {
            whole: true,
            gone: Mutex::new(vec![entries[7].clone()]),
            ..CountingFs::default()
        });
        let folders = Folders::of(&plan);
        for _ in 0..2 {
            let answers = settle_many(&fs, &plan, &folders, &entries, &|| false)
                .await
                .unwrap();
            for (i, answer) in answers.iter().enumerate() {
                assert_eq!(answer.is_ok(), i != 7, "{i}: {answer:?}");
            }
            assert_eq!(fs.sync_fs_calls.lock().unwrap().len(), 1);
            assert_eq!(fs.confirmed.lock().unwrap().len(), 1);
            assert!(fs.synced.lock().unwrap().is_empty());
        }
        // Nor does a file going into one of them flush its name again.
        folders.settle(&*fs, &entries[..1]).await.unwrap();
        assert!(fs.synced.lock().unwrap().is_empty());
    }

    /// A failed flush of the drive fails all of them, and is not taken back
    /// by one that succeeds; so does one that cannot be believed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn many_folders_on_a_drive_that_failed_all_fail() {
        for lying in [false, true] {
            let (entries, plan) = many(20);
            let fs = Arc::new(CountingFs {
                whole: true,
                lying,
                fail: (!lying).then_some(ErrorKind::Fatal),
                ..CountingFs::default()
            });
            let folders = Folders::of(&plan);
            for _ in 0..2 {
                let answers = settle_many(&fs, &plan, &folders, &entries, &|| false)
                    .await
                    .unwrap();
                assert!(answers.iter().all(|a| a.is_err()), "lying: {lying}");
            }
            assert_eq!(fs.sync_fs_calls.lock().unwrap().len(), 1);
            let healthy = CountingFs {
                own: Own(fs.own.0),
                ..CountingFs::default()
            };
            folders
                .settle(&healthy, &[vp("/a/late")])
                .await
                .unwrap_err();
        }
    }

    /// Without a flush of the whole drive, or with one that would write
    /// back much more than theirs, each is flushed on its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn many_folders_are_flushed_one_by_one_where_the_drive_cannot_be() {
        for whole in [false, true] {
            let (entries, plan) = many(20);
            let fs = Arc::new(CountingFs {
                whole,
                pending: whole.then_some(10 * 1024 * 1024 * 1024),
                ..CountingFs::default()
            });
            let answers = settle_many(&fs, &plan, &Folders::of(&plan), &entries, &|| false)
                .await
                .unwrap();
            assert!(answers.iter().all(|a| a.is_ok()));
            assert!(fs.sync_fs_calls.lock().unwrap().is_empty());
            // Themselves, the folder they are in, and that one's.
            assert_eq!(fs.synced.lock().unwrap().len(), 22);
        }
    }

    /// The entries are on a drive mounted inside the destination, and their
    /// names count only with those of the folders above it: two drives. That
    /// one of them could be flushed whole says nothing about the other.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flush_of_one_of_two_drives_does_not_answer_for_both() {
        for not_whole_on in [None, Some(1), Some(2)] {
            let (_, plan) = many(0);
            let entries: Vec<VPath> = (0..20).map(|i| vp(&format!("/a/mnt/{i}"))).collect();
            let fs = Arc::new(CountingFs {
                whole: true,
                not_whole_on,
                ..CountingFs::default()
            });
            let answers = settle_many(&fs, &plan, &Folders::of(&plan), &entries, &|| false)
                .await
                .unwrap();
            assert!(answers.iter().all(|a| a.is_ok()), "{answers:?}");
            let synced = fs.synced.lock().unwrap().clone();
            for at in &entries {
                assert_eq!(
                    synced.contains(at),
                    not_whole_on.is_some(),
                    "{not_whole_on:?}: {synced:?}"
                );
            }
        }
    }

    /// A flush of the whole drive that takes longer than the entries would
    /// one by one is left behind, and they are flushed that way; the next
    /// ones do not start a second.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_flush_of_the_drive_is_given_up_for_one_by_one() {
        let (entries, plan) = many(250);
        let hold = Arc::new(AtomicBool::new(true));
        let fs = Arc::new(CountingFs {
            whole: true,
            hold: Arc::clone(&hold),
            ..CountingFs::default()
        });
        let started = Instant::now();
        for _ in 0..2 {
            let folders = Folders::of(&plan);
            let settled = settle_many(&fs, &plan, &folders, &entries, &|| false);
            let answers = tokio::time::timeout(Duration::from_secs(20), settled)
                .await
                .expect("waited for the flush of the drive")
                .unwrap();
            assert!(answers.iter().all(|a| a.is_ok()));
            assert_eq!(fs.sync_fs_calls.lock().unwrap().len(), 1);
        }
        hold.store(false, Ordering::SeqCst);
        assert!(started.elapsed() >= FLUSH_OF_ONE * 250, "{started:?}");
        assert!(
            entries
                .iter()
                .all(|at| fs.synced.lock().unwrap().contains(at))
        );
    }

    /// The bounds of a flush of a whole drive: never less than the floors,
    /// more for more work, and none while one that overran still runs there.
    #[test]
    fn a_flush_of_the_drive_has_bounds() {
        let on = Group::Device(77);
        let secs = Duration::from_secs;
        let budget = |pending, worth, without| {
            let fs = CountingFs {
                pending,
                ..CountingFs::default()
            };
            whole_flush_budget(&fs, &on, &Limits::DEFAULT, worth, without)
        };
        assert_eq!(budget(None, 0, secs(0)), Some(SYNCFS_BUDGET_FLOOR));
        assert_eq!(budget(None, 0, secs(9)), Some(secs(9)));
        assert_eq!(budget(Some(BUSY_FLOOR_BYTES), 0, secs(9)), Some(secs(9)));
        assert_eq!(budget(Some(BUSY_FLOOR_BYTES + 1), 0, secs(9)), None);
        let much = 2 * BUSY_FLOOR_BYTES;
        assert_eq!(budget(Some(much), much, secs(9)), Some(secs(9)));
        assert_eq!(budget(Some(much + 1), much, secs(9)), None);

        let running = Arc::new(AtomicBool::new(true));
        left_running(&on, &running);
        assert_eq!(budget(None, 0, secs(0)), None);
        assert!(!overrun(&Group::Device(78)));
        running.store(false, Ordering::SeqCst);
        assert!(budget(None, 0, secs(0)).is_some());
    }

    /// A resume flushes again only the folders no finished copy has covered;
    /// the others only have to be there.
    #[tokio::test]
    async fn a_resume_flushes_only_the_folders_no_copy_has_covered() {
        let folder = |at: &str| crate::Step::CreateDir {
            dest: vp(at),
            mode: None,
        };
        let file = |at: &str| crate::Step::CopyFile {
            source: vp("/src/f"),
            dest: vp(at),
            size: 1,
            conflict: None,
        };
        let steps = vec![
            folder("/a/with"),
            folder("/a/empty"),
            folder("/a/gone"),
            file("/a/with/f"),
            file("/a/gone/f"),
            folder("/a/never-reached"),
        ];
        let mut plan = crate::Plan::new(steps, crate::PlanOptions::default());
        plan.roots = crate::plan::roots_of(&[], Some(&vp("/a")));
        let report = crate::RecoveryReport {
            job_id: crate::JobId(1),
            kind: crate::JobKind::Copy,
            plan,
            incomplete_steps: Vec::new(),
            orphaned_partials: Vec::new(),
            withdrawn: Vec::new(),
            unsuccessful_steps: Vec::new(),
            not_started_steps: vec![5],
            last_outcome: None,
        };
        let fs = CountingFs {
            gone: Mutex::new(vec![vp("/a/gone")]),
            ..CountingFs::default()
        };
        let resume = crate::prepare_resume(&fs, &report, "/no journals".as_ref())
            .await
            .unwrap();
        assert!(resume.redo.contains(&2) && resume.redo.contains(&5));
        assert!(!resume.redo.contains(&0) && !resume.redo.contains(&1));
        let synced = fs.synced.lock().unwrap().clone();
        assert!(synced.contains(&vp("/a/empty")), "{synced:?}");
        assert!(!synced.contains(&vp("/a/with")), "{synced:?}");
    }

    /// A cancel is noticed between two entries, and while the one flush of
    /// the drive hangs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_ends_the_flush_of_many_folders() {
        let (entries, plan) = many(20);
        let fs = Arc::new(CountingFs::default());
        let synced = || fs.synced.lock().unwrap().len();
        let folders = Folders::of(&plan);
        let answers = settle_many(&fs, &plan, &folders, &entries, &|| synced() >= 5).await;
        assert!(answers.is_none());
        assert_eq!(synced(), 5);
        // Each is flushed, and not yet the folder they are in.
        let folders = Folders::of(&plan);
        let answers = settle_many(&fs, &plan, &folders, &entries, &|| synced() >= 25).await;
        assert!(answers.is_none());
        assert_eq!(synced(), 25);

        // (A drive of its own: the flush left behind is known to the whole
        // process.)
        let entries: Vec<VPath> = (0..20).map(|i| vp(&format!("/b/{i}"))).collect();
        let hold = Arc::new(AtomicBool::new(true));
        let fs = Arc::new(CountingFs {
            whole: true,
            hold: Arc::clone(&hold),
            ..CountingFs::default()
        });
        let begun = || !fs.sync_fs_calls.lock().unwrap().is_empty();
        let started = Instant::now();
        let answers = settle_many(&fs, &plan, &Folders::default(), &entries, &begun).await;
        hold.store(false, Ordering::SeqCst);
        assert!(answers.is_none());
        assert!(started.elapsed() < SYNCFS_BUDGET_FLOOR, "{started:?}");
        assert!(fs.synced.lock().unwrap().is_empty());
    }

    /// Where an entry is only a name another flush can succeed after one has
    /// failed, unless a folder the job made is not on disk itself.
    #[tokio::test]
    async fn what_is_in_vain_after_a_failed_flush() {
        for only_a_name in [true, false] {
            let fs = CountingFs {
                like_fat: !only_a_name,
                ..CountingFs::default()
            };
            let at = vp("/dst/made/x");
            let made = crate::Step::CreateDir {
                dest: vp("/dst/made"),
                mode: None,
            };
            let to = vp("/dst/made");
            let plan = crate::Plan::new(vec![made], crate::PlanOptions::default())
                .with_roots(crate::plan::roots_of(&[], Some(&to)));
            let folders = Folders::of(&plan);
            assert!(!folders.is_in_vain(&fs, &plan, &at).await);
            let e = Err(Box::new(VfsError::new(ErrorKind::Fatal, "failed")));
            folders.published(&fs, &vp("/dst/made/y"), None, &e).await;
            // Nobody has asked for the folder's name yet.
            assert_eq!(folders.is_in_vain(&fs, &plan, &at).await, !only_a_name);
            assert!(
                folders
                    .settle(&fs, std::slice::from_ref(&to))
                    .await
                    .is_err()
            );
            assert!(folders.is_in_vain(&fs, &plan, &at).await);
            folders.is_named(vp("/dst/made")).await;
            assert_eq!(folders.is_in_vain(&fs, &plan, &at).await, !only_a_name);
            // What only concerns that entry says nothing of the drive.
            let folders = Folders::of(&plan);
            let gone = Err(Box::new(VfsError::new(ErrorKind::NotFound, "gone")));
            folders
                .published(&fs, &vp("/dst/made/y"), None, &gone)
                .await;
            assert!(!folders.is_in_vain(&fs, &plan, &at).await);
        }
    }

    /// While a group is flushed nobody enters it, although it has places left:
    /// what is given up then would be given up before the answer is known.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nobody_enters_a_group_that_is_being_flushed() {
        let hold = Arc::new(AtomicBool::new(true));
        let counting = Arc::new(CountingFs {
            slow: Some(vp("/a")),
            hold: Arc::clone(&hold),
            ..CountingFs::default()
        });
        let fs: Arc<dyn FileSystem> = counting.clone();
        let window = SyncWindow::spawn_with(Arc::clone(&fs), LONG).unwrap();
        let groups = Arc::new(crate::groups::Groups::default());
        let member = groups.enter(Some(1), 1).unwrap();
        let waits = groups.join(&fs, &window).unwrap();
        let answer = waits.park(entry("/a/x"), 0, None);
        let started = Instant::now();
        while !counting.synced.lock().unwrap().contains(&vp("/a")) {
            assert!(started.elapsed() < Duration::from_secs(10), "no flush");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(groups.enter(Some(1), 1).is_none(), "during the flush");
        hold.store(false, Ordering::SeqCst);
        answer.await.unwrap();
        assert!(
            groups.enter(Some(1), 1).is_none(),
            "before it is dealt with"
        );
        drop(member);
        assert!(groups.enter(Some(1), 1).is_some());
    }

    /// Files going to other folders do not wait for a slow flush of one; two
    /// that need the same folder wait for its one flush.
    #[tokio::test]
    async fn the_flush_of_one_folder_holds_up_no_other() {
        let hold = Arc::new(AtomicBool::new(true));
        let fs = CountingFs {
            slow: Some(vp("/a")),
            hold: Arc::clone(&hold),
            ..CountingFs::default()
        };
        let folders = Folders::default();
        let a = [vp("/a/x")];
        let slow = async {
            let (one, two) = tokio::join!(folders.settle(&fs, &a), folders.settle(&fs, &a));
            one.and(two)
        };
        let other = async {
            tokio::time::timeout(Duration::from_secs(10), folders.settle(&fs, &[vp("/c/x")]))
                .await
                .expect("waited for the flush of another folder")
                .unwrap();
            hold.store(false, Ordering::SeqCst);
        };
        let (slow, ()) = tokio::join!(slow, other);
        slow.unwrap();
        assert_eq!(*fs.synced.lock().unwrap(), [vp("/a"), vp("/c")]);
    }

    /// Without a journal a flush that wrote only names shows nothing: a
    /// file the run made durable is read back instead, and a flush that
    /// failed before is not taken back by one that succeeds.
    #[tokio::test]
    async fn names_on_a_drive_without_a_journal_need_a_witness() {
        // (ext2 has no journal either, and does not say so.)
        for like_fat in [true, false] {
            let fs = CountingFs {
                like_fat,
                ..CountingFs::default()
            };
            let folders = Folders::default();
            folders.published(&fs, &vp("/a/empty"), None, &Ok(())).await;
            folders
                .published(&fs, &vp("/a/file"), Some(fs.own.0 + 1), &Ok(()))
                .await;
            folders.settle(&fs, &[vp("/a/new")]).await.unwrap();
            assert_eq!(*fs.confirmed.lock().unwrap(), [vp("/a/file")]);
            // Somebody took these away, or put theirs there: the drive is
            // as good as before.
            folders
                .published(
                    &fs,
                    &vp("/a/other"),
                    Some(fs.own.0 + 1),
                    &error(ErrorKind::NotFound),
                )
                .await;
            folders
                .published(
                    &fs,
                    &vp("/a/other"),
                    Some(fs.own.0 + 1),
                    &error(ErrorKind::Conflict),
                )
                .await;
            folders.settle(&fs, &[vp("/a/new/w")]).await.unwrap();
            folders
                .published(
                    &fs,
                    &vp("/a/other"),
                    Some(fs.own.0 + 1),
                    &error(ErrorKind::Fatal),
                )
                .await;
            folders.settle(&fs, &[vp("/a/new/v/x")]).await.unwrap_err();
        }
    }

    /// The folder the job was given is in one the user may not open: it was
    /// there before. But a filesystem that became read-only answers its
    /// flush with the same kind of error, so it is asked as well -- in the
    /// job's own folder, where the user may make changes.
    #[tokio::test]
    async fn a_folder_that_cannot_be_flushed_is_believed_only_if_the_drive_still_works() {
        for lying in [false, true] {
            let fs = CountingFs {
                fail: Some(ErrorKind::Permission),
                lying,
                ..CountingFs::default()
            };
            let answer = Folders::default().settle(&fs, &[vp("/a/new")]).await;
            assert_eq!(answer.is_err(), lying, "{answer:?}");
            assert_eq!(*fs.confirmed.lock().unwrap(), [vp("/a/new")]);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiter_that_stops_listening_does_not_upset_the_count() {
        let fs = Arc::new(CountingFs {
            whole: true,
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
        let mut members = window.join(3);
        // Member 2 parks, gives up (its job was cancelled) and leaves
        // while still in the window.
        drop(members[2].park(data(2), 1, None));
        drop(members.pop());
        // Member 0 parks; member 1 is still running, so nothing flushes.
        let a = members[0].park(data(0), 1, None);
        // Member 1 parks: now everybody still running is waiting.
        let b = members[1].park(data(1), 1, None);
        for wait in [a, b] {
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .expect("the window must flush once every remaining member waits")
                .unwrap();
        }
        // And they can park again, in a new window.
        let a = members[0].park(entry("/a/published"), 0, None);
        let b = members[1].park(entry("/a/published"), 0, None);
        for wait in [a, b] {
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .unwrap()
                .unwrap();
        }
    }

    /// F1: a file whose writeback failed while someone else flushed (and
    /// was told) is not vouched for by a later successful flush: its own
    /// check decides.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_successful_flush_does_not_vouch_for_a_file_whose_own_check_fails() {
        let fs = Arc::new(CountingFs {
            whole: true,
            handles: true,
            lost: vec![vp("/a/f1")],
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
        let members = window.join(3);
        let waits: Vec<_> = (0..3)
            .map(|i| {
                let (target, handle) = staged(&fs, i);
                members[i].park(target, 1, handle)
            })
            .collect();
        let answers: Vec<_> = futures_util::future::join_all(waits).await;
        assert!(answers[0].is_ok());
        assert!(answers[1].is_err(), "f1's own writeback failed");
        assert!(answers[2].is_ok());
        assert_eq!(fs.sync_fs_calls.lock().unwrap().len(), 1);
        assert_eq!(fs.handle_syncs.load(Ordering::SeqCst), 3);
        assert_eq!(fs.sync_calls.load(Ordering::SeqCst), 0);
    }

    /// F2: a `syncfs` that overruns its budget is left running; the window
    /// is answered by flushing its own files, no second `syncfs` is
    /// started on that filesystem while the first runs, and `syncfs` is
    /// used again once it has returned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overrunning_syncfs_is_left_behind_and_the_window_flushes_its_own_files() {
        let fs = Arc::new(CountingFs {
            whole: true,
            handles: true,
            ..CountingFs::default()
        });
        fs.hold.store(true, Ordering::SeqCst);
        let limits = Limits {
            budget_floor: Duration::from_millis(200),
            max_wait: Duration::from_millis(50),
            ..LONG
        };
        let window = SyncWindow::spawn_with(fs.clone(), limits).unwrap();
        let members = window.join(4);
        let started = Instant::now();
        let (target, handle) = staged(&fs, 0);
        tokio::time::timeout(Duration::from_secs(10), members[0].park(target, 1, handle))
            .await
            .expect("answered without the stuck syncfs")
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(fs.handle_syncs.load(Ordering::SeqCst), 1);
        // A second window while the first syncfs is still stuck: no new
        // syncfs, its own files flushed, a directory once.
        let (target, handle) = staged(&fs, 1);
        let a = members[1].park(target, 1, handle);
        let b = members[2].park(entry("/a/published"), 0, None);
        let c = members[3].park(entry("/a/published"), 0, None);
        for wait in [a, b, c] {
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(fs.sync_fs_calls.lock().unwrap().len(), 1);
        assert_eq!(fs.handle_syncs.load(Ordering::SeqCst), 2);
        assert_eq!(fs.sync_calls.load(Ordering::SeqCst), 1);
        // The stuck one returns; the next window uses syncfs again.
        fs.hold.store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let more = window.join(1);
        let (target, handle) = staged(&fs, 2);
        more[0].park(target, 1, handle).await.unwrap();
        assert_eq!(fs.sync_fs_calls.lock().unwrap().len(), 2);
    }

    /// F2: with much more unflushed data around than the window's own, a
    /// `syncfs` would mostly write other programs' data: skipped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_busy_filesystem_skips_syncfs() {
        const GIB: u64 = 1024 * 1024 * 1024;
        // The window's own bytes, eight times over, are worth it.
        for (bytes, used) in [(4096, 0), (GIB, 0), (2 * GIB, 1)] {
            let fs = Arc::new(CountingFs {
                whole: true,
                handles: true,
                pending: Some(10 * GIB),
                ..CountingFs::default()
            });
            let window = SyncWindow::spawn_with(
                fs.clone(),
                Limits {
                    busy_floor: 256 * 1024 * 1024,
                    ..LONG
                },
            )
            .unwrap();
            let members = window.join(1);
            let (target, handle) = staged(&fs, 0);
            members[0].park(target, bytes, handle).await.unwrap();
            assert_eq!(fs.sync_fs_calls.lock().unwrap().len(), used, "{bytes}");
            assert_eq!(fs.handle_syncs.load(Ordering::SeqCst), 1);
        }
    }

    /// F5: a flush that reports a different filesystem than the group's
    /// proves nothing for the group.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flush_of_another_filesystem_than_expected_does_not_count() {
        let fs = Arc::new(CountingFs {
            whole: true,
            other_device: true,
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
        let members = window.join(2);
        let a = members[0].park(data(0), 1, None);
        let b = members[1].park(entry("/a/published"), 0, None);
        for wait in [a, b] {
            wait.await.unwrap();
        }
        assert_eq!(fs.sync_fs_calls.lock().unwrap().len(), 1);
        // The file and the directory, each synced on its own.
        assert_eq!(fs.sync_calls.load(Ordering::SeqCst), 2);
    }

    /// A paused job's waiting copies are flushed at once, not at the
    /// deadline: they should not sit on space while the job waits for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pause_flushes_what_is_waiting_without_the_deadline() {
        let fs = Arc::new(CountingFs {
            whole: true,
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
        let members = window.join(2);
        let waiting = members[0].park(data(0), 1, None);
        window.flush_soon();
        tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("flushed although member 1 is still running and the deadline is far")
            .unwrap();
    }

    /// A staged file that could not get a handle (the backend's cap is
    /// reached) cuts the window at once, so the handles come free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_without_a_handle_cuts_the_window() {
        let fs = Arc::new(CountingFs {
            whole: true,
            handles: true,
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG).unwrap();
        let members = window.join(5);
        let waits: Vec<_> = (0..2)
            .map(|i| {
                let (target, handle) = staged(&fs, i);
                members[i].park(target, 1, handle)
            })
            .collect();
        let cut = members[2].park_without_handle(data(2), 1);
        for wait in waits.into_iter().chain([cut]) {
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .expect("cut although two members still run and the deadline is far")
                .unwrap();
        }
        // The two with handles checked through them, the third by path.
        assert_eq!(fs.handle_syncs.load(Ordering::SeqCst), 2);
        assert_eq!(fs.sync_calls.load(Ordering::SeqCst), 1);
    }
}
