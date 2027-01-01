// SPDX-License-Identifier: MIT
//! `docs/crash-safety.md`, row by row.
//!
//! Every test below is named exactly as the table names it and kills a
//! real child process at exactly the interruption point its row describes
//! (see `harness`). Each then checks, in order:
//!
//! 1. the general invariant ([`inspect`]): the tree is in a state the
//!    journal's durable records allow, and no content is lost;
//! 2. what the row itself claims about the journal and the tree at that
//!    point (the closure each test passes);
//! 3. that **resume** turns the crash state into exactly the finished
//!    job, with nothing left over ([`finish_by_resume`]);
//! 4. in a second, identical crash, that **discard** leaves a legal state
//!    with no scratch files ([`finish_by_discard`]).
//!
//! Rows the table labels "mid-`<syscall>`" describe a state that cannot
//! be reached from user space (the kernel exposes no half-applied rename).
//! They exist so that claim is tested rather than assumed: those tests
//! kill the child at an arbitrary instant while it runs thousands of such
//! steps ([`storm_rounds`]) and require the invariant to hold wherever the
//! kill happened to land.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use duet_ops::{JobKind, JobReport, RecoveryReport, Step};
use duet_vfs::{FileSystem, LocalFs};

use crate::harness::{
    Backend, Child, ChildEnd, JOB, Resumed, World, assert_nothing_left_to_recover, block_on,
    crash_at, discard, resume, vp, write_file,
};
use crate::model::{
    Node, StepStatus, Tree, check_carried_over, check_interrupted, check_no_content_lost, compare,
    read_journal, real,
};
use crate::scenarios::{self, CopyOpts, Scenario, StormKind};

/// A crashed job, captured.
pub struct Crashed<'a> {
    pub world: &'a World,
    pub scenario: &'a Scenario,
    pub before: Tree,
    pub after: Tree,
    pub statuses: Vec<StepStatus>,
    /// The product's own view of the journal; `None` when not even
    /// `JobStarted` was durable.
    pub report: Option<RecoveryReport>,
}

impl Crashed<'_> {
    pub fn path(&self, relative: &str) -> PathBuf {
        self.world.root.join(relative)
    }

    pub fn node(&self, relative: &str) -> Option<&Node> {
        self.after.get(&self.path(relative))
    }

    #[track_caller]
    pub fn assert_absent(&self, relative: &str) {
        assert!(
            self.node(relative).is_none(),
            "{relative} must not exist yet, found {:?}",
            self.node(relative)
        );
    }

    /// `relative` is byte-for-byte and attribute-for-attribute what it was
    /// before the job started.
    #[track_caller]
    pub fn assert_unchanged(&self, relative: &str) {
        let path = self.path(relative);
        assert_eq!(
            self.after.get(&path),
            self.before.get(&path),
            "{relative} must be exactly as it was before the job"
        );
        assert!(self.before.get(&path).is_some(), "{relative} never existed");
    }

    /// `relative` holds exactly the bytes `source` held before the job.
    #[track_caller]
    pub fn assert_content_of(&self, relative: &str, source: &str) {
        let content = |tree: &Tree, rel: &str| match tree.get(&self.path(rel)) {
            Some(Node::File { len, hash, .. }) => Some((*len, *hash)),
            _ => None,
        };
        let want = content(&self.before, source).expect("source existed before the job");
        assert_eq!(
            content(&self.after, relative),
            Some(want),
            "{relative} must hold exactly the content of {source}"
        );
    }

    #[track_caller]
    pub fn assert_status(&self, step: usize, want: &str) {
        let got = match &self.statuses[step] {
            StepStatus::Untouched => "untouched",
            StepStatus::InFlight { .. } => "in-flight",
            StepStatus::Succeeded => "succeeded",
            StepStatus::Skipped => "skipped",
            StepStatus::Failed { .. } => "failed",
        };
        assert_eq!(got, want, "journal state of step {step}");
    }

    pub fn partials(&self) -> Vec<PathBuf> {
        self.after.partials()
    }

    #[track_caller]
    pub fn assert_no_partials(&self) {
        assert!(
            self.partials().is_empty(),
            "no scratch file may exist at this point: {:?}",
            self.partials()
        );
    }

    #[track_caller]
    pub fn report(&self) -> &RecoveryReport {
        self.report
            .as_ref()
            .expect("the journal must hold at least JobStarted here")
    }
}

/// Captures the crash state and checks the general invariant against it.
#[track_caller]
pub fn inspect<'a>(world: &'a World, scenario: &'a Scenario, before: Tree) -> Crashed<'a> {
    let after = world.capture();
    let statuses = world.statuses(&scenario.plan, JOB);
    if let Err(why) = check_interrupted(&before, &scenario.plan, &statuses, &after) {
        panic!("the crash left an illegal state:\n{why}\njournal: {statuses:?}");
    }
    if let Err(why) = check_no_content_lost(&before, &after, &scenario.deletable) {
        panic!("{why}");
    }
    Crashed {
        world,
        scenario,
        before,
        after,
        statuses,
        report: world.scan(JOB),
    }
}

/// The job reported exactly `expected` as skipped -- each entry once, and
/// nothing else. For nearly every fixture `expected` is empty and this is
/// "no skip at all"; for one holding special files it is "every one of
/// them, and only them".
#[track_caller]
pub fn assert_reports_exactly(report: &JobReport, expected: &[PathBuf], context: &str) {
    let mut reported: Vec<PathBuf> = report.skipped.iter().map(|skip| real(&skip.path)).collect();
    reported.sort();
    let mut expected = expected.to_vec();
    expected.sort();
    assert_eq!(
        reported, expected,
        "{context}: the entries reported as skipped are not the ones that were left out: \
         {report:?}"
    );
}

/// [`check_carried_over`] for every source the fixture's operation is
/// supposed to carry across.
pub fn check_all_carried_over(
    scenario: &Scenario,
    before: &Tree,
    after: &Tree,
) -> Result<(), String> {
    for carried in &scenario.carried {
        check_carried_over(
            before,
            after,
            &carried.source,
            &carried.dest,
            carried.moved,
            &carried.left_behind,
            &carried.sparse,
        )?;
    }
    Ok(())
}

/// The folders that `crashed` made, and that its journal does not say it made: a
/// `CreateDir` with only its `Intent`, a folder there that was not there before, and
/// a `SetMeta` of it still to come.
fn unproven_folders(crashed: &Crashed<'_>) -> Vec<PathBuf> {
    let steps = &crashed.scenario.plan.steps;
    let has_meta = |dest: &PathBuf| {
        let of_it =
            |step: &Step| matches!(step, Step::SetMeta { target, .. } if real(target) == *dest);
        steps.iter().any(of_it)
    };
    let in_flight = steps.iter().zip(&crashed.statuses);
    in_flight
        .filter_map(|(step, status)| match (step, status) {
            (Step::CreateDir { dest, .. }, StepStatus::InFlight { .. }) => Some(real(dest)),
            _ => None,
        })
        .filter(|dest| {
            crashed.before.get(dest).is_none()
                && matches!(crashed.after.get(dest), Some(Node::Dir { .. }))
                && has_meta(dest)
        })
        .collect()
}

/// Resumes the crashed job the way the product does and requires the
/// result to be exactly the finished job: every destination complete,
/// every hardlink a hardlink, no scratch file, no journal left dangling,
/// and no error or skip invented along the way.
///
/// Except for a copy or link caught before it replaced the file at its destination:
/// a resume cannot tell that file from one changed since, so it leaves it
/// and the source alone, whatever the job's policy, and says so. And for a folder
/// the job made whose record is not on disk ([`unproven_folders`]).
#[track_caller]
pub fn finish_by_resume(crashed: &Crashed<'_>, backend: Backend) -> Option<Resumed> {
    let world = crashed.world;
    let plan = &crashed.scenario.plan;
    let resumed = match &crashed.report {
        Some(report) if report.needs_attention() => Some(resume(world, backend, report)),
        _ => None,
    };
    if deletes_for_good(crashed.scenario.kind) {
        assert_only_named(crashed, resumed.as_ref());
        return resumed;
    }
    let kept: Vec<(PathBuf, PathBuf)> = plan
        .steps
        .iter()
        .zip(&crashed.statuses)
        .filter_map(|(step, status)| match (step, status) {
            (
                Step::CopyFile { source, dest, .. } | Step::Reflink { source, dest, .. },
                StepStatus::InFlight { .. },
            ) => Some((real(source), real(dest))),
            (Step::Link { source, dest, .. }, StepStatus::InFlight { .. }) => {
                Some((real(source), real(dest)))
            }
            (Step::Symlink { link_path, .. }, StepStatus::InFlight { .. }) => {
                Some((real(link_path), real(link_path)))
            }
            _ => None,
        })
        .filter(|(_, dest)| {
            let there = crashed.after.get(dest);
            there.is_some() && there == crashed.before.get(dest)
        })
        .collect();
    if !kept.is_empty() {
        let report = resumed.as_ref().and_then(|r| r.report.as_ref());
        let report = report.expect("a job that says what it left alone");
        assert!(report.errors.is_empty(), "{report:?}");
        let dests: Vec<PathBuf> = kept.iter().map(|(_, dest)| dest.clone()).collect();
        assert_reports_exactly(report, &dests, "the resumed job");
        let finished = world.capture();
        for path in kept.iter().flat_map(|(source, dest)| [source, dest]) {
            assert_eq!(finished.get(path), crashed.before.get(path), "{path:?}");
        }
        assert!(finished.partials().is_empty(), "{:?}", finished.partials());
        assert_nothing_left_to_recover(world);
        return resumed;
    }
    if let Some(Resumed {
        report: Some(report),
        ..
    }) = &resumed
    {
        assert!(
            report.errors.is_empty(),
            "a resume must finish the job cleanly, not report phantom failures: {report:?}"
        );
        // No skip invented either -- and none swallowed: what the fixture
        // cannot carry over is reported by the job that finishes it,
        // since the interrupted job's own report died with the process.
        assert_reports_exactly(report, &crashed.scenario.expected_skips, "the resumed job");
    }
    // A folder the job made, whose record did not reach the disk: it can't be told
    // from one somebody made after the crash, so it keeps the mode it was made with,
    // does not get its times, and the job that finishes names it
    // (`executor::folders::on_record`; docs/crash-safety.md, "Whose a folder is").
    let unproven = unproven_folders(crashed);
    // Left as it is, but never more open than it was made: closed.
    for dest in &unproven {
        // (A folder made with the backend's default has nothing to be closed to: its
        // source's mode was not known, and no `SetMeta` could set one either.)
        let made_with = plan.steps.iter().find_map(|step| match step {
            Step::CreateDir { dest: at, mode } if real(at) == *dest => *mode,
            _ => None,
        });
        let now = match crashed.after.get(dest) {
            Some(Node::Dir { mode, .. }) => *mode,
            _ => None,
        };
        if let (Some(now), Some(closed)) = (now, made_with) {
            assert_eq!(
                now & 0o7777 & !closed,
                0,
                "{dest:?} was left {now:o}, more open than the {closed:o} it is made with"
            );
        }
    }
    if !unproven.is_empty() {
        let report = resumed.as_ref().and_then(|r| r.report.as_ref());
        let report = report.expect("a job that names the folders it left alone");
        for dest in &unproven {
            // (`executor::folders::remarks`.)
            let is_named = report.remarks.iter().any(|r| {
                real(&r.path) == *dest && r.reason.contains("couldn't tell whether this folder")
            });
            assert!(is_named, "{dest:?} is not named: {:?}", report.remarks);
        }
    }
    let finished = world.capture();
    let journal_has_the_job = !read_journal(&world.state, JOB).is_empty();
    let verdict = if journal_has_the_job {
        let mut expected = crashed.before.clone();
        expected.apply_all(plan);
        for dest in &unproven {
            if let Some(Node::Dir { mode, .. }) = crashed.after.get(dest) {
                let left = Node::Dir {
                    mode: *mode,
                    mtime: None,
                };
                expected.nodes.insert(dest.clone(), left);
            }
        }
        compare(&expected, &finished)
    } else {
        // Killed before `JobStarted` was durable: the job never existed,
        // and nothing about the tree may say otherwise.
        compare(&crashed.before, &finished)
    };
    if let Err(why) = verdict {
        panic!("after resume the tree is not the finished job:\n{why}");
    }
    if journal_has_the_job {
        if let Err(why) = check_all_carried_over(crashed.scenario, &crashed.before, &finished) {
            panic!("after resume, not everything in the source was carried over:\n{why}");
        }
        for step in &plan.steps {
            if let Step::Link { source, dest, .. } = step {
                assert_eq!(
                    finished.inodes.get(&real(source)),
                    finished.inodes.get(&real(dest)),
                    "{dest} must be a hardlink of {source}, not a copy"
                );
            }
        }
    }
    assert_nothing_left_to_recover(world);
    resumed
}

fn deletes_for_good(kind: JobKind) -> bool {
    matches!(
        kind,
        JobKind::Delete { permanent: true } | JobKind::PurgeTrash
    )
}

/// A resumed permanent delete removes nothing: what the kill left is there as it
/// was, each item named once, and the job is closed.
#[track_caller]
fn assert_only_named(crashed: &Crashed<'_>, resumed: Option<&Resumed>) {
    let left: Vec<PathBuf> = crashed
        .scenario
        .plan
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::Remove { target, .. } => Some(real(target)),
            _ => None,
        })
        .filter(|target| crashed.after.get(target).is_some())
        .collect();
    let finished = crashed.world.capture();
    if let Err(why) = compare(&crashed.after, &finished) {
        panic!("the resumed delete changed something:\n{why}");
    }
    if let Some(Resumed {
        report: Some(report),
        ..
    }) = resumed
    {
        assert!(report.errors.is_empty(), "{report:?}");
        assert_reports_exactly(report, &left, "the resumed delete");
    } else if resumed.is_some() {
        assert!(left.is_empty(), "not named: {left:?}");
    }
    assert_nothing_left_to_recover(crashed.world);
}

/// Discards the crashed job the way the product does: afterwards no
/// scratch file exists, the state is still a legal interrupted state, and
/// nothing is offered for recovery again.
#[track_caller]
pub fn finish_by_discard(crashed: &Crashed<'_>, backend: Backend) {
    let world = crashed.world;
    if let Some(report) = &crashed.report
        && report.needs_attention()
    {
        discard(world, backend, report);
    }
    let finished = world.capture();
    assert!(
        finished.partials().is_empty(),
        "discard left scratch files behind: {:?}",
        finished.partials()
    );
    if let Err(why) = check_interrupted(
        &crashed.before,
        &crashed.scenario.plan,
        &crashed.statuses,
        &finished,
    ) {
        panic!("after discard the tree is in an illegal state:\n{why}");
    }
    if let Err(why) = check_no_content_lost(&crashed.before, &finished, &crashed.scenario.deletable)
    {
        panic!("{why}");
    }
    assert_nothing_left_to_recover(world);
}

/// One table row: crash at `failpoint`, check the row's own claims, then
/// recover -- once by resume, once (from a fresh identical crash) by
/// discard.
#[track_caller]
fn row(
    setup: impl Fn(&World) -> Scenario,
    backend: Backend,
    failpoint: &str,
    at_crash: impl Fn(&Crashed<'_>),
) {
    row_then(setup, backend, failpoint, at_crash, |_| {});
}

#[track_caller]
fn row_then(
    setup: impl Fn(&World) -> Scenario,
    backend: Backend,
    failpoint: &str,
    at_crash: impl Fn(&Crashed<'_>),
    after_resume: impl Fn(&Option<Resumed>),
) {
    row_in(
        World::new,
        setup,
        backend,
        failpoint,
        at_crash,
        after_resume,
    );
}

/// [`row_then`], in a world `new_world` makes (one with a second device,
/// for a cross-device move).
#[track_caller]
fn row_in(
    new_world: fn() -> World,
    setup: impl Fn(&World) -> Scenario,
    backend: Backend,
    failpoint: &str,
    at_crash: impl Fn(&Crashed<'_>),
    after_resume: impl Fn(&Option<Resumed>),
) {
    for resume_it in [true, false] {
        let world = new_world();
        let scenario = setup(&world);
        let before = world.capture();
        crash_at(&world, &scenario.spec(&world, backend), failpoint);
        let crashed = inspect(&world, &scenario, before);
        at_crash(&crashed);
        if resume_it {
            after_resume(&finish_by_resume(&crashed, backend));
        } else {
            finish_by_discard(&crashed, backend);
        }
    }
}

/// The row's resume must have concluded "step 0 already happened" and run
/// nothing -- the "recovery infers success" half of the after-effect rows.
#[track_caller]
fn inferred_done(resumed: &Option<Resumed>) {
    let resumed = resumed.as_ref().expect("a dangling intent needs recovery");
    assert_eq!(
        resumed.decision.already_applied,
        vec![0],
        "recovery must recognise the step as already done"
    );
    assert!(
        resumed.report.is_none(),
        "nothing was left to run, so no job may have been started"
    );
}

/// Whether the filesystem the world lives on really reflinks. Probed in
/// the world's *state* directory -- same filesystem, but outside the
/// snapshotted tree, because the probe creates and removes files.
fn reflink_supported(world: &World) -> bool {
    LocalFs
        .probe_fs_properties(&vp(&world.state))
        .expect("probe the test filesystem")
        .reflink_supported
}

const STORM_STEPS: usize = 3000;
const STORM_ROUNDS: usize = 5;

/// Kills a child at an arbitrary instant while it runs [`STORM_STEPS`]
/// steps of one kind, [`STORM_ROUNDS`] times at different depths into the
/// job, and requires the invariant to hold every time -- whichever
/// instruction, or syscall, the kill interrupted.
///
/// What makes this deterministic despite the racing kill: the assertion
/// never depends on *where* the kill landed, only on the state it left.
/// The child lingers after finishing, so there is always a process to
/// kill; and at least one round must have caught the job mid-plan, or the
/// test has not tested anything and fails.
pub fn storm_rounds(
    kind: impl Fn() -> StormKind,
    backend: Backend,
    at_crash: impl Fn(&Crashed<'_>),
) {
    let mut caught_mid_plan = 0;
    for round in 0..STORM_ROUNDS {
        let world = World::new();
        let scenario = scenarios::storm(&world, kind(), STORM_STEPS);
        let before = world.capture();
        let mut spec = scenario.spec(&world, backend);
        spec.linger = true;
        let mut child = Child::spawn(&world, &spec, None);
        // Kill once the journal shows the job this deep into the plan.
        let records_wanted = 2 + STORM_STEPS * (round + 1) / (STORM_ROUNDS + 2);
        let journal = world.state.join("jobs").join(format!("{JOB}.journal"));
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let records = std::fs::read(&journal)
                .map(|bytes| bytes.iter().filter(|b| **b == b'\n').count())
                .unwrap_or(0);
            if records >= records_wanted {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the storm child never got {records_wanted} records into its journal"
            );
            std::thread::yield_now();
        }
        child.kill();
        assert!(matches!(child.wait(), ChildEnd::Killed));

        let crashed = inspect(&world, &scenario, before);
        if crashed
            .statuses
            .iter()
            .any(|status| *status != StepStatus::Succeeded)
        {
            caught_mid_plan += 1;
        }
        at_crash(&crashed);
        finish_by_resume(&crashed, backend);
    }
    assert!(
        caught_mid_plan >= 1,
        "no kill landed while the job was still running; the storm proved nothing"
    );
}

// ---------------------------------------------------------------- CopyFile

fn copy_rows_before_intent(opts: fn() -> CopyOpts) {
    row(
        |w| scenarios::copy_file(w, opts()),
        Backend::Local,
        "journal.intent.before_write@0",
        |c| {
            c.assert_status(0, "untouched");
            c.assert_absent("dst/a.bin");
            c.assert_unchanged("src/a.bin");
            c.assert_no_partials();
        },
    );
}

fn copy_rows_after_intent(opts: fn() -> CopyOpts) {
    for replacing in [false, true] {
        row(
            |w| {
                let opts = opts();
                scenarios::copy_file(w, if replacing { opts.replacing() } else { opts })
            },
            Backend::Local,
            "step.before_effect@0",
            |c| {
                c.assert_status(0, "in-flight");
                if replacing {
                    c.assert_unchanged("dst/a.bin");
                } else {
                    c.assert_absent("dst/a.bin");
                }
                c.assert_unchanged("src/a.bin");
                c.assert_no_partials();
                assert_eq!(c.report().incomplete_steps, vec![0]);
            },
        );
    }
}

fn copy_rows_before_publish(opts: fn() -> CopyOpts) {
    copy_rows_staged_not_renamed(
        opts,
        "copy.before_publish@0",
        &[Backend::Local, Backend::Buffered],
    );
}

/// The partial holds the whole file and nothing has been renamed: right
/// after staging (`copy.before_publish`), while waiting in the sync window
/// (`copy.awaiting_data_sync`), and once the window has made it durable
/// (`copy.data_synced`). Under `SIGKILL` the three look the same on disk;
/// they differ in what a power cut would keep, which `privileged::` tests.
fn copy_rows_staged_not_renamed(opts: fn() -> CopyOpts, failpoint: &str, backends: &[Backend]) {
    copy_rows_staged(opts, failpoint, backends, &[false, true]);
}

fn copy_rows_staged(
    opts: fn() -> CopyOpts,
    failpoint: &str,
    backends: &[Backend],
    replacing: &[bool],
) {
    for &backend in backends {
        for &replacing in replacing {
            row(
                |w| {
                    let opts = opts();
                    scenarios::copy_file(w, if replacing { opts.replacing() } else { opts })
                },
                backend,
                failpoint,
                |c| {
                    c.assert_status(0, "in-flight");
                    if replacing {
                        c.assert_unchanged("dst/a.bin");
                    } else {
                        c.assert_absent("dst/a.bin");
                    }
                    c.assert_unchanged("src/a.bin");
                    // Exactly one scratch file: the one the journal names,
                    // holding the complete content.
                    let report = c.report();
                    assert_eq!(report.orphaned_partials.len(), 1);
                    let (step, name) = &report.orphaned_partials[0];
                    assert_eq!(*step, 0);
                    let partial = c.path("dst").join(name);
                    assert_eq!(c.partials(), vec![partial.clone()]);
                    assert_eq!(
                        std::fs::read(&partial).unwrap(),
                        std::fs::read(c.path("src/a.bin")).unwrap(),
                        "the partial must already hold the whole file"
                    );
                },
            );
        }
    }
}

fn copy_rows_after_publish(opts: fn() -> CopyOpts) {
    copy_rows_renamed(opts, "step.after_effect@0", Backend::Local);
}

/// The destination holds the copy under its final name and the journal
/// has no `Completion` yet: once the rename's directory entry is durable
/// (`step.after_effect`), or while waiting for the window to make it so
/// (`copy.awaiting_entry_sync`).
fn copy_rows_renamed(opts: fn() -> CopyOpts, failpoint: &str, backend: Backend) {
    for replacing in [false, true] {
        row_then(
            |w| {
                let opts = opts();
                scenarios::copy_file(w, if replacing { opts.replacing() } else { opts })
            },
            backend,
            failpoint,
            |c| {
                c.assert_status(0, "in-flight");
                c.assert_content_of("dst/a.bin", "src/a.bin");
                c.assert_unchanged("src/a.bin");
                c.assert_no_partials();
            },
            inferred_done,
        );
    }
}

fn copy_rows_after_completion(opts: fn() -> CopyOpts) {
    row(
        |w| scenarios::copy_file(w, opts()),
        Backend::Local,
        "journal.completion.after_fsync@0",
        |c| {
            c.assert_status(0, "succeeded");
            c.assert_content_of("dst/a.bin", "src/a.bin");
            c.assert_unchanged("src/a.bin");
            c.assert_no_partials();
            assert!(
                !c.report().needs_attention(),
                "a completed step leaves nothing to recover"
            );
        },
    );
}

#[test]
fn copyfile_sigkill_before_intent_leaves_no_trace() {
    copy_rows_before_intent(CopyOpts::small);
}

#[test]
fn copyfile_sigkill_after_intent_before_partial_created_dest_untouched() {
    copy_rows_after_intent(CopyOpts::small);
}

#[test]
fn copyfile_sigkill_mid_write_leaves_source_intact_and_partial_marked() {
    // The buffered path: one 1 MiB buffer of three is on disk.
    for replacing in [false, true] {
        row(
            |w| {
                let opts = CopyOpts::multi_chunk();
                scenarios::copy_file(w, if replacing { opts.replacing() } else { opts })
            },
            Backend::Buffered,
            "copy.mid_write@0",
            |c| {
                c.assert_status(0, "in-flight");
                if replacing {
                    c.assert_unchanged("dst/a.bin");
                } else {
                    c.assert_absent("dst/a.bin");
                }
                c.assert_unchanged("src/a.bin");
                let partials = c.partials();
                assert_eq!(
                    partials.len(),
                    1,
                    "exactly one marked partial: {partials:?}"
                );
                let len = std::fs::metadata(&partials[0]).unwrap().len();
                let full = std::fs::metadata(c.path("src/a.bin")).unwrap().len();
                assert!(
                    len > 0 && len < full,
                    "the partial must be a non-empty, incomplete prefix ({len} of {full} bytes)"
                );
            },
        );
    }
    // The accelerated path has a mid-write only where the kernel copies in
    // more than one `copy_file_range` call: a file larger than one 64 MiB
    // chunk, on a filesystem that cannot reflink it in one step. (Where it
    // can, there is no such state -- the Reflink table's row 3.)
    let probe = World::new();
    if !reflink_supported(&probe) {
        row(
            |w| {
                scenarios::copy_file(
                    w,
                    CopyOpts {
                        size: 70 * 1024 * 1024,
                        ..CopyOpts::small()
                    },
                )
            },
            Backend::Local,
            "copy.mid_write@0",
            |c| {
                c.assert_status(0, "in-flight");
                c.assert_absent("dst/a.bin");
                c.assert_unchanged("src/a.bin");
                let report = c.report();
                assert_eq!(report.orphaned_partials.len(), 1);
                let partial = c.path("dst").join(&report.orphaned_partials[0].1);
                assert_eq!(c.partials(), vec![partial.clone()]);
                let len = std::fs::metadata(&partial).unwrap().len();
                assert!(len > 0 && len < 70 * 1024 * 1024);
            },
        );
    }
}

#[test]
fn copyfile_sigkill_after_write_before_rename_partial_is_complete_and_resumable() {
    copy_rows_before_publish(CopyOpts::small);
}

#[test]
fn copyfile_sigkill_staged_waiting_in_the_sync_window_partial_is_complete_dest_untouched() {
    copy_rows_staged_not_renamed(
        CopyOpts::small,
        "copy.awaiting_data_sync@0",
        &[Backend::Local, Backend::Buffered],
    );
}

#[test]
fn copyfile_sigkill_after_data_sync_before_rename_partial_is_durable_and_resumable() {
    copy_rows_staged_not_renamed(
        CopyOpts::small,
        "copy.data_synced@0",
        &[Backend::Local, Backend::Buffered],
    );
}

#[test]
fn copyfile_sigkill_mid_rename_dest_is_old_or_new_never_mixed() {
    storm_rounds(
        || StormKind::Copy { reflink: false },
        Backend::Local,
        |_| {},
    );
}

#[test]
fn copyfile_sigkill_after_rename_before_completion_record_dest_correct_journal_catches_up() {
    copy_rows_after_publish(CopyOpts::small);
}

#[test]
fn copyfile_sigkill_after_rename_before_entry_sync_dest_correct_recovery_treats_as_done() {
    for backend in [Backend::Local, Backend::Buffered] {
        copy_rows_renamed(CopyOpts::small, "copy.awaiting_entry_sync@0", backend);
    }
}

/// The published copy could not be flushed on a drive where that can leave
/// it unreadable: it has just been given its scratch name back, on its way
/// out. Nothing is under the final name, and recovery clears up and copies
/// again.
#[test]
fn copyfile_sigkill_while_withdrawing_a_copy_leaves_a_marked_partial() {
    copy_rows_staged(
        CopyOpts::small,
        "copy.withdrawn@0",
        &[Backend::Stick],
        &[false],
    );
}

/// The same on a filesystem that takes no rename flags (ntfs-3g). The copy
/// goes back to the name the journal has in one step: a private name on the
/// way, which no record has, would keep a whole copy after a crash.
#[test]
fn copyfile_sigkill_while_withdrawing_without_rename_flags_takes_no_private_name() {
    let setup = |w: &World| scenarios::copy_file(w, CopyOpts::small());
    row_in(
        world_without_rename_flags,
        setup,
        Backend::Stick,
        "copy.withdrawn@0",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_absent("dst/a.bin");
            c.assert_unchanged("src/a.bin");
            let report = c.report();
            let [(0, name)] = &report.orphaned_partials[..] else {
                panic!("{:?}", report.orphaned_partials);
            };
            assert_eq!(c.partials(), [c.path("dst").join(name)]);
        },
        |_| {},
    );
    withdrawn_without_a_trace(&world_without_rename_flags());
}

/// The withdrawal is journaled before the name goes: killed right after, the
/// copy still has its final name.
#[test]
fn copyfile_sigkill_before_a_withdrawal_leaves_the_copy_under_its_name() {
    row(
        |w| scenarios::copy_file(w, CopyOpts::small()),
        Backend::Stick,
        "journal.withdrawing.after_fsync@0",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_content_of("dst/a.bin", "src/a.bin");
            c.assert_unchanged("src/a.bin");
            assert_eq!(c.report().withdrawn, [0]);
            assert!(c.partials().is_empty());
        },
    );
}

/// Another program had put its own file under the final name in the moment
/// the copy was withdrawn, and that has the scratch name now: neither a
/// resume nor a discard removes it, and the user is told where it is.
#[test]
fn copyfile_sigkill_after_withdrawing_another_programs_file_it_is_left_and_reported() {
    for resume_it in [true, false] {
        let world = World::new();
        let spec = scenarios::copy_file(&world, CopyOpts::small()).spec(&world, Backend::Stick);
        crash_at(&world, &spec, "copy.withdrawn@0");
        let partial = world.capture().partials().remove(0);
        std::fs::write(&partial, b"theirs").unwrap();
        let report = world.scan(JOB).unwrap();
        let left: Vec<PathBuf> = if resume_it {
            let done = resume(&world, Backend::Local, &report).report.unwrap();
            assert!(done.errors.is_empty(), "{done:?}");
            let copy = std::fs::read(world.root.join("dst/a.bin")).unwrap();
            assert_eq!(copy, std::fs::read(world.root.join("src/a.bin")).unwrap());
            done.skipped.iter().map(|s| real(&s.path)).collect()
        } else {
            let left = block_on(duet_ops::discard_orphaned_partials(
                &LocalFs,
                &report,
                &world.state,
            ))
            .unwrap();
            discard(&world, Backend::Local, &report);
            left.left.iter().map(real).collect()
        };
        assert_eq!(left, std::slice::from_ref(&partial));
        assert_eq!(std::fs::read(&partial).unwrap(), b"theirs");
        assert_nothing_left_to_recover(&world);
    }
}

/// Copies onto a drive (`world.root` is on it) whose flush of the finished
/// copy fails: the copy is taken away again, by way of no private name.
pub fn withdrawn_without_a_trace(world: &World) {
    let spec = scenarios::copy_file(world, CopyOpts::small()).spec(world, Backend::Stick);
    // The crash point of a name on its way to a private one: not reached.
    let child = Child::spawn(world, &spec, Some("vfs.rename.set_aside"));
    let ChildEnd::Finished(report) = child.wait() else {
        panic!("the withdrawal went through a private name");
    };
    let [error] = &report.errors[..] else {
        panic!("{report:?}");
    };
    assert!(error.message.contains("removed again"), "{error:?}");
    assert!(world.capture().partials().is_empty());
    assert!(!world.root.join("dst/a.bin").exists());
}

#[test]
fn copyfile_sigkill_after_completion_record_step_is_stable() {
    copy_rows_after_completion(CopyOpts::small);
}

/// Whether the filesystem a [`World`] lives on lets the executor replace
/// by `RENAME_EXCHANGE`; the exchange rows have nothing to reach where it
/// does not.
fn worlds_exchange() -> bool {
    let world = World::new();
    let supported = block_on(LocalFs.exchange_replace_supported(&vp(&world.root)));
    if !supported {
        eprintln!("skipped: the test filesystem has no RENAME_EXCHANGE replace");
    }
    supported
}

/// An overwrite where the copy has been swapped in by `RENAME_EXCHANGE`:
/// `dst/a.bin` holds the copy, the journal's partial name holds the file
/// it replaced, and the kill lands before that file is looked at -- before
/// it is removed, or swapped back had it been the job's own.
#[test]
fn copyfile_sigkill_after_exchange_before_removal_dest_is_new_partial_holds_the_replaced_file() {
    if !worlds_exchange() {
        return;
    }
    for backend in [Backend::Local, Backend::Buffered] {
        row_then(
            |w| scenarios::copy_file(w, CopyOpts::small().replacing()),
            backend,
            "copy.replace.exchanged@0",
            |c| {
                c.assert_status(0, "in-flight");
                c.assert_content_of("dst/a.bin", "src/a.bin");
                c.assert_unchanged("src/a.bin");
                let report = c.report();
                assert_eq!(report.orphaned_partials.len(), 1);
                let (step, name) = &report.orphaned_partials[0];
                assert_eq!(*step, 0);
                let partial = c.path("dst").join(name);
                assert_eq!(c.partials(), vec![partial.clone()]);
                assert_eq!(
                    std::fs::read(&partial).unwrap(),
                    crate::harness::pattern(2, 1500),
                    "the partial's name must hold the file the copy replaced"
                );
            },
            inferred_done,
        );
    }
}

/// What the exchange took out was the job's own entry (another program
/// linked the copy itself onto the destination first, [`Backend::
/// Interloper`]), killed before it is identified: nothing of the job's is
/// lost, and recovery takes the copy as done.
#[test]
fn copyfile_sigkill_after_exchange_of_the_jobs_own_entry_before_swap_back_nothing_is_lost() {
    if !worlds_exchange() {
        return;
    }
    row_then(
        |w| scenarios::copy_file(w, CopyOpts::small().replacing()),
        Backend::Interloper,
        "copy.replace.exchanged@0",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_content_of("dst/a.bin", "src/a.bin");
            c.assert_unchanged("src/a.bin");
            let partials = c.partials();
            assert_eq!(partials.len(), 1);
            assert_eq!(
                std::fs::read(&partials[0]).unwrap(),
                std::fs::read(c.path("src/a.bin")).unwrap(),
                "the partial is the copy itself"
            );
        },
        inferred_done,
    );
}

/// The same, killed once the entry has been swapped back and before the
/// step's refusal is journaled.
#[test]
fn copyfile_sigkill_after_swap_back_before_completion_record_nothing_is_lost() {
    if !worlds_exchange() {
        return;
    }
    row_then(
        |w| scenarios::copy_file(w, CopyOpts::small().replacing()),
        Backend::Interloper,
        "copy.replace.swapped_back@0",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_content_of("dst/a.bin", "src/a.bin");
            c.assert_unchanged("src/a.bin");
            assert_eq!(c.partials().len(), 1);
        },
        inferred_done,
    );
}

// ----------------------------------------------------------------- Reflink

fn reflink_opts() -> CopyOpts {
    CopyOpts::small().reflink()
}

#[test]
fn reflink_sigkill_before_intent_leaves_no_trace() {
    copy_rows_before_intent(reflink_opts);
}

#[test]
fn reflink_sigkill_after_intent_before_partial_created_dest_untouched() {
    copy_rows_after_intent(reflink_opts);
}

#[test]
fn reflink_sigkill_mid_ficlone_partial_is_absent_or_complete_never_truncated() {
    storm_rounds(
        || StormKind::Copy { reflink: true },
        Backend::Local,
        |c| {
            // `FICLONE` has no streaming phase: where the filesystem
            // really clones, a staged file is empty (clone not applied)
            // or whole (applied), never a prefix. Elsewhere the step
            // falls down the ladder and the general prefix rule
            // (`inspect`) is what applies.
            if !reflink_supported(c.world) {
                return;
            }
            for partial in c.partials() {
                let len = std::fs::metadata(&partial).unwrap().len();
                let name = partial.file_name().unwrap().to_str().unwrap();
                let source = c.world.root.join("src").join(&name[name.len() - 6..]);
                let full = std::fs::metadata(&source).unwrap().len();
                assert!(
                    len == 0 || len == full,
                    "{}: a reflinked partial is empty or whole, found {len} of {full}",
                    partial.display()
                );
            }
        },
    );
}

#[test]
fn reflink_sigkill_after_ficlone_before_rename_partial_is_complete_and_resumable() {
    copy_rows_before_publish(reflink_opts);
}

#[test]
fn reflink_sigkill_mid_rename_dest_is_old_or_new_never_mixed() {
    storm_rounds(|| StormKind::Copy { reflink: true }, Backend::Local, |_| {});
}

#[test]
fn reflink_sigkill_after_rename_before_completion_record_dest_correct_journal_catches_up() {
    copy_rows_after_publish(reflink_opts);
}

#[test]
fn reflink_sigkill_after_completion_record_step_is_stable_and_still_reflinked() {
    copy_rows_after_completion(reflink_opts);
    // Where the filesystem reflinks, the finished copy must really share
    // its source's extents: a clone that silently degraded to a byte copy
    // is a defect even though the content is right.
    let world = World::new();
    if reflink_supported(&world) {
        let scenario = scenarios::copy_file(&world, reflink_opts());
        crate::harness::run_to_end(&world, &scenario.spec(&world, Backend::Local));
        let physical = |path: &Path| -> Option<String> {
            let out = std::process::Command::new("filefrag")
                .arg("-v")
                .arg(path)
                .output()
                .ok()?;
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .find(|line| line.trim_start().starts_with("0:"))
                .and_then(|line| line.split_whitespace().nth(3).map(str::to_string))
        };
        let source = physical(&world.root.join("src/a.bin"));
        let dest = physical(&world.root.join("dst/a.bin"));
        assert!(
            source.is_some() && source == dest,
            "a reflinked copy must share its source's first extent (filefrag: {source:?} vs \
             {dest:?})"
        );
    }
}

// --------------------------------------------------------------- CreateDir

#[test]
fn createdir_sigkill_before_intent_leaves_no_trace() {
    row(
        scenarios::create_dir,
        Backend::Local,
        "journal.intent.before_write@0",
        |c| {
            c.assert_status(0, "untouched");
            c.assert_absent("dst/new");
        },
    );
}

#[test]
fn createdir_sigkill_after_intent_before_mkdir_dest_absent() {
    row(
        scenarios::create_dir,
        Backend::Local,
        "step.before_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_absent("dst/new");
        },
    );
}

#[test]
fn createdir_sigkill_mid_mkdir_dest_absent_or_fully_present() {
    storm_rounds(|| StormKind::CreateDir, Backend::Local, |_| {});
}

/// The `Completion` of a `CreateDir` goes to disk right after its `mkdir`, before
/// anything else (`executor::folders::on_record`): the last moment it is not there is
/// just before that record is written.
#[test]
fn createdir_sigkill_after_mkdir_before_completion_record_recovery_treats_as_done() {
    row(
        scenarios::create_dir,
        Backend::Local,
        "journal.completion.before_write@0",
        |c| {
            c.assert_status(0, "in-flight");
            assert!(matches!(c.node("dst/new"), Some(Node::Dir { .. })));
            // `finish_by_resume` then requires the redo to merge into the
            // existing directory with no error and no skip.
        },
    );
}

/// After the `mkdir` and its record, before the rest of the step: the folder is the
/// job's, and on record as made.
#[test]
fn createdir_sigkill_after_mkdir_and_its_record_step_is_done() {
    row(
        scenarios::create_dir,
        Backend::Local,
        "step.after_effect@0",
        |c| {
            c.assert_status(0, "succeeded");
            assert!(matches!(c.node("dst/new"), Some(Node::Dir { .. })));
        },
    );
}

#[test]
fn createdir_sigkill_after_completion_record_step_is_stable() {
    row(
        scenarios::create_dir,
        Backend::Local,
        "journal.completion.after_fsync@0",
        |c| {
            c.assert_status(0, "succeeded");
            assert!(matches!(c.node("dst/new"), Some(Node::Dir { .. })));
            assert!(!c.report().needs_attention());
        },
    );
}

// ------------------------------------------------------------------ Rename

#[test]
fn rename_sigkill_before_intent_leaves_no_trace() {
    row(
        scenarios::rename,
        Backend::Local,
        "journal.intent.before_write@0",
        |c| {
            c.assert_status(0, "untouched");
            c.assert_unchanged("src/a.bin");
            c.assert_absent("dst/a.bin");
        },
    );
}

#[test]
fn rename_sigkill_after_intent_before_renameat2_source_untouched() {
    row(
        scenarios::rename,
        Backend::Local,
        "step.before_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_unchanged("src/a.bin");
            c.assert_absent("dst/a.bin");
        },
    );
}

#[test]
fn rename_sigkill_mid_renameat2_entry_at_exactly_one_of_source_or_dest() {
    // `inspect` enforces "exactly one of the two names" for every rename
    // caught in flight.
    storm_rounds(|| StormKind::Rename, Backend::Local, |_| {});
}

/// A world on a filesystem whose `renameat2` takes no flags.
fn world_without_rename_flags() -> World {
    let mut world = World::new();
    world.root = world.root.join(duet_vfs::failpoint::NO_RENAME_FLAGS);
    std::fs::create_dir(&world.root).unwrap();
    world
}

/// Two hard links from before the job look the same on disk
/// (`same_name::a_resumed_rename_removes_neither_of_two_names_of_one_file`),
/// so the resume leaves both names and reports the item.
#[test]
fn rename_sigkill_between_link_and_unlink_entry_is_whole_under_both_names() {
    for resume_it in [true, false] {
        let world = world_without_rename_flags();
        let scenario = scenarios::rename(&world);
        let before = world.capture();
        crash_at(
            &world,
            &scenario.spec(&world, Backend::Local),
            "vfs.rename.linked",
        );
        let crashed = inspect(&world, &scenario, before);
        let both_names = || {
            let now = world.capture();
            let (a, b) = (crashed.path("src/a.bin"), crashed.path("dst/a.bin"));
            assert!(now.inodes.contains_key(&a));
            assert_eq!(now.inodes.get(&a), now.inodes.get(&b));
            assert_eq!(now.get(&a), crashed.before.get(&a));
        };
        crashed.assert_status(0, "in-flight");
        both_names();
        if resume_it {
            let resumed = resume(&world, Backend::Local, crashed.report());
            assert!(resumed.decision.already_applied.is_empty());
            let report = resumed.report.expect("the step is not done");
            assert!(report.errors.is_empty(), "{report:?}");
            assert_eq!(report.skipped.len(), 1, "{report:?}");
            assert!(report.skipped[0].reason.contains("was not overwritten"));
            assert_nothing_left_to_recover(&world);
        } else {
            finish_by_discard(&crashed, Backend::Local);
        }
        both_names();
    }
}

/// The same on the way to a name "auto-rename" chose, which nothing had then:
/// the resume makes no third name, and says which two there are.
#[test]
fn rename_sigkill_between_link_and_unlink_to_an_alternate_name_is_reported() {
    use duet_ops::{CancelToken, ConflictPolicy, JobKind, PlanOptions, plan_move};
    for saved_over in [false, true] {
        let world = world_without_rename_flags();
        let (old, theirs) = (world.root.join("src/a.bin"), world.root.join("dst/a.bin"));
        write_file(&old, b"mine");
        write_file(&theirs, b"theirs");
        let options = PlanOptions {
            default_conflict: ConflictPolicy::AutoRename,
            ..PlanOptions::default()
        };
        let (from, to) = ([vp(&old)], vp(&world.root.join("dst")));
        let plan = block_on(plan_move(
            &LocalFs,
            &from,
            &to,
            options,
            &CancelToken::new(),
        ));
        let spec = Scenario::planned(JobKind::Move, plan.unwrap()).spec(&world, Backend::Local);
        crash_at(&world, &spec, "vfs.rename.linked");
        if saved_over {
            std::fs::remove_file(&old).unwrap();
            write_file(&old, b"saved since");
        }
        let before = world.capture();
        let report = world.scan(JOB).unwrap();
        let alternate = real(&report.plan.landed[0].dest);
        assert_eq!(std::fs::read(&alternate).unwrap(), b"mine");
        let resumed = resume(&world, Backend::Local, &report).report.unwrap();
        assert_eq!(world.capture(), before);
        let [skipped] = &resumed.skipped[..] else {
            panic!("{resumed:?}");
        };
        assert_eq!(real(&skipped.path), alternate);
        let two_names = skipped.reason.contains("the same file as");
        assert_eq!(two_names, !saved_over, "{skipped:?}");
        assert_nothing_left_to_recover(&world);
    }
}

#[test]
fn rename_sigkill_with_old_name_set_aside_resume_finds_it_done_and_cleans_up() {
    row_in(
        world_without_rename_flags,
        scenarios::rename,
        Backend::Local,
        "vfs.rename.set_aside",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_absent("src/a.bin");
            c.assert_content_of("dst/a.bin", "src/a.bin");
            assert_eq!(c.partials().len(), 1);
        },
        inferred_done,
    );
}

/// Kills the rename of `src/a.bin` to `dst/a.bin` right after the old name was
/// set aside, lets `then` change what is there (it gets the old, the new and
/// the private name), resumes or discards, and returns what the user is told
/// was left. `finished`: whether the resume can tell that the rename was.
fn rename_killed_with_old_name_set_aside(
    world: &World,
    resume_it: bool,
    finished: bool,
    then: impl Fn(&Path, &Path, &Path),
) -> Vec<PathBuf> {
    let scenario = scenarios::rename(world);
    let spec = scenario.spec(world, Backend::Local);
    crash_at(world, &spec, "vfs.rename.set_aside");
    let aside = world.capture().partials().remove(0);
    let (old, new) = (world.root.join("src/a.bin"), world.root.join("dst/a.bin"));
    then(&old, &new, &aside);
    let report = world.scan(JOB).unwrap();
    let left = if resume_it {
        let resumed = resume(world, Backend::Local, &report);
        assert_eq!(resumed.decision.already_applied == [0], finished);
        let skipped = resumed.report.map(|r| r.skipped).unwrap_or_default();
        skipped.iter().map(|s| real(&s.path)).collect()
    } else {
        let left = block_on(duet_ops::discard_orphaned_partials(
            &LocalFs,
            &report,
            &world.state,
        ))
        .unwrap();
        discard(world, Backend::Local, &report);
        assert_eq!(left.unseen, []);
        left.left.iter().map(real).collect()
    };
    assert_nothing_left_to_recover(world);
    left
}

/// What was set aside is a file another program had just saved over the old
/// name: it stays under the private one, whether or not the old name is
/// taken again, and the user is told.
#[test]
fn rename_sigkill_with_another_programs_file_set_aside_it_is_left_and_reported() {
    for resume_it in [true, false] {
        for taken_again in [false, true] {
            let world = world_without_rename_flags();
            let moved = std::cell::RefCell::default();
            let private = std::cell::RefCell::default();
            // With the old name in use again it cannot be told whether the
            // rename was finished; nothing is replaced, and that is reported.
            let finished = !taken_again;
            let then = |old: &Path, new: &Path, aside: &Path| {
                std::fs::remove_file(aside).unwrap();
                std::fs::write(aside, b"saved").unwrap();
                if taken_again {
                    std::fs::write(old, b"saved again").unwrap();
                }
                moved.replace(std::fs::read(new).unwrap());
                private.replace(aside.to_path_buf());
            };
            let left = rename_killed_with_old_name_set_aside(&world, resume_it, finished, then);
            let private = private.into_inner();
            assert!(left.contains(&private), "{left:?}");
            assert_eq!(std::fs::read(private).unwrap(), b"saved");
            let old = std::fs::read(world.root.join("src/a.bin")).ok();
            assert_eq!(old, taken_again.then(|| b"saved again".to_vec()));
            let new = std::fs::read(world.root.join("dst/a.bin")).unwrap();
            assert_eq!(new, moved.into_inner());
        }
    }
}

/// The rename was finished, and the old name is in use again: by a newer
/// save, or because what had been set aside was just given it back. The
/// private file is a second name of one of the two and goes.
#[test]
fn rename_sigkill_after_the_old_name_was_given_back_only_the_private_name_goes() {
    for resume_it in [true, false] {
        for given_back in [false, true] {
            let world = world_without_rename_flags();
            let then = |old: &Path, _: &Path, aside: &Path| {
                std::fs::write(old, b"saved").unwrap();
                if given_back {
                    std::fs::remove_file(aside).unwrap();
                    std::fs::hard_link(old, aside).unwrap();
                }
            };
            // A link to what is at the old name can have been there before
            // the job, so it does not say that the rename was finished.
            let finished = !given_back;
            let left = rename_killed_with_old_name_set_aside(&world, resume_it, finished, then);
            // Then something is at the new name, and that is reported.
            let new = world.root.join("dst/a.bin");
            let told = if resume_it && given_back {
                vec![new]
            } else {
                vec![]
            };
            assert_eq!(left, told, "given back: {given_back}");
            assert!(world.capture().partials().is_empty());
            let old = std::fs::read(world.root.join("src/a.bin")).unwrap();
            assert_eq!(old, b"saved");
            assert_ne!(std::fs::read(world.root.join("dst/a.bin")).unwrap(), old);
        }
    }
}

#[test]
fn copyfile_sigkill_between_link_and_unlink_dest_is_whole_and_partial_is_cleaned_up() {
    row_in(
        world_without_rename_flags,
        |w| scenarios::copy_file(w, CopyOpts::small()),
        Backend::Local,
        "vfs.rename.linked",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_unchanged("src/a.bin");
            c.assert_content_of("dst/a.bin", "src/a.bin");
            assert_eq!(c.partials().len(), 1);
        },
        |_| {},
    );
}

#[test]
fn rename_sigkill_after_renameat2_before_completion_record_recovery_infers_success() {
    row_then(
        scenarios::rename,
        Backend::Local,
        "step.after_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_absent("src/a.bin");
            c.assert_content_of("dst/a.bin", "src/a.bin");
        },
        inferred_done,
    );
}

#[test]
fn rename_sigkill_after_completion_record_step_is_stable() {
    row(
        scenarios::rename,
        Backend::Local,
        "journal.completion.after_fsync@0",
        |c| {
            c.assert_status(0, "succeeded");
            c.assert_absent("src/a.bin");
            c.assert_content_of("dst/a.bin", "src/a.bin");
            assert!(!c.report().needs_attention());
        },
    );
}

// -------------------------------------------------------------------- Link

#[track_caller]
fn assert_linked(c: &Crashed<'_>) {
    assert_eq!(
        c.after.inodes.get(&c.path("src/a.bin")),
        c.after.inodes.get(&c.path("dst/a.link")),
        "the link must share the source's inode"
    );
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(c.path("src/a.bin")).unwrap().nlink(), 2);
}

#[track_caller]
fn assert_not_linked(c: &Crashed<'_>) {
    use std::os::unix::fs::MetadataExt;
    c.assert_absent("dst/a.link");
    c.assert_unchanged("src/a.bin");
    assert_eq!(std::fs::metadata(c.path("src/a.bin")).unwrap().nlink(), 1);
}

#[test]
fn link_sigkill_before_intent_leaves_no_trace() {
    row(
        scenarios::link,
        Backend::Local,
        "journal.intent.before_write@0",
        |c| {
            c.assert_status(0, "untouched");
            assert_not_linked(c);
        },
    );
}

#[test]
fn link_sigkill_after_intent_before_linkat_dest_absent() {
    row(
        scenarios::link,
        Backend::Local,
        "step.before_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            assert_not_linked(c);
        },
    );
}

#[test]
fn link_sigkill_mid_linkat_dest_absent_or_fully_linked() {
    storm_rounds(
        || StormKind::Link,
        Backend::Local,
        |c| {
            // Every destination that exists is a true second name for its
            // source -- never a dangling or half-made entry.
            for step in &c.scenario.plan.steps {
                let Step::Link { source, dest, .. } = step else {
                    unreachable!()
                };
                if let Some(inode) = c.after.inodes.get(&real(dest)) {
                    assert_eq!(Some(inode), c.after.inodes.get(&real(source)));
                }
            }
        },
    );
}

#[test]
fn link_sigkill_after_linkat_before_completion_record_recovery_treats_as_done() {
    row_then(
        scenarios::link,
        Backend::Local,
        "step.after_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            assert_linked(c);
        },
        inferred_done,
    );
}

#[test]
fn link_sigkill_after_completion_record_step_is_stable() {
    row(
        scenarios::link,
        Backend::Local,
        "journal.completion.after_fsync@0",
        |c| {
            c.assert_status(0, "succeeded");
            assert_linked(c);
            assert!(!c.report().needs_attention());
        },
    );
}

// ----------------------------------------------------------------- Symlink

#[track_caller]
fn assert_symlinked(c: &Crashed<'_>) {
    let target = c.path("src/a.bin").to_str().unwrap().to_string();
    assert_eq!(c.node("dst/a.sym"), Some(&Node::Symlink { target }));
}

#[test]
fn symlink_sigkill_before_intent_leaves_no_trace() {
    row(
        scenarios::symlink,
        Backend::Local,
        "journal.intent.before_write@0",
        |c| {
            c.assert_status(0, "untouched");
            c.assert_absent("dst/a.sym");
        },
    );
}

#[test]
fn symlink_sigkill_after_intent_before_symlinkat_link_absent() {
    row(
        scenarios::symlink,
        Backend::Local,
        "step.before_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_absent("dst/a.sym");
        },
    );
}

#[test]
fn symlink_sigkill_after_symlinkat_before_completion_record_recovery_treats_as_done() {
    row_then(
        scenarios::symlink,
        Backend::Local,
        "step.after_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            assert_symlinked(c);
        },
        inferred_done,
    );
}

#[test]
fn symlink_sigkill_after_completion_record_step_is_stable() {
    row(
        scenarios::symlink,
        Backend::Local,
        "journal.completion.after_fsync@0",
        |c| {
            c.assert_status(0, "succeeded");
            assert_symlinked(c);
            assert!(!c.report().needs_attention());
        },
    );
}

// ------------------------------------------- Link and Symlink, overwriting

/// The link that a [`scenarios::replacing`] makes is at `path`.
#[track_caller]
fn assert_made(c: &Crashed<'_>, path: &str) {
    match &c.scenario.plan.steps[0] {
        Step::Symlink { target, .. } => {
            let target = target.clone();
            assert_eq!(c.node(path), Some(&Node::Symlink { target }), "{path}");
        }
        Step::Link { source, .. } => {
            let inode = c.after.inodes.get(&c.path(path));
            assert!(inode.is_some(), "{path}");
            assert_eq!(inode, c.after.inodes.get(&real(source)), "{path}");
        }
        step => panic!("{step:?}"),
    }
}

/// `into` and backend: a filesystem that swaps entries, and one that does not.
fn swapping_or_not() -> [(&'static str, Backend); 2] {
    let drive = crate::drives::Drive::sound(670_000);
    [("", Backend::Local), ("duet-drive/", Backend::Drive(drive))]
}

/// Runs `row` for a link of the kind over a file and over a symlink, where
/// entries are swapped and where not.
fn over_each(symbolic: bool, row: impl Fn(&dyn Fn(&World) -> Scenario, Backend, &str, bool)) {
    for over_symlink in [false, true] {
        for (into, backend) in swapping_or_not() {
            let setup = |w: &World| scenarios::replacing(w, symbolic, over_symlink, into);
            row(&setup, backend, into, over_symlink);
        }
    }
}

fn staged_link_row(symbolic: bool) {
    over_each(symbolic, |setup, backend, into, _| {
        let dest = format!("dst/{into}a.link");
        row_then(
            setup,
            backend,
            "link.replace.staged@0",
            |c| {
                c.assert_status(0, "in-flight");
                c.assert_unchanged(&dest);
                c.assert_unchanged("src/a.bin");
                let [(0, name)] = &c.report().orphaned_partials[..] else {
                    panic!("{:?}", c.report());
                };
                let partial = format!("dst/{into}{name}");
                assert_eq!(c.partials(), [c.path(&partial)]);
                assert_made(c, &partial);
            },
            |resumed| {
                // Nothing is made again over what is there: it is reported.
                let resumed = resumed.as_ref().unwrap();
                let report = resumed.report.as_ref().unwrap();
                assert_eq!(report.skipped.len(), 1, "{report:?}");
            },
        );
    });
}

#[test]
fn link_sigkill_staged_over_a_file_leaves_the_file() {
    staged_link_row(false);
}

#[test]
fn symlink_sigkill_staged_over_a_file_leaves_the_file() {
    staged_link_row(true);
}

fn swapped_link_row(symbolic: bool) {
    if !worlds_exchange() {
        return;
    }
    over_each(symbolic, |setup, backend, into, over_symlink| {
        if !into.is_empty() {
            return;
        }
        row_then(
            setup,
            backend,
            "copy.replace.exchanged@0",
            |c| {
                c.assert_status(0, "in-flight");
                assert_made(c, "dst/a.link");
                c.assert_unchanged("src/a.bin");
                let [partial] = &c.partials()[..] else {
                    panic!("{:?}", c.partials());
                };
                assert_eq!(c.report().orphaned_partials.len(), 1);
                if over_symlink {
                    let target = std::fs::read_link(partial).unwrap();
                    assert_eq!(target, Path::new(scenarios::REPLACED_TARGET));
                } else {
                    assert_eq!(std::fs::read(partial).unwrap(), scenarios::replaced());
                }
            },
            inferred_done,
        );
    });
}

#[test]
fn link_sigkill_after_the_swap_dest_is_the_link_and_the_partial_the_file() {
    swapped_link_row(false);
}

#[test]
fn symlink_sigkill_after_the_swap_dest_is_the_link_and_the_partial_the_file() {
    swapped_link_row(true);
}

fn replaced_by_a_link_row(symbolic: bool) {
    over_each(symbolic, |setup, backend, into, _| {
        row_then(
            setup,
            backend,
            "step.after_effect@0",
            |c| {
                c.assert_status(0, "in-flight");
                assert_made(c, &format!("dst/{into}a.link"));
                c.assert_no_partials();
            },
            inferred_done,
        );
    });
}

#[test]
fn link_sigkill_after_replacing_a_file_is_found_done() {
    replaced_by_a_link_row(false);
}

#[test]
fn symlink_sigkill_after_replacing_a_file_is_found_done() {
    replaced_by_a_link_row(true);
}

// -------------------------------------------------------------------- Skip

/// The fifo is exactly what it was, and nothing was made in its place.
#[track_caller]
fn assert_left_alone(c: &Crashed<'_>) {
    c.assert_unchanged("src/pipe");
    assert_eq!(c.node("src/pipe"), Some(&Node::Special { kind: "fifo" }));
    c.assert_absent("dst/pipe");
    c.assert_no_partials();
}

/// The resume ran the `Skip` again, so the entry is in a report a user
/// will actually see (`finish_by_resume` has already required that it is
/// reported exactly once, with nothing else).
#[track_caller]
fn reported_again(resumed: &Option<Resumed>) {
    let resumed = resumed.as_ref().expect("an interrupted job needs recovery");
    assert!(resumed.decision.already_applied.is_empty());
    let report = resumed
        .report
        .as_ref()
        .expect("the skip must be run again, not inferred");
    assert_eq!(report.skipped[0].reason, scenarios::SKIP_REASON);
}

#[test]
fn skip_sigkill_before_intent_leaves_no_trace() {
    row_then(
        scenarios::skip_special,
        Backend::Local,
        "journal.intent.before_write@0",
        |c| {
            c.assert_status(0, "untouched");
            assert_left_alone(c);
        },
        reported_again,
    );
}

#[test]
fn skip_sigkill_after_intent_before_completion_record_entry_untouched_and_reported_on_resume() {
    row_then(
        scenarios::skip_special,
        Backend::Local,
        "step.after_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            assert_left_alone(c);
        },
        reported_again,
    );
}

#[test]
fn skip_sigkill_after_completion_record_resume_reports_the_entry_again() {
    row_then(
        // Not `skip_special`: a job that is only the `Skip` may have its
        // `JobFinished` in the same journal batch as the `Completion`
        // this row dies after, and is then finished, not interrupted
        // (see the fixture). Here a step is still owed.
        scenarios::skip_special_then_symlink,
        Backend::Local,
        "journal.completion.after_fsync@0",
        |c| {
            c.assert_status(0, "skipped");
            assert_left_alone(c);
            c.assert_absent("dst/a.sym");
            // Not finished: `JobFinished` never made it, and the only
            // report naming the fifo was in the process that died.
            assert!(c.report().was_interrupted());
            assert!(c.report().needs_attention());
            // ...and the fifo is part of what is owed in its own right,
            // not only because the symlink after it is.
            assert_eq!(c.report().unsuccessful_steps, vec![0]);
            assert!(
                c.report().remaining_steps().contains(&0),
                "the Skip itself must be run again"
            );
        },
        reported_again,
    );
}

// ----------------------------------------------------------------- SetMeta

#[track_caller]
fn assert_meta(c: &Crashed<'_>, mode: u32, mtime_secs: i64) {
    match c.node("dst/a.bin") {
        Some(Node::File {
            mode: got_mode,
            mtime,
            ..
        }) => {
            assert_eq!(*got_mode, Some(mode), "mode");
            assert_eq!(mtime.map(|(secs, _)| secs), Some(mtime_secs), "mtime");
        }
        other => panic!("dst/a.bin must be a file, found {other:?}"),
    }
    // Whatever happened to the metadata, the bytes are the original ones.
    c.assert_content_of("dst/a.bin", "dst/a.bin");
}

const SET_META_OLD_MTIME: i64 = 1_600_000_000;

#[test]
fn setmeta_sigkill_before_intent_leaves_no_trace() {
    row(
        scenarios::set_meta,
        Backend::Local,
        "journal.intent.before_write@0",
        |c| {
            c.assert_status(0, "untouched");
            c.assert_unchanged("dst/a.bin");
        },
    );
}

#[test]
fn setmeta_sigkill_after_intent_before_any_field_applied_target_untouched() {
    row(
        scenarios::set_meta,
        Backend::Local,
        "step.before_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_unchanged("dst/a.bin");
        },
    );
}

#[test]
fn setmeta_sigkill_mid_apply_content_untouched_and_reapply_is_idempotent() {
    // Mode is applied, timestamps are not: genuinely neither old nor new.
    row(
        scenarios::set_meta,
        Backend::Local,
        "vfs.set_meta.phase_done@1",
        |c| {
            c.assert_status(0, "in-flight");
            assert_meta(c, scenarios::SET_META_NEW_MODE, SET_META_OLD_MTIME);
        },
    );
}

#[test]
fn setmeta_sigkill_mid_apply_read_only_with_xattr_owner_write_is_transient() {
    // Killed with the mode on but the xattr not: the file shows the
    // transient owner-writable mode, and a resume ends at the exact mode
    // with the xattr.
    for resume_it in [true, false] {
        let world = World::new();
        let scenario = scenarios::set_meta_read_only_with_xattr(&world);
        let before = world.capture();
        crash_at(
            &world,
            &scenario.spec(&world, Backend::Local),
            "vfs.set_meta.phase_done@1",
        );
        let crashed = inspect(&world, &scenario, before);
        crashed.assert_status(0, "in-flight");
        assert_meta(
            &crashed,
            scenarios::SET_META_RO_TRANSIENT_MODE,
            SET_META_OLD_MTIME,
        );
        if !resume_it {
            finish_by_discard(&crashed, Backend::Local);
            continue;
        }
        finish_by_resume(&crashed, Backend::Local);
        let target = crashed.path("dst/a.bin");
        let meta = block_on(LocalFs.stat(&vp(&target), false)).unwrap();
        assert_eq!(
            meta.mode.map(|m| m & 0o7777),
            Some(scenarios::SET_META_RO_NEW_MODE)
        );
        assert_eq!(
            meta.xattrs
                .unwrap_or_default()
                .get(scenarios::SET_META_RO_XATTR)
                .map(Vec::as_slice),
            Some(b"kept".as_slice()),
            "the resumed SetMeta must have set the xattr (this filesystem must store user. \
             xattrs: tmpfs does from Linux 6.6)"
        );
    }
}

#[test]
fn setmeta_sigkill_after_all_fields_applied_before_completion_record_reapply_is_harmless() {
    row(
        scenarios::set_meta,
        Backend::Local,
        "step.after_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            assert_meta(
                c,
                scenarios::SET_META_NEW_MODE,
                scenarios::SET_META_NEW_MTIME,
            );
        },
    );
}

#[test]
fn setmeta_sigkill_after_completion_record_step_is_stable() {
    row(
        scenarios::set_meta,
        Backend::Local,
        "journal.completion.after_fsync@0",
        |c| {
            c.assert_status(0, "succeeded");
            assert_meta(
                c,
                scenarios::SET_META_NEW_MODE,
                scenarios::SET_META_NEW_MTIME,
            );
            assert!(!c.report().needs_attention());
        },
    );
}

// ------------------------------------------------------------------ Remove

#[test]
fn remove_sigkill_before_intent_leaves_no_trace() {
    for setup in [
        scenarios::remove_file as fn(&World) -> Scenario,
        scenarios::remove_tree,
    ] {
        row(
            setup,
            Backend::Local,
            "journal.intent.before_write@0",
            |c| {
                c.assert_status(0, "untouched");
                // Nothing at all has changed, anywhere.
                compare(&c.before, &c.after).unwrap();
            },
        );
    }
}

#[test]
fn remove_sigkill_after_intent_before_removal_target_untouched_undo_data_present() {
    for setup in [
        scenarios::remove_file as fn(&World) -> Scenario,
        scenarios::remove_tree,
    ] {
        row(setup, Backend::Local, "step.before_effect@0", |c| {
            c.assert_status(0, "in-flight");
            compare(&c.before, &c.after).unwrap();
            // The journal already says, durably, what was about to be
            // deleted -- before a single byte was.
            let report = c.report();
            assert_eq!(report.incomplete_steps, vec![0]);
            assert!(matches!(report.plan.steps[0], Step::Remove { .. }));
        });
    }
}

#[test]
fn remove_sigkill_mid_removal_file_or_emptydir_target_absent_or_fully_present() {
    storm_rounds(|| StormKind::RemoveFile, Backend::Local, |_| {});
    storm_rounds(|| StormKind::RemoveEmptyDir, Backend::Local, |_| {});
}

#[test]
fn remove_sigkill_mid_recursive_removal_partial_is_bounded_and_resumable_no_escape() {
    // Killed after 1, 4 and 8 of the subtree's entries are gone.
    for nth in [1, 4, 8] {
        row(
            scenarios::remove_tree,
            Backend::Local,
            &format!("vfs.remove_recursive.unlinked#{nth}"),
            |c| {
                c.assert_status(0, "in-flight");
                // Bounded: exactly `nth` entries of the subtree are gone,
                // each one a member of it...
                let tree = c.path("src/tree");
                let was = c
                    .before
                    .nodes
                    .keys()
                    .filter(|p| p.starts_with(&tree))
                    .count();
                let is = c
                    .after
                    .nodes
                    .keys()
                    .filter(|p| p.starts_with(&tree))
                    .count();
                assert_eq!(was - is, nth, "entries removed so far");
                // ...and nothing outside it was touched: not the sibling,
                // and not what the symlink inside the tree points at.
                c.assert_unchanged("src/sibling.bin");
                c.assert_unchanged("outside/precious.bin");
                c.assert_unchanged("outside");
            },
        );
    }
}

#[test]
fn remove_sigkill_after_removal_before_completion_record_recovery_infers_success() {
    for setup in [
        scenarios::remove_file as fn(&World) -> Scenario,
        scenarios::remove_empty_dir,
        scenarios::remove_tree,
    ] {
        row_then(
            setup,
            Backend::Local,
            "step.after_effect@0",
            |c| {
                c.assert_status(0, "in-flight");
                let target = real(match &c.scenario.plan.steps[0] {
                    Step::Remove { target, .. } => target,
                    _ => unreachable!(),
                });
                assert!(c.after.get(&target).is_none(), "the target is gone");
            },
            inferred_done,
        );
    }
}

#[test]
fn remove_sigkill_after_completion_record_step_is_stable() {
    for setup in [
        scenarios::remove_file as fn(&World) -> Scenario,
        scenarios::remove_tree,
    ] {
        row(
            setup,
            Backend::Local,
            "journal.completion.after_fsync@0",
            |c| {
                c.assert_status(0, "succeeded");
                assert!(!c.report().needs_attention());
            },
        );
    }
}

// ------------------------------------------------------------------ Verify

fn verify_matching(world: &World) -> Scenario {
    scenarios::verify(world, true)
}

#[track_caller]
fn assert_verify_touched_nothing(c: &Crashed<'_>) {
    compare(&c.before, &c.after).expect("a verify writes nothing, wherever it is killed");
}

#[test]
fn verify_sigkill_before_intent_leaves_no_trace() {
    row(
        verify_matching,
        Backend::Local,
        "journal.intent.before_write@0",
        |c| {
            c.assert_status(0, "untouched");
            assert_verify_touched_nothing(c);
        },
    );
}

#[test]
fn verify_sigkill_after_intent_before_hash_no_side_effect() {
    row(
        verify_matching,
        Backend::Local,
        "step.before_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            assert_verify_touched_nothing(c);
        },
    );
}

#[test]
fn verify_sigkill_mid_hash_computation_no_side_effect_reruns_cleanly() {
    row(verify_matching, Backend::Local, "verify.mid_hash", |c| {
        c.assert_status(0, "in-flight");
        assert_verify_touched_nothing(c);
    });
}

#[test]
fn verify_sigkill_after_result_computed_before_completion_record_reruns_conservatively() {
    row_then(
        verify_matching,
        Backend::Local,
        "step.after_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            assert_verify_touched_nothing(c);
        },
        |resumed| {
            // The lost result is not trusted: the comparison runs again.
            let resumed = resumed.as_ref().unwrap();
            assert!(resumed.decision.already_applied.is_empty());
            assert_eq!(resumed.decision.redo, vec![0]);
            assert!(resumed.report.is_some());
        },
    );
}

#[test]
fn verify_sigkill_after_completion_record_step_is_stable_and_failed_verify_blocks_source_unlink() {
    row(
        verify_matching,
        Backend::Local,
        "journal.completion.after_fsync@0",
        |c| {
            c.assert_status(0, "succeeded");
            assert_verify_touched_nothing(c);
            assert!(!c.report().needs_attention());
        },
    );

    // The other durable outcome: the verify *failed*, and the process died
    // with the source's `Remove` -- gated on that verify -- still ahead.
    // Three places the kill can land; in each the source must survive the
    // crash *and* the resume, and the resume must report the mismatch
    // rather than quietly finish the move.
    for failpoint in [
        // the failed completion is durable, the Remove not yet journaled.
        // (A `Verify`'s `Completion` is not awaited; this point is still
        // deterministic because the `Remove` after it has an awaited
        // `Intent`, so `JobFinished` cannot share the batch. Do not
        // reduce the fixture to the `Verify` alone.)
        "journal.completion.after_fsync@0",
        // the Remove's intent is durable too (it would be skipped next)
        "journal.intent.after_fsync@1",
        // its skip is decided but not yet journaled
        "step.after_effect@1",
    ] {
        let world = World::new();
        let scenario = scenarios::verify(&world, false);
        let before = world.capture();
        crash_at(&world, &scenario.spec(&world, Backend::Local), failpoint);
        let crashed = inspect(&world, &scenario, before);
        crashed.assert_status(0, "failed");
        crashed.assert_unchanged("src/a.bin");
        crashed.assert_unchanged("dst/a.bin");

        let report = crashed.report();
        assert!(
            report.needs_attention(),
            "{failpoint}: the move is unfinished"
        );
        let resumed = resume(&world, Backend::Local, report);
        let job = resumed.report.expect("the remainder must be re-run");
        assert_eq!(
            job.errors.len(),
            1,
            "{failpoint}: the resume must surface the failed verify: {job:?}"
        );
        assert_eq!(
            job.skipped.len(),
            1,
            "{failpoint}: the gated Remove must be skipped, not run: {job:?}"
        );
        let finished = world.capture();
        compare(&crashed.before, &finished).unwrap_or_else(|why| {
            panic!("{failpoint}: a source whose copy failed verification was touched:\n{why}")
        });
    }
}

// ---------------------------------------------------------- WriteTrashInfo

#[track_caller]
fn assert_not_trashed(c: &Crashed<'_>) {
    c.assert_unchanged("src/a.bin");
    c.assert_absent("data/Trash/files/a.bin");
}

#[test]
fn writetrashinfo_sigkill_before_intent_leaves_no_trace() {
    row(
        scenarios::trash_one,
        Backend::Local,
        "journal.intent.before_write@0",
        |c| {
            c.assert_status(0, "untouched");
            assert_not_trashed(c);
            c.assert_absent("data/Trash/info/a.bin.trashinfo");
            c.assert_no_partials();
        },
    );
}

#[test]
fn writetrashinfo_sigkill_after_intent_before_write_sidecar_absent() {
    row(
        scenarios::trash_one,
        Backend::Local,
        "step.before_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            assert_not_trashed(c);
            c.assert_absent("data/Trash/info/a.bin.trashinfo");
            c.assert_no_partials();
        },
    );
}

#[test]
fn writetrashinfo_sigkill_mid_write_sidecar_absent_and_staging_file_marked() {
    for failpoint in ["trashinfo.before_commit", "vfs.write.before_publish"] {
        row(scenarios::trash_one, Backend::Local, failpoint, |c| {
            c.assert_status(0, "in-flight");
            assert_not_trashed(c);
            c.assert_absent("data/Trash/info/a.bin.trashinfo");
            // The backend's staging sibling: marked, and nothing a trash
            // listing would mistake for a sidecar.
            let partials = c.partials();
            assert_eq!(partials.len(), 1, "{partials:?}");
            assert_eq!(
                partials[0].parent(),
                Some(c.path("data/Trash/info").as_path())
            );
        });
    }
}

#[test]
fn writetrashinfo_sigkill_after_write_before_completion_record_recovery_completes_the_trash() {
    row_then(
        scenarios::trash_one,
        Backend::Local,
        "step.after_effect@0",
        |c| {
            c.assert_status(0, "in-flight");
            c.assert_status(1, "untouched");
            assert_not_trashed(c);
            assert!(c.node("data/Trash/info/a.bin.trashinfo").is_some());
        },
        |resumed| {
            // The sidecar is recognised as written (a redo would collide
            // with it and block the move gated on it); only the move runs.
            let resumed = resumed.as_ref().unwrap();
            assert_eq!(resumed.decision.already_applied, vec![0]);
            assert_eq!(resumed.decision.redo, vec![1]);
        },
    );
}

#[test]
fn writetrashinfo_sigkill_after_completion_record_content_not_yet_moved_is_resumable() {
    row(
        scenarios::trash_one,
        Backend::Local,
        "journal.completion.after_fsync@0",
        |c| {
            c.assert_status(0, "succeeded");
            assert_not_trashed(c);
            // The sidecar-before-content ordering: an orphaned sidecar is
            // harmless, an orphaned trashed file with no sidecar is not.
            assert!(c.node("data/Trash/info/a.bin.trashinfo").is_some());
            assert!(c.report().needs_attention(), "the move is still owed");
        },
    );
}

/// The device guard's rows (`docs/crash-safety.md`, "Device guard"): a
/// cross-device move onto a drive that is unmounted right after the
/// second file is published, killed at `failpoint`. The kill lands while
/// the drive is away; the recovery runs once it is back, under another
/// device number (`unmount::Device::Remounted`).
#[track_caller]
fn device_guard_row(failpoint: &str, at_crash: impl Fn(&Crashed<'_>)) {
    use crate::unmount::{Device, MOUNT_MARKER};
    for resume_it in [true, false] {
        let world = World::with_second_device();
        let scenario = scenarios::move_tree_onto_a_drive(&world);
        let before = world.capture();
        let mut spec = scenario.spec(&world, Backend::Device(Device::UnmountAfterPublishes(2)));
        // One copy at a time: the second publish is the last thing done on
        // the drive before it goes, with nothing else racing it.
        spec.concurrency = 1;
        crash_at(&world, &spec, failpoint);
        let crashed = inspect(&world, &scenario, before);
        // Nothing was published on the drive after it went: exactly the
        // two files published before.
        let drive = world.far().join(MOUNT_MARKER);
        let published = crashed
            .after
            .nodes
            .iter()
            .filter(|(path, node)| {
                path.starts_with(&drive)
                    && matches!(node, Node::File { .. })
                    && !crate::model::is_partial(path)
            })
            .count();
        assert_eq!(
            published, 2,
            "files on the drive: {:#?}",
            crashed.after.nodes
        );
        // No source was removed: every source file is where it was.
        for (path, node) in &crashed.before.nodes {
            if path.starts_with(world.root.join("src")) {
                assert_eq!(crashed.after.get(path), Some(node), "{}", path.display());
            }
        }
        assert!(crashed.report().was_interrupted());
        at_crash(&crashed);
        let back = Backend::Device(Device::Remounted);
        if resume_it {
            finish_by_resume(&crashed, back);
        } else {
            finish_by_discard(&crashed, back);
        }
    }
}

#[test]
fn deviceguard_sigkill_when_the_guard_stops_the_job_nothing_after_the_unmount_is_written() {
    device_guard_row("guard.stopped", |c| {
        // The step that found the drive gone is in flight: intent, no
        // completion.
        assert!(
            c.statuses
                .iter()
                .any(|status| matches!(status, StepStatus::InFlight { .. })),
            "{:?}",
            c.statuses
        );
    });
}

#[test]
fn deviceguard_sigkill_after_the_stopped_job_is_reported_before_job_finished_resume_finishes() {
    // The job has stopped and reported; whether the failures' own
    // (unawaited) completions made it to disk before the kill is up to the
    // journal writer's batching, so the row claims only what
    // `device_guard_row` checks: nothing published after the unmount, no
    // source removed, and a journal that recovery finishes.
    device_guard_row("journal.job_finished.before_write", |_| {});
}

// -- One folder seen twice (not a step kind) ---------------------------------

#[test]
fn onefolder_sigkill_while_the_mark_is_in_the_destination_recovery_removes_it() {
    crate::second_mount::killed_at("one_folder.marked", false);
}

#[test]
fn onefolder_sigkill_while_the_mark_is_in_the_sources_folder_too_recovery_removes_both() {
    crate::second_mount::killed_at("one_folder.marked_source", true);
}

// -- Items with the same name (not a step kind) ------------------------------

/// The index of the step of `plan` that writes `name` in the destination.
fn step_writing(plan: &duet_ops::Plan, name: &str) -> usize {
    plan.steps
        .iter()
        .position(|step| match step {
            Step::Rename { dest, .. }
            | Step::CopyFile { dest, .. }
            | Step::Reflink { dest, .. } => dest.inner().file_name() == Some(name),
            _ => false,
        })
        .unwrap_or_else(|| panic!("no step writes {name}: {:?}", plan.steps))
}

#[test]
fn samename_sigkill_after_the_renamed_rename_before_its_completion_resume_keeps_all_three() {
    use duet_ops::JobKind;
    use scenarios::SameName;
    let setup = |world: &World| scenarios::same_name(world, SameName::Files, JobKind::Move, false);
    let probe = World::new();
    let index = step_writing(&setup(&probe).plan, "mod (2).rs");
    row_then(
        setup,
        Backend::Local,
        &format!("step.after_effect@{index}"),
        |c| {
            c.assert_status(index, "in-flight");
            c.assert_content_of("dst/mod (2).rs", "b/mod.rs");
            c.assert_absent("b/mod.rs");
            // The first item is where its own name put it, untouched by
            // the second; the third has not moved.
            c.assert_content_of("dst/mod.rs", "a/mod.rs");
            c.assert_unchanged("c/mod.rs");
            c.assert_absent("dst/mod (3).rs");
        },
        |resumed| {
            let resumed = resumed.as_ref().expect("a dangling rename needs recovery");
            assert!(
                resumed.decision.already_applied.contains(&(index as u32)),
                "recovery must recognise the renamed item's move as done: {:?}",
                resumed.decision.already_applied
            );
        },
    );
}

#[test]
fn samename_sigkill_after_a_renamed_copy_is_published_across_devices_resume_removes_no_source_early()
 {
    use duet_ops::JobKind;
    use scenarios::SameName;
    let setup = |world: &World| scenarios::same_name(world, SameName::Files, JobKind::Move, true);
    let probe = World::with_second_device();
    let index = step_writing(&setup(&probe).plan, "mod (2).rs");
    row_in(
        World::with_second_device,
        setup,
        Backend::Local,
        &format!("step.after_effect@{index}"),
        |c| {
            c.assert_status(index, "in-flight");
            let far = c.world.far().join("dst");
            let (len, hash) = match c.after.get(&far.join("mod (2).rs")) {
                Some(Node::File { len, hash, .. }) => (*len, *hash),
                other => panic!("the renamed copy must be published, found {other:?}"),
            };
            match c.before.get(&c.path("b/mod.rs")) {
                Some(Node::File {
                    len: l, hash: h, ..
                }) => assert_eq!((*l, *h), (len, hash)),
                other => panic!("b/mod.rs existed before the job: {other:?}"),
            }
            // No removal has run yet: every source is still there.
            for source in ["a/mod.rs", "b/mod.rs", "c/mod.rs"] {
                c.assert_unchanged(source);
            }
        },
        |_| {},
    );
}

/// `README.md` and `readme.md` moved onto a filesystem that ignores case:
/// the job is killed once the first is in place. The resume is a new job;
/// to it, the first item's entry is "a file that was there", which an
/// "overwrite all" policy would replace -- after the move removed its
/// source. The resumed plan claims it ([`duet_ops::Plan::claimed`]), so the
/// second item is refused and both files survive.
#[test]
fn samename_sigkill_after_one_of_two_case_twins_is_moved_resume_does_not_overwrite_it() {
    use duet_ops::{CancelToken, ConflictPolicy, JobKind, PlanOptions, plan_move};
    use duet_types::ErrorKind;

    use crate::harness::{pattern, write_file};
    use crate::same_name::{FoldCaseFs, NOCASE};

    let content = |tree: &Tree, path: &Path| match tree.get(path) {
        Some(Node::File { len, hash, .. }) => Some((*len, *hash)),
        _ => None,
    };
    for resume_it in [true, false] {
        let world = World::new();
        let a = world.root.join("a/README.md");
        let b = world.root.join("b/readme.md");
        write_file(&a, &pattern(60, 7000));
        write_file(&b, &pattern(61, 9000));
        let dst = world.root.join(NOCASE);
        std::fs::create_dir_all(&dst).unwrap();
        let plan = block_on(plan_move(
            &FoldCaseFs::default(),
            &[vp(&a), vp(&b)],
            &vp(&dst),
            PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            },
            &CancelToken::new(),
        ))
        .unwrap();
        assert!(
            plan.renamed.is_empty(),
            "two names to the planner: {plan:?}"
        );
        let scenario = Scenario::planned(JobKind::Move, plan);
        let before = world.capture();
        crash_at(
            &world,
            &scenario.spec(&world, Backend::FoldCase),
            "step.after_effect@0",
        );

        // The one entry the stick keeps for both names holds the first
        // item; the second has not moved.
        let stored = dst.join("readme.md");
        let after = world.capture();
        assert_eq!(content(&after, &stored), content(&before, &a));
        assert!(after.get(&a).is_none(), "the first item has moved");
        assert_eq!(after.get(&b), before.get(&b));
        check_no_content_lost(&before, &after, &[]).unwrap();

        let report = world.scan(JOB).expect("the killed job needs recovery");
        if resume_it {
            let resumed = resume(&world, Backend::FoldCase, &report);
            assert!(
                resumed.decision.already_applied.contains(&0),
                "{:?}",
                resumed.decision
            );
            assert!(
                resumed
                    .decision
                    .plan
                    .claimed
                    .contains(&vp(&dst.join("README.md"))),
                "the resumed plan must claim what the first run wrote: {:?}",
                resumed.decision.plan
            );
            let job = resumed.report.expect("the second item was still to move");
            assert!(
                job.errors.iter().any(|e| e.kind == ErrorKind::Conflict),
                "the second item must be refused, not moved over the first: {job:?}"
            );
        } else {
            discard(&world, Backend::FoldCase, &report);
        }
        let finished = world.capture();
        assert_eq!(content(&finished, &stored), content(&before, &a));
        assert_eq!(
            finished.get(&b),
            before.get(&b),
            "the refused item keeps its source"
        );
        assert!(finished.partials().is_empty(), "{:?}", finished.partials());
        check_no_content_lost(&before, &finished, &[]).unwrap();
        assert_nothing_left_to_recover(&world);
    }
}

// -- Alternate names (journal record `Landed`) -------------------------------

/// `src/a.bin` copied onto a destination where a different `a.bin` already
/// is, with "auto-rename": the copy goes to an alternate name, journaled by
/// a `Landed` record before it is published. Killed at `failpoint`, then
/// resumed or discarded. Whatever happened, the file that was there keeps
/// its content, mode and mtime, and the source's content exists exactly as
/// it was; after a resume it exists once, under an `a (N).bin`, with the
/// source's own mode and mtime.
#[track_caller]
fn landed_row(failpoint: &str, at_crash: impl Fn(&World, &Tree, &Tree)) {
    use std::os::unix::fs::PermissionsExt;

    use duet_ops::{CancelToken, ConflictPolicy, JobKind, PlanOptions, plan_copy};

    use crate::harness::{pattern, set_mtime, write_file};

    for resume_it in [true, false] {
        let world = World::new();
        let source = world.root.join("src/a.bin");
        write_file(&source, &pattern(1, 4000));
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
        set_mtime(&source, 1_600_000_000);
        let dst = world.root.join("dst");
        let existing = dst.join("a.bin");
        write_file(&existing, &pattern(2, 2500));
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
        set_mtime(&existing, 1_500_000_000);
        let plan = block_on(plan_copy(
            &LocalFs,
            &[vp(&source)],
            &vp(&dst),
            PlanOptions {
                default_conflict: ConflictPolicy::AutoRename,
                ..PlanOptions::default()
            },
            &CancelToken::new(),
        ))
        .unwrap();
        let scenario = Scenario::planned(JobKind::Copy, plan);
        let before = world.capture();
        crash_at(&world, &scenario.spec(&world, Backend::Local), failpoint);
        let after = world.capture();
        assert_eq!(after.get(&existing), before.get(&existing));
        check_no_content_lost(&before, &after, &[]).unwrap();
        at_crash(&world, &before, &after);

        let report = world.scan(JOB).expect("the killed job needs recovery");
        if resume_it {
            resume(&world, Backend::Local, &report);
        } else {
            discard(&world, Backend::Local, &report);
        }
        let finished = world.capture();
        assert_eq!(
            finished.get(&existing),
            before.get(&existing),
            "the file that was there must keep its content, mode and mtime"
        );
        assert!(finished.partials().is_empty(), "{:?}", finished.partials());
        check_no_content_lost(&before, &finished, &[]).unwrap();
        if resume_it {
            let copies: Vec<_> = finished
                .nodes
                .iter()
                .filter(|(path, node)| {
                    path.parent() == Some(dst.as_path())
                        && path != &&existing
                        && Some(*node) == before.get(&source)
                })
                .collect();
            assert_eq!(
                copies.len(),
                1,
                "the source must arrive once, with its own mode and mtime: {:#?}",
                finished.nodes
            );
        }
        assert_nothing_left_to_recover(&world);
    }
}

#[test]
fn landed_sigkill_after_the_landed_record_before_the_alternate_is_published_resume_copies_once() {
    landed_row("journal.landed.after_fsync@0", |world, _, after| {
        let landed = &world.scan(JOB).unwrap().plan.landed;
        assert_eq!(landed.len(), 1, "the Landed record is durable: {landed:?}");
        assert!(
            after.get(&real(&landed[0].dest)).is_none(),
            "nothing is published under the alternate yet"
        );
    });
}

#[test]
fn landed_sigkill_after_the_alternate_is_published_before_completion_resume_finds_it_there() {
    landed_row("step.after_effect@0", |world, before, after| {
        let landed = &world.scan(JOB).unwrap().plan.landed;
        assert_eq!(landed.len(), 1, "{landed:?}");
        let alternate = real(&landed[0].dest);
        let content = |tree: &Tree, path: &Path| match tree.get(path) {
            Some(Node::File { len, hash, .. }) => Some((*len, *hash)),
            _ => None,
        };
        assert_eq!(
            content(after, &alternate),
            content(before, &world.root.join("src/a.bin")),
            "the copy is complete under the alternate name"
        );
    });
}

#[test]
fn landed_sigkill_after_the_renamed_copys_completion_before_its_setmeta_resume_leaves_the_file_that_was_there_alone()
 {
    landed_row("step.before_effect@1", |world, _, _| {
        let report = world.scan(JOB).unwrap();
        assert_eq!(report.plan.landed.len(), 1, "{:?}", report.plan.landed);
        assert!(
            report.incomplete_steps.contains(&1),
            "the SetMeta is in flight: {report:?}"
        );
    });
}

/// A folder that can be entered but not listed: the resume goes on all the
/// same, or the journal would come back at every start.
#[test]
fn rename_sigkill_in_a_folder_that_cannot_be_listed_is_settled() {
    use std::os::unix::fs::PermissionsExt as _;
    if rustix::process::geteuid().is_root() {
        return;
    }
    for resume_it in [true, false] {
        let world = World::new();
        let scenario = scenarios::rename(&world);
        let spec = scenario.spec(&world, Backend::Local);
        crash_at(&world, &spec, "step.before_effect@0");
        let mode = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(world.root.join("src"), mode).unwrap();
        };
        mode(0o300);
        let report = world.scan(JOB).unwrap();
        if resume_it {
            let report = resume(&world, Backend::Local, &report).report.unwrap();
            assert!(report.errors.is_empty() && report.skipped.is_empty());
            assert!(world.root.join("dst/a.bin").exists());
        } else {
            discard(&world, Backend::Local, &report);
        }
        mode(0o700);
        assert_nothing_left_to_recover(&world);
    }
}

/// The scratch files that show whether inode numbers can be trusted, from a
/// kill between making and removing them: nothing has been renamed yet.
#[test]
fn rename_sigkill_while_looking_at_inode_numbers_leaves_no_scratch_file() {
    for resume_it in [true, false] {
        let world = world_without_rename_flags();
        let scenario = scenarios::rename(&world);
        let spec = scenario.spec(&world, Backend::Local);
        crash_at(&world, &spec, "vfs.rename.numbers");
        assert_eq!(world.capture().partials().len(), 3);
        let report = world.scan(JOB).unwrap();
        if resume_it {
            resume(&world, Backend::Local, &report);
        } else {
            discard(&world, Backend::Local, &report);
        }
        assert!(world.capture().partials().is_empty());
        let names = ["src/a.bin", "dst/a.bin"].map(|n| world.root.join(n).exists());
        assert_eq!(names, [!resume_it, resume_it]);
        assert_nothing_left_to_recover(&world);
    }
}

/// A private-looking name that is a hard link to the source from before the
/// job, and a kill before the rename: the name goes, but the rename has not
/// been done, whether or not something is at the new name.
#[test]
fn rename_sigkill_before_the_rename_beside_a_planted_link_is_not_called_done() {
    for resume_it in [true, false] {
        for taken in ["", "other", "same file"] {
            let world = world_without_rename_flags();
            let scenario = scenarios::rename(&world);
            let spec = scenario.spec(&world, Backend::Local);
            crash_at(&world, &spec, "step.before_effect@0");
            let (old, new) = (world.root.join("src/a.bin"), world.root.join("dst/a.bin"));
            let planted = world.root.join("src/.duet-partial-1f-a.bin.renamed");
            std::fs::hard_link(&old, &planted).unwrap();
            match taken {
                "other" => std::fs::write(&new, b"other").unwrap(),
                "same file" => std::fs::hard_link(&old, &new).unwrap(),
                _ => {}
            }
            let mine = std::fs::read(&old).unwrap();
            let report = world.scan(JOB).unwrap();
            if resume_it {
                let resumed = resume(&world, Backend::Local, &report);
                assert_eq!(resumed.decision.already_applied, [] as [u32; 0], "{taken}");
                let report = resumed.report.expect("the rename is still to be done");
                assert_eq!(report.skipped.is_empty(), taken.is_empty(), "{report:?}");
            } else {
                discard(&world, Backend::Local, &report);
            }
            assert!(!planted.exists());
            let moved = resume_it && taken.is_empty();
            assert_eq!(std::fs::read(&old).ok(), (!moved).then(|| mine.clone()));
            if moved {
                assert_eq!(std::fs::read(&new).unwrap(), mine);
            } else if taken == "other" {
                assert_eq!(std::fs::read(&new).unwrap(), b"other");
            }
            assert_nothing_left_to_recover(&world);
        }
    }
}
