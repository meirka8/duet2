// SPDX-License-Identifier: MIT
//! `QueueManager` — T-5.1.13: turns the [`Job`]/[`JobState`] interface
//! shapes T-2.3.1 already defined into a real, running multi-job scheduler
//! on top of [`crate::executor::execute`].
//!
//! design.md §9.3: "Jobs are queued, not fire-and-forget... a tray in the
//! status bar showing aggregate progress, expanding to a full manager with
//! per-job pause/resume/cancel/reorder/priority." This module is that
//! manager's engine-side half — no UI here, just the state machine and
//! scheduling a UI (or a headless caller) drives through.
//!
//! # Scheduling
//!
//! [`QueueManager::enqueue`] hands back a fresh [`JobId`] (allocated here,
//! not by the caller — a real queue, not a caller-numbered slot) and the
//! job starts immediately if a `max_concurrent` slot is free, else waits
//! `Queued`. Whenever a slot frees (a job reaches [`JobState::Terminal`]),
//! the highest-priority (`Job::priority`: lower runs first) still-`Queued`
//! job starts next, ties broken by submission order. This is a plain
//! "pick the best candidate and start it" scheduler, not a persistent
//! background loop with its own wake/notify machinery — every state
//! transition that could free up a slot or add a candidate
//! (`enqueue`/a job finishing) directly attempts to start the next job
//! itself ([`try_start_next`]), which keeps transitions synchronous and
//! easy to reason about rather than racing against a separate scheduler
//! task's own latency. `try_start_next` is a free function (not a
//! `QueueManager` method) purely so it can be called from inside a
//! spawned job's own completion task, which only has the shared
//! `Arc<Mutex<QueueState>>`/channel in scope, not a whole `&QueueManager`.
//!
//! # Reordering (T-5.1.13's own AC)
//!
//! "Reordering a running job is either supported or cleanly refused" —
//! this implementation refuses: [`QueueManager::reorder`] only ever
//! changes a still-`Queued` job's priority
//! (`Err(QueueError::NotQueued)` otherwise). A job that has already
//! started has no meaningful "place in line" left to move; the queue only
//! orders jobs that haven't started yet. [`QueueManager::move_queued`] is
//! the one-step "move this waiting job one place" a UI uses: it swaps the
//! job's `(priority, submission order)` key with its neighbour's under one
//! lock, so nothing else moves and nothing starts in between.
//!
//! # Threads
//!
//! No method does I/O or needs a Tokio context on the calling thread: a
//! job is started by spawning onto the runtime the queue was built with
//! ([`QueueManager::with_runtime`]), and its journal is opened inside that
//! task. A UI thread can call every method.
//!
//! # Queue-wide `ENOSPC` propagation
//!
//! `executor.rs`'s own module doc comment discloses exactly this gap:
//! "the queue-wide half of 'pause the whole queue, not just the job' is
//! [this crate's] own disclosed gap (T-5.1.13, multi-job queueing, doesn't
//! exist yet)." This module closes it: when any running job emits
//! [`JobEvent::QueuePausedForSpace`], every active job's
//! [`ExecutionControl`] is paused too ([`pause_queue_for_space`]), and no
//! `Queued` job is allowed to start until [`QueueManager::resume_queue`]
//! is called (presumably once the operator has freed disk space — this
//! crate has no disk-space-polling mechanism of its own, matching
//! `executor.rs`'s own precedent of surfacing the condition rather than
//! guessing when it has cleared).
//!
//! # Held jobs
//!
//! A drive without a certain journal that was cut off while a job wrote to it has
//! to be checked before anything else is written there or removed from it
//! (`crate::drives::cut`). That is looked for when a job's turn has come, before it
//! has a journal. If there is something to ask, or it cannot be told, the job is
//! [`JobState::Held`]: it gives its turn to the next one, and it is as if it had
//! never begun. Cancelled, or left behind when Duet is closed, it leaves nothing.
//!
//! - [`QueueManager::drives_checked`] is the answer. It holds for the cuts that were
//!   shown, not for one that came since.
//! - After it, and whenever [`QueueManager::look_again`] is called, every held job is
//!   looked at again: one look at a time, and one more if it was called meanwhile. One that has nothing to wait for goes back to its place among
//!   the waiting ones. (The check needs the drive unmounted: until it is there again
//!   the job stays held. `crate::drives::held`.)
//! - [`QueueManager::go_on_anyway`] is for notes that cannot be read.
//! - A job that goes on with an interrupted one has a plan that leaves out what was
//!   finished when it was made. If it was held, or a drive was mounted again since,
//!   that is worked out anew before it is released: a check can have damaged it.
//! - A drive can hang while it is looked at. The job is held then too
//!   ([`HeldFor::Look`]), and the look goes on.
//!
//! # Scope cuts (disclosed, not silently omitted)
//!
//! - **Pause/resume only apply to a `Running`/`Paused` job.** A `Queued`
//!   job has no [`ExecutionControl`] yet (one is created when it starts);
//!   "hold this job even once its turn comes" is a distinct feature this
//!   task's own AC doesn't ask for, and isn't built here —
//!   `QueueManager::pause`/`resume` return `Err(QueueError::NotRunning)`
//!   for a job in any other state.
//! - **No queue persistence across process restarts.** `Job`/`Plan` are
//!   both already `Serialize`/`Deserialize` (T-2.3.1's own interface
//!   design), but `QueueManager` itself keeps state only in memory; saving
//!   and reloading the queue itself (as opposed to the crash-safety
//!   journal recovery `crate::journal` already provides per-job) isn't
//!   part of this task's AC.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duet_types::{ErrorKind, Result, Timestamp};
use duet_vfs::FileSystem;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

use crate::conflict::ConflictResolver;
use crate::drives::CutDrive;
use crate::drives::cut;
use crate::drives::held::{self, Found, Held, HeldFor, Stood};
use crate::durability::unless_cancelled;
use crate::event::JobEvent;
use crate::executor::{ControlState, ExecutionControl, execute};
use crate::job::{Job, JobId, JobKind, JobOutcome, JobReport, JobState, StepFailure};
use crate::journal::{Interrupted, Journal};
use crate::plan::Plan;

/// Why a [`QueueManager`] operation couldn't be carried out.
#[derive(Debug)]
pub enum QueueError {
    /// No job with this [`JobId`] is known to the queue (never enqueued,
    /// or the ID is simply wrong — this module never drops a job's record
    /// on its own, so "unknown ID" is the only way to reach this).
    NotFound(JobId),
    /// [`QueueManager::reorder`] on a job that isn't `Queued` anymore.
    NotQueued(JobId),
    /// [`QueueManager::pause`]/[`QueueManager::resume`] on a job with no
    /// live [`ExecutionControl`] (not currently `Running`/`Paused`).
    NotRunning(JobId),
    /// [`QueueManager::go_on_anyway`] on a job that is not held for that reason.
    NotHeld(JobId),
    /// [`QueueManager::go_on_anyway`] on what is left of an interrupted job: that
    /// has to know what its drive went through.
    NotAnyway(JobId),
}

/// Why an answer was not taken ([`QueueManager::drives_checked`]).
#[derive(Debug)]
pub enum NotAnswered {
    /// It does not wait for one (any more).
    NotHeld,
    /// Something else is to be asked by now.
    Changed(HeldFor),
    /// It could not be written down: the question stays.
    NotWritten(Box<duet_types::VfsError>),
}

/// One job's full bookkeeping — the [`Job`] a caller sees plus everything
/// the scheduler needs to actually run and reorder it.
struct JobEntry {
    job: Job,
    fs: Arc<dyn FileSystem>,
    state_dir: PathBuf,
    concurrency: usize,
    resolver: Option<Arc<dyn ConflictResolver>>,
    /// Submission order, for stable tie-breaking among equal priorities —
    /// `Job::priority`'s own doc comment: "ties broken by queue-insertion
    /// order."
    seq: u64,
    /// Set once the job actually starts running; `None` while `Queued`
    /// (there is nothing to pause/resume/cancel-in-place yet) and left in
    /// place after the job finishes (harmless, and simplifies
    /// [`pause_queue_for_space`]'s "every active job" scan not needing a
    /// separate liveness check beyond `Job::state`).
    control: Option<ExecutionControl>,
    /// The interrupted job this one goes on with, until it has begun. (A look at a
    /// held job has it meanwhile.)
    taken_over: Option<TakenOver>,
    /// While it is held, and once somebody could look.
    stood: Option<Arc<Stood>>,
    /// While it is held: somebody is looking.
    looking: bool,
    /// And has to look once more: something has changed meanwhile.
    once_more: bool,
    /// How long its first look may take while it has its turn.
    patience: Duration,
    /// [`QueueManager::go_on_anyway`].
    anyway: bool,
}

/// An interrupted job whose journal is closed once the job that goes on with it
/// has one of its own. Until then that journal is held, so that no other Duet
/// goes on with it as well; dropped, it is there to be offered again.
struct TakenOver {
    interrupted: Interrupted,
    closed: oneshot::Sender<duet_types::Result<()>>,
}

impl TakenOver {
    /// (Not waited for: after a crash meanwhile the look at the journals leaves
    /// out the one that the other names, [`Plan::goes_on_with`].)
    fn close(self) {
        tokio::task::spawn_blocking(move || {
            let _ = self.closed.send(self.interrupted.resolve("resumed"));
        });
    }
}

#[derive(Default)]
struct QueueState {
    jobs: HashMap<JobId, JobEntry>,
    /// Never the number of an earlier session's job ([`first_id`]).
    next_id: u64,
    next_seq: u64,
    running: usize,
    /// `true` once any job has hit `ErrorKind::Space` and no
    /// [`QueueManager::resume_queue`] call has cleared it since — while
    /// set, no `Queued` job is started, matching design.md's "pause the
    /// whole queue, not just the job."
    space_paused: bool,
    /// Jobs this module itself paused in response to a `Space` condition,
    /// as opposed to a job the *caller* separately paused via
    /// [`QueueManager::pause`] — [`QueueManager::resume_queue`] only
    /// resumes the former; a deliberately, separately paused job stays
    /// paused until the caller explicitly resumes it too, so one
    /// operator's decision to hold a job never gets silently overridden by
    /// an unrelated space-recovery action.
    space_paused_jobs: HashSet<JobId>,
    /// How often the held jobs were to be looked at again. A job that is found to
    /// have to wait by a look from before the last time is looked at once more, held.
    looks: u64,
}

/// So long a look at a job's drives may take before the job is said to wait for it.
/// The first look of the job, that is: it has its turn. Twice as long the next time,
/// so that a drive that is only slow does not keep it from beginning.
const SOON: Duration = Duration::from_secs(5);

/// The number of the first job of a queue: the time in microseconds. A job's
/// number names its journal, and journals are kept. If there is one of that name
/// all the same (the clock was set back), the journal gets another number
/// ([`Journal::create`]).
fn first_id() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |now| u64::try_from(now.as_micros()).unwrap_or(0))
}

/// Which way [`QueueManager::move_queued`] moves a waiting job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueMove {
    /// One place nearer the front: it starts sooner.
    Earlier,
    /// One place further back.
    Later,
}

/// A running, in-memory multi-job scheduler over [`crate::executor::execute`].
/// See the module doc comment for the full design.
pub struct QueueManager {
    state: Arc<Mutex<QueueState>>,
    max_concurrent: usize,
    /// Every job's [`JobEvent`]s, tagged with `job_id` (as they already
    /// are — see [`JobEvent::job_id`]), forwarded here as they happen —
    /// one channel a UI subscribes to instead of one per job.
    events: mpsc::UnboundedSender<JobEvent>,
    /// The runtime every job runs on. Starting a job spawns onto it
    /// explicitly, and the job's journal is opened inside that task, so
    /// no `QueueManager` method does filesystem I/O or needs a Tokio
    /// context on the calling thread -- a UI thread can call any of them.
    runtime: Handle,
}

impl QueueManager {
    /// A queue whose jobs run on the current Tokio runtime. Panics if
    /// called outside one; a caller on another thread (a UI thread) uses
    /// [`QueueManager::with_runtime`].
    pub fn new(max_concurrent: usize, events: mpsc::UnboundedSender<JobEvent>) -> Self {
        Self::with_runtime(max_concurrent, events, Handle::current())
    }

    /// A queue whose jobs run on `runtime`.
    pub fn with_runtime(
        max_concurrent: usize,
        events: mpsc::UnboundedSender<JobEvent>,
        runtime: Handle,
    ) -> Self {
        QueueManager {
            state: Arc::new(Mutex::new(QueueState {
                next_id: first_id(),
                ..QueueState::default()
            })),
            max_concurrent: max_concurrent.max(1),
            events,
            runtime,
        }
    }

    /// Submits an already-planned job. Returns immediately with a fresh
    /// [`JobId`]; the job starts right away if a concurrency slot is free
    /// (and the queue isn't currently space-paused), otherwise it waits
    /// `Queued` in priority order. `state_dir` is where this job's own
    /// crash-safety journal (`crate::journal::Journal::create`) is made —
    /// same convention `execute`'s own tests use, just performed
    /// internally here rather than by the caller.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue(
        &self,
        kind: JobKind,
        plan: Plan,
        priority: i32,
        fs: Arc<dyn FileSystem>,
        state_dir: PathBuf,
        concurrency: usize,
        resolver: Option<Arc<dyn ConflictResolver>>,
    ) -> JobId {
        self.submit(
            kind,
            plan,
            priority,
            fs,
            state_dir,
            concurrency,
            resolver,
            None,
        )
    }

    /// [`Self::enqueue`] for what is left of an interrupted job, `plan` being
    /// [`Interrupted::prepare_resume`]'s. The journal of `interrupted`, in the same
    /// `state_dir`, is closed ([`Journal::resolve`]) as soon as the new job is in
    /// a journal of its own, and not before: a job that never begins (cancelled
    /// while it waits, Duet closed) leaves the interrupted one to be offered
    /// again.
    ///
    /// The receiver says how closing it went; it is dropped unanswered if the
    /// job never begins.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_resumed(
        &self,
        interrupted: Interrupted,
        mut plan: Plan,
        priority: i32,
        fs: Arc<dyn FileSystem>,
        state_dir: PathBuf,
        concurrency: usize,
        resolver: Option<Arc<dyn ConflictResolver>>,
    ) -> (JobId, oneshot::Receiver<duet_types::Result<()>>) {
        let (closed, answer) = oneshot::channel();
        plan.goes_on_with = Some(interrupted.report().job_id);
        let id = self.submit(
            interrupted.report().kind,
            plan,
            priority,
            fs,
            state_dir,
            concurrency,
            resolver,
            Some(TakenOver {
                interrupted,
                closed,
            }),
        );
        (id, answer)
    }

    #[allow(clippy::too_many_arguments)]
    fn submit(
        &self,
        kind: JobKind,
        plan: Plan,
        priority: i32,
        fs: Arc<dyn FileSystem>,
        state_dir: PathBuf,
        concurrency: usize,
        resolver: Option<Arc<dyn ConflictResolver>>,
        taken_over: Option<TakenOver>,
    ) -> JobId {
        let id;
        {
            let mut state = self.state.lock().unwrap();
            id = JobId(state.next_id);
            state.next_id += 1;
            let seq = state.next_seq;
            state.next_seq += 1;
            let job = Job {
                id,
                kind,
                plan: Arc::new(plan),
                state: JobState::Queued,
                priority,
            };
            state.jobs.insert(
                id,
                JobEntry {
                    job,
                    fs,
                    state_dir,
                    concurrency,
                    resolver,
                    seq,
                    control: None,
                    taken_over,
                    stood: None,
                    looking: false,
                    once_more: false,
                    patience: SOON,
                    anyway: false,
                },
            );
        }
        try_start_next(
            &self.state,
            self.max_concurrent,
            &self.events,
            &self.runtime,
        );
        id
    }

    /// Changes a still-`Queued` job's priority. `Err(QueueError::NotQueued)`
    /// once it has started — see the module doc comment's "Reordering"
    /// section for why that's a refusal, not a best-effort no-op.
    pub fn reorder(&self, id: JobId, priority: i32) -> Result<(), QueueError> {
        let mut state = self.state.lock().unwrap();
        let entry = state.jobs.get_mut(&id).ok_or(QueueError::NotFound(id))?;
        if !matches!(entry.job.state, JobState::Queued) {
            return Err(QueueError::NotQueued(id));
        }
        entry.job.priority = priority;
        Ok(())
    }

    /// Moves a still-`Queued` job one place earlier or later among the
    /// waiting jobs, in the order the scheduler starts them
    /// (`(priority, submission order)`). The two neighbours swap their
    /// whole ordering keys under one lock, so no other waiting job changes
    /// place, no priority is renumbered (a "queue it" job keeps its place
    /// behind "run now" jobs it was not moved past), and nothing can start
    /// between the read and the write. `Ok(false)` if the job is already
    /// first (or last); `Err(QueueError::NotQueued)` once it has started.
    pub fn move_queued(&self, id: JobId, direction: QueueMove) -> Result<bool, QueueError> {
        let mut state = self.state.lock().unwrap();
        let entry = state.jobs.get(&id).ok_or(QueueError::NotFound(id))?;
        if !matches!(entry.job.state, JobState::Queued) {
            return Err(QueueError::NotQueued(id));
        }
        let mut waiting: Vec<(i32, u64, JobId)> = state
            .jobs
            .values()
            .filter(|e| matches!(e.job.state, JobState::Queued))
            .map(|e| (e.job.priority, e.seq, e.job.id))
            .collect();
        waiting.sort_unstable_by_key(|&(priority, seq, _)| (priority, seq));
        let Some(ix) = waiting.iter().position(|&(_, _, job)| job == id) else {
            return Err(QueueError::NotQueued(id));
        };
        let other = match direction {
            QueueMove::Earlier => ix.checked_sub(1),
            QueueMove::Later => Some(ix + 1).filter(|&next| next < waiting.len()),
        };
        let Some(other) = other else {
            return Ok(false);
        };
        let (priority_a, seq_a, id_a) = waiting[ix];
        let (priority_b, seq_b, id_b) = waiting[other];
        for (job, priority, seq) in [(id_a, priority_b, seq_b), (id_b, priority_a, seq_a)] {
            if let Some(entry) = state.jobs.get_mut(&job) {
                entry.job.priority = priority;
                entry.seq = seq;
            }
        }
        Ok(true)
    }

    /// Pauses a `Running` job (or is a no-op on an already-`Paused` one).
    /// `Err(QueueError::NotRunning)` for a `Queued`/`Terminal` job — see
    /// the module doc comment's "Scope cuts" section.
    pub fn pause(&self, id: JobId) -> Result<(), QueueError> {
        let state = self.state.lock().unwrap();
        let entry = state.jobs.get(&id).ok_or(QueueError::NotFound(id))?;
        match &entry.job.state {
            JobState::Running { .. } | JobState::Paused { .. } => {
                entry.control.as_ref().unwrap().pause();
                Ok(())
            }
            _ => Err(QueueError::NotRunning(id)),
        }
    }

    /// Resumes a `Paused` job (or is a no-op on an already-`Running` one).
    /// Also clears this job from `space_paused_jobs`, if present, since an
    /// explicit per-job resume is a stronger, more specific signal than
    /// the queue-wide space recovery it might otherwise still be waiting
    /// to be swept up by.
    pub fn resume(&self, id: JobId) -> Result<(), QueueError> {
        let mut state = self.state.lock().unwrap();
        let entry = state.jobs.get(&id).ok_or(QueueError::NotFound(id))?;
        match &entry.job.state {
            JobState::Running { .. } | JobState::Paused { .. } => {
                entry.control.as_ref().unwrap().resume();
                state.space_paused_jobs.remove(&id);
                Ok(())
            }
            _ => Err(QueueError::NotRunning(id)),
        }
    }

    /// Cancels a job. A still-`Queued` job never actually runs at all — it
    /// goes straight to `Terminal { outcome: Cancelled, .. }` and a
    /// synthetic [`JobEvent::Finished`] is emitted so a subscriber sees
    /// the same "always ends with a report" shape regardless of whether
    /// the job ever started (`JobReport`'s own doc comment). A
    /// `Running`/`Paused` job is cancelled the normal way, through its
    /// `ExecutionControl` — the already-running `execute()` call notices
    /// and ends the job itself, and the spawned completion task (see
    /// [`spawn_job`]) does the rest. Already-`Terminal` is a harmless
    /// no-op, not an error (racing a cancel against a job that just
    /// finished on its own shouldn't be surprising to a caller).
    pub fn cancel(&self, id: JobId) -> Result<(), QueueError> {
        let mut state = self.state.lock().unwrap();
        let entry = state.jobs.get_mut(&id).ok_or(QueueError::NotFound(id))?;
        match &entry.job.state {
            JobState::Queued | JobState::Held { .. } => {
                if let Some(taken_over) = entry.taken_over.take() {
                    // It closes a file, and this can be the UI's thread.
                    self.runtime.spawn_blocking(move || drop(taken_over));
                }
                end_unstarted(entry, &self.events, JobOutcome::Cancelled, Vec::new());
                drop(state);
                try_start_next(
                    &self.state,
                    self.max_concurrent,
                    &self.events,
                    &self.runtime,
                );
                Ok(())
            }
            JobState::Running { .. } | JobState::Paused { .. } => {
                entry.control.as_ref().unwrap().cancel();
                Ok(())
            }
            // `QueueManager` never puts a job in `Planning` itself (jobs
            // arrive here already-planned -- see the module doc comment);
            // treated the same as `Terminal`, a harmless no-op, rather
            // than panicking on a state this module can't actually reach.
            JobState::Terminal { .. } | JobState::Planning => Ok(()),
        }
    }

    /// The user has checked `shown`, the drives job `id` waits for
    /// ([`HeldFor::Check`]). All held jobs are looked at again then. The receiver
    /// says whether the answer was taken; the jobs follow by their events.
    ///
    /// It holds for the cuts in `shown`: if one of them was cut off again
    /// meanwhile, that is asked.
    pub fn drives_checked(
        &self,
        id: JobId,
        shown: Vec<CutDrive>,
    ) -> oneshot::Receiver<Result<(), NotAnswered>> {
        let (answered, answer) = oneshot::channel();
        let queue = self.scheduler();
        self.runtime.spawn(async move {
            let state_dir = {
                let state = queue.state.lock().unwrap();
                match state.jobs.get(&id).map(|entry| (entry, &entry.job.state)) {
                    Some((entry, JobState::Held { why })) if is_about(why, &shown) => {
                        Ok(entry.state_dir.clone())
                    }
                    Some((_, JobState::Held { why })) => Err(NotAnswered::Changed(why.clone())),
                    _ => Err(NotAnswered::NotHeld),
                }
            };
            let noted = match state_dir {
                Ok(state_dir) => {
                    let note = move || crate::drives::drives_checked(&state_dir, &shown);
                    let noted = tokio::task::spawn_blocking(note).await;
                    let noted = noted.unwrap_or_else(|e| {
                        let e = duet_types::VfsError::new(ErrorKind::Fatal, e.to_string());
                        Err(Box::new(e))
                    });
                    noted.map_err(NotAnswered::NotWritten)
                }
                Err(e) => Err(e),
            };
            if noted.is_ok() {
                queue.look_again();
            }
            let _ = answered.send(noted);
        });
        answer
    }

    /// Looks at every held job again: the drives or their mounts have changed, a
    /// drive was checked in another way ([`crate::drives_checked`]), or the user wants
    /// it tried again. What changes is told by the jobs' events.
    pub fn look_again(&self) {
        self.scheduler().look_again();
    }

    /// Job `id` does not wait for notes that cannot be read ([`HeldFor::Notes`]).
    /// Only this job, and only for that: if they can be read by then, it does wait
    /// for a check.
    ///
    /// If they cannot be written either when the job ends, its record stays open and
    /// its report says so.
    pub fn go_on_anyway(&self, id: JobId) -> Result<(), QueueError> {
        {
            let mut state = self.state.lock().unwrap();
            let entry = state.jobs.get_mut(&id).ok_or(QueueError::NotFound(id))?;
            if !matches!(
                &entry.job.state,
                JobState::Held {
                    why: HeldFor::Notes(_)
                }
            ) {
                return Err(QueueError::NotHeld(id));
            }
            if entry.job.plan.goes_on_with.is_some() {
                return Err(QueueError::NotAnyway(id));
            }
            entry.anyway = true;
        }
        self.look_again();
        Ok(())
    }

    fn scheduler(&self) -> Scheduler {
        Scheduler {
            state: Arc::clone(&self.state),
            max_concurrent: self.max_concurrent,
            events: self.events.clone(),
            runtime: self.runtime.clone(),
        }
    }

    /// Clears the queue-wide space pause (see the module doc comment):
    /// resumes every job this module auto-paused for `Space`, then lets
    /// the scheduler start any `Queued` job that was being held back.
    pub fn resume_queue(&self) {
        {
            let mut state = self.state.lock().unwrap();
            state.space_paused = false;
            let ids: Vec<JobId> = state.space_paused_jobs.drain().collect();
            for id in ids {
                if let Some(control) = state.jobs.get(&id).and_then(|e| e.control.as_ref()) {
                    control.resume();
                }
            }
        }
        try_start_next(
            &self.state,
            self.max_concurrent,
            &self.events,
            &self.runtime,
        );
    }

    /// A point-in-time snapshot of every job the queue knows about — the
    /// "tray in the status bar showing aggregate progress" view — sorted
    /// by the scheduler's own `(priority, submission order)` key, so the
    /// `Queued` jobs in it are in the order they will start. Cheap per
    /// job: the plan is shared (`Job::plan` is an `Arc`), not copied.
    pub fn snapshot(&self) -> Vec<Job> {
        let state = self.state.lock().unwrap();
        let mut entries: Vec<&JobEntry> = state.jobs.values().collect();
        entries.sort_by_key(|e| (e.job.priority, e.seq));
        entries.into_iter().map(|e| e.job.clone()).collect()
    }

    /// The jobs `wanted` says yes to. Only those are copied: a finished
    /// job's report can name every file it was about.
    pub fn jobs_where(&self, wanted: impl Fn(&Job) -> bool) -> Vec<Job> {
        let state = self.state.lock().unwrap();
        let jobs = state.jobs.values().map(|entry| &entry.job);
        jobs.filter(|job| wanted(job)).cloned().collect()
    }

    /// What `look` finds in job `id`, without a copy of it. The queue waits
    /// meanwhile.
    pub fn with_job<R>(&self, id: JobId, look: impl FnOnce(&Job) -> R) -> Option<R> {
        let state = self.state.lock().unwrap();
        state.jobs.get(&id).map(|entry| look(&entry.job))
    }

    /// What job `id` has put at its destinations; `None` if it never ran.
    pub fn published(&self, id: JobId) -> Option<crate::Published> {
        let state = self.state.lock().unwrap();
        let control = state.jobs.get(&id)?.control.as_ref()?;
        Some(control.published().clone())
    }

    pub fn job(&self, id: JobId) -> Option<Job> {
        let state = self.state.lock().unwrap();
        state.jobs.get(&id).map(|e| e.job.clone())
    }
}

/// Whether `shown` are exactly the drives it waits for.
fn is_about(why: &HeldFor, shown: &[CutDrive]) -> bool {
    let HeldFor::Check(cut) = why else {
        return false;
    };
    cut.iter().all(|one| shown.contains(one)) && shown.iter().all(|one| cut.contains(one))
}

/// What a task needs of the queue.
#[derive(Clone)]
struct Scheduler {
    state: Arc<Mutex<QueueState>>,
    max_concurrent: usize,
    events: mpsc::UnboundedSender<JobEvent>,
    runtime: Handle,
}

impl Scheduler {
    fn try_start_next(&self) {
        try_start_next(
            &self.state,
            self.max_concurrent,
            &self.events,
            &self.runtime,
        );
    }

    /// Each job by itself: a drive that does not answer holds up only its own.
    fn look_again(&self) {
        let mut state = self.state.lock().unwrap();
        state.looks += 1;
        for entry in state.jobs.values_mut() {
            self.look_at(entry);
        }
    }

    /// Looks whether the job still has to wait, if it is held.
    fn look_at(&self, entry: &mut JobEntry) {
        if !matches!(entry.job.state, JobState::Held { .. }) {
            return;
        }
        if entry.looking {
            entry.once_more = true;
            return;
        }
        entry.looking = true;
        let (id, kind, anyway) = (entry.job.id, entry.job.kind, entry.anyway);
        let (fs, stood) = (Arc::clone(&entry.fs), entry.stood.clone());
        let (state_dir, plan) = (entry.state_dir.clone(), Arc::clone(&entry.job.plan));
        let taken_over = entry.taken_over.take();
        let folders = held::folders_of(&plan);
        let mut look = on_a_thread(&self.runtime, async move {
            let held = Held {
                kind,
                plan: &plan,
                stood: stood.as_deref(),
                interrupted: taken_over.as_ref().map(|taken| &taken.interrupted),
                anyway,
            };
            let found = held.look(&*fs, &state_dir).await;
            (found, taken_over)
        });
        let queue = self.clone();
        self.runtime.spawn(async move {
            let looked = match tokio::time::timeout(SOON, &mut look).await {
                Ok(looked) => looked,
                Err(_) => {
                    queue.waits_for(id, HeldFor::Look(folders));
                    look.await
                }
            };
            // (The interrupted job was given back then.)
            let broken = |_| (Found::Over(LOOK_BROKE.to_string()), None);
            let (found, taken_over) = looked.unwrap_or_else(broken);
            queue.looked_at(id, found, taken_over);
        });
    }

    /// Job `id`, if it is still held, is so for `why`.
    fn waits_for(&self, id: JobId, why: HeldFor) {
        let mut state = self.state.lock().unwrap();
        if let Some(entry) = state.jobs.get_mut(&id) {
            self.now_waits_for(entry, why);
        }
    }

    fn now_waits_for(&self, entry: &mut JobEntry, why: HeldFor) {
        if let JobState::Held { why: was } = &mut entry.job.state
            && *was != why
        {
            was.clone_from(&why);
            let job_id = entry.job.id;
            let _ = self.events.send(JobEvent::Held { job_id, why });
        }
    }

    fn looked_at(&self, id: JobId, found: Found, taken_over: Option<TakenOver>) {
        let mut state = self.state.lock().unwrap();
        // (It can have been cancelled. The interrupted one is given back then, once
        // the queue is free again: that closes a file.)
        let Some(entry) = (state.jobs.get_mut(&id))
            .filter(|entry| matches!(entry.job.state, JobState::Held { .. }))
        else {
            drop(state);
            drop(taken_over);
            return;
        };
        entry.looking = false;
        let once_more = std::mem::take(&mut entry.once_more);
        match found {
            Found::Waits(why, stood) => {
                entry.taken_over = taken_over;
                if let Some(stood) = stood {
                    entry.stood = Some(Arc::new(stood));
                }
                self.now_waits_for(entry, why);
                if once_more {
                    self.look_at(entry);
                }
            }
            // (Before it starts it is looked at again anyway.)
            Found::Free(plan) => {
                entry.taken_over = taken_over;
                entry.job.plan = Arc::new(*plan);
                entry.job.state = JobState::Queued;
                entry.stood = None;
                let _ = self.events.send(JobEvent::Released { job_id: id });
                drop(state);
                self.try_start_next();
            }
            Found::Over(message) => {
                end_unstarted(
                    entry,
                    &self.events,
                    JobOutcome::Failed,
                    vec![unstarted(message)],
                );
                drop(state);
                drop(taken_over);
            }
        }
    }

    /// Job `id`, whose turn it is, has to wait for `why`, by a look from after the
    /// `seen`th time all were to be looked at. `stood`: `None` if that look did not
    /// come to its end, and has to be made while it is held.
    fn hold(
        &self,
        id: JobId,
        (why, stood): (HeldFor, Option<Stood>),
        taken_over: Option<TakenOver>,
        seen: u64,
    ) {
        let mut state = self.state.lock().unwrap();
        let is_old = state.looks != seen;
        let was_paused_for_space = state.space_paused_jobs.remove(&id);
        state.running = state.running.saturating_sub(1);
        let Some(entry) = state.jobs.get_mut(&id) else {
            return;
        };
        let control = entry.control.clone().unwrap_or_default();
        if control.state() == ControlState::Cancelled {
            end_unstarted(entry, &self.events, JobOutcome::Cancelled, Vec::new());
            drop(state);
            drop(taken_over);
            return;
        }
        if was_paused_for_space {
            control.resume();
        }
        let is_unknown = stood.is_none();
        entry.taken_over = taken_over;
        entry.stood = stood.map(Arc::new);
        entry.job.state = JobState::Held { why: why.clone() };
        let _ = self.events.send(JobEvent::Held { job_id: id, why });
        if is_old || is_unknown {
            self.look_at(entry);
        }
    }

    /// Whether job `id`, whose turn it is, can begin.
    async fn look_first(
        &self,
        id: JobId,
        fs: &Arc<dyn FileSystem>,
        state_dir: &std::path::Path,
        control: &ExecutionControl,
    ) -> FirstLook {
        let known = {
            let state = self.state.lock().unwrap();
            let entry = state.jobs.get(&id);
            entry.map(|entry| (entry.job.clone(), entry.anyway, entry.patience))
        };
        let Some((job, anyway, patience)) = known else {
            return FirstLook::Over(LOOK_BROKE.to_string());
        };
        let folders = held::folders_of(&job.plan);
        let (fs, state_dir) = (Arc::clone(fs), state_dir.to_path_buf());
        let look = on_a_thread(&self.runtime, async move {
            let (kind, plan) = (job.kind, &*job.plan);
            let waits = held::at_the_start(&*fs, &state_dir, kind, plan, anyway).await;
            if let Some((why, stood)) = waits {
                return match held::cannot_go_on_after(&why, plan) {
                    Some(why) => FirstLook::Over(why),
                    None => FirstLook::Hold(why, Some(stood)),
                };
            }
            // Its drive was mounted again and perhaps checked while it waited for its
            // turn, and another job had asked.
            let is_old = plan.goes_on_with.is_some()
                && !cut::is_as_prepared(&*fs, &state_dir, kind, plan).await;
            match is_old {
                true => FirstLook::Hold(HeldFor::Look(held::folders_of(plan)), None),
                false => FirstLook::Begin,
            }
        });
        let is_cancelled = || control.state() == ControlState::Cancelled;
        let look = tokio::time::timeout(patience, look);
        match unless_cancelled(&is_cancelled, look).await {
            Some(Ok(Ok(found))) => found,
            Some(Ok(Err(_))) => FirstLook::Over(LOOK_BROKE.to_string()),
            Some(Err(_)) => {
                if let Some(entry) = self.state.lock().unwrap().jobs.get_mut(&id) {
                    entry.patience *= 2;
                }
                FirstLook::Hold(HeldFor::Look(folders), None)
            }
            // (Then it is not held but ends.)
            None => FirstLook::Hold(HeldFor::Look(folders), None),
        }
    }
}

enum FirstLook {
    Begin,
    /// As [`Scheduler::hold`] takes it.
    Hold(HeldFor, Option<Stood>),
    /// It never can. Why.
    Over(String),
}

const LOOK_BROKE: &str =
    "whether its drive has to be checked first could not be found out; nothing was done";

/// `look` on a thread of its own, which a drive that does not answer can block for
/// minutes: the runtime needs its own ones. No answer: it panicked, or there is no
/// thread.
fn on_a_thread<T: Send + 'static>(
    runtime: &Handle,
    look: impl Future<Output = T> + Send + 'static,
) -> oneshot::Receiver<T> {
    let (done, looked) = oneshot::channel();
    let runtime = runtime.clone();
    let look = move || {
        let _ = done.send(runtime.block_on(look));
    };
    let thread = std::thread::Builder::new().name("look-at-drive".into());
    if let Err(e) = thread.spawn(look) {
        tracing::warn!("no thread to look at a drive: {e}");
    }
    looked
}

/// Starts as many `Queued` jobs as there are free `max_concurrent` slots
/// (none, if `space_paused`), picking the lowest `(priority, seq)`
/// candidate each time — see the module doc comment's "Scheduling"
/// section for why this is a free function.
fn try_start_next(
    state: &Arc<Mutex<QueueState>>,
    max_concurrent: usize,
    events: &mpsc::UnboundedSender<JobEvent>,
    runtime: &Handle,
) {
    loop {
        let started = {
            let mut guard = state.lock().unwrap();
            if guard.space_paused || guard.running >= max_concurrent {
                None
            } else {
                let next_id = guard
                    .jobs
                    .values()
                    .filter(|e| matches!(e.job.state, JobState::Queued))
                    .min_by_key(|e| (e.job.priority, e.seq))
                    .map(|e| e.job.id);
                next_id.map(|id| {
                    let entry = guard.jobs.get_mut(&id).unwrap();
                    // (One that was held can have been paused before.)
                    let control = entry.control.take().unwrap_or_default();
                    entry.job.state = JobState::Running { current_step: 0 };
                    entry.control = Some(control.clone());
                    let taken_over = entry.taken_over.take();
                    guard.running += 1;
                    let entry = guard.jobs.get(&id).unwrap();
                    (
                        id,
                        entry.job.kind,
                        Plan::clone(&entry.job.plan),
                        Arc::clone(&entry.fs),
                        entry.state_dir.clone(),
                        entry.concurrency,
                        entry.resolver.clone(),
                        control,
                        taken_over,
                    )
                })
            }
        };
        match started {
            Some((id, kind, plan, fs, state_dir, concurrency, resolver, control, taken_over)) => {
                spawn_job(
                    Arc::clone(state),
                    max_concurrent,
                    events.clone(),
                    runtime.clone(),
                    id,
                    kind,
                    plan,
                    fs,
                    state_dir,
                    concurrency,
                    resolver,
                    control,
                    taken_over,
                );
            }
            None => break,
        }
    }
}

/// Holds `id` if its drives have to be checked first; else opens its journal and spawns the task that drives one job to
/// completion: `execute()` itself runs as its own inner spawned task (so
/// it makes real progress independently), while this outer task consumes
/// `id`'s own event stream live — forwarding each event onward, updating
/// `Job::state` as it goes, and reacting to `QueuePausedForSpace` the
/// instant it happens rather than only after the job finishes.
#[allow(clippy::too_many_arguments)]
fn spawn_job(
    state: Arc<Mutex<QueueState>>,
    max_concurrent: usize,
    events: mpsc::UnboundedSender<JobEvent>,
    runtime: Handle,
    id: JobId,
    kind: JobKind,
    plan: Plan,
    fs: Arc<dyn FileSystem>,
    state_dir: PathBuf,
    concurrency: usize,
    resolver: Option<Arc<dyn ConflictResolver>>,
    control: ExecutionControl,
    mut taken_over: Option<TakenOver>,
) {
    let task_runtime = runtime.clone();
    runtime.spawn(async move {
        let runtime = task_runtime;
        let queue = Scheduler {
            state: Arc::clone(&state),
            max_concurrent,
            events: events.clone(),
            runtime: runtime.clone(),
        };
        let seen = state.lock().unwrap().looks;
        match queue.look_first(id, &fs, &state_dir, &control).await {
            FirstLook::Begin => {}
            FirstLook::Hold(why, stood) => {
                queue.hold(id, (why, stood), taken_over, seen);
                queue.try_start_next();
                return;
            }
            FirstLook::Over(why) => {
                fail_unstarted_job(&state, &events, id, why);
                drop(taken_over);
                queue.try_start_next();
                return;
            }
        }
        // Opening the journal creates directories and fsyncs: blocking
        // I/O, kept off whatever thread started the job.
        let of_the_new = state_dir.clone();
        // A job that goes on with another has the higher number, also if the clock
        // was set back since: that is how a journal that cannot be read is known
        // not to be of one (`JournalReader::look`).
        let after = |job: JobId| JobId(id.0.max(job.0.saturating_add(1)));
        let first = plan.goes_on_with.map_or(id, after);
        let opened = tokio::task::spawn_blocking(move || Journal::create(first, &of_the_new))
            .await
            .map_err(|e| e.to_string())
            .and_then(|opened| opened.map_err(|e| e.to_string()));
        let journal = match opened {
            Ok(journal) => journal,
            Err(e) => {
                fail_unstarted_job(
                    &state,
                    &events,
                    id,
                    format!("couldn't create the job's record: {e}"),
                );
                try_start_next(&state, max_concurrent, &events, &runtime);
                return;
            }
        };

        let (tx, mut rx) = mpsc::unbounded_channel();
        let exec_handle = tokio::spawn(execute(
            fs,
            id,
            kind,
            plan,
            journal,
            concurrency.max(1),
            tx,
            control,
            resolver,
        ));

        while let Some(event) = rx.recv().await {
            let is_space_pause = matches!(event, JobEvent::QueuePausedForSpace { .. });
            let is_finished = matches!(event, JobEvent::Finished { .. });
            if matches!(event, JobEvent::Started { .. })
                && let Some(taken_over) = taken_over.take()
            {
                taken_over.close();
            }
            apply_event(&state, id, &event);
            let _ = events.send(event);
            if is_space_pause {
                pause_queue_for_space(&state, id);
            }
            if is_finished {
                break; // Finished is always execute()'s last event
            }
        }
        let _ = exec_handle.await;

        {
            let mut guard = state.lock().unwrap();
            guard.running = guard.running.saturating_sub(1);
            guard.space_paused_jobs.remove(&id);
        }
        // A slot may now be free (or a slot held by `id`, if it was
        // itself space-paused) -- give the scheduler another chance.
        try_start_next(&state, max_concurrent, &events, &runtime);
    });
}

/// Ends a job whose journal could not be opened. Mirrors `execute()`'s
/// own precedent for a failed `JobStarted` append: nothing durable was
/// promised yet, so the job fails outright rather than run steps a crash
/// could never recover context for. Frees the job's slot.
fn fail_unstarted_job(
    state: &Arc<Mutex<QueueState>>,
    events: &mpsc::UnboundedSender<JobEvent>,
    id: JobId,
    message: String,
) {
    let mut guard = state.lock().unwrap();
    if let Some(entry) = guard.jobs.get_mut(&id) {
        end_unstarted(entry, events, JobOutcome::Failed, vec![unstarted(message)]);
    }
    guard.running = guard.running.saturating_sub(1);
}

fn unstarted(message: String) -> StepFailure {
    StepFailure {
        step_index: 0,
        path: None,
        kind: ErrorKind::Fatal,
        message,
    }
}

/// The end of a job that has no journal.
fn end_unstarted(
    entry: &mut JobEntry,
    events: &mpsc::UnboundedSender<JobEvent>,
    outcome: JobOutcome,
    errors: Vec<StepFailure>,
) {
    let report = JobReport {
        finished_at: Some(Timestamp::from(std::time::SystemTime::now())),
        errors,
        ..JobReport::default()
    };
    entry.stood = None;
    entry.job.state = JobState::Terminal {
        outcome,
        report: report.clone(),
    };
    let _ = events.send(JobEvent::Finished {
        job_id: entry.job.id,
        outcome,
        report,
    });
}

/// Updates `id`'s [`JobState`] to reflect one observed [`JobEvent`].
fn apply_event(state: &Arc<Mutex<QueueState>>, id: JobId, event: &JobEvent) {
    let mut guard = state.lock().unwrap();
    let Some(entry) = guard.jobs.get_mut(&id) else {
        return;
    };
    match event {
        JobEvent::StepStarted { step_index, .. } => {
            entry.job.state = JobState::Running {
                current_step: *step_index,
            };
        }
        JobEvent::Paused { .. } => {
            if let JobState::Running { current_step } = entry.job.state {
                entry.job.state = JobState::Paused { current_step };
            }
        }
        JobEvent::Resumed { .. } => {
            if let JobState::Paused { current_step } = entry.job.state {
                entry.job.state = JobState::Running { current_step };
            }
        }
        JobEvent::Finished {
            outcome, report, ..
        } => {
            entry.job.state = JobState::Terminal {
                outcome: *outcome,
                report: report.clone(),
            };
        }
        _ => {}
    }
}

/// Pauses every active job in response to `source`'s
/// `QueuePausedForSpace` — see the module doc comment's "Queue-wide
/// `ENOSPC` propagation" section. A job already paused for an unrelated,
/// caller-initiated reason still gets its (idempotent, harmless)
/// `ExecutionControl::pause()` call, but is left out of
/// `space_paused_jobs` so [`QueueManager::resume_queue`] won't touch it —
/// except `source` itself, which is always tracked, since it's the job
/// whose own retry loop needs a `resume_queue` call to ever make progress
/// again.
fn pause_queue_for_space(state: &Arc<Mutex<QueueState>>, source: JobId) {
    let mut guard = state.lock().unwrap();
    guard.space_paused = true;
    let already_paused: HashSet<JobId> = guard
        .jobs
        .iter()
        .filter(|(_, e)| matches!(e.job.state, JobState::Paused { .. }))
        .map(|(id, _)| *id)
        .collect();
    let to_pause: Vec<JobId> = guard
        .jobs
        .iter()
        .filter(|(_, e)| {
            matches!(
                e.job.state,
                JobState::Running { .. } | JobState::Paused { .. }
            )
        })
        .map(|(id, _)| *id)
        .collect();
    for id in to_pause {
        let track = id == source || !already_paused.contains(&id);
        if let Some(control) = guard.jobs.get(&id).and_then(|e| e.control.as_ref()) {
            control.pause();
        }
        if track {
            guard.space_paused_jobs.insert(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use duet_types::{ErrorKind, UnixPathBuf, VPath, VfsError};
    use duet_vfs::LocalFs;
    use tempfile::TempDir;

    use super::*;
    use crate::conflict::ConflictPolicy;
    use crate::plan::PlanOptions;
    use crate::planner::{CancelToken, plan_copy};

    fn vpath_for(dir: &Path) -> VPath {
        VPath::local(UnixPathBuf::new(dir.to_str().unwrap()).unwrap())
    }

    /// A `FileSystem` test double wrapping a real [`LocalFs`], used by
    /// this module's own tests to create genuine overlap/ordering windows
    /// real (fast, tmpfs-backed) I/O wouldn't otherwise leave open —
    /// mirroring `executor.rs`'s own `TestFs`/`FlakyFs` test doubles
    /// (private to that file's own test module, so not reusable directly
    /// from here).
    struct SlowFs {
        inner: LocalFs,
        /// Sleeps this long before every `open_read`, widening the window
        /// during which a job stays observably `Running`.
        delay: Duration,
        /// While `true`, every `open_read` fails with `ErrorKind::Space`
        /// instead of delegating -- `run_step_with_retry`'s own `Space`
        /// branch (executor.rs) retries indefinitely once this flips back
        /// to `false`, exactly like a real "disk full, then freed up"
        /// episode.
        space_failing: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl FileSystem for SlowFs {
        fn scheme(&self) -> &'static str {
            self.inner.scheme()
        }
        fn caps(&self) -> duet_types::Caps {
            self.inner.caps()
        }
        fn caps_for(&self, p: &VPath) -> duet_types::Caps {
            self.inner.caps_for(p)
        }
        fn read_dir(
            &self,
            p: &VPath,
            opts: duet_vfs::ListOpts,
        ) -> futures_util::stream::BoxStream<'_, Result<Vec<duet_vfs::DirEntry>>> {
            self.inner.read_dir(p, opts)
        }
        async fn stat(&self, p: &VPath, follow: bool) -> Result<duet_types::Metadata> {
            self.inner.stat(p, follow).await
        }
        async fn volume_stats(&self, p: &VPath) -> Result<duet_vfs::VolumeStats> {
            self.inner.volume_stats(p).await
        }
        async fn open_read(&self, p: &VPath) -> Result<Box<dyn duet_vfs::AsyncReadSeek>> {
            // Delay *before* checking `space_failing` (not after): a test
            // that starts this job with the flag already `true` still
            // needs a real window to enqueue and confirm other jobs have
            // started before this one's failure fires and propagates a
            // queue-wide pause -- checking first would let it fail
            // essentially instantly, racing ahead of the test's own
            // synchronous setup.
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            if self.space_failing.load(Ordering::SeqCst) {
                return Err(Box::new(
                    VfsError::new(ErrorKind::Space, "injected ENOSPC").with_path(p.clone()),
                ));
            }
            self.inner.open_read(p).await
        }
        async fn open_write(
            &self,
            p: &VPath,
            o: duet_vfs::WriteOpts,
        ) -> Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
            self.inner.open_write(p, o).await
        }
        async fn create_dir(&self, p: &VPath, mode: Option<duet_vfs::Mode>) -> Result<()> {
            self.inner.create_dir(p, mode).await
        }
        async fn remove(&self, p: &VPath, kind: duet_vfs::RemoveKind) -> Result<()> {
            self.inner.remove(p, kind).await
        }
        async fn rename(
            &self,
            from: &VPath,
            to: &VPath,
            flags: duet_vfs::RenameFlags,
        ) -> Result<()> {
            self.inner.rename(from, to, flags).await
        }
        async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
            self.inner.link(source, dest).await
        }
        async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
            self.inner.symlink(target, link_path).await
        }
        async fn set_meta(&self, p: &VPath, m: &duet_types::MetaPatch) -> Result<()> {
            self.inner.set_meta(p, m).await
        }
        fn watch(
            &self,
            p: &VPath,
        ) -> Result<futures_util::stream::BoxStream<'_, duet_vfs::ChangeEvent>> {
            self.inner.watch(p)
        }
        async fn server_side_copy(
            &self,
            _from: &VPath,
            _to: &VPath,
            _on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> Result<duet_vfs::CopyOutcome> {
            // Always `Unsupported` -- forces every copy through
            // `naive_copy`, whose first call is `open_read`, so `delay`/
            // `space_failing` above are actually reached.
            Ok(duet_vfs::CopyOutcome::Unsupported)
        }
        async fn journal_is_certain(&self, p: &VPath) -> bool {
            LocalFs.journal_is_certain(p).await
        }
    }

    fn slow_fs(delay: Duration) -> Arc<dyn FileSystem> {
        Arc::new(SlowFs {
            inner: LocalFs,
            delay,
            space_failing: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Builds a one-file-source `Plan` copying `src` (a directory
    /// containing one small file) into a fresh subdirectory of `dst_root`.
    async fn small_copy_plan(fs: &dyn FileSystem, src: &Path, dst_root: &Path) -> Plan {
        let cancel = CancelToken::new();
        plan_copy(
            fs,
            &[vpath_for(src)],
            &vpath_for(dst_root),
            PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            },
            &cancel,
        )
        .await
        .unwrap()
    }

    fn make_source(dir: &Path, name: &str) -> PathBuf {
        let src = dir.join(name);
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"hello").unwrap();
        src
    }

    /// The interrupted job is closed once the one that goes on with it is in a
    /// journal of its own; one that never begins leaves it to be offered again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_interrupted_job_is_offered_until_its_resume_has_begun() {
        use crate::journal::{JournalReader, NotTaken};
        let root = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let fs = slow_fs(Duration::from_millis(300));
        let src = make_source(root.path(), "src");
        let dst = root.path().join("dst");
        std::fs::create_dir(&dst).unwrap();
        let plan = small_copy_plan(&*fs, &src, &dst).await;
        let take = interrupted_in(state.path(), plan.clone());
        let reports = || JournalReader::scan(state.path()).unwrap();
        let offered = || {
            let mut reports = reports().into_iter();
            reports.any(|report| report.job_id == JobId(1) && report.needs_attention())
        };

        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = QueueManager::new(1, tx);
        let resume = |concurrency| {
            queue.enqueue_resumed(
                take(),
                plan.clone(),
                0,
                Arc::clone(&fs),
                state.path().to_path_buf(),
                concurrency,
                None,
            )
        };
        let held = root.path().join("held");
        std::fs::create_dir(&held).unwrap();
        let other = queue.enqueue(
            JobKind::Copy,
            small_copy_plan(&*fs, &src, &held).await,
            0,
            Arc::clone(&fs),
            state.path().to_path_buf(),
            1,
            None,
        );
        let (waiting, closed) = resume(1);
        while !matches!(rx.recv().await.unwrap(), JobEvent::Started { job_id } if job_id == other) {
        }
        let used = || {
            matches!(
                Interrupted::take(JobId(1), state.path()),
                Err(NotTaken::InUse)
            )
        };
        assert!(used() && !offered(), "it waits, and nobody else goes on");
        queue.cancel(waiting).unwrap();
        closed.await.unwrap_err();
        assert!(offered(), "it never began");

        let open = std::fs::read(state.path().join("jobs/1.journal")).unwrap();
        let (resumed, closed) = resume(1);
        closed.await.unwrap().unwrap();
        assert!(!offered());
        // Killed before that was written: resuming both could put the old
        // content over what was changed after the first resume.
        std::fs::write(state.path().join("jobs/1.journal"), open).unwrap();
        assert!(!offered());
        loop {
            if let JobEvent::Finished {
                job_id, outcome, ..
            } = rx.recv().await.unwrap()
                && job_id == resumed
            {
                assert_eq!(outcome, JobOutcome::Completed);
                break;
            }
        }
        assert!(
            reports().iter().any(|report| report.job_id == resumed),
            "it has a journal of its own"
        );
        assert!(!offered());
    }

    /// A journal of job 1 that ends with its first record.
    fn interrupted_in(state: &std::path::Path, plan: Plan) -> impl Fn() -> Interrupted {
        interrupted_as(JobId(1), state, plan)
    }

    fn interrupted_as(
        job_id: JobId,
        state: &std::path::Path,
        plan: Plan,
    ) -> impl Fn() -> Interrupted {
        let mut journal = Journal::open(job_id, state).unwrap();
        let started_at = Timestamp::from(std::time::SystemTime::now());
        let began = crate::journal::JournalRecord::JobStarted {
            job_id,
            started_at,
            plan,
            kind: JobKind::Copy,
        };
        journal.append(&began).unwrap();
        let state = state.to_path_buf();
        move || Interrupted::take(job_id, &state).unwrap()
    }

    /// The clock was set back since the interrupted job: the one that goes on with
    /// it has the higher number all the same. If there is none, it does not begin.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resume_has_a_higher_number_than_what_it_goes_on_with() {
        let root = TempDir::new().unwrap();
        let dest =
            VPath::local(UnixPathBuf::new(root.path().join("new").to_str().unwrap()).unwrap());
        let plan = Plan::new(
            vec![crate::step::Step::CreateDir { dest, mode: None }],
            PlanOptions::default(),
        );
        for number in [u64::MAX / 2, u64::MAX - 1, u64::MAX] {
            let state = TempDir::new().unwrap();
            let take = interrupted_as(JobId(number), state.path(), plan.clone());
            let (tx, mut rx) = mpsc::unbounded_channel();
            let queue = QueueManager::new(1, tx);
            let at = state.path().to_path_buf();
            let fs = Arc::new(LocalFs);
            let (_, closed) = queue.enqueue_resumed(take(), plan.clone(), 0, fs, at, 1, None);
            let closed = closed.await;
            while !matches!(rx.recv().await.unwrap(), JobEvent::Finished { .. }) {}
            let mut numbers: Vec<u64> = std::fs::read_dir(state.path().join("jobs"))
                .unwrap()
                .map(|e| e.unwrap().path())
                .map(|path| path.file_stem().unwrap().to_str().unwrap().parse().unwrap())
                .collect();
            numbers.sort_unstable();
            if number == u64::MAX {
                closed.unwrap_err();
                assert_eq!(numbers, [number]);
                take();
            } else {
                closed.unwrap().unwrap();
                assert_eq!(numbers, [number, number + 1]);
            }
        }
    }

    /// Without a journal the new job does not begin, says so, and the
    /// interrupted one stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resume_that_gets_no_journal_leaves_the_interrupted_job() {
        let state = TempDir::new().unwrap();
        let dest = VPath::local(UnixPathBuf::new("/nowhere").unwrap());
        let plan = Plan::new(
            vec![crate::step::Step::CreateDir { dest, mode: None }],
            PlanOptions::default(),
        );
        let take = interrupted_in(state.path(), plan.clone());
        // No folder can be made in a file.
        let at = state.path().join("file");
        std::fs::write(&at, b"").unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = QueueManager::new(1, tx);
        let (_, closed) = queue.enqueue_resumed(take(), plan, 0, Arc::new(LocalFs), at, 1, None);
        closed.await.unwrap_err();
        take();
        // (Its plan was not prepared, so that is done first, held.)
        let end = loop {
            if let JobEvent::Finished { outcome, .. } = rx.recv().await.unwrap() {
                break outcome;
            }
        };
        assert_eq!(end, JobOutcome::Failed);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ten_queued_jobs_never_exceed_max_concurrency_and_all_complete() {
        let root = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let fs = slow_fs(Duration::from_millis(30));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = QueueManager::new(3, tx);

        let mut ids = Vec::new();
        for i in 0..10 {
            let src = make_source(root.path(), &format!("src-{i}"));
            let dst = root.path().join(format!("dst-{i}"));
            std::fs::create_dir(&dst).unwrap();
            let plan = small_copy_plan(&*fs, &src, &dst).await;
            let id = queue.enqueue(
                JobKind::Copy,
                plan,
                0,
                Arc::clone(&fs),
                state_dir.path().to_path_buf(),
                1,
                None,
            );
            ids.push(id);
        }

        let mut active: HashSet<JobId> = HashSet::new();
        let mut max_active = 0usize;
        let mut finished: HashSet<JobId> = HashSet::new();
        let mut outcomes = HashMap::new();
        while finished.len() < ids.len() {
            let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("timed out waiting for queue events")
                .expect("event channel closed early");
            match event {
                JobEvent::Started { job_id } => {
                    active.insert(job_id);
                    max_active = max_active.max(active.len());
                }
                JobEvent::Finished {
                    job_id, outcome, ..
                } => {
                    active.remove(&job_id);
                    finished.insert(job_id);
                    outcomes.insert(job_id, outcome);
                }
                _ => {}
            }
        }

        assert!(
            max_active <= 3,
            "observed {max_active} jobs running at once, max_concurrent was 3"
        );
        for id in &ids {
            assert_eq!(
                outcomes.get(id),
                Some(&JobOutcome::Completed),
                "job {id:?} did not complete cleanly"
            );
        }
    }

    /// The next session's jobs do not write into the journals of this one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_session_has_journals_of_its_own() {
        let state_dir = TempDir::new().unwrap();
        for sessions in 1..=2 {
            let (tx, mut rx) = mpsc::unbounded_channel();
            QueueManager::new(1, tx).enqueue(
                JobKind::Copy,
                Plan::new(Vec::new(), crate::plan::PlanOptions::default()),
                0,
                Arc::new(duet_vfs::LocalFs),
                state_dir.path().to_path_buf(),
                1,
                None,
            );
            while !matches!(rx.recv().await.unwrap(), JobEvent::Finished { .. }) {}
            let reports = crate::JournalReader::scan(state_dir.path()).unwrap();
            assert_eq!(reports.len(), sessions);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn queued_jobs_start_in_priority_order_when_running_one_at_a_time() {
        let root = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        // Slow enough that the holder job is still `Running` by the time
        // all four priority-tagged jobs have been enqueued behind it.
        let fs = slow_fs(Duration::from_millis(100));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = QueueManager::new(1, tx);

        let enqueue_one = |name: &str, priority: i32| {
            let src = make_source(root.path(), name);
            let dst = root.path().join(format!("dst-{name}"));
            std::fs::create_dir(&dst).unwrap();
            (src, dst, priority)
        };

        let holder = enqueue_one("holder", 0);
        let holder_plan = small_copy_plan(&*fs, &holder.0, &holder.1).await;
        let holder_id = queue.enqueue(
            JobKind::Copy,
            holder_plan,
            holder.2,
            Arc::clone(&fs),
            state_dir.path().to_path_buf(),
            1,
            None,
        );

        // Submitted out of priority order; lower priority runs first.
        let specs = [("b", 30), ("c", 10), ("d", 20), ("e", 0)];
        let mut ids_by_name = HashMap::new();
        for (name, priority) in specs {
            let (src, dst, priority) = enqueue_one(name, priority);
            let plan = small_copy_plan(&*fs, &src, &dst).await;
            let id = queue.enqueue(
                JobKind::Copy,
                plan,
                priority,
                Arc::clone(&fs),
                state_dir.path().to_path_buf(),
                1,
                None,
            );
            ids_by_name.insert(id, name);
        }

        let mut start_order = Vec::new();
        let mut finished_count = 0usize;
        while finished_count < 5 {
            let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("timed out waiting for queue events")
                .expect("event channel closed early");
            match event {
                JobEvent::Started { job_id } if job_id != holder_id => {
                    start_order.push(ids_by_name[&job_id]);
                }
                JobEvent::Finished { .. } => finished_count += 1,
                _ => {}
            }
        }

        assert_eq!(
            start_order,
            vec!["e", "c", "d", "b"],
            "jobs must start in ascending-priority order once queued behind a running job"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn jobs_can_be_looked_at_without_copying_them_all() {
        let root = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let fs = slow_fs(Duration::from_millis(1));
        let (tx, _rx) = mpsc::unbounded_channel();
        let queue = QueueManager::new(1, tx);
        let mut ids = Vec::new();
        for name in ["a", "b"] {
            let source = make_source(root.path(), name);
            let into = root.path().join(format!("into-{name}"));
            std::fs::create_dir(&into).unwrap();
            let plan = small_copy_plan(&*fs, &source, &into).await;
            let state_dir = state_dir.path().to_path_buf();
            ids.push(queue.enqueue(JobKind::Copy, plan, 0, fs.clone(), state_dir, 1, None));
        }
        let found = queue.jobs_where(|job| job.id == ids[1]);
        assert_eq!(found.iter().map(|job| job.id).collect::<Vec<_>>(), [ids[1]]);
        assert_eq!(queue.with_job(ids[0], |job| job.id), Some(ids[0]));
        let none = QueueManager::new(1, mpsc::unbounded_channel().0);
        assert_eq!(none.with_job(ids[0], |job| job.id), None);
        assert!(none.jobs_where(|_| true).is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn reordering_a_running_job_is_refused_but_a_queued_job_reorders_freely() {
        let root = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let fs = slow_fs(Duration::from_millis(300));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = QueueManager::new(1, tx);

        let src_a = make_source(root.path(), "a");
        let dst_a = root.path().join("dst-a");
        std::fs::create_dir(&dst_a).unwrap();
        let plan_a = small_copy_plan(&*fs, &src_a, &dst_a).await;
        let id_a = queue.enqueue(
            JobKind::Copy,
            plan_a,
            0,
            Arc::clone(&fs),
            state_dir.path().to_path_buf(),
            1,
            None,
        );

        // Wait for A to actually start before testing against it.
        loop {
            match rx.recv().await.unwrap() {
                JobEvent::Started { job_id } if job_id == id_a => break,
                _ => {}
            }
        }

        assert!(
            matches!(queue.reorder(id_a, -100), Err(QueueError::NotQueued(_))),
            "reordering an already-running job must be refused, not silently accepted"
        );

        let src_b = make_source(root.path(), "b");
        let dst_b = root.path().join("dst-b");
        std::fs::create_dir(&dst_b).unwrap();
        let plan_b = small_copy_plan(&*fs, &src_b, &dst_b).await;
        let id_b = queue.enqueue(
            JobKind::Copy,
            plan_b,
            0,
            Arc::clone(&fs),
            state_dir.path().to_path_buf(),
            1,
            None,
        );
        assert_eq!(queue.job(id_b).unwrap().state, JobState::Queued);
        assert!(
            queue.reorder(id_b, -50).is_ok(),
            "reordering a still-queued job must succeed"
        );
        assert_eq!(queue.job(id_b).unwrap().priority, -50);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_space_failure_pauses_every_other_active_job_until_resume_queue() {
        let root = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();

        let space_flag = Arc::new(AtomicBool::new(true));
        // A real delay before A's own space failure fires -- otherwise it
        // fails essentially instantly (before this test even finishes
        // enqueueing B), racing ahead of the very scenario being tested.
        let fs_a: Arc<dyn FileSystem> = Arc::new(SlowFs {
            inner: LocalFs,
            delay: Duration::from_millis(100),
            space_failing: Arc::clone(&space_flag),
        });
        // A healthy but slower job, so it's still genuinely `Running` (not
        // already finished) when A's space failure should pause it.
        let fs_b = slow_fs(Duration::from_millis(200));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = QueueManager::new(2, tx);

        let src_a = make_source(root.path(), "a");
        let dst_a = root.path().join("dst-a");
        std::fs::create_dir(&dst_a).unwrap();
        let plan_a = small_copy_plan(&*fs_a, &src_a, &dst_a).await;
        let id_a = queue.enqueue(
            JobKind::Copy,
            plan_a,
            0,
            Arc::clone(&fs_a),
            state_dir.path().to_path_buf(),
            1,
            None,
        );

        let src_b = make_source(root.path(), "b");
        let dst_b = root.path().join("dst-b");
        std::fs::create_dir(&dst_b).unwrap();
        let plan_b = small_copy_plan(&*fs_b, &src_b, &dst_b).await;
        let id_b = queue.enqueue(
            JobKind::Copy,
            plan_b,
            0,
            Arc::clone(&fs_b),
            state_dir.path().to_path_buf(),
            1,
            None,
        );

        // Event-driven, not polled: wait for the space pause, then wait
        // specifically for B's own `Paused` event -- proof the queue-wide
        // propagation actually reached a job that never itself touched
        // `ErrorKind::Space`.
        let saw_space_pause = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let JobEvent::QueuePausedForSpace { job_id, .. } = rx.recv().await.unwrap() {
                    break job_id;
                }
            }
        })
        .await
        .expect("timed out waiting for QueuePausedForSpace");
        assert_eq!(saw_space_pause, id_a);

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let JobEvent::Paused { job_id } = rx.recv().await.unwrap()
                    && job_id == id_b
                {
                    break;
                }
            }
        })
        .await
        .expect("job B was never paused by A's space failure");
        assert!(matches!(
            queue.job(id_b).unwrap().state,
            JobState::Paused { .. }
        ));

        // "The operator freed disk space."
        space_flag.store(false, Ordering::SeqCst);
        queue.resume_queue();

        let mut finished = HashSet::new();
        let mut outcomes = HashMap::new();
        while finished.len() < 2 {
            let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("timed out waiting for both jobs to finish")
                .expect("event channel closed early");
            if let JobEvent::Finished {
                job_id, outcome, ..
            } = event
            {
                finished.insert(job_id);
                outcomes.insert(job_id, outcome);
            }
        }
        assert_eq!(outcomes.get(&id_a), Some(&JobOutcome::Completed));
        assert_eq!(outcomes.get(&id_b), Some(&JobOutcome::Completed));
    }

    /// Every `QueueManager` method may be called from a thread that is not
    /// a Tokio worker and has no runtime entered (a UI thread): starting a
    /// job spawns onto the queue's own runtime, and the journal is opened
    /// inside that task. Before this, `enqueue` with a free slot (and
    /// `resume_queue`, and `cancel` in a narrow window) panicked there in
    /// `tokio::spawn`.
    #[test]
    fn a_job_starts_from_a_thread_outside_the_runtime() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let root = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = QueueManager::with_runtime(1, tx, runtime.handle().clone());

        let src = make_source(root.path(), "a");
        let dst = root.path().join("dst");
        std::fs::create_dir(&dst).unwrap();
        let plan = runtime.block_on(small_copy_plan(&*fs, &src, &dst));
        assert!(tokio::runtime::Handle::try_current().is_err());
        let id = queue.enqueue(
            JobKind::Copy,
            plan,
            0,
            fs,
            state_dir.path().to_path_buf(),
            1,
            None,
        );
        queue.resume_queue();

        let outcome = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(JobEvent::Finished {
                        job_id, outcome, ..
                    }) = rx.recv().await
                        && job_id == id
                    {
                        break outcome;
                    }
                }
            })
            .await
            .expect("the job never finished")
        });
        assert_eq!(outcome, JobOutcome::Completed);
        assert_eq!(
            std::fs::read(dst.join("a").join("a.txt")).unwrap(),
            b"hello"
        );
    }

    /// `move_queued` swaps a waiting job with its neighbour in start
    /// order and nothing else: a "queue it" job (priority 10, the F5/F6
    /// dialog's choice) moved ahead of one "run now" job does not jump the
    /// others, and the jobs it did not pass keep their priorities.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn move_queued_swaps_one_neighbour_across_mixed_priorities() {
        let root = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        // Holds the one slot for the whole test; cancelled at the end.
        let slow = slow_fs(Duration::from_secs(5));
        let fast: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let (tx, _rx) = mpsc::unbounded_channel();
        let queue = QueueManager::new(1, tx);

        let enqueue = |name: &str, priority: i32, fs: Arc<dyn FileSystem>| {
            let src = make_source(root.path(), name);
            let dst = root.path().join(format!("dst-{name}"));
            std::fs::create_dir(&dst).unwrap();
            let state_dir = state_dir.path().to_path_buf();
            let queue = &queue;
            async move {
                let plan = small_copy_plan(&*fs, &src, &dst).await;
                queue.enqueue(JobKind::Copy, plan, priority, fs, state_dir, 1, None)
            }
        };
        let holder = enqueue("holder", 0, Arc::clone(&slow)).await;
        let a = enqueue("a", 0, Arc::clone(&fast)).await;
        let b = enqueue("b", 10, Arc::clone(&fast)).await;
        let c = enqueue("c", 0, Arc::clone(&fast)).await;
        let d = enqueue("d", 0, Arc::clone(&fast)).await;

        let waiting = |queue: &QueueManager| -> Vec<JobId> {
            queue
                .snapshot()
                .into_iter()
                .filter(|job| matches!(job.state, JobState::Queued))
                .map(|job| job.id)
                .collect()
        };
        assert_eq!(waiting(&queue), vec![a, c, d, b]);

        assert!(queue.move_queued(b, QueueMove::Earlier).unwrap());
        assert_eq!(waiting(&queue), vec![a, c, b, d]);
        assert_eq!(queue.job(a).unwrap().priority, 0);
        assert_eq!(queue.job(c).unwrap().priority, 0);

        assert!(queue.move_queued(a, QueueMove::Later).unwrap());
        assert_eq!(waiting(&queue), vec![c, a, b, d]);

        assert!(!queue.move_queued(c, QueueMove::Earlier).unwrap());
        assert!(!queue.move_queued(d, QueueMove::Later).unwrap());
        assert!(matches!(
            queue.move_queued(holder, QueueMove::Later),
            Err(QueueError::NotQueued(_))
        ));
        assert_eq!(waiting(&queue), vec![c, a, b, d]);

        for id in [holder, a, b, c, d] {
            queue.cancel(id).unwrap();
        }
    }
}
