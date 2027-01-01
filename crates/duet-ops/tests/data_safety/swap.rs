// SPDX-License-Identifier: MIT
//! A folder swapped for a symbolic link between planning and execution
//! (the symlink-swap guard: `duet_ops::Plan::roots`,
//! `duet_vfs::FileSystem::confined`).
//!
//! A job is planned from listings, and the folders between the folder a
//! source was listed in and the source were real folders then. If one of
//! them becomes a symlink to somewhere else before the step's system call
//! runs, a call made by full path follows it: F8 on `sub/x` in a branch
//! view deletes `/elsewhere/x`. Each test here swaps a folder at a chosen
//! moment -- before the job starts, or from inside the job through
//! [`SwapFs`] -- and checks that the step reaching through it fails and
//! that nothing outside the tree changed. Each first shows the swap doing
//! its damage when the guard is off, so the test cannot pass by accident.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use duet_ops::{
    CancelToken, DeleteMode, JobKind, JobReport, Plan, PlanOptions, plan_copy, plan_delete,
    plan_mkdir, plan_move,
};
use duet_types::{ErrorKind, MetaPatch, Metadata, Result as VfsResult, VPath};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    LocalFs, Mode, RemoveKind, RenameFlags, SyncFsOutcome, VolumeStats, WriteOpts,
};
use futures_util::stream::BoxStream;

use crate::harness::{JOB, World, block_on, run_job, vp, write_file};

/// Replaces `folder` with a symlink to `outside`; the folder itself is
/// kept as `<folder>.swapped`.
fn swap(folder: &Path, outside: &Path) {
    let mut kept = folder.as_os_str().to_owned();
    kept.push(".swapped");
    std::fs::rename(folder, PathBuf::from(kept)).unwrap();
    std::os::unix::fs::symlink(outside, folder).unwrap();
}

/// Every entry below `dir`, with each file's content: what "nothing
/// outside the tree changed" compares.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                stack.push(path.clone());
                out.push((path, None));
            } else {
                out.push((path.clone(), Some(std::fs::read(&path).unwrap_or_default())));
            }
        }
    }
    out.sort();
    out
}

/// The plan with its roots taken away: what every job did before the
/// guard (and a job from a journal written before `Plan::roots`). Nor does it know
/// which files it was planned for, or it would leave those outside alone too.
fn unguarded(mut plan: Plan) -> Plan {
    plan.roots.clear();
    crate::left_deletes::as_an_older_duet_wrote_it(plan)
}

/// The one step that failed, refused by the guard.
fn assert_refused(report: &JobReport) {
    assert!(
        !report.errors.is_empty(),
        "the step reaching through the swapped folder must fail: {report:?}"
    );
    for e in &report.errors {
        assert_eq!(e.kind, ErrorKind::Fatal, "{e:?}");
    }
    assert!(
        report.errors.iter().any(|e| e.message.contains("refused")),
        "{report:?}"
    );
}

/// A world with `src/sub/x` (and `dst/`) and, outside it, a folder with
/// its own `x`.
struct Swap {
    world: World,
    outside: tempfile::TempDir,
}

impl Swap {
    fn new() -> Swap {
        let world = World::new();
        write_file(&world.root.join("src/sub/x"), b"inside");
        std::fs::create_dir_all(world.root.join("dst")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        write_file(&outside.path().join("x"), b"outside");
        Swap { world, outside }
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.world.root.join(rel)
    }

    fn v(&self, rel: &str) -> VPath {
        vp(&self.at(rel))
    }

    fn run(&self, fs: Arc<dyn FileSystem>, kind: JobKind, plan: Plan) -> JobReport {
        run_job(fs, &self.world.state, JOB, kind, plan, 1)
    }
}

/// F8 on `sub/x` in a branch view of `src`, `sub` swapped before the job
/// runs: the delete is refused and the outside `x` survives.
#[test]
fn a_delete_below_a_folder_swapped_for_a_symlink_removes_nothing_outside() {
    let plan_for = |s: &Swap| {
        let mut plan = block_on(plan_delete(
            &LocalFs,
            &[s.v("src/sub/x")],
            DeleteMode::Permanent,
            PlanOptions::default(),
            &CancelToken::new(),
        ))
        .unwrap();
        plan.list_sources_from(&s.v("src"));
        plan
    };

    // Unguarded, the swap redirects the delete (the hole this closes).
    let s = Swap::new();
    let plan = plan_for(&s);
    swap(&s.at("src/sub"), s.outside.path());
    let report = s.run(
        Arc::new(LocalFs),
        JobKind::Delete { permanent: true },
        unguarded(plan),
    );
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(!s.outside.path().join("x").exists());

    let s = Swap::new();
    let plan = plan_for(&s);
    let before = snapshot(s.outside.path());
    swap(&s.at("src/sub"), s.outside.path());
    let report = s.run(Arc::new(LocalFs), JobKind::Delete { permanent: true }, plan);
    assert_refused(&report);
    assert_eq!(snapshot(s.outside.path()), before);
    assert_eq!(std::fs::read(s.at("src/sub.swapped/x")).unwrap(), b"inside");
}

/// F6 of `sub/x` from a branch view into `dst`, `sub` swapped before the
/// job runs: the rename is refused; nothing leaves the outside folder and
/// nothing arrives in `dst`.
#[test]
fn a_move_from_below_a_folder_swapped_for_a_symlink_takes_nothing_from_outside() {
    let plan_for = |s: &Swap| {
        let mut plan = block_on(plan_move(
            &LocalFs,
            &[s.v("src/sub/x")],
            &s.v("dst"),
            PlanOptions::default(),
            &CancelToken::new(),
        ))
        .unwrap();
        plan.list_sources_from(&s.v("src"));
        plan
    };

    let s = Swap::new();
    let plan = plan_for(&s);
    swap(&s.at("src/sub"), s.outside.path());
    let report = s.run(Arc::new(LocalFs), JobKind::Move, unguarded(plan));
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(std::fs::read(s.at("dst/x")).unwrap(), b"outside");

    let s = Swap::new();
    let plan = plan_for(&s);
    let before = snapshot(s.outside.path());
    swap(&s.at("src/sub"), s.outside.path());
    let report = s.run(Arc::new(LocalFs), JobKind::Move, plan);
    assert_refused(&report);
    assert_eq!(snapshot(s.outside.path()), before);
    assert!(!s.at("dst/x").exists());
    assert_eq!(std::fs::read(s.at("src/sub.swapped/x")).unwrap(), b"inside");
}

/// An ordinary F5 of a folder (no flat listing): a folder *inside* the
/// copied tree swapped before the job runs is not read through, so a
/// file from outside never lands in the destination under the tree's
/// name.
#[test]
fn a_copy_does_not_read_through_a_folder_of_its_tree_swapped_for_a_symlink() {
    let plan_for = |s: &Swap| {
        block_on(plan_copy(
            &LocalFs,
            &[s.v("src")],
            &s.v("dst"),
            PlanOptions::default(),
            &CancelToken::new(),
        ))
        .unwrap()
    };

    let s = Swap::new();
    let plan = plan_for(&s);
    swap(&s.at("src/sub"), s.outside.path());
    let report = s.run(Arc::new(LocalFs), JobKind::Copy, unguarded(plan));
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(std::fs::read(s.at("dst/src/sub/x")).unwrap(), b"outside");

    let s = Swap::new();
    let plan = plan_for(&s);
    swap(&s.at("src/sub"), s.outside.path());
    let report = s.run(Arc::new(LocalFs), JobKind::Copy, plan);
    assert_refused(&report);
    assert!(!s.at("dst/src/sub/x").exists());
}

/// F5 of a folder whose destination folder is swapped for a symlink in
/// the middle of the job: right after the job created it (so the copy
/// would be staged and published outside), or right after the file's copy
/// was staged in it (so only the publish would be): neither lands
/// anything outside, and what was staged stays where it was, marked.
#[test]
fn a_copy_never_publishes_into_a_destination_folder_swapped_mid_job() {
    let run = |trigger: fn(&Swap) -> Trigger, guarded: bool| {
        let s = Swap::new();
        let empty = tempfile::tempdir().unwrap();
        let mut plan = block_on(plan_copy(
            &LocalFs,
            &[s.v("src")],
            &s.v("dst"),
            PlanOptions::default(),
            &CancelToken::new(),
        ))
        .unwrap();
        if !guarded {
            plan = unguarded(plan);
        }
        let fs = SwapFs::new(trigger(&s), s.at("dst/src/sub"), empty.path());
        let report = s.run(fs.clone(), JobKind::Copy, plan);
        assert!(fs.swapped(), "the swap must have happened mid-job");
        (s, empty, report)
    };
    let created = |s: &Swap| Trigger::Created(s.at("dst/src/sub"));
    let staged = |s: &Swap| Trigger::Writing(s.at("dst/src/sub"));

    let (_s, empty, report) = run(created, false);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(std::fs::read(empty.path().join("x")).unwrap(), b"inside");

    for trigger in [created, staged] {
        let (s, empty, report) = run(trigger, true);
        assert_refused(&report);
        assert_eq!(snapshot(empty.path()), vec![]);
        let left: Vec<_> = std::fs::read_dir(s.at("dst/src/sub.swapped"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            left.iter().all(|n| n.starts_with(".duet-partial-")),
            "{left:?}"
        );
        // The drive was not asked for anything, so nothing is wrong with it.
        let records = crate::model::read_journal(&s.world.state, JOB);
        let failed = |record: &_| matches!(record, duet_ops::JournalRecord::DriveFailed { .. });
        assert!(!records.iter().any(failed), "{records:?}");
    }
}

/// F7 `a/b/c` in `dst`: `a` swapped for a symlink right after the job
/// created it -- `b` and `c` are not created outside.
#[test]
fn a_mkdir_does_not_create_folders_through_one_swapped_after_it_made_it() {
    let run = |guarded: bool| {
        let s = Swap::new();
        let empty = tempfile::tempdir().unwrap();
        let mut plan = block_on(plan_mkdir(&LocalFs, &s.v("dst/a/b/c"))).unwrap();
        if !guarded {
            plan = unguarded(plan);
        }
        let fs = SwapFs::new(Trigger::Created(s.at("dst/a")), s.at("dst/a"), empty.path());
        let report = s.run(fs.clone(), JobKind::CreateDir, plan);
        assert!(fs.swapped());
        (s, empty, report)
    };

    let (_s, empty, report) = run(false);
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(empty.path().join("b/c").is_dir());

    let (_s, empty, report) = run(true);
    assert_refused(&report);
    assert_eq!(snapshot(empty.path()), vec![]);
}

/// A private file the job never named, and a symlink to it swapped in for
/// a listed entry.
fn private_file() -> (tempfile::TempDir, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let secret = home.path().join("secret");
    write_file(&secret, b"PRIVATE-KEY");
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    (home, secret)
}

/// F5 of `src/sub/x`, `x` itself swapped for a symlink to a private file
/// before the job runs: the copy is refused, and the private content never
/// reaches the destination (where others may read it).
#[test]
fn a_copy_does_not_read_a_private_file_through_a_source_swapped_for_a_symlink() {
    let run = |guarded: bool| {
        let s = Swap::new();
        let (home, secret) = private_file();
        let mut plan = block_on(plan_copy(
            &LocalFs,
            &[s.v("src/sub/x")],
            &s.v("dst"),
            PlanOptions::default(),
            &CancelToken::new(),
        ))
        .unwrap();
        if !guarded {
            plan = unguarded(plan);
        }
        std::fs::remove_file(s.at("src/sub/x")).unwrap();
        std::os::unix::fs::symlink(&secret, s.at("src/sub/x")).unwrap();
        let report = s.run(Arc::new(LocalFs), JobKind::Copy, plan);
        (s, home, report)
    };
    let (s, _home, report) = run(false);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(std::fs::read(s.at("dst/x")).unwrap(), b"PRIVATE-KEY");

    let (s, _home, report) = run(true);
    assert_refused(&report);
    assert!(!s.at("dst/x").exists());
}

/// F5 of `src`: right after `dst/src/sub/x` is published, it is swapped
/// for a symlink to a private file, before the job's `SetMeta` for it
/// (which runs at the end of the job): the mode change is refused and the
/// private file keeps its mode.
#[test]
fn a_metadata_step_does_not_chmod_a_private_file_through_an_entry_swapped_for_a_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let run = |guarded: bool| {
        let s = Swap::new();
        std::fs::set_permissions(s.at("src/sub/x"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let (home, secret) = private_file();
        let mut plan = block_on(plan_copy(
            &LocalFs,
            &[s.v("src")],
            &s.v("dst"),
            PlanOptions::default(),
            &CancelToken::new(),
        ))
        .unwrap();
        if !guarded {
            plan = unguarded(plan);
        }
        let fs = SwapFs::new(
            Trigger::Renamed(s.at("dst/src/sub/x")),
            s.at("dst/src/sub/x"),
            &secret,
        );
        let report = s.run(fs.clone(), JobKind::Copy, plan);
        assert!(fs.swapped(), "the swap must have happened mid-job");
        let mode = std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777;
        (home, report, mode)
    };
    let (_home, report, mode) = run(false);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(mode, 0o644, "unguarded, the chmod follows the link");

    let (_home, report, mode) = run(true);
    assert_refused(&report);
    assert_eq!(mode, 0o600);
}

/// An ordinary F8 of `src/sub/x` (not a flat listing: the root is `sub`
/// itself), `sub` swapped for a symlink while the job waits: the root no
/// longer resolves to the folder recorded at planning, and the delete is
/// refused.
#[test]
fn a_delete_whose_own_folder_was_swapped_for_a_symlink_removes_nothing_outside() {
    let plan_for = |s: &Swap| {
        block_on(plan_delete(
            &LocalFs,
            &[s.v("src/sub/x")],
            DeleteMode::Permanent,
            PlanOptions::default(),
            &CancelToken::new(),
        ))
        .unwrap()
    };

    let s = Swap::new();
    let plan = plan_for(&s);
    swap(&s.at("src/sub"), s.outside.path());
    let report = s.run(
        Arc::new(LocalFs),
        JobKind::Delete { permanent: true },
        unguarded(plan),
    );
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(!s.outside.path().join("x").exists());

    let s = Swap::new();
    let plan = plan_for(&s);
    assert!(
        plan.roots.iter().all(|r| r.identity.is_some()),
        "the planner records its roots: {:?}",
        plan.roots
    );
    let before = snapshot(s.outside.path());
    swap(&s.at("src/sub"), s.outside.path());
    let report = s.run(Arc::new(LocalFs), JobKind::Delete { permanent: true }, plan);
    assert_refused(&report);
    assert_eq!(snapshot(s.outside.path()), before);
    assert_eq!(std::fs::read(s.at("src/sub.swapped/x")).unwrap(), b"inside");
}

/// The same refused delete, then "re-run failed": the re-run is refused
/// too -- it keeps the root's identity from planning, and does not take the
/// swapped-in folder as the root.
#[test]
fn a_rerun_of_a_delete_refused_for_a_swapped_root_is_refused_too() {
    let s = Swap::new();
    let plan = block_on(plan_delete(
        &LocalFs,
        &[s.v("src/sub/x")],
        DeleteMode::Permanent,
        PlanOptions::default(),
        &CancelToken::new(),
    ))
    .unwrap();
    swap(&s.at("src/sub"), s.outside.path());
    let report = s.run(
        Arc::new(LocalFs),
        JobKind::Delete { permanent: true },
        plan.clone(),
    );
    assert_refused(&report);
    let rerun = duet_ops::plan_from_report(&plan, &report);
    let report = run_job(
        Arc::new(LocalFs),
        &s.world.state,
        crate::harness::RESUME_JOB,
        JobKind::Delete { permanent: true },
        rerun,
        1,
    );
    assert_refused(&report);
    assert_eq!(
        std::fs::read(s.outside.path().join("x")).unwrap(),
        b"outside"
    );
}

/// F5 of `src/sub/x`, `x` replaced by a FIFO before the job runs: the
/// copy fails at once (no writer ever comes), and the job does not hang.
#[test]
fn a_copy_of_a_source_swapped_for_a_fifo_fails_instead_of_hanging() {
    {
        let s = Swap::new();
        let plan = block_on(plan_copy(
            &LocalFs,
            &[s.v("src/sub/x")],
            &s.v("dst"),
            PlanOptions::default(),
            &CancelToken::new(),
        ))
        .unwrap();
        std::fs::remove_file(s.at("src/sub/x")).unwrap();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            s.at("src/sub/x"),
            rustix::fs::Mode::from(0o644),
        )
        .unwrap();
        // `LocalFs` itself: the buffered fallback's read (`open_read`) is
        // covered by `duet-vfs`'s own test of the same guard.
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let (tx, rx) = std::sync::mpsc::channel();
        let state = s.world.state.clone();
        std::thread::spawn(move || {
            let _ = tx.send(run_job(fs, &state, JOB, JobKind::Copy, plan, 1));
        });
        let report = rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the job must not hang on a FIFO");
        assert!(!report.errors.is_empty(), "{report:?}");
        assert!(!s.at("dst/x").exists());
    }
}

/// The drive is pulled out in the middle of a discard: every partial that was
/// not removed yet is named, also the one that was being removed.
#[test]
fn a_drive_pulled_out_during_a_discard_leaves_no_partial_unnamed() {
    let s = Swap::new();
    let names = ["one", "two", "three"];
    let partial = |name: &str| s.at("dst").join(format!(".duet-partial-1-{name}"));
    for name in names {
        std::fs::write(s.at("src").join(name), name).unwrap();
    }
    let sources: Vec<VPath> = names
        .iter()
        .map(|name| s.v("src").join(name).unwrap())
        .collect();
    let plan = block_on(plan_copy(
        &LocalFs,
        &sources,
        &s.v("dst"),
        PlanOptions::default(),
        &CancelToken::new(),
    ))
    .unwrap();
    let mut report = crate::drive_trash::interrupted(JobKind::Copy, plan);
    for name in names {
        std::fs::write(partial(name), b"").unwrap();
        let dest = s.v("dst").join(name).unwrap();
        let step = report.plan.steps.iter().position(
            |step| matches!(step, duet_ops::Step::CopyFile { dest: d, .. } if *d == dest),
        );
        report
            .orphaned_partials
            .push((step.unwrap() as u32, format!(".duet-partial-1-{name}")));
    }
    let fs = SwapFs::new(
        Trigger::Removing(partial("two")),
        s.at("dst"),
        s.outside.path(),
    );
    let discarded = block_on(duet_ops::discard_orphaned_partials(
        &*fs,
        &report,
        crate::harness::no_journals(),
    ))
    .unwrap();
    assert!(fs.swapped());
    let named = ["two", "three"].map(|name| crate::harness::vp(&partial(name)));
    assert_eq!(discarded.partials, named);
}

/// A copy was killed, and a file is in the place of the folder it wrote into:
/// the resume waits for the folder, and the job can be discarded. The partial
/// that is wherever the folder went is named, and the file stays. The same if it
/// was in a folder below (`below`).
#[test]
fn a_file_in_the_place_of_a_jobs_folder_does_not_keep_the_job() {
    for below in [false, true] {
        use crate::harness::{Backend, ChildSpec, crash_at};
        let world = World::new();
        let (src, dst) = (world.root.join("src/a"), world.root.join("dst"));
        write_file(&src, &crate::harness::pattern(5, 100_000));
        std::fs::create_dir_all(&dst).unwrap();
        let plan = block_on(plan_copy(
            &LocalFs,
            &[vp(if below { src.parent().unwrap() } else { &src })],
            &vp(&dst),
            PlanOptions::default(),
            &CancelToken::new(),
        ))
        .unwrap();
        let is_copy = |step: &duet_ops::Step| matches!(step, duet_ops::Step::CopyFile { .. });
        let copy = plan.steps.iter().position(is_copy).unwrap();
        let spec = ChildSpec {
            plan,
            kind: JobKind::Copy,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 1,
            backend: Backend::Local,
            linger: false,
        };
        crash_at(&world, &spec, &format!("copy.before_publish@{copy}"));
        let report = world.scan(JOB).expect("it was interrupted");
        let [(_, partial)] = &report.orphaned_partials[..] else {
            panic!("one partial: {report:?}");
        };
        let moved = world.root.join("dst.x");
        std::fs::rename(&dst, &moved).unwrap();
        std::fs::write(&dst, b"hi").unwrap();

        let resumed = block_on(duet_ops::prepare_resume(&LocalFs, &report, &world.state));
        assert!(
            matches!(resumed, Err(duet_ops::ResumeError::Away { .. })),
            "{resumed:?}"
        );
        let at = if below { "src" } else { "" };
        let discarded = block_on(duet_ops::discard_orphaned_partials(
            &LocalFs,
            &report,
            &world.state,
        ))
        .expect("the job can go");
        assert_eq!(discarded.partials, [vp(&dst.join(at).join(partial))]);
        assert_eq!(std::fs::read(&dst).unwrap(), b"hi");
        assert!(moved.join(at).join(partial).exists());

        // The folder is back: so is the job.
        std::fs::remove_file(&dst).unwrap();
        std::fs::rename(&moved, &dst).unwrap();
        block_on(duet_ops::prepare_resume(&LocalFs, &report, &world.state)).unwrap();
    }
}

/// When [`SwapFs`] swaps its folder.
#[derive(Debug, Clone)]
enum Trigger {
    /// Right after the job creates this folder.
    Created(PathBuf),
    /// Right after the job starts writing a file into this folder (its
    /// staged copy, accelerated or buffered).
    Writing(PathBuf),
    /// Just before this file is removed. The folder is then gone, with
    /// nothing in its place.
    Removing(PathBuf),
    /// Right after the job renames something onto this path (a copy's
    /// publish).
    Renamed(PathBuf),
}

/// `LocalFs` (or its confined view) that swaps one folder for a symlink
/// once, at the moment its [`Trigger`] names.
#[derive(Clone)]
struct SwapFs {
    inner: Arc<dyn FileSystem>,
    state: Arc<SwapState>,
}

struct SwapState {
    trigger: Trigger,
    folder: PathBuf,
    outside: PathBuf,
    done: Mutex<bool>,
}

impl SwapFs {
    fn new(trigger: Trigger, folder: PathBuf, outside: &Path) -> Arc<SwapFs> {
        Arc::new(SwapFs {
            inner: Arc::new(LocalFs),
            state: Arc::new(SwapState {
                trigger,
                folder,
                outside: outside.to_path_buf(),
                done: Mutex::new(false),
            }),
        })
    }

    fn swapped(&self) -> bool {
        *self.state.done.lock().unwrap()
    }

    fn after_create(&self, p: &VPath) {
        if let Trigger::Created(dir) = &self.state.trigger
            && Path::new(p.inner().as_str()) == dir
        {
            self.fire();
        }
    }

    fn after_write(&self, p: &VPath) {
        if let Trigger::Writing(dir) = &self.state.trigger
            && Path::new(p.inner().as_str()).parent() == Some(dir.as_path())
        {
            self.fire();
        }
    }

    fn fire(&self) {
        let mut done = self.state.done.lock().unwrap();
        if !*done {
            swap(&self.state.folder, &self.state.outside);
            *done = true;
        }
    }
}

#[async_trait]
impl FileSystem for SwapFs {
    fn scheme(&self) -> &'static str {
        self.inner.scheme()
    }
    fn caps(&self) -> duet_types::Caps {
        self.inner.caps()
    }
    fn caps_for(&self, p: &VPath) -> duet_types::Caps {
        self.inner.caps_for(p)
    }
    fn content_traits(&self, p: &VPath) -> duet_vfs::ContentTraits {
        self.inner.content_traits(p)
    }
    fn read_locality(&self, p: &VPath) -> Option<u64> {
        self.inner.read_locality(p)
    }
    /// The same swap, over the inner backend's confined view.
    fn confined(&self, roots: &[duet_vfs::ConfineRoot]) -> Option<Arc<dyn FileSystem>> {
        Some(Arc::new(SwapFs {
            inner: self.inner.confined(roots)?,
            state: Arc::clone(&self.state),
        }))
    }
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, VfsResult<Vec<DirEntry>>> {
        self.inner.read_dir(p, opts)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        self.inner.stat(p, follow).await
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        self.inner.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        self.inner.open_read(p).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        let w = self.inner.open_write(p, o).await;
        self.after_write(p);
        w
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        let r = self.inner.create_dir(p, mode).await;
        self.after_create(p);
        r
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        if let Trigger::Removing(path) = &self.state.trigger
            && Path::new(p.inner().as_str()) == path
        {
            let folder = &self.state.folder;
            std::fs::rename(folder, folder.with_extension("away")).unwrap();
            *self.state.done.lock().unwrap() = true;
        }
        self.inner.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        let r = self.inner.rename(from, to, flags).await;
        if let Trigger::Renamed(path) = &self.state.trigger
            && Path::new(to.inner().as_str()) == path
        {
            self.fire();
        }
        r
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        self.inner.link(source, dest).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        self.inner.symlink(target, link_path).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
        self.inner.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> VfsResult<BoxStream<'_, ChangeEvent>> {
        self.inner.watch(p)
    }
    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> VfsResult<CopyOutcome> {
        let r = self.inner.server_side_copy(from, to, on_progress).await;
        self.after_write(to);
        r
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        self.inner.sync(p).await
    }
    async fn sync_fs(&self, p: &VPath) -> VfsResult<SyncFsOutcome> {
        self.inner.sync_fs(p).await
    }
    async fn device_of(&self, p: &VPath) -> VfsResult<duet_vfs::DeviceIdentity> {
        self.inner.device_of(p).await
    }
    async fn entry_identity(&self, p: &VPath) -> VfsResult<duet_vfs::EntryIdentity> {
        self.inner.entry_identity(p).await
    }
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        LocalFs.journal_is_certain(p).await
    }
}
