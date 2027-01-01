// SPDX-License-Identifier: MIT
//! A step that panics (`docs/crash-safety.md`, "A step that panics"): the job ends
//! and names it, nothing gated on it runs, and the journal offers the job again,
//! as after a crash.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use duet_ops::{
    Again, ConflictPolicy, ConflictPrompt, ConflictResolution, ConflictResolver, ExecutionControl,
    Interrupted, Job, JobEvent, JobId, JobKind, JobOutcome, JobReport, JobState, Journal,
    JournalRecord, NotAgain, NotTaken, Plan, PlanOptions, QueueManager, RemoveMode, ResumeError,
    Step, execute, run_again,
};
use duet_vfs::LocalFs;

use crate::harness::{Backend, JOB, World, block_on, panic_at, resume, vp, write_file};
use crate::model::real;
use crate::scenarios::{self, CopyOpts, Scenario};
use crate::sigkill_matrix::{Crashed, finish_by_resume, inspect};
use crate::unmount::{Device, DeviceFs};

const MISTAKE: &str = "a mistake in Duet stopped the job";

/// Runs the job of `setup` in a child in which `failpoint` panics, and looks at what
/// that left as if the child had been killed there.
#[track_caller]
fn panics(
    setup: impl Fn(&World) -> Scenario,
    new_world: fn() -> World,
    backend: Backend,
    failpoint: &str,
    look: impl Fn(&Crashed<'_>, &JobReport),
) {
    let world = new_world();
    let scenario = setup(&world);
    let before = world.capture();
    let report = panic_at(&world, &scenario.spec(&world, backend), failpoint);
    let crashed = inspect(&world, &scenario, before);
    assert!(!report.errors.is_empty(), "{failpoint}: {report:?}");
    assert!(report.finished_at.is_some(), "{failpoint}: {report:?}");
    let offered = crashed.report().was_interrupted() && crashed.report().needs_attention();
    assert!(offered, "{failpoint}: {:?}", crashed.report());
    look(&crashed, &report);
    finish_by_resume(&crashed, backend);
}

/// `step` is the one the report says panicked, by its path, and the only one.
#[track_caller]
fn names_the_step(crashed: &Crashed<'_>, report: &JobReport, step: usize) {
    names_the_step_left(crashed, report, step, "in-flight");
}

/// The same, with the step `left` so in the journal.
#[track_caller]
fn names_the_step_left(crashed: &Crashed<'_>, report: &JobReport, step: usize, left: &str) {
    let its_own = |e: &&duet_ops::StepFailure| e.message.starts_with(MISTAKE);
    let said: Vec<_> = report.errors.iter().filter(its_own).collect();
    assert_eq!(said.len(), 1, "step {step}: {report:?}");
    assert_eq!(said[0].step_index as usize, step, "{report:?}");
    assert!(said[0].path.is_some(), "{report:?}");
    crashed.assert_status(step, left);
}

#[test]
fn data_safety_a_copy_that_panics_ends_its_job_and_can_be_gone_on_with() {
    let whole = |crashed: &Crashed<'_>| crashed.assert_content_of("dst/a.bin", "src/a.bin");
    let none = |crashed: &Crashed<'_>| crashed.assert_absent("dst/a.bin");
    type Then = fn(&Crashed<'_>);
    let cases: [(&str, CopyOpts, Backend, Then); 6] = [
        (
            "step.before_effect@0",
            CopyOpts::small(),
            Backend::Local,
            none,
        ),
        (
            "copy.mid_write@0",
            CopyOpts::multi_chunk(),
            Backend::Buffered,
            none,
        ),
        (
            "copy.awaiting_data_sync@0",
            CopyOpts::small(),
            Backend::Local,
            none,
        ),
        (
            "copy.before_publish@0",
            CopyOpts::small(),
            Backend::Local,
            none,
        ),
        (
            "copy.awaiting_entry_sync@0",
            CopyOpts::small(),
            Backend::Local,
            whole,
        ),
        (
            "step.after_effect@0",
            CopyOpts::small(),
            Backend::Local,
            whole,
        ),
    ];
    for (failpoint, opts, backend, then) in cases {
        let (size, reflink) = (opts.size, opts.reflink);
        let setup = |world: &World| {
            let opts = CopyOpts {
                size,
                reflink,
                replace_existing: false,
            };
            scenarios::copy_file(world, opts)
        };
        panics(setup, World::new, backend, failpoint, |crashed, report| {
            names_the_step(crashed, report, 0);
            then(crashed);
        });
    }
}

/// What was there is at its name or at the copy's scratch name.
#[test]
fn data_safety_a_copy_that_panics_while_it_replaces_a_file_loses_neither() {
    let setup = |world: &World| scenarios::copy_file(world, CopyOpts::small().replacing());
    for failpoint in [
        "step.before_effect@0",
        "copy.before_publish@0",
        "copy.replace.exchanged@0",
        "step.after_effect@0",
    ] {
        panics(
            setup,
            World::new,
            Backend::Local,
            failpoint,
            |crashed, report| {
                names_the_step(crashed, report, 0);
            },
        );
    }
}

/// `crashed` still has every source whose copy the journal does not call done.
#[track_caller]
fn sources_stay(crashed: &Crashed<'_>, at: &str) {
    use crate::model::StepStatus;
    let steps = &crashed.scenario.plan.steps;
    for (i, step) in steps.iter().enumerate() {
        let Step::CopyFile { source, .. } = step else {
            continue;
        };
        if !matches!(crashed.statuses[i], StepStatus::Succeeded) {
            let source = real(source);
            assert_eq!(
                crashed.after.get(&source),
                crashed.before.get(&source),
                "{at}: {source:?}"
            );
        }
    }
}

#[test]
fn data_safety_whatever_step_of_a_move_panics_no_source_goes_without_its_copy() {
    let setup = |world: &World| scenarios::move_tree_across_devices(world, false);
    let plan = setup(&World::with_second_device()).plan;
    let steps = plan.steps.len();
    assert!(steps > 10, "{steps}");
    // A folder is on record as made as soon as it is (`executor::folders::on_record`):
    // after that a `CreateDir` that panics is done in the journal, though the report
    // names it.
    let left = |step: usize, point: &str| match &plan.steps[step] {
        Step::CreateDir { .. } if point.starts_with("step.after_effect") => "succeeded",
        _ => "in-flight",
    };
    let points: Vec<(usize, String)> = (0..steps)
        .flat_map(|step| {
            let at = |point| (step, format!("step.{point}@{step}"));
            [at("before_effect"), at("after_effect")]
        })
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some((step, point)) =
                    points.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    let new = World::with_second_device;
                    panics(setup, new, Backend::Local, point, |crashed, report| {
                        names_the_step_left(crashed, report, *step, left(*step, point));
                        sources_stay(crashed, point);
                    });
                }
            });
        }
    });
}

#[test]
fn data_safety_other_steps_that_panic_leave_what_a_crash_there_leaves() {
    let one: fn() -> World = World::new;
    let point = |setup: fn(&World) -> Scenario, failpoint: &str, step: usize| {
        panics(setup, one, Backend::Local, failpoint, |crashed, report| {
            names_the_step(crashed, report, step);
        });
    };
    point(scenarios::rename, "step.after_effect@0", 0);
    point(scenarios::link, "step.after_effect@0", 0);
    point(scenarios::symlink, "step.after_effect@0", 0);
    point(scenarios::trash_one, "trashinfo.before_commit", 0);
    point(scenarios::trash_one, "step.after_effect@1", 1);
    // (On a task of its own.)
    point(|world| scenarios::verify(world, true), "verify.mid_hash", 0);
}

/// Those that wait for the flush get an error for an answer, and what comes after
/// them is not copied for nothing.
#[test]
fn data_safety_a_flush_that_panics_ends_the_job() {
    let setup = |world: &World| scenarios::copy_tree(world, false);
    // The flush of the content, and one with the names.
    for failpoint in ["sync_window.before_flush@0", "sync_window.before_flush@1"] {
        let new = World::new;
        panics(setup, new, Backend::Local, failpoint, |_, report| {
            let said = |what: &str| report.errors.iter().any(|e| e.message.contains(what));
            assert!(
                said("the flush failed: the test asked for it"),
                "{report:?}"
            );
            assert!(said("not attempted: a mistake in Duet"), "{report:?}");
        });
    }
}

/// The thread that writes the journal: nothing begins without its record.
#[test]
fn data_safety_a_journal_that_panics_ends_the_job() {
    let setup = |world: &World| scenarios::move_tree_across_devices(world, false);
    let new = World::with_second_device;
    for failpoint in [
        "journal.job_started.after_fsync",
        "journal.intent.before_write@4",
        "journal.intent.after_fsync@4",
        "journal.completion.before_write@4",
        "journal.completion.after_fsync@4",
        "journal.job_finished.before_write",
    ] {
        let world = new();
        let scenario = setup(&world);
        let before = world.capture();
        let report = panic_at(&world, &scenario.spec(&world, Backend::Local), failpoint);
        assert!(!report.errors.is_empty(), "{failpoint}: {report:?}");
        let crashed = inspect(&world, &scenario, before);
        sources_stay(&crashed, failpoint);
        finish_by_resume(&crashed, Backend::Local);
    }
}

/// How often it was asked.
struct Panics(Arc<AtomicUsize>);

impl ConflictResolver for Panics {
    fn resolve(&self, _: &ConflictPrompt) -> ConflictResolution {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("who answers has a mistake in it");
    }
}

/// `count` files to go to where there are others already.
fn conflicts(root: &Path, kind: JobKind, count: usize) -> Plan {
    let dst = root.join("dst");
    conflicts_in(root, &dst, kind, count, PlanOptions::default())
}

fn conflicts_in(
    root: &Path,
    dst: &Path,
    kind: JobKind,
    count: usize,
    options: PlanOptions,
) -> Plan {
    let src = root.join("src");
    for i in 0..count {
        write_file(
            &src.join(format!("{i:02}.txt")),
            format!("new {i}").as_bytes(),
        );
        write_file(&dst.join(format!("{i:02}.txt")), b"old");
    }
    let sources: Vec<_> = (0..count)
        .map(|i| vp(&src.join(format!("{i:02}.txt"))))
        .collect();
    let cancel = duet_ops::CancelToken::new();
    block_on(async {
        match kind {
            JobKind::Move => {
                duet_ops::plan_move(&LocalFs, &sources, &vp(dst), options, &cancel).await
            }
            JobKind::Delete { .. } => {
                let mode = duet_ops::DeleteMode::Permanent;
                duet_ops::plan_delete(&LocalFs, &sources, mode, options, &cancel).await
            }
            _ => duet_ops::plan_copy(&LocalFs, &sources, &vp(dst), options, &cancel).await,
        }
    })
    .unwrap()
}

/// `root`'s files are as [`conflicts`] made them, and no scratch file is left.
#[track_caller]
fn nothing_was_touched(root: &Path, count: usize) {
    for i in 0..count {
        let read = |folder: &str| {
            let at: PathBuf = root.join(folder).join(format!("{i:02}.txt"));
            std::fs::read_to_string(&at).unwrap_or_else(|e| panic!("{at:?}: {e}"))
        };
        assert_eq!(read("src"), format!("new {i}"));
        assert_eq!(read("dst"), "old");
    }
}

/// Found this way: the queue said "running" for ever.
#[test]
fn data_safety_a_question_nobody_can_answer_ends_the_job_and_the_next_one_runs() {
    const COUNT: usize = 20;
    for kind in [JobKind::Copy, JobKind::Move] {
        let world = World::new();
        let plan = conflicts(&world.root, kind, COUNT);
        let asked = Arc::new(AtomicUsize::new(0));
        write_file(&world.root.join("one"), b"one");
        let next = duet_ops::Plan::new(
            vec![Step::CopyFile {
                source: vp(&world.root.join("one")),
                dest: vp(&world.root.join("two")),
                size: 3,
                conflict: None,
            }],
            Default::default(),
        );
        let (first, ends) = block_on(async {
            let (events, mut told) = tokio::sync::mpsc::unbounded_channel();
            let queue = QueueManager::new(1, events);
            let state = world.state.clone();
            let resolver: Arc<dyn ConflictResolver> = Arc::new(Panics(Arc::clone(&asked)));
            let fs = || Arc::new(LocalFs);
            let first = queue.enqueue(kind, plan, 0, fs(), state.clone(), 4, Some(resolver));
            let next = queue.enqueue(JobKind::Copy, next, 0, fs(), state, 4, None);
            let ended = async {
                while let Some(event) = told.recv().await {
                    if matches!(event, JobEvent::Finished { job_id, .. } if job_id == next) {
                        return;
                    }
                }
            };
            let in_time = tokio::time::timeout(Duration::from_secs(60), ended).await;
            assert!(in_time.is_ok(), "still {:?}", queue.job(first));
            let ends = |job: Job| match job.state {
                JobState::Terminal { outcome, report } => (outcome, report),
                state => panic!("{state:?}"),
            };
            let ends = [first, next].map(|id| ends(queue.job(id).unwrap()));
            (first, ends)
        });
        let [(outcome, report), (next, _)] = &ends;
        assert_eq!(*next, JobOutcome::Completed);
        assert_eq!(*outcome, JobOutcome::Failed);
        // Four at once, and nobody after them. (Another copy that waited to be
        // named meanwhile says only at which the job stopped.)
        let here = format!("{MISTAKE} here");
        let of = |e: &duet_ops::StepFailure| e.path.is_some() && e.message.starts_with(&here);
        let named = report.errors.iter().filter(|e| of(e)).count();
        assert!((1..=4).contains(&named), "{report:?}");
        assert_eq!(asked.load(Ordering::SeqCst), named, "{report:?}");
        nothing_was_touched(&world.root, COUNT);

        // It is offered again, and changes nothing that is not asked for.
        let left = world.scan(first.0).unwrap();
        assert!(left.was_interrupted() && left.needs_attention(), "{left:?}");
        resume(&world, Backend::Local, &left);
        for folder in ["src", "dst"] {
            for entry in std::fs::read_dir(world.root.join(folder)).unwrap() {
                let name = entry.unwrap().file_name().into_string().unwrap();
                assert!(!name.starts_with('.'), "{name}");
            }
        }
        assert!(!world.scan(first.0).unwrap().needs_attention());
    }
}

/// A backend with a mistake where the job asks it something between two steps.
#[test]
fn data_safety_a_panic_that_is_no_steps_ends_the_job_too() {
    let world = World::new();
    let mut plan = conflicts(&world.root, JobKind::Move, 2);
    // Looked for by the job then, before its first step.
    plan.roots.iter_mut().for_each(|root| root.identity = None);
    let planned = plan.clone();
    let fs = DeviceFs::new(Device::Mounted);
    fs.at_next_probe(|| panic!("the backend has a mistake in it"));
    // (Whether the user cancelled is asked before Duet does, to stop what runs.)
    let journal = Journal::create(JobId(JOB), &world.state).unwrap();
    let (report, last) = block_on(async {
        let (events, mut told) = tokio::sync::mpsc::unbounded_channel();
        let report = execute(
            Arc::new(fs),
            JobId(JOB),
            JobKind::Move,
            plan,
            journal,
            4,
            events,
            ExecutionControl::new(),
            None,
        )
        .await;
        let mut last = None;
        while let Ok(event) = told.try_recv() {
            last = Some(event);
        }
        (report, last)
    });
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(report.errors[0].message.starts_with(MISTAKE), "{report:?}");
    assert!(!report.was_cancelled, "{report:?}");
    let failed = matches!(
        last,
        Some(JobEvent::Finished {
            outcome: JobOutcome::Failed,
            ..
        })
    );
    assert!(failed, "{last:?}");
    nothing_was_touched(&world.root, 2);
    assert!(world.scan(JOB).unwrap().needs_attention());
    let again = Interrupted::take(JobId(JOB), &world.state);
    assert!(again.is_ok(), "{again:?}");

    // The report knows of no item that is left. Run again, the job is not done
    // for having nothing in it.
    assert!(
        duet_ops::plan_from_report(&planned, &report)
            .steps
            .is_empty()
    );
    let busy = block_on(run_again(&LocalFs, &planned, &report, &world.state));
    let busy = matches!(busy, Err(NotAgain::NotTaken(NotTaken::InUse)));
    assert!(busy, "somebody else has it");
    drop(again);
    let kind = JobKind::Move;
    let (outcome, second) = re_run(&world, kind, &planned, &report).unwrap();
    assert_eq!(outcome, JobOutcome::CompletedWithSkips, "{second:?}");
    assert_eq!(second.skipped.len(), 2, "{second:?}");
    nothing_was_touched(&world.root, 2);
    is_closed(&world, JOB);
    let gone = block_on(run_again(&LocalFs, &planned, &report, &world.state));
    assert!(matches!(gone, Err(NotAgain::NotTaken(NotTaken::Closed))));
}

/// "Re-run failed", as the report's dialog does it.
pub fn re_run(
    world: &World,
    kind: JobKind,
    plan: &Plan,
    report: &JobReport,
) -> Result<(JobOutcome, JobReport), NotAgain> {
    block_on(async {
        let Again { plan, goes_on_with } = run_again(&LocalFs, plan, report, &world.state).await?;
        assert!(!plan.steps.is_empty());
        let (events, mut told) = tokio::sync::mpsc::unbounded_channel();
        let queue = QueueManager::new(1, events);
        let (fs, state) = (Arc::new(LocalFs), world.state.clone());
        match goes_on_with {
            Some(first) => {
                let (_, closed) = queue.enqueue_resumed(first, plan, 0, fs, state, 4, None);
                closed.await.unwrap().unwrap();
            }
            None => drop(queue.enqueue(kind, plan, 0, fs, state, 4, None)),
        }
        loop {
            let event = tokio::time::timeout(Duration::from_secs(60), told.recv());
            let event = event.await.expect("it ends").unwrap();
            if let JobEvent::Finished {
                outcome, report, ..
            } = event
            {
                return Ok((outcome, *report));
            }
        }
    })
}

/// Neither offered at the next start nor there to be gone on with.
#[track_caller]
pub fn is_closed(world: &World, job: u64) {
    let left = world.scan(job);
    assert!(!left.is_some_and(|left| left.needs_attention()));
    let taken = Interrupted::take(JobId(job), &world.state);
    assert!(matches!(taken, Err(NotTaken::Closed)), "{taken:?}");
}

/// Found by the review: the old job was offered after its re-run, and deleted what
/// had been made since under the old names. Nor does the re-run itself delete: what
/// it finds there can be new just as well.
#[test]
fn data_safety_what_is_made_after_a_re_run_is_not_deleted_by_the_first_job() {
    for failpoint in ["step.before_effect@0", "step.after_effect@0"] {
        let world = World::new();
        let scenario = scenarios::delete_tree(&world);
        let spec = scenario.spec(&world, Backend::Local);
        let report = panic_at(&world, &spec, failpoint);
        assert_eq!(report.left_open, Some(JobId(JOB)));
        let (outcome, second) = re_run(&world, scenario.kind, &scenario.plan, &report).unwrap();
        assert_eq!(
            outcome,
            JobOutcome::CompletedWithSkips,
            "{failpoint}: {second:?}"
        );
        assert!(second.errors.is_empty(), "{failpoint}: {second:?}");
        let left = scenario.deletable.iter().filter(|left| left.exists());
        assert_eq!(left.count(), second.skipped.len(), "{second:?}");

        // (Not over files that can't be written to.)
        let _ = std::fs::remove_dir_all(&scenario.deletable[0]);
        let again = scenarios::delete_tree(&world);
        assert_eq!(again.plan.steps.len(), scenario.plan.steps.len());
        let new = world.capture();
        is_closed(&world, JOB);
        let refused = block_on(run_again(&LocalFs, &scenario.plan, &report, &world.state));
        assert!(matches!(refused, Err(NotAgain::NotTaken(NotTaken::Closed))));
        assert_eq!(world.capture(), new);
    }
}

/// The source is gone, and that is what the step was for.
#[test]
fn data_safety_a_re_run_does_not_miss_a_source_that_was_removed() {
    let new = || {
        let world = World::with_second_device();
        let scenario = scenarios::move_tree_across_devices(&world, false);
        (world, scenario)
    };
    let steps = new().1.plan.steps;
    let removes = |step: &Step| match step {
        Step::Remove { mode, .. } => Some(*mode),
        _ => None,
    };
    let of = |mode| steps.iter().position(|step| removes(step) == Some(mode));
    for step in [of(RemoveMode::File), of(RemoveMode::EmptyDir)] {
        let failpoint = format!("step.after_effect@{}", step.unwrap());
        let (world, scenario) = new();
        let spec = scenario.spec(&world, Backend::Local);
        let report = panic_at(&world, &spec, &failpoint);
        let (outcome, second) = re_run(&world, scenario.kind, &scenario.plan, &report).unwrap();
        assert!(second.errors.is_empty(), "{failpoint}: {second:?}");
        assert_ne!(outcome, JobOutcome::Failed, "{failpoint}");
        for step in &steps {
            if let Step::Remove { target, .. } = step {
                assert!(!real(target).exists(), "{failpoint}: {target}");
            }
        }
        is_closed(&world, JOB);
    }
}

/// A move that replaces files: whatever the re-run leaves, no source is gone
/// without its copy, and what the user does then stays.
#[test]
fn data_safety_edits_after_a_re_run_of_an_overwriting_move_stay() {
    const COUNT: usize = 20;
    for failpoint in [
        "step.before_effect@3",
        "copy.replace.exchanged@3",
        "step.after_effect@3",
    ] {
        let world = World::with_second_device();
        let dst = world.far().join("dst");
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let plan = conflicts_in(&world.root, &dst, JobKind::Move, COUNT, options);
        let scenario = Scenario::planned(JobKind::Move, plan);
        let spec = scenario.spec(&world, Backend::Local);
        let report = panic_at(&world, &spec, failpoint);
        let (_, second) = re_run(&world, scenario.kind, &scenario.plan, &report).unwrap();
        for i in 0..COUNT {
            let name = format!("{i:02}.txt");
            let copy = std::fs::read_to_string(dst.join(&name)).unwrap();
            let is_copied = copy == format!("new {i}");
            assert!(is_copied || copy == "old", "{failpoint} {name}: {copy}");
            let source = world.root.join("src").join(&name);
            assert!(is_copied || source.exists(), "{failpoint} {name}");
            // Nothing is left out in silence.
            let is_told = |path: Option<&duet_types::VPath>| {
                path.is_some_and(|path| path.to_string().ends_with(&name))
            };
            let told = second.errors.iter().any(|e| is_told(e.path.as_ref()))
                || second.skipped.iter().any(|skip| is_told(Some(&skip.path)));
            assert!(!source.exists() || told, "{failpoint} {name}: {second:?}");
            std::fs::write(dst.join(&name), "edited").unwrap();
        }
        is_closed(&world, JOB);
        let edited = |i| std::fs::read_to_string(dst.join(format!("{i:02}.txt"))).unwrap();
        assert!((0..COUNT).all(|i| edited(i) == "edited"));
    }
}

/// As if the user had cancelled the job when it had panicked, and only the step that
/// did were known to it. `is_on_record`: its journal could take that.
pub fn then_cancelled(world: &World, mut report: JobReport, is_on_record: bool) -> JobReport {
    report.was_cancelled = true;
    report.errors.retain(|e| e.message.starts_with(MISTAKE));
    assert_eq!(report.errors.len(), 1, "{report:?}");
    if is_on_record {
        let mut journal = Journal::open(JobId(JOB), &world.state).unwrap();
        let cancelled = JournalRecord::JobFinished {
            outcome: JobOutcome::Cancelled,
            finished_at: report.finished_at.unwrap(),
        };
        journal.append(&cancelled).unwrap();
    }
    report
}

fn content(at: PathBuf) -> Option<String> {
    std::fs::read_to_string(at).ok()
}

/// Found by the audit: where the journal could not take that the user had cancelled,
/// "Re-run failed" did all that was not begun. A second one, after a first that
/// could not begin, knows it too.
#[test]
fn data_safety_what_the_user_cancelled_is_not_done_by_a_re_run() {
    const COUNT: usize = 8;
    for (kind, is_on_record) in [
        (JobKind::Delete { permanent: true }, false),
        (JobKind::Delete { permanent: true }, true),
        (JobKind::Move, false),
        (JobKind::Move, true),
        (JobKind::Copy, false),
    ] {
        let world = World::with_second_device();
        let dst = world.far().join("dst");
        let plan = conflicts_in(&world.root, &dst, kind, COUNT, PlanOptions::default());
        let name = |i: usize| format!("{i:02}.txt");
        for i in 0..COUNT {
            std::fs::remove_file(dst.join(name(i))).unwrap();
        }
        let mut spec = Scenario::planned(kind, plan.clone()).spec(&world, Backend::Local);
        spec.concurrency = 1;
        let report = panic_at(&world, &spec, "step.before_effect@3");
        let report = then_cancelled(&world, report, is_on_record);
        let now = || {
            (0..COUNT).map(|i| {
                (
                    content(world.root.join("src").join(name(i))),
                    content(dst.join(name(i))),
                )
            })
        };
        let before: Vec<_> = now().collect();
        let what = format!("{kind:?}, {is_on_record}");

        // Its journal can't be made.
        let no_folder = world.root.join("a file");
        write_file(&no_folder, b"");
        let run = |plan: Plan, report: JobReport, state: PathBuf| {
            let world = &world;
            block_on(async move {
                let again = run_again(&LocalFs, &plan, &report, &world.state).await?;
                let (events, mut told) = tokio::sync::mpsc::unbounded_channel();
                let queue = QueueManager::new(1, events);
                let first = again.goes_on_with.expect("it was left open");
                let fs = Arc::new(LocalFs);
                let (id, closed) = queue.enqueue_resumed(first, again.plan, 0, fs, state, 4, None);
                loop {
                    if let JobEvent::Finished { report, .. } = told.recv().await.unwrap() {
                        let plan = Plan::clone(&queue.job(id).unwrap().plan);
                        let _ = closed.await;
                        return Ok::<_, NotAgain>((plan, *report));
                    }
                }
            })
        };
        let (plan, report) = run(plan, report, no_folder).unwrap();
        assert!(report.started_at.is_none(), "{what}: {report:?}");
        assert!(now().eq(before.iter().cloned()), "{what}");

        let (plan, report) = run(plan, report, world.state.clone()).unwrap();
        assert!(report.errors.is_empty(), "{what}: {report:?}");
        for (i, (was, is)) in before.iter().zip(now()).enumerate() {
            match (i, kind) {
                (3, JobKind::Copy | JobKind::Move) => {
                    assert_eq!(is.1, Some("new 3".to_string()), "{what}");
                }
                _ => assert_eq!(*was, is, "{what}: {i}"),
            }
        }
        is_closed(&world, JOB);
        let again = block_on(run_again(&LocalFs, &plan, &report, &world.state));
        assert!(matches!(again, Err(NotAgain::Nothing)), "{what}: {again:?}");
    }
}

/// Copies are all put on record before the first begins. That is not begun.
#[test]
fn data_safety_what_is_only_on_record_of_a_cancelled_job_is_not_copied() {
    let world = World::new();
    let dst = world.root.join("dst");
    let plan = conflicts(&world.root, JobKind::Copy, 4);
    std::fs::remove_file(dst.join("01.txt")).unwrap();
    std::fs::remove_file(dst.join("02.txt")).unwrap();
    let mut records = vec![started(&plan, JobKind::Copy)];
    records.extend((0..4).map(|i| intent(&plan, i)));
    let report = left_with(&world, records, 1);
    for is_on_record in [false, true] {
        let report = then_cancelled(&world, report.clone(), is_on_record);
        let again = block_on(run_again(&LocalFs, &plan, &report, &world.state)).unwrap();
        let copies = again.plan.steps.iter().filter_map(Step::written_path);
        let copies: Vec<_> = copies.cloned().collect();
        assert_eq!(copies, [vp(&dst.join("01.txt"))], "{is_on_record}");
    }
}

const THEN: duet_types::Timestamp = duet_types::Timestamp { secs: 1, nanos: 0 };

fn started(plan: &Plan, kind: JobKind) -> JournalRecord {
    JournalRecord::JobStarted {
        job_id: JobId(JOB),
        started_at: THEN,
        plan: plan.clone(),
        kind,
    }
}

fn intent(plan: &Plan, step_index: u32) -> JournalRecord {
    JournalRecord::Intent {
        step_index,
        step: plan.steps[step_index as usize].clone(),
        partial_name: None,
    }
}

/// The report of a job in whose step `panicked` something did, and `records` is what
/// its journal has.
fn left_with(world: &World, records: Vec<JournalRecord>, panicked: u32) -> JobReport {
    let mut journal = Journal::create(JobId(JOB), &world.state).unwrap();
    for record in &records {
        journal.append(record).unwrap();
    }
    JobReport {
        started_at: Some(THEN),
        finished_at: Some(THEN),
        left_open: Some(JobId(JOB)),
        errors: vec![duet_ops::StepFailure {
            step_index: panicked,
            path: None,
            kind: duet_types::ErrorKind::Fatal,
            message: format!("{MISTAKE} here"),
        }],
        ..JobReport::default()
    }
}

/// Found by the audit: after a cancel the step that panicked was run again without
/// a look at what it had done, over what has its names by now.
#[test]
fn data_safety_a_re_run_of_a_cancelled_job_takes_nothing_new() {
    for (kind, failpoint, is_on_record) in [
        (JobKind::Move, "step.after_effect@3", true),
        (JobKind::Move, "step.after_effect@3", false),
        (JobKind::Copy, "step.after_effect@3", true),
        (JobKind::Copy, "copy.awaiting_entry_sync@3", true),
        (JobKind::Copy, "step.after_effect@3", false),
    ] {
        let world = World::new();
        let dst = world.root.join("dst");
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let plan = conflicts_in(&world.root, &dst, kind, 8, options);
        let mut spec = Scenario::planned(kind, plan.clone()).spec(&world, Backend::Local);
        spec.concurrency = 1;
        let report = panic_at(&world, &spec, failpoint);
        let report = then_cancelled(&world, report, is_on_record);
        let what = format!("{kind:?} {failpoint} {is_on_record}");
        let [old, new] = ["src", "dst"].map(|folder| world.root.join(folder).join("03.txt"));
        assert_eq!(content(new.clone()).as_deref(), Some("new 3"), "{what}");
        write_file(&old, b"another file");
        if kind == JobKind::Copy {
            write_file(&new, b"edited");
        }
        let now = || [content(old.clone()), content(new.clone())];
        let before = now();
        let _ = re_run(&world, kind, &plan, &report);
        assert_eq!(now(), before, "{what}");
        is_closed(&world, JOB);
    }
}

/// Whatever `Completion`s are missing (they can be lost with the drive the journal is
/// on), the re-run of a cancelled job leaves what is new.
#[test]
fn data_safety_a_re_run_of_a_cancelled_job_does_not_rely_on_its_completions() {
    for kind in [
        JobKind::Copy,
        JobKind::Move,
        JobKind::Delete { permanent: true },
    ] {
        for lost_from in 0..5 {
            let world = World::new();
            let dst = world.root.join("dst");
            let options = PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            };
            let plan = conflicts_in(&world.root, &dst, kind, 8, options);
            let mut spec = Scenario::planned(kind, plan.clone()).spec(&world, Backend::Local);
            spec.concurrency = 1;
            let report = panic_at(&world, &spec, "step.after_effect@3");
            let report = then_cancelled(&world, report, false);
            let journal = world.state.join(format!("jobs/{JOB}.journal"));
            let text = std::fs::read_to_string(&journal).unwrap();
            let mut seen = 0;
            let kept = text.split_inclusive('\n').filter(|line| {
                let is_completion = line.contains("\"Completion\"");
                seen += usize::from(is_completion);
                !is_completion || seen <= lost_from
            });
            std::fs::write(&journal, kept.collect::<String>()).unwrap();
            for i in 0..4 {
                let [old, new] =
                    ["src", "dst"].map(|f| world.root.join(f).join(format!("{i:02}.txt")));
                if kind != JobKind::Copy {
                    write_file(&old, b"another file");
                }
                write_file(&new, b"edited");
            }
            let before = world.capture();
            let what = format!("{kind:?}, completions lost from {lost_from}");
            let _ = re_run(&world, kind, &plan, &report);
            assert_eq!(world.capture(), before, "{what}");
            is_closed(&world, JOB);
        }
    }
}

/// What a rename left that was cut short is named by the re-run of a job that was
/// cancelled, too, and where nobody can look, nothing is run again. It is said to be
/// from the job that is run again: that one was not interrupted for the user.
#[test]
fn data_safety_a_re_run_of_a_cancelled_job_names_what_it_could_not_clear_away() {
    for (can_look, was_cancelled) in [(true, true), (true, false), (false, true)] {
        let world = World::new();
        let folder = world.root.join("src");
        let aside = folder.join(".duet-partial-1f-a.renamed");
        write_file(&aside, b"saved");
        write_file(&world.root.join("dst/a"), b"moved");
        let step = Step::Rename {
            source: vp(&folder.join("a")),
            dest: vp(&world.root.join("dst/a")),
            conflict: None,
            depends_on: None,
        };
        let plan = Plan::new(vec![step], PlanOptions::default());
        let records = vec![started(&plan, JobKind::Move), intent(&plan, 0)];
        let mut report = left_with(&world, records, 0);
        if was_cancelled {
            report = then_cancelled(&world, report, true);
        }
        if !can_look {
            std::fs::remove_dir_all(&folder).unwrap();
            write_file(&folder, b"");
        }
        let again = block_on(run_again(&LocalFs, &plan, &report, &world.state));
        if can_look {
            let again = again.unwrap();
            let mut steps = again.plan.steps.iter();
            let why = steps.find_map(|step| match step {
                Step::Skip { path, reason } if *path == vp(&aside) => Some(reason.as_str()),
                _ => None,
            });
            let why = why.unwrap_or_else(|| panic!("{:?}", again.plan));
            let by = "left there by the job that is run again: ";
            assert!(why.starts_with(by), "{why}");
            assert_eq!(content(aside).as_deref(), Some("saved"));
        } else {
            let unseen = matches!(again, Err(NotAgain::NotResumed(ResumeError::Unseen { .. })));
            assert!(unseen, "{again:?}");
            assert!(world.scan(JOB).unwrap().needs_attention());
        }
    }
}

/// Only what the job had begun with is left alone, not all it was to overwrite.
#[test]
fn data_safety_a_re_run_overwrites_what_was_not_begun() {
    const COUNT: usize = 20;
    let world = World::new();
    let dst = world.root.join("dst");
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let plan = conflicts_in(&world.root, &dst, JobKind::Copy, COUNT, options);
    let mut spec = Scenario::planned(JobKind::Copy, plan.clone()).spec(&world, Backend::Local);
    spec.concurrency = 1;
    let report = panic_at(&world, &spec, "step.before_effect@0");
    let not_begun = |e: &&duet_ops::StepFailure| e.message.starts_with("not attempted: ");
    let not_begun: Vec<u32> = report
        .errors
        .iter()
        .filter(not_begun)
        .map(|e| e.step_index)
        // (The rest are their times.)
        .filter(|&step| (step as usize) < COUNT)
        .collect();
    // (All can have begun by then: the next test is certain.)
    assert!(!not_begun.contains(&0), "{report:?}");
    let (outcome, second) = re_run(&world, JobKind::Copy, &plan, &report).unwrap();
    assert_eq!(outcome, JobOutcome::CompletedWithSkips, "{second:?}");
    assert!(
        second.skipped.len() <= COUNT - not_begun.len(),
        "{second:?}"
    );
    for i in not_begun {
        let copied = content(dst.join(format!("{i:02}.txt")));
        assert_eq!(copied, Some(format!("new {i}")), "{second:?}");
    }
    assert_eq!(content(dst.join("00.txt")).as_deref(), Some("old"));
}

/// As above, from the journal that leaves.
#[test]
fn data_safety_a_step_not_attempted_counts_as_never_reached() {
    let world = World::new();
    let dst = world.root.join("dst");
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let plan = conflicts_in(&world.root, &dst, JobKind::Copy, 4, options);
    let failed = |step_index, not_tried, message: &str| JournalRecord::Completion {
        step_index,
        not_tried,
        outcome: duet_ops::StepOutcome::Failed(duet_ops::StepFailure {
            step_index,
            path: None,
            kind: duet_types::ErrorKind::Fatal,
            message: message.to_string(),
        }),
        made: None,
    };
    let mut records = vec![started(&plan, JobKind::Copy)];
    records.extend((0..4).map(|i| intent(&plan, i)));
    records.push(failed(1, true, "not attempted: the job had stopped"));
    records.push(failed(2, false, "stopped: it had been tried before"));
    // An older Duet said so of steps it had tried as well.
    records.push(failed(3, false, "not attempted: the job had stopped"));
    let report = left_with(&world, records, 0);
    let (_, second) = re_run(&world, JobKind::Copy, &plan, &report).unwrap();
    assert_eq!(second.skipped.len(), 3, "{second:?}");
    let now = [0, 1, 2, 3].map(|i| content(dst.join(format!("{i:02}.txt"))).unwrap());
    assert_eq!(now, ["old", "new 1", "old", "old"]);
}

/// Its journal can't be made: "Re-run failed" would be the first step alone.
#[test]
fn data_safety_a_job_that_never_began_is_not_run_again_in_part() {
    let world = World::new();
    let plan = conflicts(&world.root, JobKind::Copy, 3);
    let no_folder = world.root.join("a file");
    write_file(&no_folder, b"");
    let report = block_on(async {
        let (events, mut told) = tokio::sync::mpsc::unbounded_channel();
        let queue = QueueManager::new(1, events);
        let fs = Arc::new(LocalFs);
        queue.enqueue(JobKind::Copy, plan.clone(), 0, fs, no_folder, 4, None);
        loop {
            if let JobEvent::Finished { report, .. } = told.recv().await.unwrap() {
                return *report;
            }
        }
    });
    assert_eq!(report.errors[0].step_index, u32::MAX, "{report:?}");
    let again = block_on(run_again(&LocalFs, &plan, &report, &world.state));
    assert!(matches!(again, Err(NotAgain::NeverBegan)));
    nothing_was_touched(&world.root, 3);
}
