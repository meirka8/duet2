// SPDX-License-Identifier: MIT
//! FR-SEL-04: which files the user's own jobs took away from a folder, and
//! which they put there in the place of others.
//!
//! When the file under a panel's cursor is gone, the cursor slides to its
//! neighbour. After the user's own delete or move that is what they expect;
//! after another program's it leaves the cursor on a file nobody chose, and
//! F8 asks there first. The panel often learns of a change (from the
//! watcher) before it hears that a job is over, so it does not wait for
//! reports: it looks at the job queue itself, where every job is, with all
//! the paths of its plan, before its first step runs.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Weak};

use duet_ops::{Job, JobOutcome, JobState, QueueManager, Step};
use duet_types::{MountId, Timestamp, VPath};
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

/// The user's jobs that may have removed something from a folder since some
/// moment: those running, and those that ended after it. A job that was
/// over before a listing was read cannot have taken a file it shows.
pub(crate) struct OwnJobs {
    /// The folder's path.
    dir: String,
    since: Timestamp,
    jobs: Vec<Job>,
}

impl OwnJobs {
    pub(crate) fn since(since: Timestamp, dir: &Path, cx: &App) -> Self {
        let queues = cx.try_global::<JobQueues>().map(|queues| &queues.0);
        let jobs = queues
            .into_iter()
            .flatten()
            .filter_map(Weak::upgrade)
            .flat_map(|queue| queue.jobs_where(|job| did_something(job, since)))
            .collect();
        Self {
            // A path that is not UTF-8 has no jobs.
            dir: dir.to_str().unwrap_or_default().to_string(),
            since,
            jobs,
        }
    }

    /// What they removed. A plan has a step per file, so it is gone through
    /// off the UI thread.
    pub(crate) async fn removals(self, tokio: &tokio::runtime::Handle) -> OwnRemovals {
        if self.jobs.is_empty() || self.dir.is_empty() {
            return OwnRemovals::default();
        }
        tokio
            .spawn_blocking(move || self.look_through())
            .await
            .unwrap_or_default()
    }

    fn look_through(&self) -> OwnRemovals {
        let mut own = self.renames();
        for job in &self.jobs {
            removed_by(job, self.since, &self.dir, &mut own.gone);
            written_by(job, self.since, &self.dir, &mut own.written);
        }
        own
    }

    /// Only which files were renamed in place (Shift+F6). Quick: a plan with
    /// more than one step is no rename.
    pub(crate) fn renames(&self) -> OwnRemovals {
        OwnRemovals {
            gone: HashSet::new(),
            written: HashSet::new(),
            renamed: self
                .jobs
                .iter()
                .filter_map(|job| self.rename(job))
                .collect(),
        }
    }

    /// The old and the new name.
    fn rename(&self, job: &Job) -> Option<(String, String)> {
        let [Step::Rename { source, dest, .. }] = job.plan.steps.as_slice() else {
            return None;
        };
        if source.parent() != dest.parent() || steps_not_run(job, self.since)?.contains(&0) {
            return None;
        }
        // The answer to a conflict may have been a third name.
        let dest = match &job.state {
            JobState::Terminal { report, .. } => {
                report.landed.first().map_or(dest, |landing| &landing.dest)
            }
            _ => dest,
        };
        let name = |path| below(&self.dir, path).map(str::to_string);
        Some((name(source)?, name(dest)?))
    }
}

/// What the user's jobs removed from a folder, and wrote to it: paths below
/// it.
#[derive(Default)]
pub(crate) struct OwnRemovals {
    gone: HashSet<String>,
    written: HashSet<String>,
    renamed: HashMap<String, String>,
}

impl OwnRemovals {
    /// Whether `name` -- in a flat listing a path below the folder -- or a
    /// folder it is in was removed.
    pub(crate) fn has(&self, name: &str) -> bool {
        !self.gone.is_empty()
            && (self.gone.contains(name)
                || name
                    .match_indices('/')
                    .any(|(slash, _)| self.gone.contains(&name[..slash])))
    }

    /// Whether what is called `name` now is what the user put there, maybe
    /// over another file.
    pub(crate) fn wrote(&self, name: &str) -> bool {
        self.written.contains(name)
    }

    /// The name `name` has now, if the user renamed it, however often.
    pub(crate) fn new_name(&self, name: &str) -> Option<&str> {
        /// `a` to `b` and back to `a` goes round in a circle.
        const TIMES: usize = 8;
        let mut now = self.renamed.get(name)?;
        for _ in 0..TIMES {
            match self.renamed.get(now) {
                Some(next) if next != name => now = next,
                _ => break,
            }
        }
        Some(now)
    }

    #[cfg(test)]
    pub(crate) fn of<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            gone: names.into_iter().map(str::to_string).collect(),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn of_written(name: &str) -> Self {
        Self {
            written: HashSet::from([name.to_string()]),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn of_rename(from: &str, to: &str) -> Self {
        Self {
            gone: HashSet::from([from.to_string()]),
            renamed: HashMap::from([(from.to_string(), to.to_string())]),
            ..Self::default()
        }
    }
}

/// `path` relative to the folder `dir` on this machine, if it is below it.
fn below<'a>(dir: &str, path: &'a VPath) -> Option<&'a str> {
    if *path.mount() != MountId::local() {
        return None;
    }
    let rest = path.inner().as_str().strip_prefix(dir)?;
    // "/" ends with the slash already.
    let rest = if dir.ends_with('/') {
        rest
    } else {
        rest.strip_prefix('/')?
    };
    (!rest.is_empty()).then_some(rest)
}

/// The steps of `job` that did not do their work, or `None` if none did
/// since `since`. A job still running counts with its whole plan, the state
/// it reports being behind what it does; one that failed or was cancelled
/// not at all, and one that skipped files without those.
fn steps_not_run(job: &Job, since: Timestamp) -> Option<HashSet<u32>> {
    if !did_something(job, since) {
        return None;
    }
    match &job.state {
        JobState::Terminal { report, .. } => Some(
            report
                .skipped
                .iter()
                .map(|skip| skip.step_index)
                .chain(report.errors.iter().map(|error| error.step_index))
                .collect(),
        ),
        _ => Some(HashSet::new()),
    }
}

/// See [`steps_not_run`]. Quick, however large the job: the queue waits.
fn did_something(job: &Job, since: Timestamp) -> bool {
    match &job.state {
        JobState::Running { .. } | JobState::Paused { .. } => true,
        JobState::Terminal {
            outcome: JobOutcome::Completed | JobOutcome::CompletedWithSkips,
            report,
        } => report.finished_at.is_some_and(|at| at >= since),
        _ => false,
    }
}

/// Adds the paths `job` takes away from below `dir`.
fn removed_by(job: &Job, since: Timestamp, dir: &str, gone: &mut HashSet<String>) {
    let Some(kept) = steps_not_run(job, since) else {
        return;
    };
    for (index, step) in job.plan.steps.iter().enumerate() {
        let (Step::Rename { source: path, .. } | Step::Remove { target: path, .. }) = step else {
            continue;
        };
        let Some(name) = below(dir, path) else {
            continue;
        };
        let kept = |index| kept.contains(&index);
        // A step whose copy was not made does not run either.
        if !u32::try_from(index).is_ok_and(kept) && !step.depends_on().is_some_and(kept) {
            gone.insert(name.to_string());
        }
    }
}

/// Adds the paths below `dir` that `job` puts files or links at.
fn written_by(job: &Job, since: Timestamp, dir: &str, written: &mut HashSet<String>) {
    let Some(not_run) = steps_not_run(job, since) else {
        return;
    };
    // An answer to a conflict may have been another name.
    let landed: HashMap<u32, &VPath> = match &job.state {
        JobState::Terminal { report, .. } => {
            let landed = report.landed.iter();
            landed.map(|at| (at.step_index, &at.dest)).collect()
        }
        _ => HashMap::new(),
    };
    for (index, step) in (0..).zip(&job.plan.steps) {
        let (Step::CopyFile { dest, .. }
        | Step::Reflink { dest, .. }
        | Step::Rename { dest, .. }
        | Step::Link { dest, .. }
        | Step::Symlink {
            link_path: dest, ..
        }) = step
        else {
            continue;
        };
        if not_run.contains(&index) || step.depends_on().is_some_and(|on| not_run.contains(&on)) {
            continue;
        }
        let dest = landed.get(&index).copied().unwrap_or(dest);
        written.extend(below(dir, dest).map(str::to_string));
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
        removed_by(&job(state), Timestamp::new(10, 0), "/d", &mut gone);
        let own = OwnRemovals {
            gone,
            ..OwnRemovals::default()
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

    /// What a job puts into the folder is the user's, under the name it got.
    #[test]
    fn a_job_writes_what_it_did_not_skip() {
        let copy = |name: &str| Step::CopyFile {
            source: vpath("/s/x"),
            dest: vpath(&format!("/d/{name}")),
            size: 1,
            conflict: None,
        };
        let written = |state: JobState| {
            let steps = vec![copy("a"), copy("b"), copy("c")];
            let job = Job {
                plan: Arc::new(Plan::new(steps, PlanOptions::default())),
                ..job(state)
            };
            let jobs = OwnJobs {
                dir: "/d".to_string(),
                since: Timestamp::new(10, 0),
                jobs: vec![job],
            };
            let own = jobs.look_through();
            let mut names = vec!["a", "b", "c", "c (2)"];
            names.retain(|name| own.wrote(name));
            names
        };
        assert_eq!(written(JobState::Queued), [""; 0]);
        assert_eq!(written(over(JobOutcome::Failed, 11, &[])), [""; 0]);
        assert_eq!(written(over(JobOutcome::Completed, 9, &[])), [""; 0]);
        let running = JobState::Running { current_step: 0 };
        assert_eq!(written(running), ["a", "b", "c"]);
        let mut state = over(JobOutcome::CompletedWithSkips, 11, &[1]);
        if let JobState::Terminal { report, .. } = &mut state {
            report.landed = vec![duet_ops::Landing {
                step_index: 2,
                dest: vpath("/d/c (2)"),
            }];
        }
        assert_eq!(written(state), ["a", "c (2)"]);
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

    #[test]
    fn only_what_is_below_the_folder_counts() {
        for (dir, path, name) in [
            ("/d", "/d/a", Some("a")),
            ("/d", "/d/sub/a", Some("sub/a")),
            ("/", "/a", Some("a")),
            ("/d", "/d", None),
            ("/", "/", None),
            ("/d", "/dd/a", None),
            ("/d", "/e/a", None),
        ] {
            assert_eq!(below(dir, &vpath(path)), name, "{path} in {dir}");
        }
        let mut gone = HashSet::new();
        let job = job(JobState::Running { current_step: 0 });
        removed_by(&job, Timestamp::EPOCH, "/d/sub", &mut gone);
        assert!(gone.is_empty());
    }

    #[test]
    fn a_renamed_file_is_followed() {
        let rename = |from: &str, to: &str, landed: Option<&str>| {
            let step = Step::Rename {
                source: vpath(from),
                dest: vpath(to),
                conflict: None,
                depends_on: None,
            };
            let mut state = over(JobOutcome::Completed, 10, &[]);
            if let JobState::Terminal { report, .. } = &mut state {
                report.landed = landed
                    .map(|dest| duet_ops::Landing {
                        step_index: 0,
                        dest: vpath(dest),
                    })
                    .into_iter()
                    .collect();
            }
            Job {
                plan: Arc::new(Plan::new(vec![step], PlanOptions::default())),
                ..job(state)
            }
        };
        let now = |jobs: Vec<Job>, name: &str| {
            let jobs = OwnJobs {
                dir: "/d".to_string(),
                since: Timestamp::new(10, 0),
                jobs,
            };
            jobs.renames().new_name(name).map(str::to_string)
        };
        let one = || rename("/d/a", "/d/b", None);
        assert_eq!(now(vec![one()], "a").as_deref(), Some("b"));
        assert_eq!(now(vec![one()], "b"), None);
        let twice = vec![one(), rename("/d/b", "/d/c", None)];
        assert_eq!(now(twice, "a").as_deref(), Some("c"));
        let circle = vec![one(), rename("/d/b", "/d/a", None)];
        assert_eq!(now(circle, "a").as_deref(), Some("b"));
        let landed = vec![rename("/d/a", "/d/b", Some("/d/b (2)"))];
        assert_eq!(now(landed, "a").as_deref(), Some("b (2)"));
        // A move elsewhere is none, nor is a job of several steps.
        assert_eq!(now(vec![rename("/d/a", "/e/a", None)], "a"), None);
        assert_eq!(now(vec![rename("/d/a", "/d/sub/a", None)], "a"), None);
        assert_eq!(
            now(vec![job(over(JobOutcome::Completed, 10, &[]))], "sub"),
            None
        );
    }
}
