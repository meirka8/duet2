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
//! staged file durable", "make this directory's entries durable" -- and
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
//! With one [`FileSystem::sync_fs`] per filesystem the window touches (the
//! requests' directories grouped by `st_dev`, so a mount point inside the
//! destination is flushed too). A backend that answers
//! [`SyncFsOutcome::Unsupported`] -- every non-local one, and `LocalFs` on
//! a filesystem whose `syncfs` it does not trust or on a kernel older than
//! 5.8 -- gets one [`FileSystem::sync`] per request instead, up to
//! [`PER_PATH_PARALLELISM`] at a time.
//!
//! A failed flush fails every request in its group: `syncfs` reports that
//! *some* writeback on the filesystem failed, not which file's, so none of
//! them may be vouched for. The copy tasks then remove their staged files
//! and go through the executor's ordinary error handling (`ENOSPC` pauses
//! the job, the rest fail the step), and no `Completion { Succeeded }` is
//! journaled for any of them.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use duet_types::{ErrorKind, Result, VPath, VfsError};
use duet_vfs::{FileSystem, SyncFsOutcome};
use tokio::sync::oneshot;

/// A window is flushed once it holds this many requests.
pub(crate) const WINDOW_MAX_FILES: usize = 256;
/// ... or this much staged file content.
pub(crate) const WINDOW_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// ... or once its first request has waited this long.
pub(crate) const WINDOW_MAX_WAIT: Duration = Duration::from_millis(100);
/// How many per-path `sync` calls run at once when the backend has no
/// whole-filesystem flush.
pub(crate) const PER_PATH_PARALLELISM: usize = 16;

/// The thresholds above, as one value, so tests can shrink them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub max_files: usize,
    pub max_bytes: u64,
    pub max_wait: Duration,
}

impl Limits {
    pub(crate) const DEFAULT: Limits = Limits {
        max_files: WINDOW_MAX_FILES,
        max_bytes: WINDOW_MAX_BYTES,
        max_wait: WINDOW_MAX_WAIT,
    };
}

/// What a copy task asks to have made durable.
#[derive(Debug, Clone)]
pub(crate) enum SyncTarget {
    /// A staged file's content.
    Data(VPath),
    /// The entries of a directory: what makes a rename into it durable.
    Entry(VPath),
}

impl SyncTarget {
    fn path(&self) -> &VPath {
        match self {
            SyncTarget::Data(path) | SyncTarget::Entry(path) => path,
        }
    }

    /// The directory whose filesystem has to be flushed.
    fn dir(&self) -> VPath {
        match self {
            SyncTarget::Data(file) => file.parent().unwrap_or_else(|| file.clone()),
            SyncTarget::Entry(dir) => dir.clone(),
        }
    }
}

enum Message {
    /// Participants `first .. first + count` exist and are running.
    Join { first: u64, count: u64 },
    /// Participant `id` waits for `target` to be durable.
    Park {
        id: u64,
        target: SyncTarget,
        bytes: u64,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Participant `id` is finished and will not park again.
    Leave { id: u64 },
}

/// Handle to one job's group-commit coordinator. Cheap to clone; the
/// coordinator thread ends once every handle and every [`Participant`] is
/// gone.
#[derive(Clone)]
pub(crate) struct SyncWindow {
    tx: std_mpsc::Sender<Message>,
    next_id: Arc<AtomicU64>,
}

impl SyncWindow {
    /// Starts a coordinator for `fs`. Must be called from inside a Tokio
    /// runtime, whose handle the coordinator uses to call the backend.
    pub(crate) fn spawn(fs: Arc<dyn FileSystem>) -> SyncWindow {
        SyncWindow::spawn_with(fs, Limits::DEFAULT)
    }

    pub(crate) fn spawn_with(fs: Arc<dyn FileSystem>, limits: Limits) -> SyncWindow {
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
            mode: FlushMode::Unknown,
            devices: HashMap::new(),
        };
        //
        // If the thread cannot be started, the receiver goes with it: every
        // park's reply channel is then dropped unanswered and every copy
        // fails as "not made durable" -- never published on an unkept
        // promise. The thread is detached; it ends once every sender is
        // gone.
        let _detached = std::thread::Builder::new()
            .name("duet-sync-window".into())
            .spawn(move || coordinator.run(rx));
        SyncWindow {
            tx,
            next_id: Arc::new(AtomicU64::new(0)),
        }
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
            })
            .collect()
    }
}

/// One copy task's membership of a [`SyncWindow`]. Dropping it tells the
/// coordinator the task is done.
pub(crate) struct Participant {
    id: u64,
    tx: std_mpsc::Sender<Message>,
}

impl Participant {
    /// Puts `target` into the current window and returns what resolves
    /// once it is durable (`Ok`) or known not to be (`Err`). The request
    /// is queued before this returns, so a crash point right after it
    /// lands with the request in the window.
    pub(crate) fn park(&self, target: SyncTarget, bytes: u64) -> Durable {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(Message::Park {
            id: self.id,
            target,
            bytes,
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
    reply: oneshot::Sender<Result<()>>,
}

/// Whether the backend has a whole-filesystem flush, learned from the
/// first window: a backend without one is never asked again, and is never
/// `stat`ed to group a window by filesystem either.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FlushMode {
    Unknown,
    Whole,
    PerPath,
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
    mode: FlushMode,
    /// `st_dev` of each directory seen, for grouping.
    devices: HashMap<VPath, Option<u64>>,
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
                reply,
            } => {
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
                if matches!(target, SyncTarget::Data(_)) {
                    self.files += 1;
                }
                self.window.push(Waiter { id, target, reply });
            }
            Message::Leave { id } => {
                if let Some(parked) = self.members.remove(&id)
                    && !parked
                {
                    self.unparked -= 1;
                }
            }
        }
    }

    fn full(&self) -> bool {
        self.files >= self.limits.max_files || self.bytes >= self.limits.max_bytes
    }

    fn overdue(&self) -> bool {
        self.opened
            .is_some_and(|opened| opened.elapsed() >= self.limits.max_wait)
    }

    fn due(&self) -> bool {
        self.opened.is_some() && (self.full() || self.unparked == 0 || self.overdue())
    }

    fn flush(&mut self) {
        if self.window.is_empty() {
            return;
        }
        let waiters = std::mem::take(&mut self.window);
        self.bytes = 0;
        self.files = 0;
        self.opened = None;
        let results = self.make_durable(&waiters);
        for (waiter, result) in waiters.into_iter().zip(results) {
            if let Some(parked) = self.members.get_mut(&waiter.id)
                && *parked
            {
                *parked = false;
                self.unparked += 1;
            }
            // A waiter that stopped listening (its job was cancelled) has
            // already removed its staged file.
            let _ = waiter.reply.send(result);
        }
    }

    /// One result per waiter, in order.
    fn make_durable(&mut self, waiters: &[Waiter]) -> Vec<Result<()>> {
        if self.mode == FlushMode::Unknown {
            let probe = waiters[0].target.dir();
            match self.handle.block_on(self.fs.sync_fs(&probe)) {
                Ok(SyncFsOutcome::Unsupported) => self.mode = FlushMode::PerPath,
                Ok(SyncFsOutcome::Synced) => self.mode = FlushMode::Whole,
                Err(e) => {
                    // Cannot tell which filesystem the failure belongs to
                    // without grouping, and must not vouch for any of
                    // them: the whole window fails. Later windows try the
                    // whole-filesystem flush again.
                    return waiters.iter().map(|w| Err(failed(&w.target, &e))).collect();
                }
            }
        }
        if self.mode == FlushMode::PerPath {
            return self.per_path(waiters.iter().collect());
        }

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
        for (_, dir, members) in groups {
            match self.handle.block_on(self.fs.sync_fs(&dir)) {
                Ok(SyncFsOutcome::Synced) => {
                    for i in members {
                        results[i] = Some(Ok(()));
                    }
                }
                // A filesystem inside the destination that this backend
                // cannot flush whole (a FUSE mount under an ext4 tree).
                Ok(SyncFsOutcome::Unsupported) => {
                    let answers = self.per_path(members.iter().map(|&i| &waiters[i]).collect());
                    for (i, answer) in members.into_iter().zip(answers) {
                        results[i] = Some(answer);
                    }
                }
                Err(e) => {
                    for i in members {
                        results[i] = Some(Err(failed(&waiters[i].target, &e)));
                    }
                }
            }
        }
        results
            .into_iter()
            .map(|r| r.expect("every waiter is in exactly one group"))
            .collect()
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

    /// `sync` for each waiter's own path, [`PER_PATH_PARALLELISM`] at a time.
    fn per_path(&self, waiters: Vec<&Waiter>) -> Vec<Result<()>> {
        let targets: Arc<Vec<SyncTarget>> =
            Arc::new(waiters.iter().map(|w| w.target.clone()).collect());
        let next = Arc::new(AtomicU64::new(0));
        let results: Arc<Mutex<Vec<Option<Result<()>>>>> =
            Arc::new(Mutex::new(targets.iter().map(|_| None).collect()));
        let workers: Vec<_> = (0..PER_PATH_PARALLELISM.min(targets.len()))
            .map(|_| {
                let (fs, handle) = (Arc::clone(&self.fs), self.handle.clone());
                let (targets, next, results) = (
                    Arc::clone(&targets),
                    Arc::clone(&next),
                    Arc::clone(&results),
                );
                self.handle.spawn_blocking(move || {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                        let Some(target) = targets.get(i) else {
                            return;
                        };
                        let answer = handle
                            .block_on(fs.sync(target.path()))
                            .map_err(|e| failed(target, &e));
                        results.lock().unwrap()[i] = Some(answer);
                    }
                })
            })
            .collect();
        for worker in workers {
            // A worker that panicked leaves its slots `None`, answered
            // below as a failure: never as durable.
            let _ = self.handle.block_on(worker);
        }
        let mut results = results.lock().unwrap();
        results
            .iter_mut()
            .zip(targets.iter())
            .map(|(answer, target)| {
                answer.take().unwrap_or_else(|| {
                    Err(Box::new(
                        VfsError::new(ErrorKind::Fatal, "the flush did not complete")
                            .with_path(target.path().clone()),
                    ))
                })
            })
            .collect()
    }
}

/// The error one waiter gets for a failed flush: the flush's kind (so
/// `ENOSPC` still pauses the job), naming the waiter's own path.
fn failed(target: &SyncTarget, e: &VfsError) -> Box<VfsError> {
    let what = match target {
        SyncTarget::Data(_) => "could not be made durable",
        SyncTarget::Entry(_) => "could not have its entries made durable",
    };
    Box::new(
        VfsError::new(e.kind(), format!("{} {what}: {e}", target.path()))
            .with_path(target.path().clone()),
    )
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
    /// flush, `fail` makes every flush fail with that kind. `/b/...` is on
    /// device 2, everything else on device 1.
    #[derive(Default)]
    struct CountingFs {
        whole: bool,
        fail: Option<ErrorKind>,
        sync_fs_calls: Mutex<Vec<VPath>>,
        sync_calls: AtomicUsize,
        /// While set, a flush does not return.
        hold: std::sync::atomic::AtomicBool,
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
            let mut meta = Metadata::minimal(duet_types::EntryKind::Directory);
            meta.dev = Some(if p.inner().as_str().starts_with("/b") {
                2
            } else {
                1
            });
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
            match self.fail {
                Some(kind) => Err(Box::new(
                    VfsError::new(kind, "flush failed").with_path(p.clone()),
                )),
                None => Ok(()),
            }
        }
        async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
            if !self.whole {
                return Ok(SyncFsOutcome::Unsupported);
            }
            self.sync_fs_calls.lock().unwrap().push(p.clone());
            while self.hold.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            match self.fail {
                Some(kind) => Err(Box::new(
                    VfsError::new(kind, "flush failed").with_path(p.clone()),
                )),
                None => Ok(SyncFsOutcome::Synced),
            }
        }
    }

    fn data(i: usize) -> SyncTarget {
        SyncTarget::Data(vp(&format!("/a/f{i}")))
    }

    const LONG: Limits = Limits {
        max_files: 1000,
        max_bytes: u64::MAX,
        max_wait: Duration::from_secs(3600),
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drained_batch_is_flushed_at_once_with_one_sync_per_filesystem() {
        let fs = Arc::new(CountingFs {
            whole: true,
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG);
        let members = window.join(3);
        let waits = vec![
            members[0].park(data(0), 10),
            members[1].park(SyncTarget::Data(vp("/b/f1")), 10),
            members[2].park(SyncTarget::Entry(vp("/a")), 0),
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
        // The probe of the first window, then one per device.
        calls.sort();
        assert_eq!(calls, vec!["/a", "/a", "/b"]);
        assert_eq!(fs.sync_calls.load(Ordering::SeqCst), 0);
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
        );
        let members = window.join(2);
        let started = Instant::now();
        // Member 1 is still copying (or stuck behind a prompt): the window
        // must not wait for it beyond its deadline -- and must not flush
        // before it either, since member 1 could still arrive.
        members[0].park(data(0), 1).await.unwrap();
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
        let window = SyncWindow::spawn_with(fs.clone(), LONG);
        let mut members = window.join(2);
        let waiting = members[0].park(data(0), 1);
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
        );
        let members = window.join(5);
        let a = members[0].park(data(0), 1);
        let b = members[1].park(data(1), 1);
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
        let window = SyncWindow::spawn_with(fs.clone(), bytes);
        let members = window.join(5);
        tokio::time::timeout(Duration::from_secs(10), members[0].park(data(0), 100))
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
        );
        let members = window.join(10);
        let first: Vec<_> = (0..2).map(|i| members[i].park(data(i), 1)).collect();
        // The first window (two files) is being flushed, and the flush
        // does not return yet.
        let deadline = Instant::now() + Duration::from_secs(10);
        while fs.sync_fs_calls.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the first window never flushed");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let rest: Vec<_> = (2..10).map(|i| members[i].park(data(i), 1)).collect();
        tokio::time::sleep(Duration::from_millis(50)).await;
        fs.hold.store(false, Ordering::SeqCst);
        for wait in first.into_iter().chain(rest) {
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .expect("every request is answered")
                .unwrap();
        }
        // The first window: the probe, then its one filesystem. The eight
        // that queued meanwhile: one more, not four.
        assert_eq!(fs.sync_fs_calls.lock().unwrap().len(), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_flush_fails_every_request_in_the_window_with_its_kind() {
        let fs = Arc::new(CountingFs {
            whole: true,
            fail: Some(ErrorKind::Space),
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG);
        let members = window.join(3);
        let waits: Vec<_> = (0..3).map(|i| members[i].park(data(i), 1)).collect();
        for (i, wait) in waits.into_iter().enumerate() {
            let err = wait
                .await
                .expect_err("nothing in a failed window is durable");
            assert_eq!(err.kind(), ErrorKind::Space);
            assert_eq!(err.path(), Some(&vp(&format!("/a/f{i}"))));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_a_whole_filesystem_flush_every_path_is_synced_and_nothing_is_stated() {
        let fs = Arc::new(CountingFs::default());
        let window = SyncWindow::spawn_with(fs.clone(), LONG);
        let members = window.join(40);
        let waits: Vec<_> = (0..40)
            .map(|i| {
                members[i].park(
                    if i % 2 == 0 {
                        data(i)
                    } else {
                        SyncTarget::Entry(vp("/a"))
                    },
                    1,
                )
            })
            .collect();
        for wait in waits {
            wait.await.unwrap();
        }
        assert_eq!(fs.sync_calls.load(Ordering::SeqCst), 40);
        assert!(fs.sync_fs_calls.lock().unwrap().is_empty());

        let failing = Arc::new(CountingFs {
            fail: Some(ErrorKind::Fatal),
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(failing, LONG);
        let members = window.join(1);
        assert_eq!(
            members[0].park(data(0), 1).await.unwrap_err().kind(),
            ErrorKind::Fatal
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiter_that_stops_listening_does_not_upset_the_count() {
        let fs = Arc::new(CountingFs {
            whole: true,
            ..CountingFs::default()
        });
        let window = SyncWindow::spawn_with(fs.clone(), LONG);
        let mut members = window.join(3);
        // Member 2 parks, gives up (its job was cancelled) and leaves
        // while still in the window.
        drop(members[2].park(data(2), 1));
        drop(members.pop());
        // Member 0 parks; member 1 is still running, so nothing flushes.
        let a = members[0].park(data(0), 1);
        // Member 1 parks: now everybody still running is waiting.
        let b = members[1].park(data(1), 1);
        for wait in [a, b] {
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .expect("the window must flush once every remaining member waits")
                .unwrap();
        }
        // And they can park again, in a new window.
        let a = members[0].park(SyncTarget::Entry(vp("/a")), 0);
        let b = members[1].park(SyncTarget::Entry(vp("/a")), 0);
        for wait in [a, b] {
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .unwrap()
                .unwrap();
        }
    }
}
