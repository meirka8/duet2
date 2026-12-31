// SPDX-License-Identifier: MIT
//! The crash harness: a throwaway world to run a job in, a child process
//! to run it and die in, and the same recovery path the product uses.
//!
//! # How a kill is injected
//!
//! The parent test builds a fixture and a `Plan`, writes both into a
//! [`ChildSpec`], and re-executes this very test binary with
//! [`CHILD_ENV`] pointing at the spec and `DUET_FAILPOINT` naming a crash
//! point. The child ([`child_main`], reached through the
//! `child_process_entry` test) runs the plan through the real
//! [`duet_ops::execute`] against the real [`LocalFs`] and, on reaching the
//! crash point, sends itself `SIGKILL` (`duet_vfs::failpoint`). The parent
//! then inspects what the kernel kept: the tree, and the journal.
//!
//! Nothing in the child is simulated. The kill is a real signal, the files
//! are real files, and no destructor, flush or `Drop` runs in between.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use duet_ops::{
    ExecutionControl, Interrupted, JobEvent, JobId, JobKind, JobReport, Journal, JournalReader,
    Plan, RecoveryReport, ResumePlan, execute,
};
use duet_types::{Caps, MetaPatch, Metadata, Result as VfsResult, UnixPathBuf, VPath, VfsError};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, ConfineRoot, ContentTraits, CopyOutcome,
    DeviceIdentity, DirEntry, FileIdentity, FileSystem, ListOpts, LocalFs, Mode, RemoveKind,
    RenameFlags, SyncFsOutcome, SyncHandle, VolumeStats, WriteOpts, Writers,
};
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::model::{StepStatus, Tree, read_journal, step_statuses};

pub const CHILD_ENV: &str = "DUET_DATA_SAFETY_CHILD";
pub const FAILPOINT_ENV: &str = "DUET_FAILPOINT";

/// The job id every interrupted job in the suite runs under; resumes get
/// [`RESUME_JOB`].
pub const JOB: u64 = 1;
pub const RESUME_JOB: u64 = 2;

pub fn vp(path: &Path) -> VPath {
    VPath::local(UnixPathBuf::new(path.to_str().expect("utf-8 test path")).expect("absolute"))
}

/// Where the journal of a report that a test made up is not.
pub fn no_journals() -> &'static Path {
    Path::new("/there are no journals here")
}

/// Deterministic, incompressible-looking bytes: the same `(seed, len)`
/// always yields the same content, and different seeds never collide, so
/// "which file's bytes are these" always has an answer.
pub fn pattern(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

pub fn write_file(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

/// Pins an entry's mtime to a fixed instant, so that "the copy carries the
/// source's mtime" is a comparison against a known value and not against
/// whenever the fixture happened to be built.
pub fn set_mtime(path: &Path, secs: u64) {
    let file = std::fs::File::open(path).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// A temporary directory guaranteed to be on a different `st_dev` than
/// `other`, for cross-device moves. Fails loudly rather than skipping: a
/// data-safety run that quietly drops its cross-device half has not run.
pub fn tempdir_on_another_device(other: &Path) -> TempDir {
    use std::os::unix::fs::MetadataExt;
    let other_dev = std::fs::metadata(other).unwrap().dev();
    let candidates = [
        PathBuf::from("/dev/shm"),
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")),
        PathBuf::from("/var/tmp"),
        std::env::temp_dir(),
    ];
    for candidate in &candidates {
        let Ok(meta) = std::fs::metadata(candidate) else {
            continue;
        };
        if meta.dev() == other_dev {
            continue;
        }
        if let Ok(dir) = tempfile::Builder::new()
            .prefix("duet-data-safety-")
            .tempdir_in(candidate)
        {
            return dir;
        }
    }
    panic!(
        "no writable directory on a filesystem other than {}'s was found among {candidates:?}; \
         the cross-device data-safety cases cannot run on this machine",
        other.display()
    );
}

/// A scratch world: `root` is where the job's files live (and what gets
/// snapshotted), `state` holds the journal, and `far` -- when asked for --
/// is a second root on another device.
pub struct World {
    _tmp: TempDir,
    _far_tmp: Option<TempDir>,
    pub root: PathBuf,
    pub far: Option<PathBuf>,
    pub state: PathBuf,
}

impl World {
    pub fn new() -> World {
        let tmp = tempfile::Builder::new()
            .prefix("duet-data-safety-")
            .tempdir()
            .unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("world");
        let state = base.join("state");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        World {
            _tmp: tmp,
            _far_tmp: None,
            root,
            far: None,
            state,
        }
    }

    pub fn with_second_device() -> World {
        let mut world = World::new();
        let far_tmp = tempdir_on_another_device(&world.root);
        let far = far_tmp.path().canonicalize().unwrap().join("world");
        std::fs::create_dir_all(&far).unwrap();
        world.far = Some(far);
        world._far_tmp = Some(far_tmp);
        world
    }

    /// `far`: a folder to make on another device.
    pub fn with_far(far: PathBuf) -> World {
        use std::os::unix::fs::MetadataExt;
        let mut world = World::new();
        std::fs::create_dir_all(&far).unwrap();
        let dev = |path: &Path| std::fs::metadata(path).unwrap().dev();
        assert_ne!(dev(&far), dev(&world.root), "{far:?}");
        world.far = Some(far);
        world
    }

    pub fn far(&self) -> &Path {
        self.far.as_deref().expect("world has no second device")
    }

    pub fn roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.root.clone()];
        roots.extend(self.far.clone());
        roots
    }

    pub fn capture(&self) -> Tree {
        Tree::capture(&self.roots())
    }

    pub fn statuses(&self, plan: &Plan, job_id: u64) -> Vec<StepStatus> {
        step_statuses(plan, &read_journal(&self.state, job_id))
    }

    /// The product's own recovery scan, narrowed to one job.
    pub fn scan(&self, job_id: u64) -> Option<RecoveryReport> {
        JournalReader::scan(&self.state)
            .expect("a journal left by a SIGKILL must always scan")
            .into_iter()
            .find(|report| report.job_id == JobId(job_id))
    }
}

/// Which `FileSystem` the child runs the plan against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backend {
    /// The real `LocalFs`: reflink / `copy_file_range` / sparse buffered.
    Local,
    /// `LocalFs` with `server_side_copy` reporting `Unsupported`, forcing
    /// the executor's own buffered `open_read`/`open_write` fallback -- the
    /// path every non-accelerating backend (archives, remotes) will take.
    Buffered,
    /// `LocalFs` with a drive mounted at every `duet-mnt` folder, doing
    /// what [`crate::unmount::Device`] says.
    Device(crate::unmount::Device),
    /// `LocalFs` with a drive that keeps no journal at every `duet-drive`
    /// folder ([`crate::drives::DriveFs`]).
    Drive(crate::drives::Drive),
    /// `LocalFs` that ignores case below every `nocase` folder, like a
    /// vfat or exFAT stick ([`crate::same_name::FoldCaseFs`]).
    FoldCase,
    /// `LocalFs` where another program links the copy itself onto its
    /// destination just before it is swapped in ([`Interloper`]).
    Interloper,
    /// `Buffered` on a drive like FAT: no whole flush, and an entry holds
    /// its file's size. In a child with a crash point, the flush of a file
    /// under its final name fails -- so the job takes the copy away again.
    Stick,
    /// `LocalFs` with mounts `a` and `b` of two storages
    /// ([`crate::second_mount::TwoMounts`]).
    TwoMounts(crate::second_mount::Driver),
    /// The same on drives without a journal, one of which fails a call.
    FailingMounts(crate::second_mount::Drives),
}

impl Backend {
    pub fn fs(self) -> Arc<dyn FileSystem> {
        match self {
            Backend::Local => Arc::new(LocalFs),
            Backend::Buffered => Arc::new(BufferedOnly::default()),
            Backend::Stick => Arc::new(BufferedOnly {
                stick: true,
                ..BufferedOnly::default()
            }),
            Backend::Device(device) => Arc::new(crate::unmount::DeviceFs::new(device)),
            Backend::Drive(drive) => Arc::new(crate::drives::DriveFs::new(drive)),
            Backend::FoldCase => Arc::new(crate::same_name::FoldCaseFs::default()),
            Backend::Interloper => Arc::new(Interloper),
            Backend::TwoMounts(driver) => Arc::new(crate::second_mount::TwoMounts::of_two(driver)),
            Backend::FailingMounts(drives) => {
                Arc::new(crate::second_mount::TwoMounts::on_drives(drives))
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildSpec {
    pub plan: Plan,
    pub kind: JobKind,
    pub job_id: u64,
    pub state_dir: PathBuf,
    pub concurrency: usize,
    pub backend: Backend,
    /// Park instead of exiting once the job is done, so a parent that kills
    /// at an arbitrary instant always finds a process to kill.
    pub linger: bool,
}

/// How a child run ended.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ChildEnd {
    /// Died of `SIGKILL` -- its own (a crash point) or the parent's.
    Killed,
    /// Ran the job to the end and reported.
    Finished(JobReport),
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
}

/// A fresh runtime of the shape `execute` needs, for a test that drives
/// it itself.
pub fn build_runtime() -> tokio::runtime::Runtime {
    runtime()
}

/// Runs a future on a fresh multi-thread runtime -- the shape `execute`
/// needs (it uses `block_in_place`).
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    runtime().block_on(future)
}

/// Says on stderr where every thread is waiting if this is not dropped within
/// a minute: a test that hangs is killed from outside, and leaves nothing else
/// to go by.
pub struct Overdue(#[allow(dead_code)] std::sync::mpsc::Sender<()>);

impl Overdue {
    /// `what` is asked once the minute is over.
    pub fn watch(what: impl Fn() -> String + Send + 'static) -> Overdue {
        let (alive, gone) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            use std::sync::mpsc::RecvTimeoutError::Timeout;
            if gone.recv_timeout(Duration::from_secs(60)) == Err(Timeout) {
                eprintln!("still not done after a minute: {}", what());
                for thread in std::fs::read_dir("/proc/self/task").into_iter().flatten() {
                    let Ok(thread) = thread else { continue };
                    let read = |name| {
                        let text = std::fs::read_to_string(thread.path().join(name));
                        text.unwrap_or_default().trim().to_string()
                    };
                    let state = read("stat");
                    let state = state
                        .rsplit(')')
                        .next()
                        .and_then(|s| s.trim().chars().next());
                    let (name, at, call) = (read("comm"), read("wchan"), read("syscall"));
                    eprintln!("  {name}: {state:?}, in {at}, system call {call}");
                }
            }
        });
        Overdue(alive)
    }
}

/// What to do when a job waits because the drive says it is full.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WhenFull {
    /// Panic: nobody would ever wake it.
    Panic,
    /// Cancel the job, as a user can.
    Cancel,
}

/// Runs `plan` to completion in this process. Panics if the job pauses because
/// the drive is full.
pub fn run_job(
    fs: Arc<dyn FileSystem>,
    state_dir: &Path,
    job_id: u64,
    kind: JobKind,
    plan: Plan,
    concurrency: usize,
) -> JobReport {
    run_job_or(
        WhenFull::Panic,
        fs,
        state_dir,
        job_id,
        kind,
        plan,
        concurrency,
    )
}

/// As [`run_job`], but a job that waits for space is cancelled.
pub fn run_job_cancelled_when_full(
    fs: Arc<dyn FileSystem>,
    state_dir: &Path,
    kind: JobKind,
    plan: Plan,
) -> JobReport {
    run_job_or(WhenFull::Cancel, fs, state_dir, JOB, kind, plan, 4)
}

fn run_job_or(
    when_full: WhenFull,
    fs: Arc<dyn FileSystem>,
    state_dir: &Path,
    job_id: u64,
    kind: JobKind,
    plan: Plan,
    concurrency: usize,
) -> JobReport {
    let journal = Journal::create(JobId(job_id), state_dir).expect("make a journal");
    block_on(async move {
        let (events, mut told) = tokio::sync::mpsc::unbounded_channel();
        let last = Arc::new(std::sync::Mutex::new(String::new()));
        let seen = Arc::clone(&last);
        let _overdue =
            Overdue::watch(move || format!("job {job_id}, last heard: {}", seen.lock().unwrap()));
        let control = ExecutionControl::new();
        let job = execute(
            fs,
            JobId(job_id),
            kind,
            plan,
            journal,
            concurrency,
            events,
            control.clone(),
            None,
        );
        tokio::pin!(job);
        loop {
            tokio::select! {
                report = &mut job => return report,
                Some(event) = told.recv() => {
                    if let JobEvent::QueuePausedForSpace { path, shows_free, .. } = &event {
                        let told = format!("{path:?}, the drive shows {shows_free:?} bytes free");
                        assert!(
                            when_full == WhenFull::Cancel,
                            "job {job_id} waits for space, which nobody frees: {told}"
                        );
                        eprintln!("job {job_id} waited for space and is cancelled: {told}");
                        control.cancel();
                    }
                    // (Every 100 ms, whatever happens.)
                    if !matches!(event, JobEvent::Progress { .. }) {
                        *last.lock().unwrap() = format!("{event:?}").chars().take(300).collect();
                    }
                }
            }
        }
    })
}

/// The child half. A no-op in an ordinary test run (no [`CHILD_ENV`]);
/// otherwise never returns.
pub fn child_main() {
    let Some(spec_path) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let spec_path = PathBuf::from(spec_path);
    let spec: ChildSpec =
        serde_json::from_slice(&std::fs::read(&spec_path).expect("read child spec"))
            .expect("parse child spec");
    let report = run_job(
        spec.backend.fs(),
        &spec.state_dir,
        spec.job_id,
        spec.kind,
        spec.plan,
        spec.concurrency,
    );
    std::fs::write(
        spec_path.with_extension("report"),
        serde_json::to_vec(&report).unwrap(),
    )
    .unwrap();
    if spec.linger {
        loop {
            std::thread::park();
        }
    }
    std::process::exit(0);
}

/// A spawned child and where it writes.
pub struct Child {
    process: std::process::Child,
    spec_path: PathBuf,
}

/// How long any single child may take before the harness declares it hung.
/// Generous: the slowest legitimate child copies a few tens of MiB.
const CHILD_TIMEOUT: Duration = Duration::from_secs(120);

impl Child {
    pub fn spawn(world: &World, spec: &ChildSpec, failpoint: Option<&str>) -> Child {
        Child::spawn_holding(world, spec, failpoint, None)
    }

    /// [`Child::spawn`], with the failpoint *holding* the child instead of
    /// killing it when `hold` names a directory (`duet_vfs::failpoint`'s
    /// `DUET_FAILPOINT_HOLD`).
    pub fn spawn_holding(
        world: &World,
        spec: &ChildSpec,
        failpoint: Option<&str>,
        hold: Option<&Path>,
    ) -> Child {
        let hold = hold.map(|dir| ("DUET_FAILPOINT_HOLD", dir.as_os_str()));
        Child::start(world, spec, failpoint, hold)
    }

    fn start(
        world: &World,
        spec: &ChildSpec,
        failpoint: Option<&str>,
        instead_of_dying: Option<(&str, &std::ffi::OsStr)>,
    ) -> Child {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let spec_path = world.state.join(format!("child-{n}.spec"));
        std::fs::write(&spec_path, serde_json::to_vec(spec).unwrap()).unwrap();
        let stderr = std::fs::File::create(spec_path.with_extension("stderr")).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "child_process_entry",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, &spec_path)
            .env_remove(FAILPOINT_ENV)
            .env_remove("DUET_FAILPOINT_HOLD")
            .env_remove("DUET_FAILPOINT_PANIC")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        if let Some(failpoint) = failpoint {
            command.env(FAILPOINT_ENV, failpoint);
        }
        if let Some((name, value)) = instead_of_dying {
            command.env(name, value);
        }
        Child {
            process: command.spawn().expect("spawn the crash-test child"),
            spec_path,
        }
    }

    pub fn kill(&mut self) {
        self.process.kill().expect("SIGKILL the crash-test child");
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.spec_path.with_extension("stderr")).unwrap_or_default()
    }

    /// Waits for the child to end and classifies how. Anything other than
    /// "killed by SIGKILL" or "exited 0 with a report" is a harness
    /// failure and panics with the child's stderr.
    pub fn wait(mut self) -> ChildEnd {
        use std::os::unix::process::ExitStatusExt;
        let deadline = Instant::now() + CHILD_TIMEOUT;
        let status: ExitStatus = loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = self.process.kill();
                let _ = self.process.wait();
                panic!(
                    "crash-test child still running after {CHILD_TIMEOUT:?}\n{}",
                    self.stderr()
                );
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        if status.signal() == Some(9) {
            return ChildEnd::Killed;
        }
        if status.success() {
            let report = std::fs::read(self.spec_path.with_extension("report"))
                .expect("a child that exits 0 writes its report first");
            return ChildEnd::Finished(serde_json::from_slice(&report).unwrap());
        }
        panic!(
            "crash-test child ended with {status:?} (neither SIGKILL nor a clean exit)\n{}",
            self.stderr()
        );
    }
}

/// Runs `spec` in a child told to die at `failpoint`, and insists that it
/// did. A child that runs to the end means the crash point was never
/// reached -- the test would be asserting about a crash that did not
/// happen, so that is a failure, not a pass.
pub fn crash_at(world: &World, spec: &ChildSpec, failpoint: &str) {
    match Child::spawn(world, spec, Some(failpoint)).wait() {
        ChildEnd::Killed => {}
        ChildEnd::Finished(report) => panic!(
            "crash point {failpoint:?} was never reached: the job ran to completion ({report:?})"
        ),
    }
}

/// Runs `spec` in a child in which `failpoint` panics. The child ends its job.
#[track_caller]
pub fn panic_at(world: &World, spec: &ChildSpec, failpoint: &str) -> JobReport {
    let panics = Some(("DUET_FAILPOINT_PANIC", "1".as_ref()));
    let child = Child::start(world, spec, Some(failpoint), panics);
    let stderr = child.spec_path.with_extension("stderr");
    let ChildEnd::Finished(report) = child.wait() else {
        panic!("{failpoint:?} killed the child");
    };
    let said = std::fs::read_to_string(stderr).unwrap();
    let asked = format!("the test asked for it at {}", name_of(failpoint));
    assert!(
        said.contains(&asked),
        "{failpoint:?} was never reached: {report:?}"
    );
    report
}

fn name_of(failpoint: &str) -> &str {
    failpoint.split(['@', '#']).next().unwrap()
}

/// Runs `spec` in a child with no crash point; it must finish.
pub fn run_to_end(world: &World, spec: &ChildSpec) -> JobReport {
    match Child::spawn(world, spec, None).wait() {
        ChildEnd::Finished(report) => report,
        ChildEnd::Killed => panic!("a child with no crash point was killed"),
    }
}

/// What a resume did, for assertions.
pub struct Resumed {
    pub decision: ResumePlan,
    /// `None` when nothing was left to run.
    pub report: Option<JobReport>,
}

/// The product's resume, step for step (`duet-ui`'s recovery dialog does
/// exactly this through the queue): [`prepare_resume`], run what is left
/// as a fresh job, then close the interrupted job's journal.
pub fn resume(world: &World, backend: Backend, report: &RecoveryReport) -> Resumed {
    resume_in(&world.state, backend, report)
}

/// [`resume`], on a drive that may say it is full although it is not: the job
/// is cancelled then.
pub fn resume_until_full(world: &World, backend: Backend, report: &RecoveryReport) -> Resumed {
    resume_or(WhenFull::Cancel, &world.state, backend, report)
}

/// [`resume`], for a journal that lives somewhere other than a `World`'s
/// own state directory.
pub fn resume_in(state_dir: &Path, backend: Backend, report: &RecoveryReport) -> Resumed {
    resume_or(WhenFull::Panic, state_dir, backend, report)
}

fn resume_or(
    when_full: WhenFull,
    state_dir: &Path,
    backend: Backend,
    report: &RecoveryReport,
) -> Resumed {
    let fs = backend.fs();
    let interrupted = Interrupted::take(report.job_id, state_dir).expect("take the job");
    let decision = block_on(interrupted.prepare_resume(&*fs)).expect("prepare_resume");
    let job_report = if decision.plan.steps.is_empty() {
        None
    } else {
        Some(run_job_or(
            when_full,
            fs,
            state_dir,
            RESUME_JOB,
            report.kind,
            decision.plan.clone(),
            4,
        ))
    };
    interrupted
        .resolve("resumed by the data-safety suite")
        .expect("resolve the interrupted job's journal");
    Resumed {
        decision,
        report: job_report,
    }
}

/// The product's discard: remove the scratch files, close the journal.
pub fn discard(world: &World, backend: Backend, report: &RecoveryReport) {
    let fs = backend.fs();
    let interrupted = Interrupted::take(report.job_id, &world.state).expect("take the job");
    block_on(interrupted.discard_orphaned_partials(&*fs)).expect("discard_orphaned_partials");
    interrupted
        .resolve("discarded by the data-safety suite")
        .expect("resolve the interrupted job's journal");
}

/// After a resume or a discard, no journal may still ask for attention:
/// nothing dangling, nothing orphaned.
pub fn assert_nothing_left_to_recover(world: &World) {
    for report in JournalReader::scan(&world.state).unwrap() {
        assert!(
            report.incomplete_steps.is_empty() && report.orphaned_partials.is_empty(),
            "job {:?} still needs recovery after it was recovered: incomplete {:?}, partials {:?}",
            report.job_id,
            report.incomplete_steps,
            report.orphaned_partials
        );
    }
}

/// `LocalFs`, or its view for a job, that never accelerates a copy, as the
/// router is for a copy out of an archive: all else is done as there, the
/// flushes above all.
#[derive(Clone)]
pub struct BufferedOnly {
    fs: Arc<dyn FileSystem>,
    /// See [`Backend::Stick`]: none of the ways to flush but the plain one.
    pub stick: bool,
    /// `WriteOpts::flushed_later` of each file written.
    pub later: Arc<std::sync::Mutex<Vec<bool>>>,
    /// The drive keeps no times of birth.
    pub no_births: bool,
    /// The kernel copies after all.
    pub by_kernel: bool,
    /// Called before each file is copied; may block.
    pub before_copy: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for BufferedOnly {
    fn default() -> Self {
        BufferedOnly {
            fs: Arc::new(LocalFs),
            stick: false,
            later: Arc::default(),
            no_births: false,
            by_kernel: false,
            before_copy: None,
        }
    }
}

#[async_trait]
impl FileSystem for BufferedOnly {
    fn scheme(&self) -> &'static str {
        self.fs.scheme()
    }
    fn caps(&self) -> Caps {
        self.fs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        self.fs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, VfsResult<Vec<DirEntry>>> {
        self.fs.read_dir(p, opts)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        let mut meta = self.fs.stat(p, follow).await?;
        if self.no_births {
            meta.created = None;
        }
        Ok(meta)
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        self.fs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        self.fs.open_read(p).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        self.later.lock().unwrap().push(o.flushed_later);
        self.fs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        self.fs.create_dir(p, mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        self.fs.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        self.fs.rename(from, to, flags).await
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        self.fs.link(source, dest).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        self.fs.symlink(target, link_path).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
        self.fs.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> VfsResult<BoxStream<'_, ChangeEvent>> {
        self.fs.watch(p)
    }
    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> VfsResult<CopyOutcome> {
        if let Some(before_copy) = &self.before_copy {
            before_copy();
        }
        if self.by_kernel {
            return self.fs.server_side_copy(from, to, on_progress).await;
        }
        Ok(CopyOutcome::Unsupported)
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        let name = p.inner().file_name().unwrap_or_default();
        if self.stick
            && std::env::var_os("DUET_FAILPOINT").is_some()
            && name.ends_with(".bin")
            && !name.starts_with(".duet-partial-")
        {
            return Err(Box::new(VfsError::from_io(
                std::io::Error::from_raw_os_error(5),
            )));
        }
        self.fs.sync(p).await
    }
    async fn entry_is_only_a_name(&self, dir: &VPath) -> bool {
        if self.before_copy.is_some() {
            // (On whatever drive the test made.)
            return self.fs.entry_is_only_a_name(dir).await;
        }
        !self.stick
    }
    async fn sync_fs(&self, p: &VPath) -> VfsResult<SyncFsOutcome> {
        if self.stick {
            return Ok(SyncFsOutcome::Unsupported);
        }
        self.fs.sync_fs(p).await
    }
    async fn entry_identity(&self, p: &VPath) -> VfsResult<duet_vfs::EntryIdentity> {
        self.fs.entry_identity(p).await
    }
    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        self.fs.exchange_replace_supported(p).await
    }
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        self.fs.journal_is_certain(p).await
    }
    fn confined(&self, roots: &[ConfineRoot]) -> Option<Arc<dyn FileSystem>> {
        let fs = self.fs.confined(roots)?;
        Some(Arc::new(BufferedOnly { fs, ..self.clone() }))
    }
    fn content_traits(&self, p: &VPath) -> ContentTraits {
        self.fs.content_traits(p)
    }
    fn read_locality(&self, p: &VPath) -> Option<u64> {
        self.fs.read_locality(p)
    }
    async fn stat_fresh(&self, p: &VPath) -> VfsResult<Metadata> {
        self.fs.stat_fresh(p).await
    }
    async fn open_regular(&self, p: &VPath) -> VfsResult<Option<Box<dyn AsyncReadSeek>>> {
        self.fs.open_regular(p).await
    }
    async fn open_regular_with_metadata(
        &self,
        p: &VPath,
    ) -> VfsResult<Option<(Box<dyn AsyncReadSeek>, Metadata)>> {
        self.fs.open_regular_with_metadata(p).await
    }
    async fn hold_off_writers(&self, p: &VPath) -> VfsResult<Writers> {
        self.fs.hold_off_writers(p).await
    }
    async fn sync_published(&self, p: &VPath) -> VfsResult<()> {
        if !self.stick {
            return self.fs.sync_published(p).await;
        }
        self.sync(p).await?;
        self.sync(&p.parent().unwrap()).await
    }
    async fn confirm_flushed(&self, p: &VPath) -> VfsResult<()> {
        self.fs.confirm_flushed(p).await
    }
    async fn sync_handle(&self, p: &VPath) -> VfsResult<Option<Box<dyn SyncHandle>>> {
        if self.stick {
            return Ok(None);
        }
        self.fs.sync_handle(p).await
    }
    fn sync_handles_supported(&self) -> bool {
        !self.stick && self.fs.sync_handles_supported()
    }
    fn pending_writeback_bytes(&self) -> Option<u64> {
        self.fs.pending_writeback_bytes()
    }
    fn pending_writeback_upper_bound(&self) -> Option<u64> {
        self.fs.pending_writeback_upper_bound()
    }
    async fn device_of(&self, p: &VPath) -> VfsResult<DeviceIdentity> {
        self.fs.device_of(p).await
    }
    async fn file_identity(&self, p: &VPath) -> VfsResult<Option<FileIdentity>> {
        self.fs.file_identity(p).await
    }
    async fn numbers_are_lent(&self, p: &VPath) -> bool {
        self.fs.numbers_are_lent(p).await
    }
    async fn is_in_memory(&self, p: &VPath) -> bool {
        self.fs.is_in_memory(p).await
    }
    async fn may_miss_new_names(&self, p: &VPath) -> bool {
        self.fs.may_miss_new_names(p).await
    }
}

/// `LocalFs` where, just before a copy is swapped into its destination
/// (`RENAME_EXCHANGE`), another program puts a hard link to that very
/// copy there: what the swap takes out is then the job's own entry, and
/// the executor swaps it back and refuses the step. Under the job's own
/// turns this cannot happen; this is how a test reaches that path.
pub struct Interloper;

#[async_trait]
impl FileSystem for Interloper {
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
        LocalFs.stat(p, follow).await
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        LocalFs.open_read(p).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        LocalFs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        LocalFs.create_dir(p, mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        LocalFs.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if flags.contains(RenameFlags::EXCHANGE)
            && from.inner().as_str().contains(".duet-partial-")
            && !ONCE.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let from_real = std::path::Path::new(from.inner().as_str());
            let to_real = std::path::Path::new(to.inner().as_str());
            let aside = to_real.with_extension("interloper");
            std::fs::hard_link(from_real, &aside).expect("interloper: link the copy");
            std::fs::rename(&aside, to_real).expect("interloper: put it at the destination");
        }
        LocalFs.rename(from, to, flags).await
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        LocalFs.link(source, dest).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        LocalFs.symlink(target, link_path).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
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
        LocalFs.server_side_copy(from, to, on_progress).await
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        LocalFs.sync(p).await
    }
    async fn sync_fs(&self, p: &VPath) -> VfsResult<SyncFsOutcome> {
        LocalFs.sync_fs(p).await
    }
    async fn entry_identity(&self, p: &VPath) -> VfsResult<duet_vfs::EntryIdentity> {
        LocalFs.entry_identity(p).await
    }
    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        LocalFs.exchange_replace_supported(p).await
    }
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        LocalFs.journal_is_certain(p).await
    }
}
