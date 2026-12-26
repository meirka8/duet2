// SPDX-License-Identifier: MIT
//! I/O errors and mid-transfer disconnects, at every backend call.
//!
//! [`FaultFs`] wraps the real `LocalFs` and numbers every call the
//! executor makes through the `FileSystem` trait -- each `stat`, `rename`,
//! `set_meta`, `sync`, each chunk read from or written to a stream, each
//! commit. A job is first run clean to learn how many calls it makes, and
//! then run again once per call with a fault injected at exactly that
//! call:
//!
//! - **one I/O error** (`EIO`): that call fails, everything after works;
//! - **the device goes away**: that call and every later one fail, as
//!   after a pulled USB drive or a dropped mount, until it is plugged
//!   back in and the failed part of the job is re-run;
//! - **a transient disconnect**: a short burst of retryable failures, as
//!   from a network blip, after which the job must simply complete.
//!
//! A copy that fails "mid-transfer" is the adversarial version: the
//! backend has already written part of the file where it was told to
//! before it reports the error, and leaves that debris behind.
//!
//! This tier drives the executor through its public seam with injected
//! results. `privileged::` drives the same cases with errors that come out
//! of the kernel (`dm-flakey`, a detached device).
//!
//! The sweeps run under the default batched durability. `FaultFs` has no
//! whole-filesystem flush there, so the sync window falls back to one
//! numbered `sync` per staged file and one per *distinct* directory a
//! window renamed into. How many of the latter a run makes depends on how
//! its windows happened to be cut, so "call number k" can name a different
//! call from one run to the next, and a late k may not be reached at all;
//! the checks below hold whichever call fails, and a sweep run whose fault
//! never fired is not held to "the device vanished". The window's own
//! flush failing is tested separately ([`FaultFs::with_flush_faults`]).

use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};

use async_trait::async_trait;
use duet_ops::{
    AnchorRole, ExecutionControl, JobEvent, JobId, JobReport, Journal, Plan, Step, execute,
    plan_from_report,
};
use duet_types::{Caps, MetaPatch, Metadata, Result as VfsResult, VPath, VfsError};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CommitOutcome, CopyOutcome, DirEntry, FileSystem,
    ListOpts, LocalFs, Mode, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle, VolumeStats,
    WriteOpts,
};
use futures_util::stream::BoxStream;
use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};

use crate::harness::{JOB, RESUME_JOB, World, block_on, run_job};
use crate::model::{
    StepStatus, Tree, check_finished, check_interrupted, check_no_content_lost, is_partial, real,
};
use crate::scenarios::{self, Scenario};

/// What goes wrong, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    None,
    /// Call number `at` fails once with `EIO`.
    ErrorAt {
        at: u64,
    },
    /// Call number `from` and every call after it fail (`EIO`), until
    /// [`FaultFs::reconnect`].
    GoneFrom {
        from: u64,
    },
    /// Calls `from .. from + len` fail with a retryable error
    /// (`ECONNRESET`), then service resumes by itself.
    BlipAt {
        from: u64,
        len: u64,
    },
}

struct Shared {
    calls: AtomicU64,
    fault: Fault,
    reconnected: AtomicBool,
    /// Some call has failed.
    fired: AtomicBool,
    /// `sync` calls on a directory: the window's entry flushes, whose
    /// number depends on how windows were cut.
    dir_syncs: AtomicU64,
}

impl Shared {
    /// Numbers this call and decides its fate.
    fn gate(&self) -> Result<(), std::io::Error> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let (fails, errno) = match self.fault {
            Fault::None => (false, 0),
            Fault::ErrorAt { at } => (n == at, 5), // EIO
            Fault::GoneFrom { from } => (n >= from && !self.reconnected.load(Ordering::SeqCst), 5),
            Fault::BlipAt { from, len } => (n >= from && n < from + len, 104), // ECONNRESET
        };
        if fails {
            self.fired.store(true, Ordering::SeqCst);
            Err(std::io::Error::from_raw_os_error(errno))
        } else {
            Ok(())
        }
    }

    fn vfs_gate(&self, path: &VPath) -> VfsResult<()> {
        self.gate()
            .map_err(|e| Box::new(VfsError::from_io(e).with_path(path.clone())))
    }
}

/// What the sweeps run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drive {
    Plain,
    /// Refuses accelerated copies, so the executor streams every file through
    /// `open_read` / `open_write` -- which is where a transfer can fail between
    /// two chunks.
    Buffered,
    /// May miss a name made through another mount, as a server's mount: a move
    /// from it makes a mark in the source's folder too
    /// (`executor::one_folder`).
    Remembers,
    /// An entry there is only a name. (After a failure nothing is replaced on
    /// the others, in no other run of the test either.)
    Names,
    /// The same, and it swaps two entries in one call, where the filesystem below
    /// does.
    Swaps,
}

/// `LocalFs` with faults.
pub struct FaultFs {
    shared: Arc<Shared>,
    drive: Drive,
    /// The drive has one, so that what failed once shows for good.
    has_a_journal: bool,
    /// `Some`: this backend has a whole-filesystem flush (`LocalFs`'s),
    /// and its first `failing` calls fail with `errno`. `None`: it has
    /// none, as for the sweeps.
    flush_faults: Option<FlushFaults>,
}

struct FlushFaults {
    failing: u64,
    errno: i32,
    calls: AtomicU64,
}

impl FaultFs {
    pub fn new(fault: Fault, drive: Drive) -> Arc<FaultFs> {
        Arc::new(FaultFs {
            shared: Arc::new(Shared {
                calls: AtomicU64::new(0),
                fault,
                reconnected: AtomicBool::new(false),
                fired: AtomicBool::new(false),
                dir_syncs: AtomicU64::new(0),
            }),
            drive,
            has_a_journal: true,
            flush_faults: None,
        })
    }

    /// A healthy backend whose whole-filesystem flush fails its first
    /// `failing` times with `errno`.
    pub fn with_flush_faults(failing: u64, errno: i32) -> Arc<FaultFs> {
        Arc::new(FaultFs {
            shared: Arc::new(Shared {
                calls: AtomicU64::new(0),
                fault: Fault::None,
                reconnected: AtomicBool::new(false),
                fired: AtomicBool::new(false),
                dir_syncs: AtomicU64::new(0),
            }),
            drive: Drive::Plain,
            has_a_journal: true,
            flush_faults: Some(FlushFaults {
                failing,
                errno,
                calls: AtomicU64::new(0),
            }),
        })
    }

    /// How many whole-filesystem flushes were asked for.
    pub fn flushes(&self) -> u64 {
        self.flush_faults
            .as_ref()
            .map_or(0, |faults| faults.calls.load(Ordering::SeqCst))
    }

    /// Calls every run of the fixture makes whichever way its windows are
    /// cut: all but the directory syncs.
    pub fn fixed_calls(&self) -> u64 {
        self.calls() - self.shared.dir_syncs.load(Ordering::SeqCst)
    }

    /// Whether the fault was injected at all in this run.
    pub fn fired(&self) -> bool {
        self.shared.fired.load(Ordering::SeqCst)
    }

    pub fn calls(&self) -> u64 {
        self.shared.calls.load(Ordering::SeqCst)
    }

    /// The device is back.
    pub fn reconnect(&self) {
        self.shared.reconnected.store(true, Ordering::SeqCst);
    }
}

struct FaultyReader {
    inner: Box<dyn AsyncReadSeek>,
    shared: Arc<Shared>,
}

impl AsyncRead for FaultyReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if let Err(e) = self.shared.gate() {
            return Poll::Ready(Err(e));
        }
        Pin::new(&mut *self.inner).poll_read(cx, buf)
    }
}

impl AsyncSeek for FaultyReader {
    fn start_seek(mut self: Pin<&mut Self>, position: std::io::SeekFrom) -> std::io::Result<()> {
        Pin::new(&mut *self.inner).start_seek(position)
    }
    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
        Pin::new(&mut *self.inner).poll_complete(cx)
    }
}

/// A held descriptor whose `fdatasync` is a numbered, faultable call.
struct FaultyHandle {
    inner: Box<dyn SyncHandle>,
    shared: Arc<Shared>,
    path: VPath,
}

impl SyncHandle for FaultyHandle {
    fn start_writeback(&self) {
        self.inner.start_writeback();
    }
    fn sync_data(&self) -> VfsResult<()> {
        self.shared.vfs_gate(&self.path)?;
        self.inner.sync_data()
    }
}

struct FaultyWriter {
    inner: Box<dyn AsyncWriteCommit>,
    shared: Arc<Shared>,
    path: VPath,
}

impl AsyncWrite for FaultyWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if let Err(e) = self.shared.gate() {
            return Poll::Ready(Err(e));
        }
        Pin::new(&mut *self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

#[async_trait]
impl AsyncWriteCommit for FaultyWriter {
    async fn commit(self: Box<Self>) -> VfsResult<CommitOutcome> {
        let this = *self;
        if let Err(e) = this.shared.vfs_gate(&this.path) {
            // A commit that fails has published nothing; like the real
            // backend's own failed publish, it does not leave its staging
            // file behind when it can help it.
            let _ = this.inner.abort().await;
            return Err(e);
        }
        this.inner.commit().await
    }
    async fn abort(self: Box<Self>) -> VfsResult<()> {
        let this = *self;
        // Cleanup is a call like any other: on a device that is gone it
        // fails too, and the staging file stays where it is.
        this.shared.vfs_gate(&this.path)?;
        this.inner.abort().await
    }
}

#[async_trait]
impl FileSystem for FaultFs {
    fn scheme(&self) -> &'static str {
        LocalFs.scheme()
    }
    fn caps(&self) -> Caps {
        LocalFs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, VfsResult<Vec<DirEntry>>> {
        LocalFs.read_dir(p, opts)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        self.shared.vfs_gate(p)?;
        LocalFs.stat(p, follow).await
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        self.shared.vfs_gate(p)?;
        Ok(Box::new(FaultyReader {
            inner: LocalFs.open_read(p).await?,
            shared: Arc::clone(&self.shared),
        }))
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        self.shared.vfs_gate(p)?;
        Ok(Box::new(FaultyWriter {
            inner: LocalFs.open_write(p, o).await?,
            shared: Arc::clone(&self.shared),
            path: p.clone(),
        }))
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        self.shared.vfs_gate(p)?;
        LocalFs.create_dir(p, mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        self.shared.vfs_gate(p)?;
        LocalFs.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        self.shared.vfs_gate(from)?;
        LocalFs.rename(from, to, flags).await
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        self.shared.vfs_gate(dest)?;
        LocalFs.link(source, dest).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        self.shared.vfs_gate(link_path)?;
        LocalFs.symlink(target, link_path).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
        self.shared.vfs_gate(p)?;
        LocalFs.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> VfsResult<BoxStream<'_, ChangeEvent>> {
        LocalFs.watch(p)
    }
    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> VfsResult<CopyOutcome> {
        if self.drive == Drive::Buffered {
            return Ok(CopyOutcome::Unsupported);
        }
        // Two numbered moments: before the transfer starts, and partway
        // through it.
        self.shared.vfs_gate(to)?;
        if let Err(e) = self.shared.vfs_gate(to) {
            // Mid-transfer: the backend has already written half the file
            // at the path it was given, and now reports the error without
            // tidying up -- a device that died has no chance to.
            if LocalFs.server_side_copy(from, to, &|_| false).await.is_ok() {
                let path = crate::model::real(to);
                let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                file.set_len(len / 2).unwrap();
            }
            return Err(e);
        }
        LocalFs.server_side_copy(from, to, on_progress).await
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        if std::fs::metadata(real(p)).is_ok_and(|m| m.is_dir()) {
            self.shared.dir_syncs.fetch_add(1, Ordering::SeqCst);
        }
        self.shared.vfs_gate(p)?;
        LocalFs.sync(p).await
    }
    // The held-descriptor path the window takes on `LocalFs`: opening the
    // handle and its `fdatasync` are numbered calls like any other.
    async fn sync_handle(&self, p: &VPath) -> VfsResult<Option<Box<dyn SyncHandle>>> {
        if self.flush_faults.is_some() {
            return LocalFs.sync_handle(p).await;
        }
        self.shared.vfs_gate(p)?;
        Ok(LocalFs
            .sync_handle(p)
            .await?
            .map(|inner| -> Box<dyn SyncHandle> {
                Box::new(FaultyHandle {
                    inner,
                    shared: Arc::clone(&self.shared),
                    path: p.clone(),
                })
            }))
    }
    fn sync_handles_supported(&self) -> bool {
        true
    }
    /// A device that is gone does not show what was written to it.
    async fn confirm_flushed(&self, p: &VPath) -> VfsResult<()> {
        self.shared.vfs_gate(p)
    }
    async fn sync_fs(&self, p: &VPath) -> VfsResult<SyncFsOutcome> {
        let Some(faults) = &self.flush_faults else {
            return Ok(SyncFsOutcome::Unsupported);
        };
        if faults.calls.fetch_add(1, Ordering::SeqCst) < faults.failing {
            return Err(Box::new(
                VfsError::from_io(std::io::Error::from_raw_os_error(faults.errno))
                    .with_path(p.clone()),
            ));
        }
        LocalFs.sync_fs(p).await
    }
    async fn entry_is_only_a_name(&self, _: &VPath) -> bool {
        matches!(self.drive, Drive::Names | Drive::Swaps)
    }
    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        self.drive == Drive::Swaps && LocalFs.exchange_replace_supported(p).await
    }
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        self.has_a_journal && LocalFs.journal_is_certain(p).await
    }
    /// (One mark, in the destination, is made anyway: this backend does not
    /// say that it can swap entries, as an ordinary drive does.)
    async fn may_miss_new_names(&self, _: &VPath) -> bool {
        self.drive == Drive::Remembers
    }
}

/// Runs `scenario` once against a `FaultFs`. Concurrency 1, so that "call
/// number k" names the same call on every run.
fn run_with(world: &World, scenario: &Scenario, fs: Arc<FaultFs>, job_id: u64) -> JobReport {
    run_job(
        fs,
        &world.state,
        job_id,
        scenario.kind,
        scenario.plan.clone(),
        1,
    )
}

/// How many backend calls a clean run of the scenario makes.
fn count_calls(
    new_world: fn() -> World,
    setup: &dyn Fn(&World) -> Scenario,
    drive: Drive,
) -> (u64, u64) {
    let world = new_world();
    let scenario = setup(&world);
    let before = world.capture();
    let fs = FaultFs::new(Fault::None, drive);
    let report = run_with(&world, &scenario, Arc::clone(&fs), JOB);
    forget_marks_times(&before, &scenario, drive);
    assert!(
        report.errors.is_empty() && report.skipped.is_empty(),
        "the fixture must run cleanly with no fault: {report:?}"
    );
    check_finished(&before, &scenario.plan, &world.capture()).expect("clean run");
    (fs.calls(), fs.fixed_calls())
}

/// A fault injected at call `k` below the calls every run makes must have
/// fired; only the tail a run may or may not reach can go uninjected.
#[track_caller]
fn assert_fired_if_reachable(fs: &FaultFs, k: u64, fixed: u64, context: &str) {
    assert!(
        fs.fired() || k >= fixed,
        "{context}: the fault never fired, although every run makes at least {fixed} calls"
    );
}

/// The invariant after a job that *finished* (it was not killed) with
/// some steps failed: every step the journal says succeeded is in effect,
/// every other step is in its before- or after-state, any leftover is a
/// marked partial holding a prefix of its source, and no content is gone.
#[track_caller]
fn check_after_fault(
    world: &World,
    scenario: &Scenario,
    before: &Tree,
    plan: &Plan,
    job_id: u64,
    context: &str,
) -> Tree {
    let after = world.capture();
    let statuses = world.statuses(plan, job_id);
    if let Err(why) = check_interrupted(before, plan, &statuses, &after) {
        panic!("{context}: illegal state after the fault:\n{why}\njournal: {statuses:?}");
    }
    if let Err(why) = check_no_content_lost(before, &after, &scenario.deletable) {
        panic!("{context}: {why}");
    }
    after
}

/// A job that reports no error and no skip claims to be done -- so it
/// must be: complete, with nothing left behind.
#[track_caller]
fn assert_clean_report_means_finished(
    report: &JobReport,
    before: &Tree,
    plan: &Plan,
    after: &Tree,
    context: &str,
) -> bool {
    if !report.errors.is_empty() || !report.skipped.is_empty() {
        return false;
    }
    if let Err(why) = check_finished(before, plan, after) {
        panic!("{context}: the job reported success but is not complete:\n{why}");
    }
    true
}

fn sweep_calls(calls: u64, each: impl Fn(u64) + Sync) {
    let next = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                loop {
                    let k = next.fetch_add(1, Ordering::SeqCst);
                    if k >= calls {
                        break;
                    }
                    each(k);
                }
            });
        }
    });
}

/// One `EIO`, at every call in turn.
fn single_io_error_sweep(
    new_world: fn() -> World,
    setup: impl Fn(&World) -> Scenario + Sync,
    drive: Drive,
) {
    let (calls, fixed) = count_calls(new_world, &setup, drive);
    assert!(calls > 0);
    sweep_calls(calls, |k| {
        let context = format!("EIO at backend call {k} of {calls}");
        let world = new_world();
        let scenario = setup(&world);
        let before = world.capture();
        let fs = FaultFs::new(Fault::ErrorAt { at: k }, drive);
        let report = run_with(&world, &scenario, Arc::clone(&fs), JOB);
        forget_marks_times(&before, &scenario, drive);
        assert_fired_if_reachable(&fs, k, fixed, &context);
        let after = check_after_fault(&world, &scenario, &before, &scenario.plan, JOB, &context);
        // One failed call never strands a scratch file: every cleanup
        // after it works.
        assert!(
            after.partials().is_empty(),
            "{context}: scratch files left behind: {:?}",
            after.partials()
        );
        if assert_clean_report_means_finished(&report, &before, &scenario.plan, &after, &context) {
            return;
        }
        // The user's "re-run failed" on the report, on a healthy backend.
        let rerun = plan_from_report(&scenario.plan, &report);
        let retry = scenario.with_plan(rerun.clone());
        let rerun_report = run_with(&world, &retry, FaultFs::new(Fault::None, drive), RESUME_JOB);
        let finished = world.capture();
        check_no_content_lost(&before, &finished, &scenario.deletable)
            .unwrap_or_else(|why| panic!("{context}: after re-run: {why}"));
        if rerun_report.errors.is_empty() && rerun_report.skipped.is_empty() {
            check_finished(&before, &scenario.plan, &finished).unwrap_or_else(|why| {
                panic!("{context}: the re-run reported success but the job is not complete:\n{why}")
            });
        }
    });
}

/// A mark that came and went in a source's folder gave that another time.
fn forget_marks_times(before: &Tree, scenario: &Scenario, drive: Drive) {
    let anchors = scenario.plan.anchors.iter();
    for anchor in anchors.filter(|a| drive == Drive::Remembers && a.role == AnchorRole::Source) {
        restore_time(before, &real(&anchor.path));
    }
}

fn restore_time(before: &Tree, folder: &Path) {
    let Some(crate::model::Node::Dir {
        mtime: Some((secs, nanos)),
        ..
    }) = before.get(folder)
    else {
        return;
    };
    let then = std::time::UNIX_EPOCH + std::time::Duration::new(*secs as u64, *nanos);
    let folder = std::fs::File::open(folder).unwrap();
    folder.set_modified(then).unwrap();
}

/// The device went away while the job looked whether it had one folder
/// twice (`executor::one_folder`): its empty mark is still there, and counts
/// as a scratch file. Fails if anything is in it.
fn remove_marks_left_behind(world: &World, before: &Tree) {
    for mark in world.capture().partials() {
        if mark.to_str().unwrap().ends_with("-duet-one-folder") {
            let _ = std::fs::remove_dir(mark.join("in"));
            std::fs::remove_dir(&mark).unwrap();
            restore_time(before, mark.parent().unwrap());
        }
    }
}

/// The device disappears at call k and stays gone until the job has
/// given up; then it comes back and the failed part is re-run.
fn device_gone_sweep(
    new_world: fn() -> World,
    setup: impl Fn(&World) -> Scenario + Sync,
    drive: Drive,
) {
    let (calls, fixed) = count_calls(new_world, &setup, drive);
    sweep_calls(calls, |k| {
        let context = format!("device gone from backend call {k} of {calls}");
        let world = new_world();
        let scenario = setup(&world);
        let before = world.capture();
        let fs = FaultFs::new(Fault::GoneFrom { from: k }, drive);
        let report = run_with(&world, &scenario, Arc::clone(&fs), JOB);
        forget_marks_times(&before, &scenario, drive);
        assert_fired_if_reachable(&fs, k, fixed, &context);
        if !fs.fired() {
            // This run made fewer calls than the clean one counted (its
            // windows were cut differently); the device never went away.
            check_after_fault(&world, &scenario, &before, &scenario.plan, JOB, &context);
            return;
        }
        assert!(
            !report.errors.is_empty(),
            "{context}: a job whose device vanished cannot report a clean finish: {report:?}"
        );
        remove_marks_left_behind(&world, &before);
        // With the device still gone: nothing lost, nothing half-made
        // under a real name. Scratch files may remain -- their cleanup
        // failed along with everything else -- but only marked ones.
        check_after_fault(&world, &scenario, &before, &scenario.plan, JOB, &context);

        fs.reconnect();
        let rerun = plan_from_report(&scenario.plan, &report);
        let retry = scenario.with_plan(rerun);
        let rerun_report = run_with(&world, &retry, fs, RESUME_JOB);
        let finished = world.capture();
        check_no_content_lost(&before, &finished, &scenario.deletable)
            .unwrap_or_else(|why| panic!("{context}: after reconnect and re-run: {why}"));
        if rerun_report.errors.is_empty() && rerun_report.skipped.is_empty() {
            // Complete -- apart from scratch files the dead device kept,
            // which are marked and which no real name points at.
            let mut expected = before.clone();
            expected.apply_all(&scenario.plan);
            let mut without_debris = finished.clone();
            without_debris.nodes.retain(|path, _| !is_partial(path));
            crate::model::compare(&expected, &without_debris).unwrap_or_else(|why| {
                panic!("{context}: the re-run reported success but the job is not complete:\n{why}")
            });
        }
    });
}

/// A burst of retryable failures starting at call k: the job must ride it
/// out and finish as if nothing had happened.
fn transient_disconnect_sweep(
    new_world: fn() -> World,
    setup: impl Fn(&World) -> Scenario + Sync,
    drive: Drive,
) {
    let (calls, fixed) = count_calls(new_world, &setup, drive);
    sweep_calls(calls, |k| {
        let context = format!("transient disconnect at backend call {k} of {calls}");
        let world = new_world();
        let scenario = setup(&world);
        let before = world.capture();
        let fs = FaultFs::new(Fault::BlipAt { from: k, len: 2 }, drive);
        let report = run_with(&world, &scenario, Arc::clone(&fs), JOB);
        forget_marks_times(&before, &scenario, drive);
        assert_fired_if_reachable(&fs, k, fixed, &context);
        let after = check_after_fault(&world, &scenario, &before, &scenario.plan, JOB, &context);
        assert!(
            after.partials().is_empty(),
            "{context}: scratch files left behind: {:?}",
            after.partials()
        );
        assert_clean_report_means_finished(&report, &before, &scenario.plan, &after, &context);
    });
}

fn copy(world: &World) -> Scenario {
    scenarios::copy_tree(world, true)
}

fn cross_device_move(world: &World) -> Scenario {
    scenarios::move_tree_across_devices(world, true)
}

/// A link that replaces an entry, with one call or that and all later ones
/// failing: at every one of them the old entry or the link has the name, and
/// whatever is left with a scratch name is what was replaced or the link, and is
/// named in the report if it can be seen that it is there.
#[test]
fn a_link_over_an_entry_survives_an_io_error_at_every_backend_call() {
    let mut fired = 0;
    for drive in [Drive::Names, Drive::Swaps] {
        for (symbolic, over_symlink) in [(false, false), (false, true), (true, false), (true, true)]
        {
            for for_good in [false, true] {
                for k in 0.. {
                    let context = format!("{drive:?} {symbolic} {over_symlink} {for_good} at {k}");
                    let world = World::new();
                    let scenario = scenarios::replacing(&world, symbolic, over_symlink, "");
                    let before = world.capture();
                    let fault = match for_good {
                        true => Fault::GoneFrom { from: k },
                        false => Fault::ErrorAt { at: k },
                    };
                    let fs = FaultFs::new(fault, drive);
                    let report = run_with(&world, &scenario, Arc::clone(&fs), JOB);
                    if !fs.fired() {
                        assert!(report.errors.is_empty(), "{context}: {report:?}");
                        break;
                    }
                    fired += 1;
                    remove_marks_left_behind(&world, &before);
                    let plan = &scenario.plan;
                    let after = check_after_fault(&world, &scenario, &before, plan, JOB, &context);
                    let dest = world.root.join("dst/a.link");
                    assert!(after.get(&dest).is_some(), "{context}: {report:?}");
                    for partial in after.partials() {
                        let name = partial.file_name().unwrap().to_str().unwrap();
                        let named = report.errors.iter().any(|e| e.message.contains(name));
                        assert!(for_good || named, "{context}: {report:?}");
                    }
                    assert_clean_report_means_finished(&report, &before, plan, &after, &context);
                }
            }
        }
    }
    assert!(fired > 100, "{fired}");
}

#[test]
fn copy_survives_an_io_error_at_every_backend_call() {
    single_io_error_sweep(World::new, copy, Drive::Plain);
}

#[test]
fn buffered_copy_survives_an_io_error_at_every_backend_call() {
    single_io_error_sweep(World::new, copy, Drive::Buffered);
}

#[test]
fn cross_device_move_survives_an_io_error_at_every_backend_call() {
    single_io_error_sweep(World::with_second_device, cross_device_move, Drive::Plain);
}

#[test]
fn buffered_cross_device_move_survives_an_io_error_at_every_backend_call() {
    single_io_error_sweep(
        World::with_second_device,
        cross_device_move,
        Drive::Buffered,
    );
}

#[test]
fn same_device_move_survives_an_io_error_at_every_backend_call() {
    single_io_error_sweep(World::new, scenarios::move_tree_same_device, Drive::Plain);
}

#[test]
fn permanent_delete_survives_an_io_error_at_every_backend_call() {
    single_io_error_sweep(World::new, scenarios::delete_tree, Drive::Plain);
}

#[test]
fn delete_to_trash_survives_an_io_error_at_every_backend_call() {
    single_io_error_sweep(World::new, scenarios::trash_tree, Drive::Plain);
}

#[test]
fn copy_survives_the_device_disappearing_at_every_backend_call() {
    device_gone_sweep(World::new, copy, Drive::Plain);
}

#[test]
fn buffered_copy_survives_the_device_disappearing_mid_transfer() {
    device_gone_sweep(World::new, copy, Drive::Buffered);
}

#[test]
fn cross_device_move_survives_the_device_disappearing_at_every_backend_call() {
    device_gone_sweep(World::with_second_device, cross_device_move, Drive::Plain);
}

#[test]
fn buffered_cross_device_move_survives_the_device_disappearing_mid_transfer() {
    device_gone_sweep(
        World::with_second_device,
        cross_device_move,
        Drive::Buffered,
    );
}

#[test]
fn delete_to_trash_survives_the_device_disappearing_at_every_backend_call() {
    device_gone_sweep(World::new, scenarios::trash_tree, Drive::Plain);
}

#[test]
fn copy_rides_out_a_transient_disconnect_at_every_backend_call() {
    transient_disconnect_sweep(World::new, copy, Drive::Plain);
}

#[test]
fn buffered_copy_rides_out_a_transient_disconnect_mid_transfer() {
    transient_disconnect_sweep(World::new, copy, Drive::Buffered);
}

#[test]
fn cross_device_move_rides_out_a_transient_disconnect_at_every_backend_call() {
    transient_disconnect_sweep(World::with_second_device, cross_device_move, Drive::Plain);
}

#[test]
fn buffered_cross_device_move_rides_out_a_transient_disconnect_mid_transfer() {
    transient_disconnect_sweep(
        World::with_second_device,
        cross_device_move,
        Drive::Buffered,
    );
}

/// Also at the calls about the mark in the source's folder.
#[test]
fn a_move_from_a_server_survives_an_io_error_at_every_backend_call() {
    single_io_error_sweep(
        World::with_second_device,
        cross_device_move,
        Drive::Remembers,
    );
}

#[test]
fn a_move_from_a_server_survives_its_disappearing_at_every_backend_call() {
    device_gone_sweep(
        World::with_second_device,
        cross_device_move,
        Drive::Remembers,
    );
}

#[test]
fn a_move_from_a_server_rides_out_a_transient_disconnect_at_every_backend_call() {
    transient_disconnect_sweep(
        World::with_second_device,
        cross_device_move,
        Drive::Remembers,
    );
}

// ------------------------------------------- the sync window's flush fails

/// The indices and destinations of the plan's copies.
fn copies(plan: &Plan) -> Vec<(usize, std::path::PathBuf)> {
    plan.steps
        .iter()
        .enumerate()
        .filter_map(|(i, step)| match step {
            Step::CopyFile { dest, .. } | Step::Reflink { dest, .. } => Some((i, real(dest))),
            _ => None,
        })
        .collect()
}

/// `syncfs` reports that writeback failed (`EIO`) for every window: no
/// copy may be published, none may be journaled as having succeeded, and
/// no staged file may stay behind. Then the device is healthy again and
/// the user re-runs what failed.
#[test]
fn a_failed_window_flush_publishes_nothing_and_journals_no_success() {
    let world = World::new();
    let scenario = copy(&world);
    let before = world.capture();
    let copies = copies(&scenario.plan);
    assert!(copies.len() > 1, "the fixture must copy several files");

    let fs = FaultFs::with_flush_faults(u64::MAX, 5); // EIO
    let report = run_job(
        Arc::clone(&fs) as Arc<dyn FileSystem>,
        &world.state,
        JOB,
        scenario.kind,
        scenario.plan.clone(),
        4,
    );
    assert!(
        fs.flushes() >= 1,
        "the copies never reached the sync window"
    );
    let after = check_after_fault(
        &world,
        &scenario,
        &before,
        &scenario.plan,
        JOB,
        "every flush fails",
    );
    assert!(
        after.partials().is_empty(),
        "a failed flush must remove every staged file in its window: {:?}",
        after.partials()
    );
    let statuses = world.statuses(&scenario.plan, JOB);
    for (i, dest) in &copies {
        assert!(
            report.errors.iter().any(|e| e.step_index as usize == *i),
            "copy step {i} was not reported failed: {report:?}"
        );
        assert!(
            !matches!(statuses[*i], StepStatus::Succeeded),
            "copy step {i} was journaled as succeeded although nothing was durable"
        );
        assert!(
            after.get(dest).is_none(),
            "{} was published although its content was never made durable",
            dest.display()
        );
    }

    let rerun = plan_from_report(&scenario.plan, &report);
    let rerun_report = run_job(
        Arc::new(LocalFs),
        &world.state,
        RESUME_JOB,
        scenario.kind,
        rerun,
        4,
    );
    // The links were made, and reported because their flush failed too: the
    // re-run finds them there.
    let links = scenario.plan.steps.iter().filter_map(|step| match step {
        Step::Symlink { link_path, .. } => Some(link_path),
        _ => None,
    });
    let links: Vec<_> = links.collect();
    assert!(
        rerun_report.errors.is_empty()
            && rerun_report
                .skipped
                .iter()
                .all(|s| links.contains(&&s.path)),
        "{rerun_report:?}"
    );
    check_finished(&before, &scenario.plan, &world.capture())
        .unwrap_or_else(|why| panic!("after the re-run: {why}"));
}

/// `syncfs` reports `ENOSPC` once: delayed allocation found no room at
/// writeback. The job pauses for space like any other `ENOSPC`, the copies
/// in the failed window are staged again on resume, and the job finishes
/// clean with nothing left behind.
#[test]
fn enospc_at_the_window_flush_pauses_the_job_and_the_resume_redoes_the_window() {
    let world = World::new();
    let scenario = copy(&world);
    let before = world.capture();
    let fs = FaultFs::with_flush_faults(1, 28); // ENOSPC
    let journal = Journal::open(JobId(JOB), &world.state).expect("open journal");
    let (report, pauses) = block_on(async {
        let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let resumer = control.clone();
        // The user frees space and presses resume as soon as asked.
        let listener = tokio::spawn(async move {
            let mut pauses = 0;
            while let Some(event) = rx.recv().await {
                if matches!(event, JobEvent::QueuePausedForSpace { .. }) {
                    pauses += 1;
                    resumer.resume();
                }
            }
            pauses
        });
        let report = execute(
            Arc::clone(&fs) as Arc<dyn FileSystem>,
            JobId(JOB),
            scenario.kind,
            scenario.plan.clone(),
            journal,
            4,
            events,
            control,
            None,
        )
        .await;
        (report, listener.await.unwrap())
    });
    assert!(pauses >= 1, "ENOSPC at the flush must pause the job");
    assert!(
        fs.flushes() >= 2,
        "the failed window was never flushed again"
    );
    assert!(
        report.errors.is_empty() && report.skipped.is_empty(),
        "{report:?}"
    );
    check_finished(&before, &scenario.plan, &world.capture())
        .unwrap_or_else(|why| panic!("after resuming: {why}"));
}
