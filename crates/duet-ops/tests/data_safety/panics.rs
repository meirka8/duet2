// SPDX-License-Identifier: MIT
//! A step that panics (`docs/crash-safety.md`, "A step that panics"): the job ends
//! and names it, nothing gated on it runs, and the journal offers the job again,
//! as after a crash.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use duet_ops::{
    ConflictPrompt, ConflictResolution, ConflictResolver, ExecutionControl, Job, JobEvent, JobId,
    JobKind, JobOutcome, JobReport, JobState, Journal, QueueManager, Step, execute,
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
    let its_own = |e: &&duet_ops::StepFailure| e.message.starts_with(MISTAKE);
    let said: Vec<_> = report.errors.iter().filter(its_own).collect();
    assert_eq!(said.len(), 1, "step {step}: {report:?}");
    assert_eq!(said[0].step_index as usize, step, "{report:?}");
    assert!(said[0].path.is_some(), "{report:?}");
    crashed.assert_status(step, "in-flight");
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
    let steps = setup(&World::with_second_device()).plan.steps.len();
    assert!(steps > 10, "{steps}");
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
                        names_the_step(crashed, report, *step);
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

struct Panics;

impl ConflictResolver for Panics {
    fn resolve(&self, _: &ConflictPrompt) -> ConflictResolution {
        panic!("who answers has a mistake in it");
    }
}

/// `count` files to go to where there are others already.
fn conflicts(root: &Path, kind: JobKind, count: usize) -> duet_ops::Plan {
    let (src, dst) = (root.join("src"), root.join("dst"));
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
    let (options, cancel) = (Default::default(), duet_ops::CancelToken::new());
    block_on(async {
        match kind {
            JobKind::Move => {
                duet_ops::plan_move(&LocalFs, &sources, &vp(&dst), options, &cancel).await
            }
            _ => duet_ops::plan_copy(&LocalFs, &sources, &vp(&dst), options, &cancel).await,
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
            let resolver: Arc<dyn ConflictResolver> = Arc::new(Panics);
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
        let of = |e: &duet_ops::StepFailure| e.path.is_some() && e.message.starts_with(MISTAKE);
        let named = report.errors.iter().filter(|e| of(e)).count();
        // (Several can be asked at once.)
        assert!((1..=4).contains(&named), "{report:?}");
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
    let fs = DeviceFs::new(Device::Mounted);
    fs.at_next_probe(|| panic!("the backend has a mistake in it"));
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
    let again = duet_ops::Interrupted::take(JobId(JOB), &world.state);
    assert!(again.is_ok(), "{again:?}");
}
