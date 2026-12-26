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
use crate::drives::{Drive, DriveFs, Moved};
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

/// While the job is looked at whose turn it is.
#[test]
fn an_answer_a_cancel_or_a_pause_in_the_moment_a_job_is_held_is_not_lost() {
    run(async {
        for meanwhile in ["checked", "cancel", "pause"] {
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
