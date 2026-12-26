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
//!
//! Their own is what was started from the panel that asks. With both panels on
//! one folder, a delete in the left one moves the cursor of the right one to a
//! file the user never saw it on.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use duet_ops::{Job, JobId, JobOutcome, JobState, Published, QueueManager, Step};
use duet_types::{FileKey, MountId, Timestamp, VPath};
use gpui::{App, EntityId, Global};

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

/// Where a job was started.
struct Start {
    /// The table of the panel whose files it takes away.
    panel: EntityId,
    /// Where the job is.
    queue: Weak<QueueManager>,
}

impl Start {
    fn is_of_a_job_in_a_queue(&self, job: JobId) -> bool {
        let queue = self.queue.upgrade();
        queue.is_some_and(|queue| queue.with_job(job, |_| ()).is_some())
    }
}

/// Of the jobs in the queues; one that is in none any more goes with the next
/// that starts.
static STARTED_FROM: Mutex<BTreeMap<JobId, Start>> = Mutex::new(BTreeMap::new());

fn started() -> MutexGuard<'static, BTreeMap<JobId, Start>> {
    STARTED_FROM.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `enqueue`, which puts a job for the files of `panel` into `queue`. The
/// job may be over before this returns: whoever asks meanwhile waits. Not on
/// the UI thread, as queueing a job is not.
pub(crate) fn started_from(
    panel: EntityId,
    queue: &Arc<QueueManager>,
    enqueue: impl FnOnce() -> JobId,
) -> JobId {
    let mut started = started();
    started.retain(|job, start| start.is_of_a_job_in_a_queue(*job));
    let job = enqueue();
    let queue = Arc::downgrade(queue);
    started.insert(job, Start { panel, queue });
    job
}

/// The panel whose files `job` takes away, if it was started from one. Not on
/// the UI thread ([`started_from`]).
pub(crate) fn panel_of(job: JobId) -> Option<EntityId> {
    started().get(&job).map(|start| start.panel)
}

/// The user's jobs that may have removed something from a folder since some
/// moment: those running, and those that ended after it. A job that was
/// over before a listing was read cannot have taken a file it shows.
pub(crate) struct OwnJobs {
    /// The folder's path.
    dir: String,
    since: Timestamp,
    /// The panel that asks.
    panel: EntityId,
    /// Each with what it has put at its destinations.
    jobs: Vec<(Job, Published)>,
}

impl OwnJobs {
    pub(crate) fn since(since: Timestamp, dir: &Path, panel: EntityId, cx: &App) -> Self {
        let queues = cx.try_global::<JobQueues>().map(|queues| &queues.0);
        let jobs = queues
            .into_iter()
            .flatten()
            .filter_map(Weak::upgrade)
            .flat_map(|queue| {
                let jobs = queue.jobs_where(|job| did_something(job, since));
                let with_files = move |job: Job| {
                    let published = queue.published(job.id).unwrap_or_default();
                    (job, published)
                };
                jobs.into_iter().map(with_files)
            })
            .collect();
        Self {
            // A path that is not UTF-8 has no jobs.
            dir: dir.to_str().unwrap_or_default().to_string(),
            since,
            panel,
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
        for (job, published) in &self.jobs {
            // What another panel's F8 or F6 took is a surprise in this one.
            // So is what a job of no panel took: a paste of what another
            // program cut, say.
            if panel_of(job.id) == Some(self.panel) {
                removed_by(job, self.since, &self.dir, &mut own.gone);
            }
            written_by(job, published, &self.dir, &mut own.written);
        }
        own
    }

    /// Only which files were renamed in place (Shift+F6). Quick: a plan with
    /// more than one step is no rename.
    pub(crate) fn renames(&self) -> OwnRemovals {
        OwnRemovals {
            gone: HashSet::new(),
            written: HashMap::new(),
            renamed: self
                .jobs
                .iter()
                .filter_map(|(job, _)| self.rename(job))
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
    /// The files themselves, by [`duet_types::FileIdentity::key`].
    written: HashMap<String, Vec<FileKey>>,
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

    /// Whether `file`, which is called `name` now, is what the user put
    /// there, maybe over another one. Not if that cannot be told.
    pub(crate) fn wrote(&self, name: &str, file: Option<FileKey>) -> bool {
        file.is_some_and(|file| {
            self.written
                .get(name)
                .is_some_and(|own| own.contains(&file))
        })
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
    pub(crate) fn of_written(name: &str, file: Option<FileKey>) -> Self {
        Self {
            written: HashMap::from([(name.to_string(), file.into_iter().collect())]),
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

/// Adds what `job` has put at paths below `dir`.
fn written_by(
    job: &Job,
    published: &Published,
    dir: &str,
    written: &mut HashMap<String, Vec<FileKey>>,
) {
    // An answer to a conflict may have been another name. Until the job is
    // over it is not known: its file is not found under the planned one.
    let landed: HashMap<u32, &VPath> = match &job.state {
        JobState::Terminal { report, .. } => {
            let landed = report.landed.iter();
            landed.map(|at| (at.step_index, &at.dest)).collect()
        }
        _ => HashMap::new(),
    };
    published.each(|index, file| {
        let planned = || job.plan.steps.get(index as usize)?.written_path();
        let dest = landed.get(&index).copied().or_else(planned);
        if let Some(name) = dest.and_then(|dest| below(dir, dest)) {
            written.entry(name.to_string()).or_default().push(file);
        }
    });
}

#[cfg(test)]
mod tests {
    use duet_ops::{JobKind, JobReport, Plan, PlanOptions, RemoveMode, SkipEntry};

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

    /// A copy that was given another name is found under that one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_copy_is_the_users_under_the_name_it_got() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        std::fs::write(path("source"), "new").unwrap();
        std::fs::write(path("c"), "old").unwrap();
        let step = Step::CopyFile {
            source: vpath(path("source").to_str().unwrap()),
            dest: vpath(path("c").to_str().unwrap()),
            size: 3,
            conflict: Some(duet_ops::ConflictPolicy::AutoRename),
        };
        let (events, mut ended) = tokio::sync::mpsc::unbounded_channel();
        let queue = QueueManager::new(1, events);
        let id = queue.enqueue(
            JobKind::Copy,
            Plan::new(vec![step], PlanOptions::default()),
            0,
            Arc::new(duet_vfs::LocalFs),
            path("state"),
            1,
            None,
        );
        while !matches!(
            ended.recv().await,
            Some(duet_ops::JobEvent::Finished { .. })
        ) {}
        let published = queue.published(id).unwrap();
        let jobs = OwnJobs {
            dir: dir.path().to_str().unwrap().to_string(),
            since: Timestamp::new(0, 0),
            panel: EntityId::from(1),
            jobs: vec![(queue.job(id).unwrap(), published)],
        };
        let own = jobs.look_through();
        let file = |name: &str| {
            let meta = std::fs::symlink_metadata(path(name)).unwrap();
            let meta = duet_search::metadata_from_std(&meta);
            meta.identity().map(|file| file.key())
        };
        assert_eq!(std::fs::read(path("c (2)")).unwrap(), b"new");
        assert!(own.wrote("c (2)", file("c (2)")));
        assert!(!own.wrote("c (2)", file("c")), "another file");
        assert!(!own.wrote("c", file("c")) && !own.wrote("c", file("c (2)")));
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
                panel: EntityId::from(1),
                jobs: jobs
                    .into_iter()
                    .map(|job| (job, Published::default()))
                    .collect(),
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

    /// Nothing is kept about the jobs of a window that was closed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_in_no_queue_is_forgotten() {
        let state = tempfile::tempdir().unwrap();
        let start = || {
            let queue = Arc::new(QueueManager::new(
                1,
                tokio::sync::mpsc::unbounded_channel().0,
            ));
            let job = started_from(EntityId::from(1), &queue, || {
                queue.enqueue(
                    JobKind::Copy,
                    Plan::new(vec![], PlanOptions::default()),
                    0,
                    Arc::new(duet_vfs::LocalFs),
                    state.path().to_path_buf(),
                    1,
                    None,
                )
            });
            (queue, job)
        };
        let (closed, first) = start();
        let (open, second) = start();
        assert!(panel_of(first).is_some() && panel_of(second).is_some());
        // Its job may still be ending.
        while closed
            .job(first)
            .is_some_and(|job| !matches!(job.state, JobState::Terminal { .. }))
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let gone = Arc::downgrade(&closed);
        drop(closed);
        while gone.strong_count() > 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (_open_too, third) = start();
        assert_eq!(panel_of(first), None);
        assert!(panel_of(second).is_some() && panel_of(third).is_some());
        drop(open);
    }
}
