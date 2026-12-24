// SPDX-License-Identifier: MIT
//! FR-SEL-04: which files the user's own jobs took away from a folder.
//!
//! When the file under a panel's cursor is gone, the cursor slides to its
//! neighbour. After the user's own delete or move that is what they expect;
//! after another program's it leaves the cursor on a file nobody chose, and
//! F8 asks there first. The panel often learns of a change (from the
//! watcher) before it hears that a job is over, so it does not wait for
//! reports: it looks at the job queue itself, where every job is, with all
//! the paths of its plan, before its first step runs.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use duet_ops::{Job, JobOutcome, JobState, QueueManager, Step};
use duet_types::{Timestamp, VPath};
use gpui::{App, Global};

/// The queues of the open windows.
#[derive(Default)]
struct JobQueues(Vec<Weak<QueueManager>>);

impl Global for JobQueues {}

/// Every window's queue is looked at: a job is the user's own whichever
/// window it was started in.
pub(crate) fn register(queue: &Arc<QueueManager>, cx: &mut App) {
    let queues = &mut cx.default_global::<JobQueues>().0;
    queues.retain(|queue| queue.strong_count() > 0);
    queues.push(Arc::downgrade(queue));
}

/// What the user's jobs removed from a folder since some moment.
#[derive(Default)]
pub(crate) struct OwnRemovals {
    dir: PathBuf,
    gone: HashSet<VPath>,
}

impl OwnRemovals {
    /// From `dir`, by the jobs that are running or that ended after `since`, the moment
    /// the listing being replaced was read: a job that was over by then
    /// cannot have taken a file that listing still shows.
    pub(crate) fn since(since: Timestamp, dir: &Path, cx: &App) -> Self {
        let Some(queues) = cx.try_global::<JobQueues>() else {
            return Self::default();
        };
        let mut gone = HashSet::new();
        for queue in queues.0.iter().filter_map(Weak::upgrade) {
            for job in queue.snapshot() {
                removed_by(&job, since, &mut gone);
            }
        }
        Self {
            dir: dir.to_path_buf(),
            gone,
        }
    }

    /// Whether `name` -- in a flat listing a path below the folder -- or a
    /// folder it is in was removed.
    pub(crate) fn has(&self, name: &str) -> bool {
        let removed = |name: &str| {
            crate::file_table::local_vpath(&self.dir.join(name))
                .is_ok_and(|path| self.gone.contains(&path))
        };
        !self.gone.is_empty()
            && (removed(name)
                || name
                    .match_indices('/')
                    .any(|(slash, _)| removed(&name[..slash])))
    }
}

/// Adds the paths `job` takes away. A job still running counts with its
/// whole plan, the state it reports being behind what it does; one that
/// failed or was cancelled not at all, and one that skipped files without
/// those.
fn removed_by(job: &Job, since: Timestamp, gone: &mut HashSet<VPath>) {
    let kept: HashSet<u32> = match &job.state {
        JobState::Running { .. } | JobState::Paused { .. } => HashSet::new(),
        JobState::Terminal {
            outcome: JobOutcome::Completed | JobOutcome::CompletedWithSkips,
            report,
        } if report.finished_at.is_some_and(|at| at >= since) => report
            .skipped
            .iter()
            .map(|skip| skip.step_index)
            .chain(report.errors.iter().map(|error| error.step_index))
            .collect(),
        _ => return,
    };
    for (index, step) in job.plan.steps.iter().enumerate() {
        let (Step::Rename { source: path, .. } | Step::Remove { target: path, .. }) = step else {
            continue;
        };
        let kept = |index| kept.contains(&index);
        // A step whose copy was not made does not run either.
        if !u32::try_from(index).is_ok_and(kept) && !step.depends_on().is_some_and(kept) {
            gone.insert(path.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use duet_ops::{JobId, JobKind, JobReport, Plan, PlanOptions, RemoveMode, SkipEntry};

    use super::*;

    fn vpath(path: &str) -> VPath {
        crate::file_table::local_vpath(Path::new(path)).unwrap()
    }

    fn remove(path: &str, depends_on: Option<u32>) -> Step {
        Step::Remove {
            target: vpath(path),
            mode: RemoveMode::File,
            depends_on,
        }
    }

    /// A job deleting `/d/a`, `/d/b`, `/d/c` (which waits for `b`) and
    /// moving `/d/sub` away.
    fn job(state: JobState) -> Job {
        let steps = vec![
            remove("/d/a", None),
            remove("/d/b", None),
            remove("/d/c", Some(1)),
            Step::Rename {
                source: vpath("/d/sub"),
                dest: vpath("/e/sub"),
                conflict: None,
                depends_on: None,
            },
        ];
        Job {
            id: JobId(1),
            kind: JobKind::Move,
            plan: Arc::new(Plan::new(steps, PlanOptions::default())),
            state,
            priority: 0,
        }
    }

    fn over(outcome: JobOutcome, at: i64, skipped: &[u32]) -> JobState {
        let report = JobReport {
            finished_at: Some(Timestamp::new(at, 0)),
            skipped: skipped
                .iter()
                .map(|&step_index| SkipEntry {
                    step_index,
                    path: vpath("/d/b"),
                    reason: String::new(),
                })
                .collect(),
            ..JobReport::default()
        };
        JobState::Terminal { outcome, report }
    }

    /// What a job in `state` took from `/d` since second 10.
    fn taken(state: JobState) -> Vec<&'static str> {
        let mut gone = HashSet::new();
        removed_by(&job(state), Timestamp::new(10, 0), &mut gone);
        let own = OwnRemovals {
            dir: PathBuf::from("/d"),
            gone,
        };
        ["a", "b", "c", "sub", "sub/deep/x", "subway", "other"]
            .into_iter()
            .filter(|name| own.has(name))
            .collect()
    }

    #[test]
    fn a_job_takes_what_it_did_not_skip() {
        let all = ["a", "b", "c", "sub", "sub/deep/x"];
        assert_eq!(taken(JobState::Running { current_step: 0 }), all);
        assert_eq!(taken(JobState::Paused { current_step: 3 }), all);
        assert_eq!(taken(over(JobOutcome::Completed, 10, &[])), all);
        assert_eq!(
            taken(over(JobOutcome::CompletedWithSkips, 11, &[1])),
            ["a", "sub", "sub/deep/x"]
        );
    }

    #[test]
    fn other_jobs_take_nothing() {
        for state in [
            JobState::Queued,
            over(JobOutcome::Completed, 9, &[]),
            over(JobOutcome::Failed, 11, &[]),
            over(JobOutcome::Cancelled, 11, &[]),
        ] {
            assert!(taken(state.clone()).is_empty(), "{state:?}");
        }
    }
}
