// SPDX-License-Identifier: MIT
//! Jobs that wait because an earlier one was cut off from the drive they write to
//! (`duet_ops`'s queue, "Held jobs"): they begin only once the user has said that it
//! was checked, and until then there is no trace of them on the disk. Real drives
//! are in `privileged`.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use duet_ops::{
    CancelToken, CutDrive, HeldFor, Interrupted, JobEvent, JobId, JobKind, JobOutcome, JobReport,
    JobState, NotAnswered, Plan, PlanOptions, QueueError, QueueManager, plan_copy,
};
use duet_types::VPath;
use duet_vfs::FileSystem;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::cut::{cut_in_the_middle, plugged_in_again, stick};
use crate::drives::{Drive, DriveFs, MARKER, Moved};
use crate::harness::{JOB, vp, write_file};
use crate::model::real;

/// A queue of one job at a time, and a drive in which the last job was cut off.
pub struct Held {
    moved: Moved,
    fs: Arc<DriveFs>,
    queue: Arc<QueueManager>,
    events: UnboundedReceiver<JobEvent>,
}

fn run<T>(test: impl Future<Output = T>) -> T {
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    let runtime = runtime.worker_threads(3).enable_all().build().unwrap();
    runtime.block_on(test)
}

pub async fn copy_to(fs: &dyn FileSystem, from: &Path, to: &VPath) -> Plan {
    let (from, cancel) = ([vp(from)], CancelToken::new());
    let plan = plan_copy(fs, &from, to, PlanOptions::default(), &cancel);
    plan.await.unwrap()
}

/// The next event of that kind; it fails if the job ends without.
pub async fn next<T>(
    events: &mut UnboundedReceiver<JobEvent>,
    id: JobId,
    wanted: impl Fn(&JobEvent) -> Option<T>,
) -> T {
    let next = async {
        loop {
            let event = events.recv().await.expect("the queue is there");
            if event.job_id() != id {
                continue;
            }
            if let Some(found) = wanted(&event) {
                return found;
            }
            if let JobEvent::Finished { report, .. } = event {
                panic!("the job ended: {report:?}");
            }
        }
    };
    let next = tokio::time::timeout(Duration::from_secs(60), next);
    next.await.expect("it happens in a minute")
}

pub async fn held(events: &mut UnboundedReceiver<JobEvent>, id: JobId) -> HeldFor {
    let why = |event: &JobEvent| match event {
        JobEvent::Held { why, .. } => Some(why.clone()),
        _ => None,
    };
    next(events, id, why).await
}

pub async fn finished(
    events: &mut UnboundedReceiver<JobEvent>,
    id: JobId,
) -> (JobOutcome, JobReport) {
    let end = |event: &JobEvent| match event {
        JobEvent::Finished {
            outcome, report, ..
        } => Some((*outcome, report.clone())),
        _ => None,
    };
    next(events, id, end).await
}

pub fn cuts(why: HeldFor) -> Vec<CutDrive> {
    match why {
        HeldFor::Check(cut) => cut,
        why => panic!("{why:?}"),
    }
}

impl Held {
    async fn new(drive: Drive) -> Held {
        // (It runs jobs of its own.)
        let moved = tokio::task::spawn_blocking(move || cut_in_the_middle(drive));
        let moved = moved.await.unwrap();
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        Held {
            moved,
            fs: Arc::new(DriveFs::new(plugged_in_again(drive))),
            queue: Arc::new(QueueManager::new(1, sender)),
            events,
        }
    }

    /// A copy of a new file `name` to the drive, or to somewhere else.
    async fn copy(&self, name: &str, to_the_drive: bool) -> JobId {
        let root = &self.moved.world.root;
        write_file(&root.join("new").join(name), name.as_bytes());
        let to = match to_the_drive {
            true => self.moved.to.clone(),
            false => {
                std::fs::create_dir_all(root.join("elsewhere")).unwrap();
                vp(&root.join("elsewhere"))
            }
        };
        let plan = copy_to(&*self.fs, &root.join("new").join(name), &to).await;
        self.enqueue(plan)
    }

    fn enqueue(&self, plan: Plan) -> JobId {
        let (fs, state) = (Arc::clone(&self.fs), self.moved.world.state.clone());
        let kind = JobKind::Copy;
        self.queue.enqueue(kind, plan, 0, fs, state, 1, None)
    }

    fn arrived(&self, name: &str) -> bool {
        let at = real(&self.moved.to).join(name);
        std::fs::read(at).is_ok_and(|content| content == name.as_bytes())
    }

    fn journals(&self) -> usize {
        let jobs = self.moved.world.state.join("jobs");
        std::fs::read_dir(jobs).unwrap().count()
    }

    fn is_held(&self, id: JobId) -> bool {
        matches!(self.queue.job(id).unwrap().state, JobState::Held { .. })
    }
}

#[test]
fn a_held_job_leaves_the_others_their_turn_and_nothing_on_the_disk() {
    run(async {
        let mut on = Held::new(stick(70_000)).await;
        let before = on.journals();
        let waiting = on.copy("waiting", true).await;
        let cut = cuts(held(&mut on.events, waiting).await);
        assert_eq!(cut.len(), 1, "{cut:?}");
        assert!(on.is_held(waiting) && !on.arrived("waiting"));
        assert_eq!(on.journals(), before);

        // Its turn goes to the next one, and nothing is asked for another drive.
        let other = on.copy("other", false).await;
        assert_eq!(
            finished(&mut on.events, other).await.0,
            JobOutcome::Completed
        );
        assert!(on.is_held(waiting));
        let paused = on.queue.pause(waiting);
        assert!(matches!(paused, Err(QueueError::NotRunning(_))));

        let before = on.journals();
        on.queue.cancel(waiting).unwrap();
        let (outcome, report) = finished(&mut on.events, waiting).await;
        assert_eq!(outcome, JobOutcome::Cancelled);
        assert!(report.errors.is_empty() && report.started_at.is_none());
        on.queue.look_again();
        assert!(matches!(
            on.queue.drives_checked(waiting, cut).await.unwrap(),
            Err(NotAnswered::NotHeld)
        ));
        assert!(!on.arrived("waiting"));
        assert_eq!(on.journals(), before);
    });
}

#[test]
fn an_answer_is_for_the_drives_that_were_shown_and_for_every_job() {
    run(async {
        let mut on = Held::new(stick(71_000)).await;
        let first = on.copy("first", true).await;
        let cut = cuts(held(&mut on.events, first).await);
        let second = on.copy("second", true).await;
        assert_eq!(cuts(held(&mut on.events, second).await), cut);

        // What was shown is not what is asked.
        for shown in [Vec::new()] {
            match on.queue.drives_checked(first, shown).await.unwrap() {
                Err(NotAnswered::Changed(now)) => assert_eq!(cuts(now), cut),
                other => panic!("{other:?}"),
            }
        }
        // Nor can it be written down.
        let state = on.moved.world.state.clone();
        let notes = state.join("cut-drives");
        std::fs::create_dir(&notes).unwrap();
        let answer = on.queue.drives_checked(first, cut.clone()).await.unwrap();
        assert!(
            matches!(answer, Err(NotAnswered::NotWritten(_))),
            "{answer:?}"
        );
        std::fs::remove_dir(&notes).unwrap();
        assert!(on.is_held(first) && on.is_held(second));

        on.queue.drives_checked(first, cut).await.unwrap().unwrap();
        let mut left = vec![first, second];
        while !left.is_empty() {
            match on.events.recv().await.unwrap() {
                JobEvent::Finished {
                    job_id, outcome, ..
                } => {
                    assert_eq!(outcome, JobOutcome::Completed);
                    left.retain(|id| *id != job_id);
                }
                JobEvent::Held { why, .. } => panic!("{why:?}"),
                _ => {}
            }
        }
        assert!(on.arrived("first") && on.arrived("second"));
    });
}

/// The check needs the drive unmounted. The job waits until it is there again, and
/// not another one in its place; then it knows its folders by their new numbers.
#[test]
fn a_held_job_waits_for_its_drive_to_be_mounted_again() {
    run(async {
        let mut on = Held::new(stick(72_000)).await;
        let id = on.copy("waiting", true).await;
        let cut = cuts(held(&mut on.events, id).await);
        on.fs.away.store(true, Ordering::SeqCst);
        on.queue.drives_checked(id, cut).await.unwrap().unwrap();
        let why = held(&mut on.events, id).await;
        assert!(
            matches!(&why, HeldFor::Drive(at) if at.contains(&on.moved.to)),
            "{why:?}"
        );
        let looked = async |on: &Held| {
            on.queue.look_again();
            tokio::time::sleep(Duration::from_millis(500)).await;
            on.is_held(id)
        };
        assert!(looked(&on).await, "it is still away");
        on.fs.another.store(true, Ordering::SeqCst);
        on.fs.away.store(false, Ordering::SeqCst);
        on.fs.again.fetch_add(1, Ordering::SeqCst);
        assert!(looked(&on).await, "another one is there");
        assert!(!on.arrived("waiting"));
        on.fs.another.store(false, Ordering::SeqCst);
        on.fs.again.fetch_add(1, Ordering::SeqCst);
        on.queue.look_again();
        let released = |event: &JobEvent| matches!(event, JobEvent::Released { .. }).then_some(());
        next(&mut on.events, id, released).await;
        let (outcome, report) = finished(&mut on.events, id).await;
        assert_eq!(outcome, JobOutcome::Completed, "{report:?}");
        assert!(on.arrived("waiting"));
    });
}

/// The archive a job copies from is on its drive too. It is still not replaced by one of
/// its files after the drive was mounted again, when it has other numbers.
#[test]
fn a_held_job_knows_its_archive_again() {
    run(async {
        let mut on = Held::new(stick(75_000)).await;
        let archive = real(&on.moved.to).join("in it");
        write_file(&archive, b"all of the archive");
        let archive = on.moved.to.join("in it").unwrap();
        let stamp = duet_vfs::mount::container_stamp(&*on.fs, &archive).await;
        let new = on.moved.world.root.join("new/in it");
        write_file(&new, b"one of its files");
        let options = PlanOptions {
            default_conflict: duet_ops::ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let (from, cancel) = ([vp(&new)], CancelToken::new());
        let plan = plan_copy(&*on.fs, &from, &on.moved.to, options, &cancel).await;
        let id = on.enqueue(plan.unwrap().with_containers([stamp.unwrap()]));
        let cut = cuts(held(&mut on.events, id).await);
        on.fs.again.fetch_add(1, Ordering::SeqCst);
        on.fs.plug.store(0x1000, Ordering::SeqCst);
        on.queue.drives_checked(id, cut).await.unwrap().unwrap();
        let (_, report) = finished(&mut on.events, id).await;
        let refused = |e: &duet_ops::StepFailure| e.message.contains("this is the archive");
        assert!(report.errors.iter().any(refused), "{report:?}");
        let there = std::fs::read(real(&archive)).unwrap();
        assert_eq!(there, b"all of the archive");
    });
}

#[test]
fn notes_that_cannot_be_read_hold_a_job_until_they_can_or_it_goes_on_anyway() {
    run(async {
        let mut on = Held::new(stick(73_000)).await;
        let state = on.moved.world.state.clone();
        let notes = state.join("cut-drives");
        std::fs::create_dir(&notes).unwrap();
        let id = on.copy("anyway", true).await;
        let why = held(&mut on.events, id).await;
        assert!(matches!(why, HeldFor::Notes(_)), "{why:?}");
        // They say nothing about a job that goes elsewhere.
        let other = on.copy("other", false).await;
        assert_eq!(
            finished(&mut on.events, other).await.0,
            JobOutcome::Completed
        );
        on.queue.go_on_anyway(id).unwrap();
        assert_eq!(finished(&mut on.events, id).await.0, JobOutcome::Completed);
        assert!(on.arrived("anyway"));

        // Only that one. And what is left of an interrupted job never.
        let next_one = on.copy("next", true).await;
        assert!(matches!(
            held(&mut on.events, next_one).await,
            HeldFor::Notes(_)
        ));
        let taken = Interrupted::take(JobId(JOB), &state).unwrap();
        let plan = taken.report().plan.clone();
        let fs = Arc::clone(&on.fs);
        let (resumed, closed) =
            on.queue
                .enqueue_resumed(taken, plan, 0, fs, state.clone(), 1, None);
        assert!(matches!(
            held(&mut on.events, resumed).await,
            HeldFor::Notes(_)
        ));
        let refused = on.queue.go_on_anyway(resumed);
        assert!(matches!(refused, Err(QueueError::NotAnyway(_))));
        on.queue.cancel(resumed).unwrap();
        closed.await.unwrap_err();
        assert!(
            Interrupted::take(JobId(JOB), &state).is_ok(),
            "offered again"
        );

        std::fs::remove_dir(&notes).unwrap();
        on.queue.look_again();
        let cut = cuts(held(&mut on.events, next_one).await);
        let refused = on.queue.go_on_anyway(next_one);
        assert!(matches!(refused, Err(QueueError::NotHeld(_))));
        let answer = on.queue.drives_checked(next_one, cut).await.unwrap();
        answer.unwrap();
        let (outcome, _) = finished(&mut on.events, next_one).await;
        assert_eq!(outcome, JobOutcome::Completed);
    });
}

/// Duet was only killed, and the rest of the job waits for its turn. Then the drive is
/// pulled out, and the check damages what had arrived: size, time and number stay. What
/// had been found finished before must not be called done.
#[test]
fn what_is_left_of_a_job_is_worked_out_again_after_a_check() {
    let kinds = [JobKind::Copy, JobKind::Move];
    for (i, (kind, by)) in kinds
        .iter()
        .flat_map(|k| {
            let old = "another job, before Linux 6.8";
            [(*k, "it"), (*k, "another job"), (*k, old)]
        })
        .enumerate()
    {
        // There it gets the numbers again it had.
        let old_linux = by.ends_with("6.8");
        let drive = Drive {
            old_linux,
            attached: stick(0).attached.filter(|_| !old_linux),
            ..stick(76_000 + 100 * i as u64)
        };
        let moved = Moved::new();
        let src = moved.world.root.join("src");
        let to = real(&moved.to).join("src");
        let mut spec = moved.spec(drive);
        if kind == JobKind::Copy {
            spec.kind = kind;
            spec.plan = crate::harness::block_on(copy_to(&DriveFs::new(drive), &src, &moved.to));
        }
        let is_content = |step: &duet_ops::Step| matches!(step, duet_ops::Step::CopyFile { dest, .. } if dest.to_string().ends_with(".bin"));
        let last = spec.plan.steps.iter().rposition(is_content).unwrap();
        crate::harness::crash_at(&moved.world, &spec, &format!("copy.before_publish@{last}"));
        moved.world.scan(JOB);
        run(async {
            let state = moved.world.state.clone();
            let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
            let queue = QueueManager::new(1, sender);
            let fs = Arc::new(DriveFs::new(drive));
            let taken = Interrupted::take(JobId(JOB), &state).unwrap();
            if old_linux {
                // (It cannot be told that Duet was only killed.)
                let plan = taken.report().plan.clone();
                let cut = duet_ops::unchecked_drives(&*fs, &state, kind, &plan).await;
                duet_ops::drives_checked(&state, &cut.unwrap()).unwrap();
            }
            let plan = taken.prepare_resume(&*fs).await.unwrap().plan;

            if old_linux {
                let new = moved.world.root.join("new");
                write_file(&new, b"of the other job");
                let spec = crate::harness::ChildSpec {
                    plan: copy_to(&*fs, &new, &moved.to).await,
                    kind: JobKind::Copy,
                    job_id: 900,
                    ..spec.clone()
                };
                tokio::task::block_in_place(|| {
                    crate::harness::crash_at(&moved.world, &spec, "step.after_effect@0");
                });
            } else {
                fs.again.fetch_add(1, Ordering::SeqCst);
            }
            let mut damaged = Vec::new();
            for name in ["a.bin", "d/b.bin", "e/c.bin"] {
                let at = to.join(name);
                let Ok(was) = std::fs::metadata(&at) else {
                    continue;
                };
                std::fs::write(&at, vec![0; was.len() as usize]).unwrap();
                let file = std::fs::File::options().write(true).open(&at).unwrap();
                file.set_modified(was.modified().unwrap()).unwrap();
                damaged.push(name);
            }
            assert!(damaged.len() > 1, "{damaged:?}");
            if by != "it" {
                let cut = duet_ops::unchecked_drives(&*fs, &state, kind, &plan).await;
                let cut = cut.unwrap();
                assert!(!cut.is_empty());
                duet_ops::drives_checked(&state, &cut).unwrap();
            }
            let (id, closed) =
                queue.enqueue_resumed(taken, plan, 0, fs.clone(), state.clone(), 1, None);
            let why = held(&mut events, id).await;
            match by {
                "it" => {
                    let answer = queue.drives_checked(id, cuts(why)).await;
                    answer.unwrap().unwrap();
                }
                _ => assert!(matches!(why, HeldFor::Look(_)), "{why:?}"),
            }
            let (outcome, report) = finished(&mut events, id).await;
            closed.await.unwrap().unwrap();
            assert_ne!(outcome, JobOutcome::Completed, "{kind:?}, {by}");
            for name in damaged {
                let is_told = report.skipped.iter().any(|skip| {
                    skip.path
                        .to_string()
                        .ends_with(&format!("{MARKER}/src/{name}"))
                });
                assert!(is_told, "{kind:?}, {by}, {name}: {report:?}");
            }
        });
    }
}

/// The journal of an older Duet names no folders: then the first entry of what is left
/// says which drive it is, and that is another one than of the whole job.
#[test]
fn the_rest_of_a_job_without_folders_is_worked_out_once() {
    let drive = stick(82_000);
    let moved = Moved::new();
    let mut spec = moved.spec(drive);
    spec.plan.roots.clear();
    spec.plan.anchors.clear();
    let last = spec.plan.steps.len() - 1;
    crate::harness::crash_at(&moved.world, &spec, &format!("step.before_effect@{last}"));
    moved.world.scan(JOB);
    run(async {
        let state = moved.world.state.clone();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let queue = QueueManager::new(1, sender);
        let fs = Arc::new(DriveFs::new(plugged_in_again(drive)));
        let taken = Interrupted::take(JobId(JOB), &state).unwrap();
        let plan = taken.report().plan.clone();
        let (id, _closed) = queue.enqueue_resumed(taken, plan, 0, fs, state, 1, None);
        let cut = cuts(held(&mut events, id).await);
        queue.drives_checked(id, cut).await.unwrap().unwrap();
        let mut released = 0;
        let end = async {
            loop {
                match events.recv().await.unwrap() {
                    JobEvent::Released { .. } => released += 1,
                    JobEvent::Finished { .. } => return released,
                    _ => {}
                }
                assert!(released < 2, "again and again");
            }
        };
        let end = tokio::time::timeout(Duration::from_secs(60), end).await;
        assert_eq!(end.unwrap(), 1);
    });
}

/// Nor for ever if the drive is never the same twice.
#[test]
fn the_rest_of_a_job_on_a_drive_that_comes_and_goes_is_given_up() {
    run(async {
        let mut on = Held::new(stick(83_000)).await;
        let state = on.moved.world.state.clone();
        let taken = Interrupted::take(JobId(JOB), &state).unwrap();
        let (plan, fs) = (taken.report().plan.clone(), Arc::clone(&on.fs));
        let resumed = on
            .queue
            .enqueue_resumed(taken, plan, 0, fs, state.clone(), 1, None);
        let (id, closed) = resumed;
        let cut = cuts(held(&mut on.events, id).await);
        on.fs.restless.store(true, Ordering::SeqCst);
        on.queue.drives_checked(id, cut).await.unwrap().unwrap();
        let (outcome, report) = finished(&mut on.events, id).await;
        assert_eq!(outcome, JobOutcome::Failed, "{report:?}");
        assert!(
            report.errors[0].message.contains("does not stay the same"),
            "{report:?}"
        );
        closed.await.unwrap_err();
        assert!(Interrupted::take(JobId(JOB), &state).is_ok());
    });
}

/// On FAT without a volume ID nothing tells the drive again after the check: that is
/// said before anybody is asked for it, whoever looks.
#[test]
fn the_rest_of_a_job_that_a_check_would_end_is_not_held_for_one() {
    for held_first in [false, true] {
        let drive = Drive {
            lent: true,
            id: Some(0),
            ..stick(85_000)
        };
        let moved = Moved::new();
        let mut spec = moved.spec(drive);
        spec.kind = JobKind::Move;
        let is_content = |step: &duet_ops::Step| matches!(step, duet_ops::Step::CopyFile { dest, .. } if dest.to_string().ends_with(".bin"));
        let last = spec.plan.steps.iter().rposition(is_content).unwrap();
        crate::harness::crash_at(&moved.world, &spec, &format!("copy.before_publish@{last}"));
        moved.world.scan(JOB);
        run(async {
            let state = moved.world.state.clone();
            let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
            let queue = QueueManager::new(1, sender);
            let fs = Arc::new(DriveFs::new(plugged_in_again(drive)));
            let taken = Interrupted::take(JobId(JOB), &state).unwrap();
            let plan = taken.report().plan.clone();
            if held_first {
                let new = moved.world.root.join("new");
                write_file(&new, b"new");
                let plan = copy_to(&*fs, &new, &moved.to).await;
                let id = queue.enqueue(JobKind::Copy, plan, 0, fs.clone(), state.clone(), 1, None);
                cuts(held(&mut events, id).await);
            }
            let (id, closed) = queue.enqueue_resumed(taken, plan, 0, fs, state.clone(), 1, None);
            let end = |event: &JobEvent| match event {
                JobEvent::Held { why, .. } => panic!("{why:?}"),
                JobEvent::Finished { report, .. } => Some(report.clone()),
                _ => None,
            };
            let report = next(&mut events, id, end).await;
            assert!(report.started_at.is_none());
            let why = &report.errors[0].message;
            assert!(
                why.contains("no volume ID") && why.contains("only discarded"),
                "{why}"
            );
            closed.await.unwrap_err();
            assert!(Interrupted::take(JobId(JOB), &state).is_ok());
        });
    }
}

/// Nobody waits for the look then: neither the turn nor the interrupted job is lost.
#[test]
fn a_look_that_panics_ends_only_its_job() {
    run(async {
        let mut on = Held::new(stick(84_000)).await;
        let state = on.moved.world.state.clone();
        let first = on.copy("first", true).await;
        held(&mut on.events, first).await;
        let taken = Interrupted::take(JobId(JOB), &state).unwrap();
        let (plan, fs) = (taken.report().plan.clone(), Arc::clone(&on.fs));
        let resumed = on
            .queue
            .enqueue_resumed(taken, plan, 0, fs, state.clone(), 1, None);
        let (held_one, closed) = resumed;
        held(&mut on.events, held_one).await;
        on.queue.cancel(first).unwrap();
        let panics = || -> Option<crate::drives::Happens> { Some(Box::new(|| panic!("a test's"))) };

        *on.fs.when_asked.lock().unwrap() = panics();
        on.queue.look_again();
        let (outcome, _) = finished(&mut on.events, held_one).await;
        assert_eq!(outcome, JobOutcome::Failed);
        closed.await.unwrap_err();
        assert!(Interrupted::take(JobId(JOB), &state).is_ok());

        let root = on.moved.world.root.join("new/now");
        write_file(&root, b"now");
        let plan = copy_to(&*on.fs, &root, &on.moved.to).await;
        *on.fs.when_asked.lock().unwrap() = panics();
        let id = on.enqueue(plan);
        let (outcome, _) = finished(&mut on.events, id).await;
        assert_eq!(outcome, JobOutcome::Failed);

        let other = on.copy("other", false).await;
        let end = finished(&mut on.events, other).await.0;
        assert_eq!(end, JobOutcome::Completed);
    });
}

/// If that cannot be done, the job has not begun, and the interrupted one is there as
/// before.
#[test]
fn a_rest_that_cannot_be_worked_out_again_leaves_the_interrupted_job() {
    run(async {
        let mut on = Held::new(stick(77_000)).await;
        let state = on.moved.world.state.clone();
        let before = on.journals();
        let taken = Interrupted::take(JobId(JOB), &state).unwrap();
        let (plan, fs) = (taken.report().plan.clone(), Arc::clone(&on.fs));
        let resumed = on
            .queue
            .enqueue_resumed(taken, plan, 0, fs, state.clone(), 1, None);
        let (id, closed) = resumed;
        let cut = cuts(held(&mut on.events, id).await);
        // What it left there cannot be looked for.
        use std::os::unix::fs::PermissionsExt;
        let to = real(&on.moved.to).join("src");
        let allow = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&to, mode).unwrap();
        };
        allow(0);
        on.queue.drives_checked(id, cut).await.unwrap().unwrap();
        let (outcome, report) = finished(&mut on.events, id).await;
        allow(0o755);
        assert_eq!(outcome, JobOutcome::Failed, "{report:?}");
        assert!(report.started_at.is_none());
        assert!(
            report.errors[0].message.contains("offers it again"),
            "{report:?}"
        );
        closed.await.unwrap_err();
        assert_eq!(on.journals(), before);
        assert!(Interrupted::take(JobId(JOB), &state).is_ok());
    });
}

/// The look that runs then has read the notes before.
#[test]
fn an_answer_during_a_look_is_not_lost() {
    run(async {
        let mut on = Held::new(stick(81_000)).await;
        let id = on.copy("waiting", true).await;
        let cut = cuts(held(&mut on.events, id).await);
        on.fs.hangs.store(true, Ordering::SeqCst);
        on.queue.look_again();
        while on.fs.asking.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        on.queue.drives_checked(id, cut).await.unwrap().unwrap();
        on.fs.hangs.store(false, Ordering::SeqCst);
        let end = finished(&mut on.events, id).await.0;
        assert_eq!(end, JobOutcome::Completed);
    });
}

/// It did not say its name when the job was held, and does after the answer. It is
/// mounted as it was.
#[test]
fn a_drive_whose_name_was_unknown_for_a_moment_is_the_same() {
    run(async {
        let mut on = Held::new(stick(78_000)).await;
        on.fs.nameless.store(true, Ordering::SeqCst);
        let id = on.copy("waiting", true).await;
        let cut = cuts(held(&mut on.events, id).await);
        on.fs.nameless.store(false, Ordering::SeqCst);
        on.queue.drives_checked(id, cut).await.unwrap().unwrap();
        let (outcome, report) = finished(&mut on.events, id).await;
        assert_eq!(outcome, JobOutcome::Completed, "{report:?}");
    });
}

/// Mounts can change all the time.
#[test]
fn a_job_is_held_and_released_however_often_it_is_to_be_looked_at() {
    run(async {
        let mut on = Held::new(stick(79_000)).await;
        on.fs.slow.store(20, Ordering::SeqCst);
        let is_over = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (queue, over) = (Arc::clone(&on.queue), Arc::clone(&is_over));
        let calls = tokio::spawn(async move {
            while !over.load(Ordering::SeqCst) {
                queue.look_again();
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        let id = on.copy("waiting", true).await;
        let cut = cuts(held(&mut on.events, id).await);
        let other = on.copy("other", false).await;
        let end = finished(&mut on.events, other).await.0;
        assert_eq!(end, JobOutcome::Completed);
        on.fs.asked_at_once.store(0, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(on.fs.asked_at_once.load(Ordering::SeqCst), 1);
        on.queue.drives_checked(id, cut).await.unwrap().unwrap();
        let end = finished(&mut on.events, id).await.0;
        assert_eq!(end, JobOutcome::Completed);
        is_over.store(true, Ordering::SeqCst);
        calls.await.unwrap();
    });
}

/// A drive that does not answer the first look holds up only its own job, which says
/// so, can be cancelled, and goes on once it answers.
#[test]
fn a_job_whose_drive_hangs_says_so_and_gives_its_turn_away() {
    run(async {
        let mut on = Held::new(stick(80_000)).await;
        let first = on.copy("first", true).await;
        let cut = cuts(held(&mut on.events, first).await);
        let root = on.moved.world.root.join("new/hangs");
        write_file(&root, b"hangs");
        let plans = [0, 1, 2].map(|_| copy_to(&*on.fs, &root, &on.moved.to));
        let [one, two, three] = plans;
        let (one, two, three) = (one.await, two.await, three.await);
        on.fs.hangs.store(true, Ordering::SeqCst);
        // A cancel does not wait for the look.
        let id = on.enqueue(three);
        while on.fs.asking.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let began = std::time::Instant::now();
        on.queue.cancel(id).unwrap();
        let end = finished(&mut on.events, id).await.0;
        assert_eq!(end, JobOutcome::Cancelled);
        assert!(began.elapsed() < Duration::from_secs(4));
        let (hangs, cancelled) = (on.enqueue(one), on.enqueue(two));
        let other = on.copy("other", false).await;
        for id in [hangs, cancelled] {
            let why = held(&mut on.events, id).await;
            assert!(
                matches!(&why, HeldFor::Look(at) if at.contains(&on.moved.to)),
                "{why:?}"
            );
        }
        let end = finished(&mut on.events, other).await.0;
        assert_eq!(end, JobOutcome::Completed);
        on.queue.cancel(cancelled).unwrap();
        let end = finished(&mut on.events, cancelled).await.0;
        assert_eq!(end, JobOutcome::Cancelled);

        on.fs.hangs.store(false, Ordering::SeqCst);
        assert_eq!(cuts(held(&mut on.events, hangs).await), cut);
        on.queue.drives_checked(hangs, cut).await.unwrap().unwrap();
        let end = finished(&mut on.events, hangs).await.0;
        assert_eq!(end, JobOutcome::Completed);
        assert!(on.arrived("hangs"));
    });
}

/// While the job is looked at whose turn it is.
#[test]
fn an_answer_a_cancel_or_a_pause_in_the_moment_a_job_is_held_is_not_lost() {
    run(async {
        let mut cases = vec![("cancel", 0), ("pause", 0)];
        cases.extend((0..8).map(|asks| ("checked", asks)));
        for (meanwhile, asks) in cases {
            let mut on = Held::new(stick(74_000)).await;
            let first = on.copy("first", true).await;
            let cut = cuts(held(&mut on.events, first).await);
            on.queue.cancel(first).unwrap();
            let before = on.journals();
            let (queue, state) = (Arc::clone(&on.queue), on.moved.world.state.clone());
            let shown = cut.clone();
            let root = on.moved.world.root.join("new/now");
            write_file(&root, b"now");
            let plan = copy_to(&*on.fs, &root, &on.moved.to).await;
            on.fs.not_when_asked.store(asks, Ordering::SeqCst);
            *on.fs.when_asked.lock().unwrap() = Some(Box::new(move || {
                let jobs = queue.jobs_where(|job| matches!(job.state, JobState::Running { .. }));
                match meanwhile {
                    "checked" => {
                        duet_ops::drives_checked(&state, &shown).unwrap();
                        queue.look_again();
                    }
                    "cancel" => queue.cancel(jobs[0].id).unwrap(),
                    _ => queue.pause(jobs[0].id).unwrap(),
                }
            }));
            let id = on.enqueue(plan);
            // The look did not ask that often: then it is a later answer.
            while meanwhile == "checked" && !on.arrived("now") {
                let is_held = on.is_held(id);
                let late = on.fs.when_asked.lock().unwrap().take_if(|_| is_held);
                if let Some(happens) = late {
                    happens();
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            if meanwhile == "pause" {
                assert_eq!(cuts(held(&mut on.events, id).await), cut);
                on.queue.drives_checked(id, cut).await.unwrap().unwrap();
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(!on.arrived("now"), "it was paused");
                on.queue.resume(id).unwrap();
            }
            let end = finished(&mut on.events, id).await.0;
            if meanwhile == "cancel" {
                assert_eq!(end, JobOutcome::Cancelled);
                assert_eq!(on.journals(), before);
            } else {
                assert_eq!(end, JobOutcome::Completed, "{meanwhile}");
                assert!(on.arrived("now"));
            }
        }
    });
}
