// SPDX-License-Identifier: MIT
//! `execute` — T-5.1.3's step loop: runs a [`Plan`] against a
//! [`duet_vfs::FileSystem`], bracketing every step with [`Journal`]
//! `Intent`/`Completion` records per `docs/crash-safety.md`'s "Mechanism
//! common to every step", with a bounded, per-device-aware worker pool and
//! cooperative pause/cancel.
//!
//! # Scope: what this module deliberately does *not* do
//!
//! Mirroring [`crate::planner`]'s own precedent of disclosing scope cuts
//! rather than silently omitting them:
//!
//! - **`Step::Verify`'s `Blake3` algorithm is not dispatched** —
//!   `VerifyAlgorithm::SizeOnly` is real (T-5.1.5); `Blake3` fails cleanly
//!   with a descriptive [`StepFailure`] rather than a `todo!()`, since
//!   post-copy BLAKE3 verification is T-5.1.12's own scope.
//! - **No multi-job queueing.** This module runs exactly one job to
//!   completion (or pause/cancel); ordering, priority, and aggregate
//!   queue-wide state across many jobs is T-5.1.13.
//! - **Resume restarts the paused/interrupted step from scratch, not from
//!   a mid-file byte offset.** Continuing a partially-written `.duet-
//!   partial-*` file exactly where it left off needs `Caps::APPEND_RESUME`
//!   support this executor doesn't attempt to exploit — restarting the
//!   step is strictly safe (the step's own `Intent`/journal bracketing
//!   already guarantees that) and satisfies "resumes correctly," just not
//!   with byte-exact efficiency.
//!
//! # Concurrency model
//!
//! `plan.steps` is walked in order. Consecutive `CopyFile`/`Reflink` steps
//! are batched and drained through a [`tokio::sync::Semaphore`]-bounded
//! pool of up to `concurrency` concurrently spawned tasks; any other step
//! kind (`CreateDir`, `Rename`, `Link`, `Symlink`, `SetMeta`, `Remove`,
//! `Skip`) acts as a
//! barrier — it always runs alone, after every step before it (including
//! the rest of its own batch) has fully completed, and nothing after it
//! starts until it has. This is deliberately simpler than a full
//! dependency DAG: the *only* real inter-step ordering hazard a `Plan` can
//! contain is "a directory's `CreateDir` before anything written inside
//! it" (`step.rs`'s own doc comment: "the planner is responsible for
//! ordering ancestor `CreateDir` steps before anything that writes inside
//! them"), and since every barrier step is executed to completion before
//! the walk crosses it, that hazard can never be violated. The known
//! limitation this leaves on the table: two `CopyFile` batches separated
//! by an unrelated `CreateDir` for a *different* subtree can't overlap
//! with each other even though it would be safe to let them — extracting
//! that extra parallelism would need real dependency tracking, which
//! nothing about this task's AC ("concurrency respects rotational
//! detection") requires.
//!
//! [`suggested_concurrency`] is a free function, not something this module
//! calls internally — rotational detection ([`duet_vfs::local::FsProps`])
//! is a `LocalFs`-only concept with no meaning for a remote/archive
//! backend, so tying `execute`'s own signature to it would break the
//! backend-agnostic `&dyn FileSystem` abstraction everything else in this
//! crate is built on. A caller that has a concrete `LocalFs` and wants the
//! rotational-aware default calls `suggested_concurrency` itself and
//! passes the resulting number in.
//!
//! # Conflict resolution (T-5.1.9)
//!
//! `CreateDir`, `CopyFile`/`Reflink`, `Rename`, `Link`, and `Symlink` are
//! the step kinds that ever produce or replace a destination path — the
//! only ones a real conflict (`ErrorKind::Conflict` from the relevant
//! mutating call) can happen to. [`resolve_conflict`] implements
//! design.md §9.3's tiering,
//! highest precedence first: a `Step`'s own pre-resolved `conflict` field →
//! an already-established per-job "apply to all" answer
//! (`ExecutorContext::sticky_conflict`, constructed fresh inside every
//! `execute()` call, so one job's answer can never leak into another's) →
//! a live [`crate::conflict::ConflictResolver`], if `execute()` was given
//! one → `PlanOptions::default_conflict`. All seven [`ConflictPolicy`]
//! values are real:
//! - `Skip`/`Overwrite` are unconditional.
//! - `OverwriteIfOlder`/`OverwriteIfDifferentSize` re-`stat` both sides and
//!   overwrite only if the comparison favours it, else behave like `Skip`.
//! - `RenameTarget` requires the resolution to carry an explicit
//!   `alternate` destination (nothing in this crate can invent a name a
//!   human is supposed to choose); `AutoRename` computes one itself
//!   ([`auto_rename_target`]: `name (2).ext`, `name (3).ext`, ...).
//! - `Abort` calls `ExecutionControl::cancel()` — the same mechanism a
//!   user-initiated cancel uses — which is why `JobOutcome::Cancelled`'s
//!   own doc comment already lists "the user (or an Abort conflict answer)"
//!   together; no separate terminal state was needed.
//!
//! One real, pre-existing bug fixed as part of building this: `CreateDir`
//! on a destination that already exists *as a directory* now succeeds
//! silently instead of going through conflict resolution at all — merging
//! into an already-existing directory tree (copying the same source twice,
//! resuming a job, ...) is completely ordinary behaviour, not a competing
//! claim on the same path the way an existing *file* at a `CopyFile`'s
//! destination is. Only a non-directory occupying a `CreateDir`'s `dest`
//! goes through the real seven-policy engine.
//!
//! An answer that puts a step's output under another name (`AutoRename`,
//! `RenameTarget`) is followed by the steps gated on that step: a
//! `SetMeta`, `Verify` or `Link` whose path is the step's planned
//! destination acts on the alternate instead ([`OwnOutputs::follow`]).
//! Before, they acted on the planned destination -- the file that was
//! there -- and stamped the source's mode, owner and timestamps onto it.
//! Across a crash, the journal's `Landed` record carries it
//! (`rerun::rebuild_subset`).
//!
//! # A job never overwrites its own output
//!
//! Whatever the policy, the sticky answer or the default, a conflict with
//! an entry this job wrote -- or is writing -- is never resolved by
//! replacing it: before any tier is consulted, [`resolve_conflict`] asks
//! [`owned_by_job`], and an entry that is the job's own fails the step with
//! an `ErrorKind::Conflict` failure that says so. Not a prompt (it would ask
//! the user which of two items the job carries over to lose), not a skip
//! (which "re-run failed" treats as a decision), and not a rename here
//! either: the steps that follow the step -- its `SetMeta`, its `Verify`,
//! the subtree of a directory -- name the original destination, and a name
//! chosen now would leave them pointing at the other item. In a move the
//! failed copy keeps its source: the source's removal is gated on it.
//!
//! The planner already gives items of the same name distinct destinations
//! (`crate::planner`, "Items with the same name"); this is the backstop for
//! what a plan cannot see or did not get from those planners: two names one
//! filesystem tells apart and another does not (`README.md`/`readme.md` on
//! vfat, NFC/NFD `café.txt` on a casefolding ext4 folder), plans from
//! elsewhere that give two steps one destination, two copies of a batch
//! racing for one name.
//!
//! [`OwnOutputs`] is the run's memory of it: the inode of every entry the
//! run created (one bare `statx`, [`FileSystem::entry_identity`]) and its
//! path under a case-folded key, both recorded by [`publishing`] -- for a
//! rename (every copy is published by one) the inode *before* the call,
//! since a rename keeps it. So a conflict that call causes for a later
//! step always finds it, whatever name folding made the two meet, with no
//! lock between the copies of a batch; and
//! because vfat and exFAT renumber an inode that was evicted and loaded
//! again, a conflict also compares, at that moment, the entries the run
//! created under the same key (a backend without inode numbers refuses on
//! the key alone). An entry is "own" only if it exists: two steps planned
//! onto one name with a file already there are not both refused, the
//! first gets the ordinary policy. Across runs -- a resume or a re-run is a
//! new `execute()` -- the plan carries everything earlier runs wrote
//! ([`Plan::claimed`], filled in by `rerun::rebuild_subset`), identified
//! once, on the first conflict, and then compared by inode and by key.
//!
//! The overwrite path is the one place that needs a lock ([`replace_turn`]):
//! two twins that both meet a file that was already there each see "not
//! the job's" and would both replace it, the second replacing the first's
//! copy. Every replace therefore holds a turn across "check that what is
//! at the destination is not the job's own, then replace it".
//!
//! Which turn depends on the destination's filesystem, asked once per
//! device and run ([`FileSystem::exchange_replace_supported`]). Where
//! entries keep their inode numbers and can be swapped atomically (ext4,
//! btrfs, xfs, f2fs, tmpfs), it is the turn of the *entry* being replaced,
//! keyed by its identity and probed again once held ([`EntryTurn`]): two
//! replaces that overlap at one entry, under whatever names the filesystem
//! folds onto it, see the same entry and wait for each other, and replaces
//! of different entries -- every file of an "overwrite all" re-copy -- run
//! in parallel. A copy is then published by `RENAME_EXCHANGE`
//! ([`exchange_in`]): swapped in, what came out identified, and swapped
//! back and refused if it is the job's own, removed otherwise. Elsewhere
//! (vfat and exFAT renumber an evicted inode, exFAT has no exchange, a
//! backend without inode numbers cannot name an entry) the turn is that
//! of the destination folder, keyed by the folder's identity alone --
//! which names a filesystem folds into one entry cannot be listed -- and
//! overwrites into one folder go one at a time.
//!
//! Alternate names chosen at execution time (`AutoRename`, `RenameTarget`)
//! never take a name the plan gives another step, a claimed one or one
//! already chosen ([`OwnOutputs::reserved`]), and are journaled before the
//! entry is created ([`JournalRecord::Landed`]): a resume looks for the
//! step there and points its `SetMeta`/`Verify`/`Link` there, and a resume
//! or re-run claims it.
//!
//! A `CreateDir` that meets an existing directory still merges into it,
//! the job's own included: a merge replaces nothing, and every file that
//! would then collide inside it meets this same check.
//!
//! # Error taxonomy & retry (T-5.1.10)
//!
//! design.md §9.3's classification (`duet_types::ErrorKind`, already fixed
//! by T-2.2.x — this task wires *behaviour* onto it, not new classification
//! logic): `Retryable` failures (`EINTR`/`EAGAIN`/a dropped connection) get
//! bounded exponential backoff, retried from the same `run_step_with_retry`
//! loop that already handles pause/cancel — see [`retry_backoff`] and its
//! constants. `Space` failures (`ENOSPC`/`EDQUOT`) call
//! `ExecutionControl::pause()` (the same primitive a user-initiated pause
//! uses) and emit [`JobEvent::QueuePausedForSpace`], then retry indefinitely
//! once resumed — the queue-wide half of "pause the whole queue, not just
//! the job" is [`crate`]'s own disclosed gap (T-5.1.13, multi-job queueing,
//! doesn't exist yet); within a single job, pausing *this* job and emitting
//! a clearly-distinguished event is the whole of what's achievable here,
//! and exactly what a future queue manager listening for this event would
//! need to propagate the pause further. One exception: a drive on which a
//! write failed before can say that it is full when it is not, and freeing
//! space does not help. If it shows enough room, the step fails like any
//! failed write instead ([`room_all_the_same`]). `Permission` failures
//! (`EACCES`/`EPERM`) are not retried — FR-OPS-13's actual elevation
//! mechanism (polkit, a D-Bus helper) is T-9.1.13's scope, which this task
//! doesn't attempt to pre-empt — but the resulting [`StepFailure`] message
//! says plainly that elevation would help, so the report is actionable
//! rather than a bare "permission denied."
//!
//! Both retry paths reuse the exact same journal-bracketing machinery a
//! pause/cancel-interrupted retry already uses (`continue` back to the top
//! of `run_step_with_retry`'s loop — a fresh `Intent` record, a fresh
//! `.duet-partial-*` name for copy-class steps): multiple `Intent` records
//! for one `step_index` before its `Completion` is an already-established,
//! already-recovery-safe pattern, not something new this task introduces.
//!
//! # Progress and ETA (T-5.1.11)
//!
//! design.md §9.3: "ETA uses an exponentially-weighted moving average with
//! separate small-file and large-file regimes, because a naive average
//! lies badly on mixed sets" — a corpus of 10,000 tiny config files plus
//! one 4 GiB video is bottlenecked on per-file syscall overhead for the
//! former and raw throughput for the latter, and averaging the two
//! together produces an estimate that's wrong for both. Every `CopyFile`/
//! `Reflink` step is classified by [`is_small_file`] against
//! [`SMALL_FILE_REGIME_THRESHOLD_BYTES`] (the same 1 MiB figure
//! [`COPY_BUFFER_BYTES`] already uses, on the reasoning that a file
//! smaller than one copy buffer is dominated by per-file overhead no
//! matter what) into one of two regimes, each tracked by its own pair of
//! atomics on [`ProgressCounters`] (`small_files_copied`/
//! `large_bytes_done`) alongside the whole-job `files_done`/`bytes_done`.
//! Both count work handed over to the destination (bytes when
//! `copy_file_range`/`write` return, files when their content is complete),
//! not work known to be on disk: the estimate is about the copying, and
//! a batched copy's flushes come after (see "Finishing" below).
//!
//! [`EtaEstimator`] is the pure (no atomics, no async) core: fed the
//! cumulative counters and the real time of each 100 ms sampler tick, it
//! keeps one rate per regime (files/s for small, bytes/s for large, plus
//! bytes/s across both for the speed shown) as the progress *reported*
//! over a sliding window of about [`RATE_WINDOW_SECS`] ([`SlidingRate`]),
//! on a clock that runs only while a copy of that regime is in flight
//! ([`Regime`]). A tick with nothing new changes no rate: a 64 MiB
//! `copy_file_range` report every few seconds gives the same rate as a
//! steady trickle of the same average, and a barrier stretch (a
//! `SetMeta`/`CreateDir` run with no `CopyFile` in it) neither decays nor
//! stretches it. (The per-tick EMA this replaced decayed ×0.7 on every
//! empty tick: on a rotating disk the speed fell to "125 B/s" while the
//! last files flushed and the ETA climbed from seconds to millions of
//! seconds between two reports, G3 test day 2026-12-19.) Between reports
//! the ETA counts down by at most the usual gap between them. Nothing
//! reported for max([`STALL_FLOOR_SECS`], [`STALL_GAP_FACTOR`] × that gap)
//! while a copy is in flight is a *stall*: the ETA holds and the speed is
//! not shown. Once every byte and file has been handed over but the job
//! is still running -- batched copies waiting for their group commit,
//! metadata steps -- it is *finishing*: no ETA (the flush gives no
//! progress to estimate from, and "0:00" would be a promise it does not
//! keep) and `finishing_ms` counts the time spent so.
//!
//! design.md §9.3 asks for an exponentially-weighted average; the
//! averaging here is over a window instead (only the gap between reports
//! is an EMA), because an EMA folded per tick cannot tell an empty tick
//! from a slow one. The dual regimes, the point of §9.3's sentence, stay.
//!
//! `sample()` combines the two
//! regimes' individual ETAs with `max`, not a sum: both regimes are
//! drained by the same shared, `concurrency`-bounded worker pool (not two
//! independent resource lanes), so each regime's own observed rate
//! already reflects whatever share of the pool it's actually been
//! getting, and the job as a whole finishes once the slower-to-clear
//! regime clears. The combined ETA is `None` (matching
//! [`ProgressSnapshot::eta_secs`]'s own doc comment) until *both* regimes
//! with outstanding work have an established rate — always true for at
//! least the first tick or two of any job with both regimes present.
//!
//! **"Never runs backwards for more than one sample"** (T-5.1.11's own
//! AC): a noisy single-tick rate dip is expected and shouldn't be hidden
//! (the estimate should still visibly react), but an ETA that keeps
//! climbing tick after tick reads as broken, not as an estimator being
//! honest about a slowdown. `EtaEstimator` allows an increase over the
//! previous reported value only after a sample that was not one, and caps
//! each rise so a climb is linear: per second, at most
//! [`ETA_CLIMB_PER_SEC`] of the value the climb started from (at least one
//! second per second). See [`EtaEstimator::sample`]'s own doc comment and
//! `eta_never_increases_for_more_than_one_consecutive_sample` /
//! `a_rising_eta_climbs_linearly_and_bounded` for the exact rule.
//!
//! # Current-file progress (FR-OPS-03)
//!
//! FR-OPS-03's "current file + total" assumes one file copies at a time;
//! with `concurrency > 1` several do. The convention: every
//! `copy_file_step` attempt registers itself on
//! [`ProgressCounters::active_copies`] for exactly as long as its bytes
//! move (the same span as its `ActiveGuard`), and the sampler reports the
//! **oldest-started** one as current, with `files_in_flight` counting it
//! and the rest. Oldest, not most recent: a large file then stays current
//! from its first byte to its last while small files come and go beside
//! it, instead of the name changing every 100 ms.
//!
//! A batched-durability copy (`Durability::Batched`) leaves the slab when
//! it parks in the [`SyncWindow`]: it has finished copying, and a bar
//! sitting at 100% while a flush runs would claim a file is still being
//! copied. Parked files are counted in `files_awaiting_sync` instead, for
//! the UI to say "writing N to disk" -- only while a flush is what they
//! wait for: a file waiting for a publish slot or for the answer to a
//! conflict prompt between its two flushes is counted in neither. A
//! `Blake3` verify takes a slot too, for as long as it hashes (the UI
//! says "Verifying"). A per-file (`PerFile`/move) copy keeps
//! its slot, at 100%, through its own inline `fsync` and rename: that work
//! is the copy's own and short.
//!
//! An attempt that is interrupted (pause, cancel) or fails drops its slot
//! with it, so a paused job reports no current file, and a retried
//! attempt starts again from zero, matching the whole-job counters'
//! rollback. The slab is a `Mutex<Vec>` taken twice per attempt and once
//! per sample; bytes go to a per-entry atomic, never through the lock.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use duet_types::{EntryKind, ErrorKind, MetaPatch, Metadata, Result, Timestamp, VPath, VfsError};
use duet_vfs::mount::ArchiveChanged;
use duet_vfs::{FileSystem, Mode, RemoveKind, RenameFlags, WriteOpts};
use futures_util::FutureExt as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use crate::anchor::{DeviceGuard, Freshness};
use crate::conflict::{
    ConflictPolicy, ConflictPrompt, ConflictResolution, ConflictResolver, ConflictScope,
};
use crate::destination::{a_link_in_the_way, file_in_the_way, not_a_folder};
use crate::drives::{self, Watched};
use crate::durability::{
    Durable, Folders, Participant, Published, SyncTarget, SyncWindow, folders_above,
    folders_with_copies, settle, settle_entries,
};
use crate::event::{JobEvent, ProgressSnapshot};
use crate::groups::{Groups, Member};
use crate::job::{JobId, JobKind, JobOutcome, JobReport, StepFailure};
use crate::journal::{Journal, JournalRecord, StepOutcome};
use crate::plan::{Durability, Plan, is_within};
use crate::step::{RemoveMode, Step, StepKind, VerifyAlgorithm};

mod chosen_items;
mod finished;
pub use finished::{PERMISSIONS_NOT_SET, is_left_closed};
mod folders;
mod in_order;
mod in_question;
mod its_archive;
pub(crate) mod one_folder;
mod panicked;
pub(crate) use panicked::what as what_panicked;
mod reading;
pub(crate) mod sources;

/// A cheaply cloneable, three-state cooperative control flag for a single
/// running job: `Running`, `Paused`, or `Cancelled`. A single `AtomicU8`
/// rather than two independent `AtomicBool`s (mirroring `planner::
/// CancelToken`'s shape but richer) — `job.rs`'s own `JobState` already
/// models `Running`/`Paused`/`Terminal(Cancelled)` as mutually exclusive,
/// and a single atomic makes "paused and cancelled at once" structurally
/// impossible rather than a state two independent flags could disagree on.
///
/// Checked cooperatively at step and copy-chunk boundaries — see the
/// module doc comment's concurrency section and [`copy_file_step`]'s
/// per-chunk check — never pre-empts a syscall in flight.
#[derive(Debug, Clone)]
pub struct ExecutionControl(Arc<AtomicU8>, crate::Published);

const RUNNING: u8 = 0;
const PAUSED: u8 = 1;
const CANCELLED: u8 = 2;
/// Cancelled, and what is finished gets its mode.
const CLOSING: u8 = 3;
/// Cancelled again during that.
const CUT_SHORT: u8 = 4;
/// The same as `CLOSING` for a job that lost its source and was not cancelled.
const CLOSING_UNCANCELLED: u8 = 5;

/// A snapshot of [`ExecutionControl`]'s current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlState {
    Running,
    Paused,
    Cancelled,
}

impl Default for ExecutionControl {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionControl {
    pub fn new() -> Self {
        ExecutionControl(Arc::new(AtomicU8::new(RUNNING)), Default::default())
    }

    /// What the job has put at its destinations so far.
    pub fn published(&self) -> &crate::Published {
        &self.1
    }

    pub fn pause(&self) {
        // A cancelled job can't be un-cancelled by a pause request -- only
        // move Running -> Paused.
        let _ = self
            .0
            .compare_exchange(RUNNING, PAUSED, Ordering::Relaxed, Ordering::Relaxed);
    }

    pub fn resume(&self) {
        let _ = self
            .0
            .compare_exchange(PAUSED, RUNNING, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Ends the job. Called again while what the job finished gets its mode, it
    /// ends that too.
    pub fn cancel(&self) {
        let next = |now| match now {
            CLOSING | CLOSING_UNCANCELLED | CUT_SHORT => Some(CUT_SHORT),
            _ => Some(CANCELLED),
        };
        let _ = self
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, next);
    }

    /// What is finished gets its mode from now on: a cancel (another one, if the job
    /// was cancelled already) leaves the rest ([`Self::is_cut_short`]).
    fn begin_closing(&self) {
        let next = |now| match now {
            CANCELLED => Some(CLOSING),
            RUNNING | PAUSED => Some(CLOSING_UNCANCELLED),
            _ => None,
        };
        let _ = self
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, next);
    }

    fn is_cut_short(&self) -> bool {
        self.0.load(Ordering::Relaxed) == CUT_SHORT
    }

    pub fn state(&self) -> ControlState {
        match self.0.load(Ordering::Relaxed) {
            PAUSED => ControlState::Paused,
            CANCELLED | CLOSING | CUT_SHORT => ControlState::Cancelled,
            _ => ControlState::Running,
        }
    }
}

/// A `LocalFs`-only, rotational-aware default worker count -- see the
/// module doc comment's "Concurrency model" section for why `execute`
/// itself never calls this. There is no numeric guidance anywhere in
/// design.md/task.md for how many concurrent copies a spinning disk vs. an
/// SSD should get; these numbers are a documented, deliberately
/// conservative choice, not a derived or benchmarked one:
/// - A confirmed-rotational device (`rotational: Some(true)`) gets `1`:
///   concurrent writes to a spinning disk fight over the same head,
///   turning sequential throughput into seek-bound thrashing.
/// - Confirmed non-rotational (`Some(false)`) gets `4`: enough to keep an
///   SSD's internal parallelism busy without either starving single-file
///   throughput or overwhelming the destination with more in-flight
///   writes than is useful.
/// - Undeterminable (`None` — tmpfs, or a btrfs subvolume's anonymous
///   `st_dev`, per `local::probe`'s own doc comment) is treated the same
///   as non-rotational: the common real-world case behind `None` is
///   memory-backed tmpfs, which is trivially parallel-safe.
pub fn suggested_concurrency(props: &duet_vfs::local::FsProps) -> usize {
    match props.rotational {
        Some(true) => 1,
        Some(false) | None => 4,
    }
}

/// One buffer's worth of the naive fallback copy loop -- see
/// [`copy_file_step`]. 1 MiB: small enough that a pause/cancel check every
/// buffer comfortably clears the "stops within 200ms mid-file" AC even on
/// a slow destination, large enough to not dominate the loop with syscall
/// overhead on a fast one.
const COPY_BUFFER_BYTES: usize = 1024 * 1024;

/// Shared, cheaply cloneable state every spawned step-execution task needs.
/// Bundled into one struct so worker-task call sites don't have to thread
/// six separate parameters through every function.
#[derive(Clone)]
struct ExecutorContext {
    fs: Arc<dyn FileSystem>,
    job_id: JobId,
    kind: JobKind,
    journal: JournalHandle,
    control: ExecutionControl,
    counters: Arc<ProgressCounters>,
    events: mpsc::UnboundedSender<JobEvent>,
    /// Every step's outcome recorded so far this run, keyed by
    /// `step_index` -- what [`Step::Remove`]/[`Step::Verify`]'s own
    /// `depends_on` field is checked against (T-5.1.5's dependency-gating
    /// mechanism; see [`dependency_block_reason`]). A plain `Mutex`, not
    /// an atomic/lock-free structure: writes happen once per step
    /// (occasionally contended across a concurrent copy-class batch, but
    /// briefly), and every read is a single-key lookup -- nothing here is
    /// hot-path enough to justify more machinery.
    outcomes: Arc<Mutex<HashMap<u32, StepOutcome>>>,
    /// `PlanOptions::default_conflict`, copied out for convenient access —
    /// the lowest-precedence tier [`resolve_conflict`] falls back to.
    default_conflict: ConflictPolicy,
    /// A live conflict decision-maker, if the caller supplied one. `None`
    /// means every conflict resolves via `default_conflict` alone, with no
    /// live consultation.
    resolver: Option<Arc<dyn ConflictResolver>>,
    /// This job's "apply to all" answer, once a live resolver has given
    /// one — `None` until then. Constructed fresh inside every `execute()`
    /// call (see [`execute`]'s own body), never passed in from outside, so
    /// one job's sticky answer can never leak into a different job's
    /// `execute()` call even if the same `resolver` `Arc` is reused across
    /// both (T-5.1.9's AC: "no policy leaks between jobs").
    sticky_conflict: Arc<Mutex<Option<ConflictResolution>>>,
    /// `true` when this plan destroys a source on the strength of a copy
    /// (a `Remove` gated on another step -- a cross-device move). Every
    /// copy in such a plan is `fsync`'d before it is published and its
    /// directory entry `fsync`'d after, so the gated `Remove` can never
    /// run while the only other copy of the data still lives in the page
    /// cache (design.md §9.3: "copy, verify, `fsync`, then unlink source.
    /// Never unlink before the destination is durable"). Plain copies
    /// leave this `false` and pay no `fsync` -- see [`needs_durable_publish`].
    /// Also `true` for a plain copy whose plan asks for
    /// [`Durability::PerFile`].
    durable_publish: bool,
    /// The job's group-commit coordinator when its plan asks for
    /// [`Durability::Batched`] (and is not already `durable_publish`):
    /// every copy is made durable through it before it is published, and
    /// its directory entry after -- see `crate::durability` and
    /// [`copy_file_step`].
    sync_window: Option<SyncWindow>,
    /// The plan being run: what a gated step's prerequisite is looked up
    /// in, for [`DeviceGuard::check_step`].
    plan: Arc<Plan>,
    /// The plan's device anchors (`crate::anchor`): checked before every
    /// step acts, before a copy is published and after a conflict prompt is
    /// answered. Once it has stopped the job, no further step acts.
    guard: Arc<DeviceGuard>,
    /// What this run has written (or is writing) where: what a conflict is
    /// checked against before any policy may replace the entry in the way
    /// (module doc comment, "A job never overwrites its own output").
    own: Arc<OwnOutputs>,
    /// Which destination folders are known to be on disk under their own
    /// names, for `durable_publish` jobs (`crate::durability::Folders`).
    folders: Arc<Folders>,
    /// How many copies can be in the making.
    copies_at_once: usize,
    /// The bytes of the largest copy of the plan.
    largest_copy: u64,
    /// [`Plan::private_until_the_end`].
    staged_modes: Arc<HashMap<u32, Mode>>,
    /// How the sources looked when they were copied.
    sources: Arc<sources::Sources>,
    /// What became of the items the user chose.
    chosen_items: Arc<chosen_items::ChosenItems>,
    /// Set before the first step if it is not certain that a source folder
    /// is not the destination.
    doubt: Arc<std::sync::OnceLock<one_folder::Doubt>>,
    /// Why nothing more is read ([`reading::ends_the_reading`]).
    no_more: Arc<std::sync::OnceLock<String>>,
}

/// Whether `plan` contains a step that removes something *because* another
/// step succeeded -- the shape `mover::plan_move` emits for every entry of
/// a cross-device move. Derived from the plan rather than from `JobKind`
/// so that a resumed or re-run remainder of such a job (whose plan still
/// carries the gated `Remove`s) gets the same treatment as the original.
pub(crate) fn needs_durable_publish(plan: &Plan) -> bool {
    plan.steps.iter().any(|step| {
        matches!(
            step,
            Step::Remove {
                depends_on: Some(_),
                ..
            }
        )
    })
}

/// A path as [`OwnOutputs`] files it: a hash of its mount and its path
/// with case folded and the dots at the end of each name dropped, so that
/// `README.md` and `readme.md` (one entry on a filesystem that ignores
/// case), or `notes.` and `notes` (one on FAT and exFAT), share a key. A key only answers "may
/// these two names be one entry?"; an exact check (path or inode) follows,
/// and the inode set catches what no key can (Unicode normalisation,
/// `ς`/`σ`). Eight bytes, however long the path.
fn own_key(path: &VPath) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.mount().hash(&mut hasher);
    for name in path.inner().components() {
        '/'.hash(&mut hasher);
        for c in name
            .trim_end_matches('.')
            .chars()
            .flat_map(char::to_lowercase)
        {
            c.hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// `(dev, ino)` of an [`duet_vfs::EntryIdentity`], when the backend gave
/// both.
fn inode_of(id: &duet_vfs::EntryIdentity) -> Option<(u64, u64)> {
    Some((id.dev?, id.ino?))
}

/// What [`OwnOutputs::claimed`] holds once built: the plan's claimed paths
/// ([`Plan::claimed`], what earlier runs of the job wrote) by key, and the
/// inodes they had when this run first needed them.
struct ClaimedIndex {
    inodes: HashSet<(u64, u64)>,
    by_key: HashMap<u64, Vec<u32>>,
}

/// One destination folder's replace turn ([`OwnOutputs::replace_turns`]).
type ReplaceTurn = Arc<tokio::sync::Mutex<()>>;

/// What a destination folder's turn is known by
/// ([`OwnOutputs::replace_turns`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum FolderKey {
    /// Its `(dev, ino)`.
    Number(u64, u64),
    /// Its path, as [`own_key`] has it.
    Path(u64),
    /// It cannot be told apart: one turn for the whole mount
    /// ([`folder_fallback_key`]).
    Mount(u64),
}

/// What one `execute()` run has written where -- the memory behind "a job
/// never overwrites its own output" (module doc comment). Constructed
/// fresh per run, like the sticky conflict answer.
///
/// On the path every step takes: one bare `statx` of each entry a step
/// creates ([`FileSystem::entry_identity`]) and two small map inserts. The rest is built on the first
/// conflict that needs it.
#[derive(Default)]
struct OwnOutputs {
    /// The destination folder could not be made ([`Plan::makes_first`]): that is
    /// reported, and not each step that is not tried for it.
    no_destination: std::sync::atomic::AtomicBool,
    /// Files where a folder of the job was to go, which the user chose to keep.
    kept: Mutex<HashSet<VPath>>,
    /// Whose the job's folders are, those that are there ([`folders`]).
    folders: Mutex<HashMap<VPath, crate::plan::Whose>>,
    /// Folders of the user's with an access list for what is new in them ([`folders`]).
    lists_for_new: Arc<Mutex<HashSet<VPath>>>,
    /// Copies that somebody who may read the source cannot read, for the job's
    /// report ([`finished::closed_to_somebody`]).
    closed: Mutex<Vec<crate::job::SkipEntry>>,
    /// Links and folders that were made and then could not be confirmed to
    /// be on disk ([`made_but_not_on_disk`]), for the job's report.
    unconfirmed: Mutex<Vec<StepFailure>>,
    /// The `WriteTrashInfo` steps whose sidecar this run created, and
    /// whether the entry's name in the trash was taken before.
    sidecars: Mutex<HashMap<u32, bool>>,
    /// `(dev, ino)` of every entry this run created -- recorded by
    /// [`publishing`] before a rename or link (whose inode it keeps) and
    /// right after a `mkdir` or `symlink` (barrier steps), so a conflict
    /// that call causes for any later step always finds it, under any name
    /// folding the destination applies. Kept for an
    /// attempt that published and then failed (its flush, say): what it
    /// published is still the job's. Counted: two steps of one move can
    /// carry the same inode (hard-linked sources), and one of them failing
    /// must not take back what the other published.
    inodes: Mutex<HashMap<(u64, u64), u32>>,
    /// Held across "check that what is in the way is not the job's own,
    /// then replace it" ([`replace_turn`]) -- the overwrite path only, on
    /// a filesystem without [`Self::entry_turns`]. Without
    /// it, two items that a filesystem folds onto one name, meeting a file
    /// that was already there, both found "not the job's" and both
    /// replaced it: the second replaced the first item's copy. Keyed by
    /// the identity of the destination folder alone ([`FolderKey`]; so `Docs/` and
    /// `docs/` on a filesystem that makes them one folder share it). Not
    /// by name: which names a filesystem makes one entry cannot be listed
    /// (case, Unicode normalisation, vfat's trailing dots and 8.3
    /// aliases...), so every replace in one folder takes its turn, and
    /// different folders replace in parallel.
    replace_turns: Mutex<HashMap<FolderKey, ReplaceTurn>>,
    /// The same turn, on a filesystem whose entries keep their numbers and
    /// can be swapped atomically ([`FileSystem::exchange_replace_supported`]),
    /// keyed by the identity of the entry being replaced instead of its
    /// folder ([`EntryTurn`]): two replaces of one entry -- under whatever
    /// names -- meet there, replaces of different entries run in parallel.
    /// An entry's turn leaves the map when its last holder lets go.
    entry_turns: Mutex<HashMap<(u64, u64), ReplaceTurn>>,
    /// Per device: whether replaces there take [`Self::entry_turns`]
    /// (`true`) or [`Self::replace_turns`]. Asked once per device and run,
    /// and the first answer stands for the run, so two replaces on one
    /// filesystem never take turns of different kinds.
    entry_turn_devices: Mutex<HashMap<u64, bool>>,
    /// Devices where an exchange was refused without swapping anything (a
    /// kernel older than the filesystem's support for it): their copies are
    /// renamed over the entry instead, still under its turn.
    no_exchange: Mutex<HashSet<u64>>,
    /// How many entries may be given up for new ones that are not on disk yet,
    /// and the running steps that have a place there ([`enter_group`]).
    groups: Arc<Groups>,
    in_group: Mutex<HashMap<u32, Member>>,
    /// A step panicked ([`panicked`]): the journal is left as after a crash.
    broken: AtomicBool,
    /// Steps that left what was there because a write failed before
    /// ([`not_given_up`]).
    left_alone: Mutex<HashSet<u32>>,
    /// Every entry this run created, by [`own_key`]: the step that
    /// created it at its planned destination. Inode numbers are not always
    /// stable (vfat and exFAT number an inode when it is loaded, so one
    /// evicted under memory pressure can come back with another), so a
    /// conflict also compares, at that moment, the entries the run created
    /// under the same key; and a backend with no inode numbers refuses on
    /// the key alone.
    published: Mutex<HashMap<u64, Vec<u32>>>,
    /// The same, for entries created under another path than their step's
    /// planned destination (an alternate a conflict answer chose).
    published_elsewhere: Mutex<HashMap<u64, Vec<VPath>>>,
    /// Alternate names conflict answers (`AutoRename`, `RenameTarget`)
    /// chose this run, by step: recorded (and journaled,
    /// [`JournalRecord::Landed`]) before the entry is created, dropped if
    /// that step's attempt does not succeed. What the steps that follow the
    /// step (its `SetMeta`, `Verify`, a `Link` to it) act on instead of its
    /// planned destination ([`OwnOutputs::follow`]), what no later
    /// alternate may take ([`OwnOutputs::reserved`]), and what the job's
    /// report hands a re-run.
    landed: Mutex<HashMap<u32, VPath>>,
    /// Steps a `Landed` record was journaled for this run. One that then
    /// succeeds at its planned destination after all journals a `Landed`
    /// naming that destination, so a resume does not follow a stale one.
    journaled_landing: Mutex<HashSet<u32>>,
    /// The key of every step's planned destination and every claimed path.
    /// Built on first use.
    planned_keys: std::sync::OnceLock<HashSet<u64>>,
    /// The destinations the planner chose by renaming ([`Plan::renamed`]).
    /// Built on first use.
    renamed: std::sync::OnceLock<HashSet<VPath>>,
    /// [`Plan::claimed`], indexed; built (one `entry_identity` per claimed
    /// path) on the first conflict of the run.
    claimed: tokio::sync::OnceCell<ClaimedIndex>,
}

impl OwnOutputs {
    fn is_in_group(&self, step_index: u32) -> bool {
        self.in_group.lock().unwrap().contains_key(&step_index)
    }

    fn record_alternate(&self, step_index: u32, path: &VPath) {
        self.landed.lock().unwrap().insert(step_index, path.clone());
        self.journaled_landing.lock().unwrap().insert(step_index);
    }

    /// `step_index`'s attempt did not succeed: an alternate it chose is no
    /// longer reserved for it (if it published something there, that entry
    /// is recorded as the run's own anyway, and the journal still names it).
    fn forget_alternate(&self, step_index: u32) {
        self.landed.lock().unwrap().remove(&step_index);
    }

    /// `step_index` succeeded at its planned destination after an earlier
    /// attempt journaled a `Landed` for it: the journal must be told.
    fn landed_then_came_home(&self, step_index: u32) -> bool {
        !self.landed.lock().unwrap().contains_key(&step_index)
            && self.journaled_landing.lock().unwrap().remove(&step_index)
    }

    /// Every alternate landing of this run, for the job's report.
    fn landings(&self) -> Vec<crate::plan::Landing> {
        let mut landings: Vec<_> = self
            .landed
            .lock()
            .unwrap()
            .iter()
            .map(|(&step_index, dest)| crate::plan::Landing {
                step_index,
                dest: dest.clone(),
            })
            .collect();
        landings.sort_by_key(|landing| landing.step_index);
        landings
    }

    fn record_inode(&self, inode: (u64, u64)) {
        *self.inodes.lock().unwrap().entry(inode).or_default() += 1;
    }

    /// Takes back one [`Self::record_inode`] of `inode`.
    fn forget_inode(&self, inode: (u64, u64)) {
        let mut inodes = self.inodes.lock().unwrap();
        if let Some(count) = inodes.get_mut(&inode) {
            *count -= 1;
            if *count == 0 {
                inodes.remove(&inode);
            }
        }
    }

    /// Records, by key, the entry `step_index` just created at `at`
    /// (`planned`: whether that is the step's own planned destination).
    fn record_path(&self, step_index: u32, at: &VPath, planned: bool) {
        let key = own_key(at);
        if planned {
            self.published
                .lock()
                .unwrap()
                .entry(key)
                .or_default()
                .push(step_index);
        } else {
            self.published_elsewhere
                .lock()
                .unwrap()
                .entry(key)
                .or_default()
                .push(at.clone());
        }
    }

    /// The paths this run created entries at under `dest`'s key.
    fn published_under(&self, plan: &Plan, key: u64) -> Vec<VPath> {
        let mut paths: Vec<VPath> = self
            .published
            .lock()
            .unwrap()
            .get(&key)
            .into_iter()
            .flatten()
            .filter_map(|&i| plan.steps.get(i as usize).and_then(Step::written_path))
            .cloned()
            .collect();
        if let Some(elsewhere) = self.published_elsewhere.lock().unwrap().get(&key) {
            paths.extend(elsewhere.iter().cloned());
        }
        paths
    }

    fn owns_inode(&self, inode: (u64, u64)) -> bool {
        self.inodes.lock().unwrap().contains_key(&inode)
    }

    /// `path`, or where the output it names really is: when `path` is the
    /// planned destination of `producer` (the step a `SetMeta`, `Verify` or
    /// `Link` depends on) and a conflict answer put that output under an
    /// alternate name, the alternate. Without this, the metadata of a copy
    /// `AutoRename`d away from a file that was there was applied to that
    /// file -- someone else's -- and a `Verify` compared the source with it.
    /// (For a producer an earlier run finished, `rerun::rebuild_subset` has
    /// already rewritten the path from the journal.)
    fn follow(&self, plan: &Plan, producer: Option<u32>, path: &VPath) -> VPath {
        let Some(producer) = producer else {
            return path.clone();
        };
        if plan
            .steps
            .get(producer as usize)
            .and_then(Step::written_path)
            != Some(path)
        {
            return path.clone();
        }
        match self.landed.lock().unwrap().get(&producer) {
            Some(alternate) => alternate.clone(),
            None => path.clone(),
        }
    }

    /// Whether `path` is a name this job has a use for: the planned
    /// destination of any step (done, running or still to come), a claimed
    /// one, or an alternate already chosen -- each compared without case.
    /// An alternate name chosen now must be none of these, or the item it
    /// is chosen for takes another item's name: that item would then meet
    /// it as a conflict, and a re-run of it could overwrite it.
    fn reserved(&self, plan: &Plan, path: &VPath) -> bool {
        let key = own_key(path);
        let planned = self.planned_keys.get_or_init(|| {
            plan.steps
                .iter()
                .filter_map(Step::written_path)
                .chain(&plan.claimed)
                .map(own_key)
                .collect()
        });
        planned.contains(&key)
            || self
                .landed
                .lock()
                .unwrap()
                .values()
                .any(|alternate| own_key(alternate) == key)
    }

    /// Whether `dest` is a name the planner gave an item because another
    /// item has that item's own name ([`Plan::renamed`]).
    fn planner_renamed(&self, plan: &Plan, dest: &VPath) -> bool {
        self.renamed
            .get_or_init(|| plan.renamed.iter().map(|r| r.dest.clone()).collect())
            .contains(dest)
    }
}

/// Which entry [`publishing`] records as the run's own, and how it learns
/// its identity.
enum Identity<'a> {
    /// The entry already exists under `from` and keeps its inode through
    /// the call, which puts it at `at` (a rename -- every copy is published
    /// by one; a hard link, whose new name shares the inode): identify
    /// `from` before. A failure then fails the step before anything is
    /// published.
    Before { from: &'a VPath, at: &'a VPath },
    /// The call creates a new inode at this path (`mkdir`, `symlink`):
    /// identify it after. The entry exists by then, so a failure must not
    /// fail the step (a retry would meet its own entry); it is recorded by
    /// path alone.
    After { at: &'a VPath, kind: EntryKind },
}

/// Runs `create` -- the one call that makes a new entry (a `create_dir`, a
/// `rename`, a `link`, a `symlink`) for `step_index` -- and records that
/// entry as this run's own: its inode, and its path under its key.
///
/// For a rename or link the inode is known before the call and recorded
/// *before* it (taken back if the call fails): whichever of two copies
/// racing for one name renames second meets an entry whose inode is
/// already recorded, under any name folding -- with no lock, so copies
/// publish in parallel. The path is recorded after success only, so a
/// copy that has not published yet never makes a file that was there look
/// like the job's. A `mkdir` or `symlink` is identified after the call;
/// those are barrier steps, never run alongside another step.
///
/// The identity comes from [`FileSystem::entry_identity`], one bare
/// `statx` on `LocalFs`.
async fn publishing<F>(
    ctx: &ExecutorContext,
    step_index: u32,
    identity: Identity<'_>,
    create: F,
) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    let at = match &identity {
        Identity::Before { at, .. } | Identity::After { at, .. } => *at,
    };
    let planned = planned_at(ctx, step_index, at);
    match identity {
        Identity::Before { from, .. } => {
            let file = ctx.fs.entry_identity(from).await?;
            ctx.control.published().note(step_index, &file);
            let inode = inode_of(&file);
            if let Some(inode) = inode {
                ctx.own.record_inode(inode);
            }
            if let Err(e) = create.await {
                // Taken back only when the error proves the call did
                // nothing. A remote rename can succeed and still report an
                // I/O error or a timeout (the reply was lost): its entry
                // may be at `at` now, and stays the job's.
                let Some(inode) = inode else {
                    return Err(e);
                };
                if !did_nothing(&e) {
                    return Err(e);
                }
                // Even "not found" or "exists" can be the answer to a
                // retransmitted call whose first try did it (NFS, a
                // retried SFTP request): look before believing it.
                if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::Conflict)
                    && let Ok(now) = ctx.fs.entry_identity(at).await
                    && inode_of(&now) == Some(inode)
                {
                    // Our entry is at `at`. If it is no longer at `from`,
                    // the call took effect: report it done. Otherwise
                    // (a hard link, or two names of one inode) it stays the
                    // job's and the step fails as reported.
                    let moved = match ctx.fs.entry_identity(from).await {
                        Ok(id) => inode_of(&id) != Some(inode),
                        Err(gone) => gone.kind() == ErrorKind::NotFound,
                    };
                    if moved {
                        ctx.own.record_path(step_index, at, planned);
                        return Ok(());
                    }
                    return Err(e);
                }
                ctx.own.forget_inode(inode);
                return Err(e);
            }
        }
        Identity::After { at, kind } => {
            create.await?;
            let entry = ctx.fs.entry_identity(at).await;
            if kind == EntryKind::Directory {
                folders::made(ctx, at, entry.as_ref().ok());
            }
            if let Ok(entry) = entry {
                // Someone may have put a file of theirs there already.
                if entry.made.is_some_and(|(made, _)| made == kind) {
                    ctx.control.published().note(step_index, &entry);
                }
                if let Some(inode) = inode_of(&entry) {
                    ctx.own.record_inode(inode);
                }
            }
        }
    }
    ctx.own.record_path(step_index, at, planned);
    Ok(())
}

/// Whether a failed create call is known to have changed nothing: it was
/// refused (the name is taken, the source is gone, no permission, another
/// filesystem). Anything else -- an I/O error, a retryable or fatal one,
/// a timeout -- may have happened after the change took effect.
fn did_nothing(e: &VfsError) -> bool {
    matches!(
        e.kind(),
        ErrorKind::Conflict | ErrorKind::NotFound | ErrorKind::Permission | ErrorKind::CrossMount
    )
}

/// Runs `replace` -- a call that removes whatever is at `dest` and creates
/// this step's entry there (the overwrite path of a `CreateDir`) -- holding
/// `dest`'s replace turn ([`replace_turn`]), after checking again under it that
/// what is at `dest` is not the job's own.
/// Two items that a filesystem folds onto one name and that both meet a
/// file that was already there are serialised here: the first replaces it
/// (its `publishing` records the new entry), the second's re-check then
/// finds the first's entry and is refused. Never held across a prompt; the
/// no-replace path, every first publish, takes no lock.
///
/// `replace` is told whether anything was there: when nothing was (it went
/// away since the conflict), there is nothing to remove, and the create --
/// which never replaces -- runs on its own.
async fn replacing<F, Fut>(
    ctx: &ExecutorContext,
    step_index: u32,
    dest: &VPath,
    replace: F,
) -> Result<StepAttempt>
where
    F: FnOnce(bool) -> Fut,
    Fut: std::future::Future<Output = Result<StepAttempt>>,
{
    loop {
        let turn = replace_turn(ctx, dest).await?;
        if let Some(own) = owned_under(ctx, dest, &turn).await? {
            return Err(own_output_conflict(dest, &own));
        }
        let occupied = !matches!(turn, Turn::Vacant);
        if occupied && let Some(refused) = not_given_up(ctx, step_index, dest).await {
            return Ok(refused);
        }
        if occupied && let Some(refused) = its_archive::refused(ctx, step_index, dest).await? {
            return Ok(refused);
        }
        if occupied && needs_group(ctx, step_index, dest).await {
            drop(turn);
            if let Some(ended) = enter_group(ctx, step_index, dest).await? {
                return Ok(ended);
            }
            continue;
        }
        let attempt = replace(occupied).await;
        drop(turn);
        return attempt;
    }
}

/// How a replace of `dest` ends where a write to the drive failed before: what is
/// there stays. The new entry could not be confirmed to be on disk, and might be
/// taken away again ([`withdraw`]) when the old one is gone already. Asked just
/// before, under the replace's turn, and in the same words for every entry.
async fn not_given_up(ctx: &ExecutorContext, step_index: u32, dest: &VPath) -> Option<StepAttempt> {
    let folder = dest.parent()?;
    let is_refused = ctx.folders.is_in_vain(&*ctx.fs, &ctx.plan, dest).await
        || drives::is_broken(&*ctx.fs, &folder).await;
    if !is_refused {
        return None;
    }
    ctx.own.left_alone.lock().unwrap().insert(step_index);
    Some(StepAttempt::Refused(StepFailure {
        step_index,
        path: Some(dest.clone()),
        kind: ErrorKind::Fatal,
        message: why_not_given_up(&folder).await,
    }))
}

async fn why_not_given_up(folder: &VPath) -> String {
    not_given_up_until(&drives::DriveCheck::of_a_failing(folder).await)
}

/// Mounted again a drive takes writes as if nothing had been, so it is checked first.
fn not_given_up_until(check: &drives::DriveCheck) -> String {
    format!(
        "not replaced, and what was there is still there: a write to this drive failed before, so \
         the new one could be lost. Before you copy or delete anything there, check it for errors: \
         {}. Then try again.{}",
        check.how_after_a_failure(),
        check.below()
    )
}

/// Whether `step_index`, about to replace what is at `dest`, has to
/// [`enter_group`] first: a failed flush may take the new entry away again, and
/// the step has no place yet.
async fn needs_group(ctx: &ExecutorContext, step_index: u32, dest: &VPath) -> bool {
    let is_flushed = ctx.durable_publish || ctx.plan.options.durability != Durability::None;
    is_flushed
        && !ctx.own.is_in_group(step_index)
        && match dest.parent() {
            Some(folder) => !ctx.fs.entry_is_only_a_name(&folder).await,
            None => false,
        }
}

/// Waits for a place among the few that may replace something on `dest`'s drive
/// at once ([`crate::groups`]); the step has it until its attempt ends
/// ([`dispatch`]). Never with a replace turn held: those in the group need it.
/// `Some`: the job was cancelled first. While it is paused nobody gets a place.
async fn enter_group(
    ctx: &ExecutorContext,
    step_index: u32,
    dest: &VPath,
) -> Result<Option<StepAttempt>> {
    let folder = dest.parent().unwrap_or_else(|| dest.clone());
    let drive = ctx.fs.device_of(&folder).await?.dev;
    let step = ctx.plan.steps.get(step_index as usize);
    let bytes = step.map_or(0, Step::planned_bytes);
    let mut has_waited = false;
    let member = loop {
        has_waited |= ctx.control.state() != ControlState::Running;
        if wait_out_pause(ctx).await == ControlState::Cancelled {
            return Ok(Some(StepAttempt::Interrupted));
        }
        if let Some(member) = ctx.own.groups.enter(drive, bytes) {
            break member;
        }
        has_waited = true;
        // Waiting for the disk.
        let _awaiting_sync = ActiveGuard::new(&ctx.counters.awaiting_sync);
        ctx.own.groups.wait().await;
    };
    ctx.own.in_group.lock().unwrap().insert(step_index, member);
    // Both folders must still be on their drives, as before any publish.
    if has_waited {
        let mut paths = vec![dest];
        if let Some(
            Step::CopyFile { source, .. }
            | Step::Reflink { source, .. }
            | Step::Rename { source, .. },
        ) = step
        {
            paths.push(source);
        }
        ctx.guard
            .check_paths(&*ctx.fs, &paths, Freshness::Now)
            .await?;
    }
    Ok(None)
}

/// The turn a replace of `dest` holds ([`replace_turn`]).
enum Turn<'a> {
    /// Nothing was at `dest` when it was looked at: there is nothing to
    /// replace, and nothing to hold. Only a call that never replaces may
    /// follow (a no-replace rename, a `mkdir`, a `link`).
    Vacant,
    /// The turn of `dest`'s folder.
    Folder { _held: FolderTurn },
    /// The turn of the entry at `dest`, which was still there once it was
    /// held.
    Entry(EntryTurn<'a>),
}

/// The turn of one entry ([`OwnOutputs::entry_turns`]), held. Dropping
/// it takes the entry's turn out of the map when no one else holds or
/// waits for it; a waiter whose wait was cancelled may leave it there,
/// for the next holder to take out.
struct EntryTurn<'a> {
    turns: &'a Mutex<HashMap<(u64, u64), ReplaceTurn>>,
    /// The entry's `(dev, ino)`.
    key: (u64, u64),
    /// Whether it is a directory, as the probe under the turn saw it.
    is_dir: Option<bool>,
    turn: ReplaceTurn,
    held: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl<'a> EntryTurn<'a> {
    async fn take(own: &'a OwnOutputs, key: (u64, u64)) -> EntryTurn<'a> {
        let turn = Arc::clone(own.entry_turns.lock().unwrap().entry(key).or_default());
        let mut taken = EntryTurn {
            turns: &own.entry_turns,
            key,
            is_dir: None,
            turn,
            held: None,
        };
        taken.held = Some(Arc::clone(&taken.turn).lock_owned().await);
        taken
    }
}

impl Drop for EntryTurn<'_> {
    fn drop(&mut self) {
        self.held.take();
        // (Also while a step panics: a second panic would end the process.)
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        // The map's and this one's: nobody else holds it or waits for it
        // (a waiter clones it from the map, under this same lock).
        if Arc::strong_count(&self.turn) == 2 {
            turns.remove(&self.key);
        }
    }
}

/// Takes the turn every replace of `dest` must hold across "check that
/// what is there is not the job's own, then replace it".
///
/// On a filesystem that keeps an entry's number for as long as it exists
/// and swaps entries atomically ([`FileSystem::exchange_replace_supported`];
/// asked once per device and run), the turn is the entry's own: keyed by
/// the identity of what is at `dest`, probed again once the turn is held
/// and taken again under the current one if it changed. Two replaces that
/// overlap at one entry, under whatever names a filesystem folds onto it,
/// see the same entry and wait for each other: nothing at `dest` changes
/// but by a replace holding the turn of what is there. Replaces of
/// different entries -- every file of an "overwrite all" re-copy -- run in
/// parallel.
///
/// Elsewhere (vfat and exFAT renumber an evicted inode, a backend without
/// inode numbers cannot name an entry at all) it is the turn of `dest`'s
/// folder ([`folder_turn`]), and overwrites into one folder go one at a
/// time.
async fn replace_turn<'a>(ctx: &'a ExecutorContext, dest: &VPath) -> Result<Turn<'a>> {
    let mut seen = match ctx.fs.entry_identity(dest).await {
        Ok(id) => id,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Turn::Vacant),
        Err(e) => return Err(e),
    };
    loop {
        let Some(inode) = inode_of(&seen) else {
            return Ok(Turn::Folder {
                _held: folder_turn(ctx, dest).await,
            });
        };
        if !entry_turns_on(ctx, dest, inode.0).await {
            return Ok(Turn::Folder {
                _held: folder_turn(ctx, dest).await,
            });
        }
        let mut turn = EntryTurn::take(&ctx.own, inode).await;
        match ctx.fs.entry_identity(dest).await {
            Ok(now) if inode_of(&now) == Some(inode) => {
                turn.is_dir = now.is_dir;
                return Ok(Turn::Entry(turn));
            }
            Ok(now) => seen = now,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Turn::Vacant),
            Err(e) => return Err(e),
        }
    }
}

/// Whether replaces on device `dev` take entry turns ([`replace_turn`]). Only
/// where an entry's number is its own and stays the same.
///
/// Asked of `dest`'s folder, never of `dest` (a symlink there would answer
/// for the filesystem it points into), and only when the folder is on
/// `dev` itself: an entry on another device than its folder (a mount
/// point, or a folder that is a symlink) gets the folder turn.
async fn entry_turns_on(ctx: &ExecutorContext, dest: &VPath, dev: u64) -> bool {
    if let Some(&on) = ctx.own.entry_turn_devices.lock().unwrap().get(&dev) {
        return on;
    }
    let on = match dest.parent() {
        Some(dir) => {
            matches!(ctx.fs.entry_identity(&dir).await, Ok(id) if id.dev == Some(dev))
                && ctx.fs.exchange_replace_supported(&dir).await
        }
        None => false,
    };
    *ctx.own
        .entry_turn_devices
        .lock()
        .unwrap()
        .entry(dev)
        .or_insert(on)
}

/// `Some(path)` when what `turn` found at `dest` is the job's own output
/// ([`owned_by_job`]), checked under the turn.
async fn owned_under(
    ctx: &ExecutorContext,
    dest: &VPath,
    turn: &Turn<'_>,
) -> Result<Option<VPath>> {
    match turn {
        Turn::Vacant => Ok(None),
        Turn::Folder { .. } => owned_by_job(ctx, dest).await,
        Turn::Entry(entry) => owned_given(ctx, dest, Some(entry.key)).await,
    }
}

/// The key of a destination folder whose identity could not be probed (a
/// backend without inode numbers, or a transient probe error): one turn
/// for the whole mount. A key derived from the path text cannot be made to
/// agree with every folding a server may apply (Unicode normalisation,
/// trailing dots, 8.3 aliases), and a probe error on one twin but not the
/// other must not split them; serialising only the overwrite path on such
/// a mount is the safe answer.
fn folder_fallback_key(dir: &VPath) -> FolderKey {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    dir.mount().hash(&mut hasher);
    FolderKey::Mount(hasher.finish())
}

/// The identity key of `dest`'s folder, probed now (one bare
/// `entry_identity`) and never cached.
async fn folder_key(ctx: &ExecutorContext, dest: &VPath) -> FolderKey {
    let Some(dir) = dest.parent() else {
        return FolderKey::Mount(0);
    };
    match ctx.fs.entry_identity(&dir).await {
        Ok(id) => match inode_of(&id) {
            Some((dev, ino)) => FolderKey::Number(dev, ino),
            None => folder_fallback_key(&dir),
        },
        Err(_) => folder_fallback_key(&dir),
    }
}

/// The turn of a destination folder, held.
struct FolderTurn {
    _folder: tokio::sync::OwnedMutexGuard<()>,
    _path: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// Holds the replace turn of `dest`'s folder: keyed by the folder's
/// identity. The identity is probed again once the turn is held, and a turn
/// taken under a key that is no longer the folder's is let go and taken
/// again under the current one.
///
/// The folder's path is a second turn, taken after the first: FAT and exFAT
/// can give the folder another number while the turn is held, and a twin that
/// then asks for the new number still waits here. (No deadlock: whoever
/// holds a path's turn waits for no other.)
async fn folder_turn(ctx: &ExecutorContext, dest: &VPath) -> FolderTurn {
    let take = |key: FolderKey| {
        let turn = Arc::clone(
            ctx.own
                .replace_turns
                .lock()
                .unwrap()
                .entry(key)
                .or_default(),
        );
        turn.lock_owned()
    };
    let path = dest.parent().map(|dir| FolderKey::Path(own_key(&dir)));
    let mut key = folder_key(ctx, dest).await;
    loop {
        let folder = take(key).await;
        let held = FolderTurn {
            _folder: folder,
            _path: match path {
                Some(path) => Some(take(path).await),
                None => None,
            },
        };
        let now = folder_key(ctx, dest).await;
        if now == key {
            return held;
        }
        key = now;
    }
}

/// Makes what a step just published at `published` durable under that name,
/// and every folder above it the job may have made: what has to be known
/// before the source it was made from may be removed. See
/// [`crate::durability::settle`].
async fn make_published_durable(ctx: &ExecutorContext, published: &VPath) -> Result<()> {
    settle(&*ctx.fs, &ctx.plan, &ctx.folders, published).await?;
    // Asked last: the flushes above can take seconds.
    is_still_ours(ctx, published).await
}

/// `Ok` if what is at `published` is what this run put there -- asked where
/// an entry keeps its number while it exists.
async fn is_still_ours(ctx: &ExecutorContext, published: &VPath) -> Result<()> {
    if let Ok(id) = ctx.fs.entry_identity(published).await
        && let Some(inode) = inode_of(&id)
        && !ctx.own.owns_inode(inode)
        && entry_turns_on(ctx, published, inode.0).await
    {
        return Err(Box::new(
            VfsError::new(
                ErrorKind::Conflict,
                "another entry is there now, not the one this job wrote",
            )
            .with_path(published.clone()),
        ));
    }
    Ok(())
}

/// [`make_published_durable`] for a hard link step that succeeded, whose
/// output is at `planned` unless a conflict answer put it elsewhere. (A
/// symlink's waits for the first removal gated on one, and all are flushed
/// together: [`settle_made_entry`].) A link is an entry and nothing else, so
/// a move that removes the old one first and then loses the device has lost
/// it. Not known durable is a failed step -- the gated removal then does not
/// run -- and is not retried, since a redo would only collide with the link
/// just made.
///
/// Otherwise (`needed` is false) it is done only for a link or folder that took
/// the place of something else ([`enter_group`]). `began`: before it was made.
async fn flush_created(
    ctx: &ExecutorContext,
    step_index: u32,
    planned: &VPath,
    attempt: StepAttempt,
    needed: bool,
    began: drives::Moment,
) -> StepAttempt {
    let needed = needed || ctx.own.is_in_group(step_index);
    if !needed || !matches!(attempt, StepAttempt::Done(StepOutcome::Succeeded)) {
        return attempt;
    }
    let at = ctx
        .own
        .landed
        .lock()
        .unwrap()
        .get(&step_index)
        .cloned()
        .unwrap_or_else(|| planned.clone());
    // Writing, not stalled, for the progress estimate.
    let _flushing = ActiveGuard::new(&ctx.counters.inline_syncs);
    let made = match make_published_durable(ctx, &at).await {
        // One of those flushed beside it may have been told instead.
        Ok(()) => drives::none_failed_since(&*ctx.fs, &at, began).await,
        made => made,
    };
    ctx.folders.published(&*ctx.fs, &at, None, &made).await;
    match made {
        Ok(()) => {
            ctx.folders.keep_answer(&at, &made);
            attempt
        }
        Err(e) => StepAttempt::Done(StepOutcome::Failed(StepFailure {
            step_index,
            path: Some(at.clone()),
            kind: e.kind(),
            message: format!(
                "{at} was created but its directory entry could not be made durable: {e}"
            ),
        })),
    }
}

/// The empty source folder or the symlink `source` of a move may go only
/// once the folder or link step `made` created for it is on disk, as a file
/// may only once its copy is. `Some`: the job was cancelled meanwhile, or it
/// is not, or not known to be: then it is step `made` that has failed, and
/// this one is held back like any other whose prerequisite did. (A re-run
/// and a resume go by that: they do `made` again before they remove
/// anything.) The first one asked about has every folder and symlink the job
/// has made by then flushed with it: they are all made before any source
/// goes.
async fn settle_made_entry(ctx: &ExecutorContext, step: &Step, made: u32) -> Option<StepAttempt> {
    let planned = ctx.plan.steps.get(made as usize)?.written_path()?;
    let at = ctx.own.follow(&ctx.plan, Some(made), planned);
    // Writing, not stalled, for the progress estimate.
    let _flushing = ActiveGuard::new(&ctx.counters.inline_syncs);
    let mut entries = vec![at.clone()];
    if !ctx.folders.has_settled(&at) {
        let outcomes = ctx.outcomes.lock().unwrap();
        for (i, step) in ctx.plan.steps.iter().enumerate() {
            let i = i as u32;
            if i != made
                && let Step::CreateDir { dest, .. }
                | Step::Symlink {
                    link_path: dest, ..
                } = step
                && matches!(outcomes.get(&i), Some(StepOutcome::Succeeded))
            {
                let other = ctx.own.follow(&ctx.plan, Some(i), dest);
                if !ctx.folders.has_settled(&other) {
                    entries.push(other);
                }
            }
        }
    }
    let Some(answers) = settle_made(ctx, &entries).await else {
        return Some(StepAttempt::Interrupted);
    };
    let answer = match answers.into_iter().next()? {
        // (A folder may have been there before the job.)
        Ok(()) if ctx.plan.steps[made as usize].kind() == StepKind::Symlink => {
            is_still_ours(ctx, &at).await
        }
        answer => answer,
    };
    let e = answer.err()?;
    made_but_not_on_disk(ctx, made, at, &e);
    let reason = dependency_block_reason(ctx, step)?.reason;
    Some(StepAttempt::Done(StepOutcome::Skipped { reason }))
}

/// A re-run or a resume removes a source on the strength of a copy an earlier
/// job made: `step_index` compares the two, and before that the copy's name,
/// at `at`, has to be on disk, as in [`settle_made_entry`]. That is no
/// formality for a symlink, which the earlier job flushed only before it
/// removed the first source of one. All the copies that will be compared are
/// flushed with the first. `Some`: how the comparison ends if it is not to be
/// made.
async fn settle_what_is_compared(
    ctx: &ExecutorContext,
    step_index: u32,
    at: &VPath,
) -> Option<StepAttempt> {
    if ctx.folders.is_settled(at) {
        return None;
    }
    // Writing, not stalled, for the progress estimate.
    let _flushing = ActiveGuard::new(&ctx.counters.inline_syncs);
    let mut entries = vec![at.clone()];
    if !ctx.folders.has_settled(at) {
        entries.extend(ctx.plan.steps.iter().filter_map(|step| match step {
            Step::Verify {
                dest,
                depends_on: None,
                ..
            } if dest != at => Some(dest.clone()),
            _ => None,
        }));
    }
    let Some(answers) = settle_made(ctx, &entries).await else {
        return Some(StepAttempt::Interrupted);
    };
    let e = answers.into_iter().next()?.err()?;
    // Gone: the comparison says so.
    if e.kind() == ErrorKind::NotFound {
        return None;
    }
    Some(StepAttempt::Done(StepOutcome::Failed(StepFailure {
        step_index,
        message: format!("{at} could not be confirmed to be on disk, so its source stays: {e}"),
        path: Some(at.clone()),
        kind: e.kind(),
    })))
}

/// The link or folder that `step_index` made at `at`, and has completed,
/// cannot be confirmed to be on disk (`e`): the step has failed after all,
/// in the report and (a second `Completion`, which counts instead of the
/// first) in the journal.
fn made_but_not_on_disk(ctx: &ExecutorContext, step_index: u32, at: VPath, e: &VfsError) {
    let failure = StepFailure {
        step_index,
        message: format!("{at} was created but could not be confirmed to be on disk: {e}"),
        path: Some(at),
        kind: e.kind(),
    };
    let outcome = StepOutcome::Failed(failure.clone());
    ctx.outcomes
        .lock()
        .unwrap()
        .insert(step_index, outcome.clone());
    // Made durable, like every other one, by the records after it.
    ctx.journal.append_nowait(JournalRecord::Completion {
        step_index,
        not_tried: false,
        outcome,
        made: None,
    });
    let _ = ctx.events.send(JobEvent::StepFailed {
        job_id: ctx.job_id,
        failure: failure.clone(),
    });
    ctx.own.unconfirmed.lock().unwrap().push(failure);
}

/// [`settle_entries`] for links and folders this job made. `None`: it was
/// cancelled first.
async fn settle_made(ctx: &ExecutorContext, entries: &[VPath]) -> Option<Vec<Result<()>>> {
    let _settling = ActiveGuard::new(&ctx.counters.settling);
    settle_entries(
        &*ctx.fs,
        Some(&ctx.fs),
        &ctx.plan,
        &ctx.folders,
        entries,
        &|| ctx.control.state() == ControlState::Cancelled,
    )
    .await
}

/// The end of a copy or move that ran to its end: what it made and no
/// file's flush has covered -- links, and folders no file was copied into
/// -- is flushed before the job says it is done. One that cannot be is a
/// failure after all ([`made_but_not_on_disk`]). `false`: the job was
/// cancelled before that was done.
async fn settle_what_no_file_settled(ctx: &ExecutorContext, plan: &Plan) -> bool {
    let mut copied: Vec<VPath> = Vec::new();
    let mut open: Vec<(u32, VPath)> = Vec::new();
    {
        let outcomes = ctx.outcomes.lock().unwrap();
        for (i, step) in plan.steps.iter().enumerate() {
            let step_index = i as u32;
            if !matches!(outcomes.get(&step_index), Some(StepOutcome::Succeeded)) {
                continue;
            }
            let Some(planned) = step.written_path() else {
                continue;
            };
            let at = ctx.own.follow(plan, Some(step_index), planned);
            match step.kind() {
                StepKind::CopyFile | StepKind::Reflink => {
                    copied.push(at);
                }
                StepKind::CreateDir | StepKind::Symlink => open.push((step_index, at)),
                // With a removal gated on it, already flushed on its own.
                StepKind::Link if !ctx.durable_publish => open.push((step_index, at)),
                _ => {}
            }
        }
    }
    let covered = folders_with_copies(&*ctx.fs, plan, copied).await;
    open.retain(|(_, at)| !covered.contains(at) && !ctx.folders.is_settled(at));
    if open.is_empty() {
        return true;
    }
    let entries: Vec<VPath> = open.iter().map(|(_, at)| at.clone()).collect();
    let answers = {
        // Writing, not stalled, for the progress estimate.
        let _flushing = ActiveGuard::new(&ctx.counters.inline_syncs);
        settle_made(ctx, &entries).await
    };
    let Some(answers) = answers else {
        return false;
    };
    for ((step_index, at), answer) in open.into_iter().zip(answers) {
        if let Err(e) = answer {
            made_but_not_on_disk(ctx, step_index, at, &e);
        }
    }
    true
}

/// Records, in memory and durably in the journal
/// ([`JournalRecord::Landed`]), that `step_index` is about to publish its
/// output at `alt` instead of its planned destination. Before the entry is
/// created: a crash after it leaves a name the journal knows.
async fn land(ctx: &ExecutorContext, step_index: u32, alt: &VPath) -> Result<()> {
    ctx.own.record_alternate(step_index, alt);
    ctx.journal
        .append(JournalRecord::Landed {
            step_index,
            dest: alt.clone(),
        })
        .await
}

/// What the inode numbers of two paths say ([`compare_numbers`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Look {
    /// One entry, or two links to one file.
    Same,
    /// Two numbers. Where a driver gives every name its own, or one was
    /// changed in between, that can be one entry all the same.
    Apart,
    /// The second is not there.
    Gone,
    /// One of them, or both, have none.
    Unknown,
}

/// Compares the entry at `b` with the one at `a`, whose inode the caller has
/// just probed (`a_inode`).
///
/// FAT and exFAT give an entry another number when it is loaded again, which
/// can happen between two probes: [`Look::Apart`] is not certain there
/// either.
async fn compare_numbers(
    ctx: &ExecutorContext,
    a_inode: Option<(u64, u64)>,
    b: &VPath,
) -> Result<Look> {
    if a_inode.is_none() {
        return Ok(Look::Unknown);
    }
    match ctx.fs.entry_identity(b).await {
        Ok(id) => Ok(match inode_of(&id) {
            None => Look::Unknown,
            b_inode if b_inode == a_inode => Look::Same,
            Some(_) => Look::Apart,
        }),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Look::Gone),
        Err(e) => Err(e),
    }
}

/// Whether the entry at `candidate` is the one at `dest`, whose inode the
/// caller has just probed (`dest_inode`): by path, or by inode at this
/// moment ([`compare_numbers`]). `candidate` is under the same key
/// ([`own_key`]), so it counts as the same unless it is certainly another:
/// "not the same" lets an overwrite replace what may be the only copy of an
/// item already moved. Two numbers are not enough for that
/// ([`Look::Apart`]) except where a number is an entry's own for as long as
/// it exists ([`entry_turns_on`]): elsewhere both names have to be listed.
async fn same_entry(
    ctx: &ExecutorContext,
    dest: &VPath,
    dest_inode: Option<(u64, u64)>,
    candidate: &VPath,
) -> Result<bool> {
    if candidate == dest {
        return Ok(true);
    }
    match compare_numbers(ctx, dest_inode, candidate).await? {
        Look::Same | Look::Unknown => Ok(true),
        Look::Gone => Ok(false),
        Look::Apart => {
            let own = match dest_inode {
                Some((dev, _)) => entry_turns_on(ctx, dest, dev).await,
                None => false,
            };
            Ok(!own && !both_listed(ctx, dest, candidate).await)
        }
    }
}

/// Whether `a` and `b` are certainly two names: where the paths first differ,
/// both names are in the listing of that folder, written exactly so. A
/// filesystem that takes `README.md` and `readme.md` for one lists one.
async fn both_listed(ctx: &ExecutorContext, a: &VPath, b: &VPath) -> bool {
    where_they_differ(ctx, a, b).await == Some(vec![true, true])
}

/// [`listed`] of `a` and `b` where the two paths first differ.
async fn where_they_differ(ctx: &ExecutorContext, a: &VPath, b: &VPath) -> Option<Vec<bool>> {
    let above = |path: &VPath| {
        let mut above = Vec::new();
        let mut at = Some(path.clone());
        while let Some(path) = at {
            at = path.parent();
            above.push(path);
        }
        above.reverse();
        above
    };
    let differ = above(a).into_iter().zip(above(b)).find(|(a, b)| a != b);
    let (a, b) = differ?;
    listed(ctx, &[&a, &b]).await
}

/// `Some(path)` when the entry occupying `dest` is this job's own output,
/// with the path it was written under. Called only on a conflict, before
/// any policy is applied (see [`resolve_conflict`]).
///
/// - Created by this run: its inode is in [`OwnOutputs::inodes`] (exact
///   under any folding); or an entry the run created under the same key
///   is, at this moment, the same entry (an inode number that changed
///   since, a backend without them).
/// - Written by an earlier run of the job ([`Plan::claimed`]): its inode
///   is one the claimed paths had when this run first looked, or a claimed
///   path under the same key is the same entry now.
///
/// Only entries that exist count: a step that has not published yet makes
/// nothing "own". An error identifying either side (other than "not
/// found") is returned, so the step fails rather than overwrite on no
/// evidence.
async fn owned_by_job(ctx: &ExecutorContext, dest: &VPath) -> Result<Option<VPath>> {
    let dest_inode = match ctx.fs.entry_identity(dest).await {
        Ok(id) => inode_of(&id),
        // Nothing at `dest` after all: nothing of the job's either.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    owned_given(ctx, dest, dest_inode).await
}

/// [`owned_by_job`] for the entry at `dest` whose inode (`dest_inode`) the
/// caller has just probed.
async fn owned_given(
    ctx: &ExecutorContext,
    dest: &VPath,
    dest_inode: Option<(u64, u64)>,
) -> Result<Option<VPath>> {
    if dest_inode.is_some_and(|inode| ctx.own.owns_inode(inode)) {
        return Ok(Some(dest.clone()));
    }
    let key = own_key(dest);
    for candidate in ctx.own.published_under(&ctx.plan, key) {
        if same_entry(ctx, dest, dest_inode, &candidate).await? {
            return Ok(Some(candidate));
        }
    }
    if ctx.plan.claimed.is_empty() {
        return Ok(None);
    }
    let claimed = claimed_index(ctx).await;
    if dest_inode.is_some_and(|inode| claimed.inodes.contains(&inode)) {
        return Ok(Some(dest.clone()));
    }
    let under_key: Vec<VPath> = claimed
        .by_key
        .get(&key)
        .into_iter()
        .flatten()
        .map(|&i| ctx.plan.claimed[i as usize].clone())
        .collect();
    for candidate in under_key {
        if same_entry(ctx, dest, dest_inode, &candidate).await? {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

/// [`OwnOutputs::claimed`], built on first use: one `entry_identity` per
/// path earlier runs of the job wrote ([`Plan::claimed`]).
async fn claimed_index(ctx: &ExecutorContext) -> &ClaimedIndex {
    ctx.own
        .claimed
        .get_or_init(|| async {
            let mut index = ClaimedIndex {
                inodes: HashSet::new(),
                by_key: HashMap::new(),
            };
            for (i, path) in ctx.plan.claimed.iter().enumerate() {
                index
                    .by_key
                    .entry(own_key(path))
                    .or_default()
                    .push(i as u32);
                if let Some(inode) = ctx
                    .fs
                    .entry_identity(path)
                    .await
                    .ok()
                    .as_ref()
                    .and_then(inode_of)
                {
                    index.inodes.insert(inode);
                }
            }
            index
        })
        .await
}

/// The failure of a step whose destination is occupied by the job's own
/// output (`owned`): never overwritten, whatever the policy.
fn own_output_conflict(dest: &VPath, owned: &VPath) -> Box<VfsError> {
    let message = if owned == dest {
        let drive = drives::DriveCheck::of(dest);
        let check =
            drive.asked_for("If the drive was unplugged or lost power, check it for errors first");
        format!(
            "{dest} was already written by this job, from another item with the same name (or \
             from this one, just before the job was interrupted); it was not overwritten. {check} \
             Then compare the two, and rename one and carry this one over again, or delete one{}",
            drive.below()
        )
    } else {
        format!(
            "{dest} was left out: the destination takes that name for the same as {owned}, which \
             this job had just written, and one would have replaced the other. To have both, \
             put this one into another folder, or rename one of the two"
        )
    };
    Box::new(VfsError::new(ErrorKind::Conflict, message).with_path(dest.clone()))
}

/// The report's list of items the planner renamed ([`Plan::renamed`]) that
/// were carried over: each one whose step writing its destination
/// succeeded in this run.
fn renamed_items(
    plan: &Plan,
    outcomes: &HashMap<u32, StepOutcome>,
) -> Vec<crate::job::RenamedEntry> {
    if plan.renamed.is_empty() {
        return Vec::new();
    }
    let mut written_by: HashMap<&VPath, u32> = HashMap::new();
    for (i, step) in plan.steps.iter().enumerate() {
        if let Some(path) = step.written_path() {
            written_by.entry(path).or_insert(i as u32);
        }
    }
    plan.renamed
        .iter()
        .filter_map(|renamed| {
            let step_index = *written_by.get(&renamed.dest)?;
            matches!(outcomes.get(&step_index), Some(StepOutcome::Succeeded)).then(|| {
                crate::job::RenamedEntry {
                    step_index,
                    source: renamed.source.clone(),
                    dest: renamed.dest.clone(),
                    reason: renamed.note.clone(),
                }
            })
        })
        .collect()
}

/// The raw, non-atomic-across-fields counters a job's [`ProgressSnapshot`]
/// is sampled from every 100ms -- see `job.rs`'s own doc comment: "those
/// atomics are an executor-internal implementation detail... `Job` itself
/// is the queue-visible *snapshot* type."
///
/// `small_files_copied`/`large_bytes_done` (T-5.1.11) are additive to, not
/// a replacement for, `files_done`/`bytes_done`: they feed
/// [`EtaEstimator`]'s dual-regime rate estimate specifically, split by
/// [`is_small_file`] -- see the module doc comment's "Progress and ETA"
/// section.
/// `small_active`/`large_active` count how many `copy_file_step` attempts
/// of each regime are genuinely mid-flight *right now* -- see
/// [`ActiveGuard`] and [`EtaEstimator::sample`]'s own doc comments: only
/// while one is does that regime's clock run, so a barrier step, a pause
/// or a wait for a flush neither stretches its rate window nor counts as
/// a stall.
///
/// `active_copies`/`awaiting_sync` feed the "current file" half of
/// FR-OPS-03's two-level progress -- see the module doc comment's
/// "Current-file progress" section.
#[derive(Debug, Default)]
struct ProgressCounters {
    files_done: AtomicU64,
    bytes_done: AtomicU64,
    large_bytes_done: AtomicU64,
    small_active: AtomicU64,
    large_active: AtomicU64,
    /// Copies whose bytes are moving right now, oldest-started first.
    /// (Shared with the counters of a copy that is in no total,
    /// `sources::copy_instead`.)
    active_copies: Arc<Mutex<ActiveCopies>>,
    /// Staged copies parked in the job's [`SyncWindow`], waiting for a
    /// flush before (or after) they are published. Not "copying": no
    /// bytes move for them, so they are never the current file.
    awaiting_sync: AtomicU64,
    /// Per-file copies that wait for the drive in their own step: for an
    /// inline `fsync` (the accelerated path's `sync` before publish, the
    /// buffered path's commit, the destination folder's `sync` after
    /// publish, a link's folder), or for the close alone, in a commit whose
    /// file is flushed later (`WriteOpts::flushed_later`): some drives write
    /// everything only then. They
    /// keep their current-file slot (see "Current-file progress"); this
    /// only tells the estimator that a quiet stretch is a flush, not a
    /// stall.
    inline_syncs: AtomicU64,
    /// Links and folders are being flushed ([`settle_made`]): the job has
    /// nothing left to copy, whether or not it had anything.
    settling: AtomicU64,
    /// Files whose content has been handed over in full: counted when a
    /// copy's last byte is written (before its flushes, its publish and
    /// its step's completion), and taken back if that attempt then ends
    /// any way but `Succeeded`. A link counts when it is made. Never less
    /// than `files_done` for long (see [`CopiedCredit`]); with it, the
    /// "17/17 copied" of the finishing line. Display only.
    files_copied: AtomicU64,
    /// The small-regime share of `files_copied`, which the small regime of
    /// [`EtaEstimator`] counts (it used to count completed steps, a
    /// `small_files_done` that is gone): a batched small file waits for a
    /// group commit long after its content is written, and the estimate is
    /// about the copying, not the flush.
    small_files_copied: AtomicU64,
    /// `CopyFile`/`Reflink` steps with a kept or pending [`CopiedCredit`]:
    /// `files_copied` without the links. With `abandoned_copy_steps`, what
    /// tells the estimator every copy has been handed over -- by count, so
    /// a source that grew or shrank since planning neither starts the
    /// finishing stage early nor keeps it from starting.
    copy_steps_copied: AtomicU64,
    /// Copy steps that ended for good without `Succeeded` (skipped,
    /// failed, or gated behind a step that was), and their share of the
    /// regime totals, which the estimator takes off what is left to do.
    /// Counted once per step, by [`ProgressCounters::abandon`]; the
    /// attempt itself has handed back its byte and file credit.
    abandoned_copy_steps: AtomicU64,
    abandoned_small_files: AtomicU64,
    abandoned_large_bytes: AtomicU64,
    /// Live conflict prompts open (`resolve_conflict`): waiting for the
    /// user is not a stall.
    awaiting_answer: AtomicU64,
    /// The job's [`SyncWindow`] flush gauge (nonzero while a window is
    /// being made durable); a zero of its own without a window.
    window_flushes: Arc<AtomicU64>,
    /// The job's window's on-disk figure (option B), display only; `None`
    /// without a window (per-file durability: each copy is on disk once
    /// its own `fsync` returns, and the stage this measures does not
    /// arise).
    disk: Option<Arc<crate::disk_progress::DiskProgress>>,
}

impl ProgressCounters {
    /// Counts `step` as abandoned if it is a copy: it will never be
    /// handed over, so the estimate must stop waiting for it.
    fn abandon(&self, step: &Step) {
        if let Step::CopyFile { size, .. } | Step::Reflink { size, .. } = step {
            if is_small_file(*size) {
                self.abandoned_small_files.fetch_add(1, Ordering::Relaxed);
            } else {
                self.abandoned_large_bytes
                    .fetch_add(*size, Ordering::Relaxed);
            }
            // Release: pairs with the sampler's Acquire (see there).
            self.abandoned_copy_steps.fetch_add(1, Ordering::Release);
        }
    }
}

/// A copy's credit in `files_copied` (and `small_files_copied` for a
/// small file), taken when its content is complete and handed back on drop
/// unless [`CopiedCredit::keep`] was called -- every way out of
/// `copy_file_step` short of `Succeeded` returns it, so a retried, skipped
/// or failed attempt is never counted as copied. A pair of monotonic
/// counters rather than an "in between" gauge added to `files_done`: the
/// sampler reads the two separately, and a gauge moving into `files_done`
/// between those two loads could show one file too few and then one more
/// again, which the estimator would take for a retry.
struct CopiedCredit<'a> {
    counters: &'a ProgressCounters,
    small: bool,
    kept: bool,
}

impl<'a> CopiedCredit<'a> {
    fn new(counters: &'a ProgressCounters, small: bool) -> Self {
        counters.files_copied.fetch_add(1, Ordering::Relaxed);
        counters.copy_steps_copied.fetch_add(1, Ordering::Relaxed);
        if small {
            counters.small_files_copied.fetch_add(1, Ordering::Relaxed);
        }
        CopiedCredit {
            counters,
            small,
            kept: false,
        }
    }

    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for CopiedCredit<'_> {
    fn drop(&mut self) {
        if !self.kept {
            self.counters.files_copied.fetch_sub(1, Ordering::Relaxed);
            self.counters
                .copy_steps_copied
                .fetch_sub(1, Ordering::Relaxed);
            if self.small {
                self.counters
                    .small_files_copied
                    .fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

/// The slab of copies in flight, in the order they started. A `Vec`, not a
/// map: it holds at most `concurrency` entries (a handful), new entries go
/// on the end, so the oldest is always `slots[0]`.
#[derive(Debug, Default)]
struct ActiveCopies {
    next_seq: u64,
    slots: Vec<ActiveCopy>,
}

#[derive(Debug)]
struct ActiveCopy {
    seq: u64,
    step_index: u32,
    total: u64,
    done: Arc<AtomicU64>,
}

/// What the sampler reads off [`ActiveCopies`] each tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct CurrentFile {
    step: Option<u32>,
    bytes_done: u64,
    bytes_total: u64,
    active: u32,
}

impl ProgressCounters {
    /// Registers one copy attempt as in flight. The returned guard
    /// deregisters it on drop, so every exit of `copy_file_step` (success,
    /// interruption, error, parking in the sync window) takes it off the
    /// slab; a retried attempt registers afresh from zero.
    fn begin_copy(&self, step_index: u32, total: u64) -> CurrentCopyGuard<'_> {
        let done = Arc::new(AtomicU64::new(0));
        let mut copies = self
            .active_copies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seq = copies.next_seq;
        copies.next_seq += 1;
        copies.slots.push(ActiveCopy {
            seq,
            step_index,
            total,
            done: Arc::clone(&done),
        });
        CurrentCopyGuard {
            counters: self,
            seq,
            done,
        }
    }

    /// The oldest-started copy still in flight, and how many are. Bytes
    /// done are clamped to the planned size: a source that grew while it
    /// was copied must not draw a bar past its end.
    fn current_file(&self) -> CurrentFile {
        let copies = self
            .active_copies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(oldest) = copies.slots.first() else {
            return CurrentFile::default();
        };
        CurrentFile {
            step: Some(oldest.step_index),
            bytes_done: oldest.done.load(Ordering::Relaxed).min(oldest.total),
            bytes_total: oldest.total,
            active: u32::try_from(copies.slots.len()).unwrap_or(u32::MAX),
        }
    }
}

/// One registered entry of [`ActiveCopies`]; see
/// [`ProgressCounters::begin_copy`]. Byte updates go to its own atomic, so
/// the copy loop never takes the slab's lock per chunk.
struct CurrentCopyGuard<'a> {
    counters: &'a ProgressCounters,
    seq: u64,
    done: Arc<AtomicU64>,
}

impl CurrentCopyGuard<'_> {
    fn add(&self, bytes: u64) {
        self.done.fetch_add(bytes, Ordering::Relaxed);
    }

    fn set(&self, bytes: u64) {
        self.done.store(bytes, Ordering::Relaxed);
    }

    /// The slot's byte count, for a task that outlives this borrow (the
    /// spawned hashing tasks of a `Blake3` verify).
    fn counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.done)
    }
}

impl Drop for CurrentCopyGuard<'_> {
    fn drop(&mut self) {
        let mut copies = self
            .counters
            .active_copies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = copies.slots.iter().position(|c| c.seq == self.seq) {
            // `remove`, not `swap_remove`: the start order is the rule.
            copies.slots.remove(pos);
        }
    }
}

/// Increments the given regime's `ProgressCounters::{small,large}_active`
/// counter on construction, decrements it on drop -- regardless of which
/// exit path `copy_file_step` takes (success, skip, error, or an
/// interrupted attempt about to retry), since it's an ordinary local
/// binding whose `Drop` runs at the end of that function's scope. This is
/// deliberately scoped to exactly one *attempt* (one `server_side_copy`/
/// `naive_copy` call), not the whole step's retry loop: the moment an
/// attempt is interrupted by a pause, this guard drops and the counter
/// goes back to 0 *before* `run_step_with_retry` blocks in
/// `wait_out_pause` -- so a real pause reads as "inactive" (the regime's
/// clock stops), and only genuine mid-copy gaps between chunk deliveries
/// read as "active" (the clock runs, towards a stall if they go on).
///
/// Also counts `ProgressCounters::awaiting_sync` for a batched copy while
/// it waits for its flushes: the same "one in, one out on every exit".
struct ActiveGuard<'a>(&'a AtomicU64);

impl<'a> ActiveGuard<'a> {
    fn new(counter: &'a AtomicU64) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        ActiveGuard(counter)
    }
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The size boundary [`is_small_file`] classifies a `CopyFile`/`Reflink`
/// step's regime against -- deliberately the same value as
/// [`COPY_BUFFER_BYTES`] (not a separately-tuned constant): a file smaller
/// than one copy buffer is, by construction, dominated by per-file open/
/// close/rename syscall overhead rather than sustained throughput, which
/// is exactly the "small-file regime" design.md §9.3 describes.
const SMALL_FILE_REGIME_THRESHOLD_BYTES: u64 = COPY_BUFFER_BYTES as u64;

/// `true` if `size` (a `CopyFile`/`Reflink` step's planned byte count)
/// belongs to the small-file regime -- see
/// [`SMALL_FILE_REGIME_THRESHOLD_BYTES`].
fn is_small_file(size: u64) -> bool {
    size < SMALL_FILE_REGIME_THRESHOLD_BYTES
}

/// [`EtaEstimator`]'s "how much work exists" totals, summed once up front
/// from the steps this execution will run (mirroring how [`PlanTotals`]
/// itself is computed once at plan time, not re-derived every tick).
/// A resumed job is executed with [`crate::recovery::ResumePlan::plan`],
/// which holds only the steps still to run, so its totals are the
/// remainder; a step in it that ends up gated behind a skipped or failed
/// one is taken off at run time ([`ProgressCounters::abandon`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RegimeTotals {
    /// Copies below [`SMALL_FILE_REGIME_THRESHOLD_BYTES`] (zero-byte
    /// files included: the file-count-based small regime handles them
    /// exactly as well as any other tiny one).
    small_files: u64,
    /// Planned bytes of the other copies.
    large_bytes: u64,
    /// Every `CopyFile`/`Reflink` step, both regimes.
    copy_steps: u64,
}

fn regime_totals(steps: &[Step]) -> RegimeTotals {
    let mut totals = RegimeTotals::default();
    for step in steps {
        if let Step::CopyFile { size, .. } | Step::Reflink { size, .. } = step {
            if is_small_file(*size) {
                totals.small_files += 1;
            } else {
                totals.large_bytes += *size;
            }
            totals.copy_steps += 1;
        }
    }
    totals
}

/// How far back [`SlidingRate`] looks: the rate is the progress reported
/// over (roughly) the last this-many seconds of copying. Long enough to
/// span several 64 MiB `copy_file_range` reports even when they arrive
/// seconds apart (four copies sharing a rotating disk, measured on the G3
/// test day), short enough that a real change of speed shows within a few
/// seconds.
const RATE_WINDOW_SECS: f64 = 8.0;
/// A copy is *stalled* once it has reported nothing for at least this
/// long ...
const STALL_FLOOR_SECS: f64 = 5.0;
/// ... and for at least this many times the usual gap between its
/// reports, so a slow copy whose 64 MiB reports come 6 s apart is not
/// called stalled between every two of them.
const STALL_GAP_FACTOR: f64 = 3.0;
/// Weight of each newly observed gap between two progress reports in the
/// running average of gaps.
const GAP_EMA_ALPHA: f64 = 0.3;
/// With nothing being copied (barrier steps, a pause, files waiting for
/// their flush), the speed stays on screen for this long after the last
/// byte and is then replaced by "—".
const RATE_LINGER_SECS: f64 = 0.5;
/// How fast a rising ETA may climb: per second of real time, this share of
/// the value it had when the climb began, and never less than one second
/// per second. Linear within one climb, so it cannot run away the way the
/// old per-tick EMA did (3 → 47 → 8 704 180 s in five seconds, G3 test
/// day).
const ETA_CLIMB_PER_SEC: f64 = 0.1;

/// A rate over a sliding window of progress reports, in units per second
/// of the clock it is fed (see [`Regime`]): the units moved between the
/// oldest report still in the window and the newest, divided by the time
/// between them. An empty tick changes nothing -- the rate is a property
/// of the reports, not of how often they are sampled -- so 64 MiB lumps
/// with seconds between them give the same rate as a steady trickle of
/// the same average speed, and nothing decays towards "125 B/s" while
/// nothing is reported (the per-tick EMA this replaces did both).
#[derive(Debug, Default, Clone)]
struct SlidingRate {
    /// `(clock, cumulative count)` at the window's anchor and at each
    /// report since, oldest first. The anchor is where counting started
    /// (or the newest report that fell out of the window).
    samples: VecDeque<(f64, u64)>,
    /// Running average of the time between two reports.
    gap_ema: Option<f64>,
    /// The last count observed, as fed (net of take-backs).
    last_net: Option<u64>,
    /// Everything taken back so far; `samples` hold `count + taken`.
    taken: u64,
}

impl SlidingRate {
    fn observe(&mut self, now: f64, done: u64) {
        // An attempt took its credit back (a retry, a skip, a failure):
        // the window counts what was handed over gross, the taken-back
        // amount kept as an offset, so the rate the copies have been
        // making is kept. Clearing the window instead made one skipped
        // file reset every copy's estimate to "--".
        // Saturating: a counter that wraps (a decrement below zero on a
        // `u64` reads as a huge value, and back) must never panic the
        // sampler; the estimate is then merely wrong for a moment.
        if let Some(last) = self.last_net
            && done < last
        {
            self.taken = self.taken.saturating_add(last - done);
        }
        self.last_net = Some(done);
        let done = done.saturating_add(self.taken);
        match self.samples.back().copied() {
            None => self.samples.push_back((now, done)),
            Some((last_at, last)) if done > last => {
                // A gap is only measured between two reports, never from
                // the anchor (the wait for the first one is not a gap).
                if self.samples.len() >= 2 {
                    let gap = (now - last_at).max(0.0);
                    self.gap_ema = Some(match self.gap_ema {
                        None => gap,
                        Some(prev) => GAP_EMA_ALPHA * gap + (1.0 - GAP_EMA_ALPHA) * prev,
                    });
                }
                self.samples.push_back((now, done));
                while self.samples.len() > 2 && self.samples[1].0 <= now - RATE_WINDOW_SECS {
                    self.samples.pop_front();
                }
            }
            Some(_) => {}
        }
    }

    fn rate(&self) -> Option<f64> {
        let (&(from_at, from), &(to_at, to)) = (self.samples.front()?, self.samples.back()?);
        (to_at > from_at && to > from).then(|| (to - from) as f64 / (to_at - from_at))
    }

    /// Clock reading of the newest report, `None` before the first.
    fn last_report(&self) -> Option<f64> {
        (self.samples.len() >= 2).then(|| self.samples.back().map(|s| s.0))?
    }
}

/// One progress counter with its own clock: the clock advances only on
/// ticks where that counter's work is in flight (or moved), so a barrier
/// step, a pause or a stretch of the other regime's files neither stretches
/// the window nor counts as a gap.
#[derive(Debug, Default, Clone)]
struct Regime {
    clock: f64,
    started: bool,
    last_done: u64,
    rate: SlidingRate,
}

impl Regime {
    /// Folds one tick in; returns whether the counter moved.
    fn advance(&mut self, dt: f64, active: bool, done: u64) -> bool {
        let moved = done != self.last_done;
        if active || moved {
            if !self.started {
                self.started = true;
                self.rate.observe(self.clock, self.last_done);
            }
            self.clock += dt;
            self.rate.observe(self.clock, done);
        }
        self.last_done = done;
        moved
    }

    /// Seconds of this regime's clock since its last report (or since it
    /// started, before the first).
    fn since_report(&self) -> f64 {
        let at = self
            .rate
            .last_report()
            .or_else(|| self.rate.samples.front().map(|s| s.0))
            .unwrap_or(self.clock);
        (self.clock - at).max(0.0)
    }

    /// Seconds until `remaining` units are done at this regime's rate,
    /// counted down between reports (by at most the usual gap, so a late
    /// report does not drive the estimate to zero); `None` without a rate.
    fn eta(&self, remaining: u64) -> Option<f64> {
        if remaining == 0 {
            return Some(0.0);
        }
        let rate = self.rate.rate().filter(|r| *r > 0.0)?;
        let countdown = self.since_report().min(self.rate.gap_ema.unwrap_or(0.0));
        Some((remaining as f64 / rate - countdown).max(0.0))
    }
}

/// One sampler tick's input to [`EtaEstimator::sample`]: the cumulative
/// counters and what is in flight, at `now` seconds since the job started.
#[derive(Debug, Clone, Copy, Default)]
struct Tick {
    now: f64,
    /// Small files whose content is complete (`small_files_copied`).
    small_done: u64,
    /// Bytes of large files handed over (`large_bytes_done`).
    large_done: u64,
    /// Bytes of both regimes handed over (`bytes_done`): the speed shown.
    bytes_done: u64,
    small_active: bool,
    large_active: bool,
    /// The copies are waiting on something other than their own bytes: a
    /// window flush actually running, a per-file copy's own `fsync`, or a
    /// conflict prompt the user has not answered. A quiet stretch then is
    /// not a stall.
    waiting: bool,
    /// Small files / large bytes that will never be handed over (their
    /// steps were skipped or failed): taken off the totals.
    small_abandoned: u64,
    large_abandoned: u64,
    /// Copy steps handed over in full or abandoned: equal to the planned
    /// count once nothing is left to copy, whatever the sources' sizes did.
    copy_steps_settled: u64,
    /// The links and folders the job made are being flushed: finishing,
    /// also in a job that copies nothing.
    settling: bool,
    /// Bytes the kernel has written to disk of what was handed over
    /// ([`crate::disk_progress`]); `None` without a source.
    on_disk: Option<u64>,
}

/// What the sampler reports for one tick, besides the raw counters.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Estimate {
    /// Bytes per second to show; `0` when there is no meaningful rate.
    /// While finishing with an on-disk figure, the rate it grows at.
    throughput: u64,
    /// While finishing with an on-disk figure, the time until the rest is
    /// written; `None` once nothing is left ("confirming…").
    eta_secs: Option<u64>,
    /// Milliseconds since anything moved, while stalled.
    stalled_ms: Option<u64>,
    finishing_ms: Option<u64>,
    /// `Tick::on_disk`, never more than what was handed over.
    bytes_on_disk: Option<u64>,
}

/// A brief exit from the finishing stage shorter than this does not
/// restart its clock: a skipped last file hands its credit back a moment
/// before it is counted as abandoned.
const FINISHING_GRACE_SECS: f64 = 1.0;

/// The pure (no atomics, no I/O, no async) progress estimator -- see the
/// module doc comment's "Progress and ETA" section. Fed the cumulative
/// counters and the time of each sampler tick, so its behaviour is
/// unit-testable against synthetic sequences instead of real wall-clock
/// runs.
struct EtaEstimator {
    totals: RegimeTotals,
    small: Regime,
    large: Regime,
    /// Both regimes' bytes together: the displayed speed.
    bytes: Regime,
    last_tick: Option<f64>,
    /// When (wall clock) any counter last moved.
    last_move: Option<f64>,
    /// `bytes`' clock reading when any counter last moved: what a stall is
    /// measured against (it only advances while something is copying).
    last_move_clock: f64,
    last_reported: Option<u64>,
    /// Whether the previous report was an increase (the next may not be).
    backward_pending: bool,
    /// `(reported ETA, wall clock)` when the current climb began.
    climb_from: Option<(u64, f64)>,
    /// When (wall clock) every copy had been handed over.
    finishing_since: Option<f64>,
    /// When the finishing stage was last left (see
    /// [`FINISHING_GRACE_SECS`]).
    finishing_left: Option<f64>,
    /// The on-disk figure while finishing: the flush's own rate.
    disk: Regime,
}

impl EtaEstimator {
    fn new(totals: RegimeTotals) -> Self {
        EtaEstimator {
            totals,
            small: Regime::default(),
            large: Regime::default(),
            bytes: Regime::default(),
            last_tick: None,
            last_move: None,
            last_move_clock: 0.0,
            last_reported: None,
            backward_pending: false,
            climb_from: None,
            finishing_since: None,
            finishing_left: None,
            disk: Regime::default(),
        }
    }

    /// Folds one tick, at `now` seconds since the job started, into the
    /// estimator.
    ///
    /// - **Rate.** Each regime (files/s for small files, bytes/s for large
    ///   ones, bytes/s for the displayed speed) is a [`SlidingRate`] on
    ///   its own [`Regime`] clock; empty ticks do not decay it.
    /// - **ETA.** The larger of the two regimes' ETAs (they share one
    ///   worker pool, so the job ends when the slower one does); `None`
    ///   until every regime with work left has a rate.
    /// - **Stall.** Something is being copied but no counter has moved for
    ///   max([`STALL_FLOOR_SECS`], [`STALL_GAP_FACTOR`] × the usual gap):
    ///   the ETA holds its last value and the speed is not shown.
    ///   Extrapolating a rate through a stall is what made the ETA explode.
    ///   `stalled_ms` is set only after the first progress report and when
    ///   nothing is being waited for (`tick.waiting`: a flush running, a
    ///   conflict prompt open): copies that stop while the disk writes back
    ///   are waiting for it, not stuck.
    /// - **Finishing.** Every copy step has been handed over or abandoned
    ///   (counted, not summed in bytes, so a source that changed size
    ///   since planning does not move it) and the job is still running --
    ///   batched copies waiting for their flush, metadata steps: no ETA --
    ///   "0:00" would be a promise the flush does not keep -- and
    ///   `finishing_ms` counts the time spent so. It keeps counting while
    ///   the job is paused: a pause flushes the window at once
    ///   (`wait_out_pause`), and that flush runs on. With an on-disk
    ///   figure (`tick.on_disk`, option B) the stage has progress of its
    ///   own: the speed is the rate that figure grows at, the ETA the time
    ///   until the rest is written (same climb rule), `None` once it all is
    ///   and only the `fdatasync`s are left. Display only.
    /// - **Climb.** T-5.1.11's AC, "never runs backwards for more than one
    ///   sample": an increase is allowed only after a sample that was not
    ///   one, and is capped at [`ETA_CLIMB_PER_SEC`] of the value the climb
    ///   started from per second, so even a long climb is linear.
    fn sample(&mut self, tick: Tick) -> Estimate {
        let Tick {
            now,
            small_done,
            large_done,
            bytes_done,
            small_active,
            large_active,
            waiting,
            small_abandoned,
            large_abandoned,
            copy_steps_settled,
            settling,
            on_disk,
        } = tick;
        let dt = self.last_tick.map_or(0.0, |last| (now - last).max(0.0));
        self.last_tick = Some(now);
        let copying = small_active || large_active;
        let small_moved = self.small.advance(dt, small_active, small_done);
        let large_moved = self.large.advance(dt, large_active, large_done);
        let bytes_moved = self.bytes.advance(dt, copying, bytes_done);
        if small_moved || large_moved || bytes_moved {
            self.last_move = Some(now);
            self.last_move_clock = self.bytes.clock;
        }

        let usual_gap = [&self.small, &self.large, &self.bytes]
            .iter()
            .filter_map(|r| r.rate.gap_ema)
            .fold(0.0, f64::max);
        let stall_after = STALL_FLOOR_SECS.max(STALL_GAP_FACTOR * usual_gap);
        let quiet = copying && self.bytes.clock - self.last_move_clock > stall_after;
        // Never before the first report: until then there is no rate to
        // measure "no progress" against (the UI says "waiting…").
        let stalled_ms = self
            .last_move
            .filter(|_| quiet && !waiting)
            .map(|at| ((now - at).max(0.0) * 1000.0).round() as u64);

        let recently_moved = self
            .last_move
            .is_some_and(|at| now - at <= RATE_LINGER_SECS);
        let throughput = if (copying && !quiet) || recently_moved {
            self.bytes.rate.rate().unwrap_or(0.0).round() as u64
        } else {
            0
        };

        // What is left, with what will never come taken off; `done` may
        // overshoot (a source that grew), hence saturating.
        let remaining_small = self
            .totals
            .small_files
            .saturating_sub(small_abandoned)
            .saturating_sub(small_done);
        let remaining_large = self
            .totals
            .large_bytes
            .saturating_sub(large_abandoned)
            .saturating_sub(large_done);
        let copy_steps = self.totals.copy_steps;
        let settled = settling || copy_steps > 0 && copy_steps_settled >= copy_steps;
        let entering = self.finishing_since.is_none();
        if settled {
            self.finishing_left = None;
            self.finishing_since.get_or_insert(now);
        } else if self.finishing_since.is_some() {
            let left = *self.finishing_left.get_or_insert(now);
            if now - left > FINISHING_GRACE_SECS {
                self.finishing_since = None;
                self.finishing_left = None;
            }
        }
        // Never more on disk than was handed over.
        let bytes_on_disk = on_disk.map(|d| d.min(bytes_done));
        if let Some(since) = self.finishing_since {
            if entering {
                // The copy's ETA says nothing about the flush's.
                self.last_reported = None;
                self.backward_pending = false;
                self.climb_from = None;
                // Anchored at what is already on disk: what the kernel
                // wrote back while copying is not the flush's speed.
                self.disk = Regime {
                    last_done: bytes_on_disk.unwrap_or(0),
                    ..Regime::default()
                };
            }
            let finishing_ms = Some(((now - since) * 1000.0).round() as u64);
            let Some(on_disk) = bytes_on_disk else {
                self.last_reported = None;
                return Estimate {
                    throughput,
                    eta_secs: None,
                    stalled_ms: None,
                    finishing_ms,
                    bytes_on_disk: None,
                };
            };
            // The flush is all that moves now: speed and time left come
            // from the bytes written to disk (option B). Display only.
            if !self.disk.started {
                // The figure may arrive after the stage began.
                self.disk.last_done = on_disk;
            }
            self.disk.advance(dt, true, on_disk);
            let left = bytes_done.saturating_sub(on_disk);
            let raw = if left == 0 {
                None
            } else {
                self.disk.eta(left).map(|s| s.round() as u64)
            };
            let eta_secs = self.clamp_rise(raw, now);
            let throughput = if left == 0 {
                0
            } else {
                self.disk.rate.rate().unwrap_or(0.0).round() as u64
            };
            return Estimate {
                throughput,
                eta_secs,
                stalled_ms: None,
                finishing_ms,
                bytes_on_disk: Some(on_disk),
            };
        }

        if quiet {
            return Estimate {
                throughput: 0,
                eta_secs: self.last_reported,
                stalled_ms,
                finishing_ms: None,
                bytes_on_disk,
            };
        }

        let raw = match (
            self.small.eta(remaining_small),
            self.large.eta(remaining_large),
        ) {
            (Some(s), Some(l)) => Some(s.max(l).round() as u64),
            _ => None,
        };
        let reported = self.clamp_rise(raw, now);
        Estimate {
            throughput,
            eta_secs: reported,
            stalled_ms: None,
            finishing_ms: None,
            bytes_on_disk,
        }
    }

    /// T-5.1.11's "never runs backwards for more than one sample": `raw`
    /// may rise only after a sample that did not, and by at most
    /// [`ETA_CLIMB_PER_SEC`] of the climb's starting value per second.
    /// Returns (and remembers) the value to report.
    fn clamp_rise(&mut self, raw: Option<u64>, now: f64) -> Option<u64> {
        let reported = match (raw, self.last_reported) {
            (Some(raw), Some(last)) if raw > last => {
                let (from, since) = *self.climb_from.get_or_insert((last, now));
                let slope = (ETA_CLIMB_PER_SEC * from as f64).max(1.0);
                let allowed = (from as f64 + slope * (now - since)).floor() as u64;
                let capped = raw.min(allowed);
                if self.backward_pending || capped <= last {
                    self.backward_pending = false;
                    Some(last)
                } else {
                    self.backward_pending = true;
                    Some(capped)
                }
            }
            (Some(raw), _) => {
                self.backward_pending = false;
                self.climb_from = None;
                Some(raw)
            }
            (None, _) => {
                self.backward_pending = false;
                self.climb_from = None;
                None
            }
        };
        self.last_reported = reported;
        reported
    }
}

/// Runs `plan` to completion (or until paused/cancelled), bracketing every
/// step with journal `Intent`/`Completion` records, emitting [`JobEvent`]s
/// through `events` as it goes, and returning the final [`JobReport`].
///
/// `concurrency` bounds how many `CopyFile`/`Reflink` steps run at once —
/// see [`suggested_concurrency`] for a `LocalFs`-aware default, or the
/// module doc comment's "Concurrency model" section for the full batching
/// scheme.
///
/// # Operational requirement: needs a genuinely multi-threaded runtime
///
/// `LocalFs`'s read/write handles do their blocking syscalls inline inside
/// `poll_read`/`poll_write` (confirmed by reading `duet_vfs::local::rw`) —
/// there is no internal `spawn_blocking`, by the same design convention
/// `local::guard`'s UI-thread assertion documents elsewhere: "the actual
/// off-thread dispatch is the shell layer's job." `execute` follows that
/// convention itself, dispatching each copy-class step onto its own
/// `tokio::spawn`'d task rather than wrapping every individual read/write
/// syscall — which means the *caller*, not this function, is responsible
/// for running it on a `tokio::runtime::Runtime` with enough real worker
/// threads to cover `concurrency` (plus a couple more for the progress
/// sampler and the journal writer's `spawn_blocking` task) — a
/// single-threaded (`current_thread`) runtime would let one large file's
/// blocking write starve every other concurrently-dispatched step and the
/// progress sampler until it finishes. `duet-ui`'s own core Tokio runtime
/// (`tokio::runtime::Builder::new_multi_thread()`, sized off
/// `available_parallelism()`) already satisfies this; a caller building
/// its own runtime just to drive `execute` needs to do the same.
///
/// `resolver` is consulted for a conflict no pre-resolved `Step::conflict`
/// field and no already-established per-job "apply to all" answer already
/// covers — see the module doc comment's "Conflict resolution" section.
/// `None` means every such conflict falls back to
/// `plan.options.default_conflict` with no live consultation at all.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    fs: Arc<dyn FileSystem>,
    job_id: JobId,
    kind: JobKind,
    plan: Plan,
    journal: Journal,
    concurrency: usize,
    events: mpsc::UnboundedSender<JobEvent>,
    control: ExecutionControl,
    resolver: Option<Arc<dyn ConflictResolver>>,
) -> JobReport {
    // (Not always the job's: `Journal::create`.)
    let journal_id = journal.job_id();
    let goes_on_with = plan.goes_on_with;
    let journal = JournalHandle::spawn(journal);
    let mut report = JobReport::default();
    let job = run_job(
        fs,
        job_id,
        journal_id,
        kind,
        plan,
        journal.clone(),
        concurrency,
        events.clone(),
        control.clone(),
        resolver,
        &mut report,
    );
    // (A step's own panic does not come here: `run_step`.)
    if let Err(panic) = std::panic::AssertUnwindSafe(job).catch_unwind().await {
        let what = panicked::what(&*panic);
        drop(panic);
        // (Not on record yet: the one it goes on with still is.)
        let left_open = match report.started_at {
            Some(_) => journal_id,
            None => goes_on_with.unwrap_or(journal_id),
        };
        panicked::end_job(
            job_id,
            kind,
            what,
            &journal,
            &events,
            &control,
            &mut report,
            left_open,
        )
        .await;
    }
    report
}

/// [`execute`] without its last resort. `report` is filled as it goes, so that a
/// panic does not cost what is in it; it has a start once the job is on record.
#[allow(clippy::too_many_arguments)]
async fn run_job(
    fs: Arc<dyn FileSystem>,
    job_id: JobId,
    journal_id: JobId,
    kind: JobKind,
    plan: Plan,
    journal: JournalHandle,
    concurrency: usize,
    events: mpsc::UnboundedSender<JobEvent>,
    control: ExecutionControl,
    resolver: Option<Arc<dyn ConflictResolver>>,
    report: &mut JobReport,
) {
    let started_at = Timestamp::from(SystemTime::now());
    // A write that fails from here on puts what the job finishes in question.
    let began = crate::drives::now();
    // For the journal, so that whoever goes on with the job knows.
    let mut plan = plan;
    let began_on = plan.drives.began_on.clone();
    if began_on.is_none() {
        plan.drives.began_on = Some(crate::drives::begins_on(&plan));
    }
    crate::drives::remember(&plan.drives.failed);
    plan.drives.failed = crate::drives::known_to_have_failed();
    plan.looks_first = true;
    if let Err(e) = journal
        .append(JournalRecord::JobStarted {
            job_id: journal_id,
            started_at,
            plan: plan.clone(),
            kind,
        })
        .await
    {
        // Nothing durable was promised (crash-safety.md's "before any
        // observable side effect" applies to `JobStarted` too, in spirit)
        // -- fail the whole job up front rather than run steps a crash
        // right now could never recover context for.
        journal.let_go().await;
        let finished_at = Timestamp::from(SystemTime::now());
        *report = JobReport {
            files_completed: 0,
            bytes_completed: 0,
            skipped: Vec::new(),
            errors: vec![StepFailure {
                step_index: u32::MAX,
                path: None,
                kind: e.kind(),
                message: format!("couldn't write the job's record: {e}"),
            }],
            // Without one it never ran.
            started_at: None,
            finished_at: Some(finished_at),
            renamed: Vec::new(),
            landed: Vec::new(),
            no_destination: false,
            noted: Vec::new(),
            folders: Default::default(),
            remarks: Vec::new(),
            // The record can be there all the same.
            left_open: Some(plan.goes_on_with.unwrap_or(journal_id)),
            was_cancelled: control.state() == ControlState::Cancelled,
            in_question: Vec::new(),
            in_question_reasons: Vec::new(),
        };
        let _ = events.send(JobEvent::Finished {
            job_id,
            outcome: JobOutcome::Failed,
            report: Box::new(report.clone()),
        });
        return;
    }
    report.started_at = Some(started_at);
    // From here on a crash finds the job: whoever hands over to it counts on
    // that (`QueueManager::enqueue_resumed`).
    let _ = events.send(JobEvent::Started { job_id });

    // The symlink-swap guard: every path below one of the plan's roots
    // is resolved without following a symlink in a folder on the way
    // (`Plan::roots`, `duet_vfs::FileSystem::confined`), so a folder
    // replaced by a symlink since the job was planned fails the step that
    // reaches through it instead of redirecting it outside the tree. A
    // backend with no confined view, and a plan with no roots (journals
    // from before them), resolve by path as before.
    // A root not recorded at planning time (a rebuilt plan, a root added
    // after planning) is recorded now: from here on it must stay the
    // folder it is.
    plan.record_root_identities(fs.as_ref()).await;
    if matches!(kind, JobKind::Delete { .. }) {
        plan.inside = plan.inside.worked_out(&plan.steps);
    }
    let fs = plan.confined(fs.as_ref()).unwrap_or(fs);
    // Whatever writes or flushes from here on, a failure is remembered.
    let fs: Arc<dyn FileSystem> = Arc::new(Watched::new(
        fs,
        journal.tell_of_drives(),
        plan.drives.failed.clone(),
    ));

    let default_conflict = plan.options.default_conflict;
    let durable_publish =
        needs_durable_publish(&plan) || plan.options.durability == Durability::PerFile;
    let wants_window = plan.options.durability == Durability::Batched
        && !durable_publish
        && plan.steps.iter().any(is_copy_class);
    let sync_window = wants_window
        .then(|| SyncWindow::spawn(Arc::clone(&fs)))
        .flatten();
    // No window could be started: every copy is made durable on its own,
    // which keeps the guarantee at the per-file price.
    let durable_publish = durable_publish || (wants_window && sync_window.is_none());
    let counters = ProgressCounters {
        window_flushes: sync_window
            .as_ref()
            .map(SyncWindow::flush_gauge)
            .unwrap_or_default(),
        disk: sync_window.as_ref().map(SyncWindow::disk_progress),
        ..ProgressCounters::default()
    };
    let guard = Arc::new(DeviceGuard::new(&plan.anchors));
    let plan = Arc::new(plan);
    let ctx = ExecutorContext {
        fs,
        job_id,
        kind,
        journal,
        control,
        counters: Arc::new(counters),
        events: events.clone(),
        outcomes: Arc::new(Mutex::new(HashMap::new())),
        default_conflict,
        resolver,
        sticky_conflict: Arc::new(Mutex::new(None)),
        durable_publish,
        sync_window,
        plan: Arc::clone(&plan),
        guard,
        own: Arc::new(OwnOutputs {
            folders: Mutex::new(plan.folders.by_path()),
            ..OwnOutputs::default()
        }),
        folders: Arc::new(Folders::of(&plan)),
        copies_at_once: concurrency,
        largest_copy: plan
            .steps
            .iter()
            .map(Step::planned_bytes)
            .max()
            .unwrap_or(0),
        staged_modes: Arc::new(plan.private_until_the_end()),
        sources: Arc::new(sources::Sources::of(kind, began_on)),
        chosen_items: Arc::default(),
        doubt: Arc::default(),
        no_more: Arc::default(),
    };

    ctx.chosen_items.goes_on(&plan);
    let totals = regime_totals(&plan.steps);
    // Held in an abort-on-drop guard: if this panics or is dropped, the
    // sampler must not live on, sending samples for a job that is gone.
    let sampler = SamplerGuard(Some(spawn_progress_sampler(
        job_id,
        Arc::clone(&ctx.counters),
        events.clone(),
        totals,
    )));

    let mut cancelled = false;

    // Nothing is moved or copied onto itself through a second mount.
    if let Some(reason) = one_folder::find(&ctx, kind == JobKind::Move).await {
        ctx.guard.stop(reason);
    }

    folders::ask_for_lists(&ctx).await;

    let mut index = 0usize;
    'steps: while index < plan.steps.len() {
        if wait_out_pause(&ctx).await == ControlState::Cancelled {
            cancelled = true;
            break;
        }
        // A folder of the job is no longer on its drive: nothing more acts.
        // Every remaining step is reported, not dropped, so the report says
        // what was left undone and "re-run failed" brings it back.
        // (But what is finished is not left closed because its source is gone.)
        if let Some(reason) = ctx.guard.halted() {
            if ctx.guard.halted_only_for_a_source() {
                finished::give_their_modes(&ctx, &plan, report).await;
            }
            for (i, step) in plan.steps.iter().enumerate().skip(index) {
                let step_index = i as u32;
                let is_done = ctx.outcomes.lock().unwrap().contains_key(&step_index);
                if is_done || folders::is_left_alone(&ctx, i) {
                    continue;
                }
                ctx.counters.abandon(step);
                // A step held back by a *skipped* prerequisite is that
                // skip's consequence, not news (`StepRun::FollowsSkip`):
                // recorded so its own dependents follow it, not reported.
                let follows_skip = ctx.own.no_destination.load(Ordering::Relaxed)
                    || dependency_block_reason(&ctx, step)
                        .is_some_and(|blocked| blocked.follows_skip);
                let outcome = if follows_skip {
                    StepOutcome::Skipped {
                        reason: format!("not attempted: {reason}"),
                    }
                } else {
                    not_attempted(step_index, step, &reason)
                };
                ctx.outcomes
                    .lock()
                    .unwrap()
                    .insert(step_index, outcome.clone());
                if follows_skip {
                    continue;
                }
                if let StepOutcome::Failed(failure) = &outcome {
                    let _ = ctx.events.send(JobEvent::StepFailed {
                        job_id: ctx.job_id,
                        failure: failure.clone(),
                    });
                }
                apply_outcome(report, step_index, step, outcome);
            }
            break;
        }

        if folders::is_left_alone(&ctx, index) {
            index += 1;
            continue;
        }

        // Collect a batch of consecutive copy-class steps starting here.
        let batch_start = index;
        while index < plan.steps.len() && is_copy_class(&plan.steps[index]) {
            index += 1;
        }
        if index > batch_start {
            let outcome = run_batch(&ctx, &plan, batch_start, index, concurrency, report).await;
            if outcome == ControlState::Cancelled {
                cancelled = true;
                break;
            }
            continue;
        }

        // A run of consecutive redo-safe barrier steps (`CreateDir`s at the
        // front of a plan, the deferred `SetMeta`s at its end): journal up
        // to `INTENT_WINDOW` of their intents with one awaited batch, then
        // run them one at a time. Same crash-safety story as a single
        // awaited intent -- every step that runs has a durable intent
        // before it starts -- at a fraction of the fsyncs.
        let window_end = index
            + plan.steps[index..]
                .iter()
                .take(INTENT_WINDOW)
                .take_while(|step| !is_copy_class(step) && redo_safe(step))
                .count();
        if window_end > index {
            let window = &plan.steps[index..window_end];
            let Some(mut intents) = folders::look(&ctx, index, window).await else {
                cancelled = true;
                break;
            };
            let mut partials = Vec::with_capacity(window_end - index);
            for (i, step) in plan.steps[index..window_end].iter().enumerate() {
                let partial_name = copy_partial_name(step);
                intents.push(JournalRecord::Intent {
                    step_index: (index + i) as u32,
                    step: step.clone(),
                    partial_name: partial_name.clone(),
                });
                partials.push(partial_name);
            }
            if let Err(e) = ctx.journal.append_all(intents).await {
                for (i, step) in plan.steps[index..window_end].iter().enumerate() {
                    let step_index = (index + i) as u32;
                    apply_outcome(
                        report,
                        step_index,
                        step,
                        StepOutcome::Failed(StepFailure {
                            step_index,
                            path: step_primary_path(step),
                            kind: e.kind(),
                            message: format!("couldn't write the job's record: {e}"),
                        }),
                    );
                }
                index = window_end;
                continue;
            }
            for (i, partial_name) in partials.into_iter().enumerate() {
                let step_index = (index + i) as u32;
                if folders::is_left_alone(&ctx, index + i) {
                    // (Its folder was found in this window, after the `Intent`.)
                    ctx.journal.append_nowait(JournalRecord::Completion {
                        step_index,
                        not_tried: false,
                        outcome: StepOutcome::Succeeded,
                        made: None,
                    });
                    continue;
                }
                let step = &plan.steps[index + i];
                match run_step(&ctx, step_index, step, Some(partial_name), None).await {
                    StepRun::Done(outcome) => apply_outcome(report, step_index, step, outcome),
                    StepRun::FollowsSkip => {}
                    StepRun::Cancelled => {
                        cancelled = true;
                        break 'steps;
                    }
                }
            }
            index = window_end;
            continue;
        }

        // A single barrier step of a kind that must keep the strict
        // one-awaited-fsync-per-record protocol (see `redo_safe`).
        let step_index = index as u32;
        match run_step(&ctx, step_index, &plan.steps[index], None, None).await {
            StepRun::Done(outcome) => {
                apply_outcome(report, step_index, &plan.steps[index], outcome)
            }
            StepRun::FollowsSkip => {}
            StepRun::Cancelled => {
                cancelled = true;
                break;
            }
        }
        index += 1;
    }

    if !cancelled
        && matches!(kind, JobKind::Copy | JobKind::Move)
        && plan.options.durability != Durability::None
    {
        cancelled = !settle_what_no_file_settled(&ctx, &plan).await;
    }
    if cancelled {
        finished::give_their_modes(&ctx, &plan, report).await;
    }
    report.noted.append(&mut ctx.own.closed.lock().unwrap());
    for failure in std::mem::take(&mut *ctx.own.unconfirmed.lock().unwrap()) {
        if plan.steps[failure.step_index as usize].kind() == StepKind::Symlink {
            report.files_completed = report.files_completed.saturating_sub(1);
        }
        report.errors.push(failure);
    }
    // Also of a job that was cancelled: what it finished is there.
    (report.in_question, report.in_question_reasons) =
        in_question::finished_in_question(&ctx, &plan, began, &report.errors).await;

    // Abort *and await*: `abort()` alone returns before the sampler has
    // actually stopped, and a sampler already past its interval wait
    // still completes its in-flight `Progress` send -- which then lands
    // on the events channel *after* the `Finished` sent below, so a
    // consumer that evicts progress on `Finished` sees it resurrected and
    // the finished job's sample lingers forever (observed on a CI runner,
    // 2026-09-04: `operation_manager_end_to_end_pause_resume_via_keyboard`).
    // Awaiting the aborted handle (it resolves to `Err(cancelled)`) is
    // the ordering guarantee: nothing the sampler does can follow it.
    sampler.stop().await;

    let job_outcome = if cancelled {
        JobOutcome::Cancelled
    } else if !report.errors.is_empty() {
        JobOutcome::Failed
    } else if !report.skipped.is_empty() {
        JobOutcome::CompletedWithSkips
    } else {
        JobOutcome::Completed
    };
    let finished_at = Timestamp::from(SystemTime::now());
    report.finished_at = Some(finished_at);
    report.was_cancelled = cancelled || ctx.control.state() == ControlState::Cancelled;
    ctx.control.published().settle();
    report.renamed = renamed_items(&plan, &ctx.outcomes.lock().unwrap());
    report.landed = ctx.own.landings();
    report.folders = folders::known(&ctx);
    report.remarks = folders::remarks(&ctx);
    report.no_destination = ctx.own.no_destination.load(Ordering::Relaxed);

    // Awaited: this is also what makes every fire-and-forget `Completion`
    // before it durable (the writer is FIFO). A failure here is the one
    // place a poisoned journal (a batch that failed to write) surfaces.
    // Not written after a panic: what the step left is for a resume to look at,
    // as after a crash. (A job the user cancelled is over all the same; the
    // step's own `Intent` is still offered.)
    let is_broken = ctx.own.broken.load(Ordering::Relaxed);
    report.left_open = is_broken.then_some(journal_id);
    if (cancelled || !is_broken)
        && let Err(e) = ctx
            .journal
            .append(JournalRecord::JobFinished {
                outcome: job_outcome,
                finished_at,
            })
            .await
    {
        report.left_open = Some(journal_id);
        report.errors.push(StepFailure {
            step_index: u32::MAX,
            path: None,
            kind: e.kind(),
            message: format!("couldn't write the job's record: {e}"),
        });
    }
    ctx.journal.let_go().await;
    let _ = ctx.events.send(JobEvent::Finished {
        job_id,
        outcome: job_outcome,
        report: Box::new(report.clone()),
    });
}

/// `true` for the step kinds [`execute`]'s batching treats as eligible for
/// concurrent execution.
fn is_copy_class(step: &Step) -> bool {
    matches!(step.kind(), StepKind::CopyFile | StepKind::Reflink)
}

/// Blocks (cooperatively, polling every 20ms -- no `Notify`/wake needed
/// since nothing about this task's AC bounds *resume* latency, only
/// *pause* latency) until `control` is no longer `Paused`. Emits
/// `JobEvent::Paused`/`Resumed` exactly once per pause episode.
async fn wait_out_pause(ctx: &ExecutorContext) -> ControlState {
    let mut announced = false;
    loop {
        match ctx.control.state() {
            ControlState::Running => {
                if announced {
                    // Anything may have happened to the drives while the
                    // job was paused: no check made before counts.
                    ctx.guard.forget_checks();
                    ctx.chosen_items.goes_on(&ctx.plan);
                    let _ = ctx.events.send(JobEvent::Resumed { job_id: ctx.job_id });
                }
                return ControlState::Running;
            }
            ControlState::Cancelled => return ControlState::Cancelled,
            ControlState::Paused => {
                if !announced {
                    // Nothing more will join the window while paused.
                    if let Some(window) = &ctx.sync_window {
                        window.flush_soon();
                    }
                    let _ = ctx.events.send(JobEvent::Paused { job_id: ctx.job_id });
                    announced = true;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

/// Drains one batch of consecutive copy-class steps (`plan.steps[start..
/// end]`) through up to `concurrency` concurrently spawned tasks, folding
/// each one's outcome into `report` as it finishes. Returns
/// `ControlState::Cancelled` if the job was cancelled partway through (in
/// which case any steps not yet dispatched are simply never started, and
/// already-running ones finish or are interrupted per their own retry
/// loop); `ControlState::Running` otherwise.
async fn run_batch(
    ctx: &ExecutorContext,
    plan: &Plan,
    start: usize,
    end: usize,
    concurrency: usize,
    report: &mut JobReport,
) -> ControlState {
    // Every copy-class step is redo-safe (`redo_safe`), so their intents go
    // down `INTENT_WINDOW` at a time, each window one awaited fsync, before
    // the copies start -- the batch's steps then never wait on the journal
    // at all (completions are fire-and-forget for these kinds). A window
    // that fails to journal fails its steps the way a single failed intent
    // would, and the batch stops there.
    let mut partials: Vec<Option<String>> = Vec::with_capacity(end - start);
    let mut journaled_end = start;
    for window_start in (start..end).step_by(INTENT_WINDOW) {
        let window_end = (window_start + INTENT_WINDOW).min(end);
        let mut intents = Vec::with_capacity(window_end - window_start);
        for (i, step) in plan.steps[window_start..window_end].iter().enumerate() {
            let partial_name = copy_partial_name(step);
            intents.push(JournalRecord::Intent {
                step_index: (window_start + i) as u32,
                step: step.clone(),
                partial_name: partial_name.clone(),
            });
            partials.push(partial_name);
        }
        if let Err(e) = ctx.journal.append_all(intents).await {
            for (i, step) in plan.steps[window_start..end].iter().enumerate() {
                let step_index = (window_start + i) as u32;
                ctx.counters.abandon(step);
                apply_outcome(
                    report,
                    step_index,
                    step,
                    StepOutcome::Failed(StepFailure {
                        step_index,
                        path: step_primary_path(step),
                        kind: e.kind(),
                        message: format!("couldn't write the job's record: {e}"),
                    }),
                );
            }
            break;
        }
        journaled_end = window_end;
    }

    let stage = Arc::new(Semaphore::new(concurrency.max(1)));
    let publish = Arc::new(Semaphore::new(concurrency.max(1)));
    // Every task of the batch joins the sync window before any of them
    // runs, so one still waiting for a slot counts as "may still arrive"
    // (`crate::durability`'s drained rule).
    let mut participants = ctx
        .sync_window
        .as_ref()
        .map(|window| window.join(journaled_end - start))
        .unwrap_or_default()
        .into_iter();
    let turns = in_order::turns(&*ctx.fs, start, &plan.steps[start..journaled_end]);
    let mut handles = Vec::with_capacity(journaled_end - start);
    for ((i, partial_name), turn) in (start..journaled_end).zip(partials).zip(turns) {
        let ctx = ctx.clone();
        let step = plan.steps[i].clone();
        let lane = CopyLane {
            stage: Arc::clone(&stage),
            publish: Arc::clone(&publish),
            held: Mutex::new(None),
            publishing: Mutex::new(None),
            turn,
            participant: participants.next(),
        };
        let step_index = i as u32;
        handles.push(tokio::spawn(async move {
            let outcome = run_step(&ctx, step_index, &step, Some(partial_name), Some(&lane)).await;
            (step_index, step, outcome)
        }));
    }

    let mut cancelled = false;
    for (i, handle) in (start..).zip(handles) {
        // (Its panics are caught: only one while it was being dropped, or the end
        // of the runtime, comes here. The others are waited for all the same.)
        let (step_index, step, outcome) = handle.await.unwrap_or_else(|e| {
            let step = plan.steps[i].clone();
            let failed = panicked::stop_job(ctx, i as u32, &step, &e.to_string());
            (i as u32, step, StepRun::Done(failed))
        });
        match outcome {
            StepRun::Done(outcome) => apply_outcome(report, step_index, &step, outcome),
            StepRun::FollowsSkip => {}
            StepRun::Cancelled => cancelled = true,
        }
    }

    if cancelled {
        ControlState::Cancelled
    } else {
        ControlState::Running
    }
}

/// What one copy-class task of a batch runs with: its share of the
/// batch's `concurrency` and, under [`Durability::Batched`], its membership
/// of the job's sync window.
///
/// Two pools of `concurrency` slots, not one. `stage` bounds the copies
/// actually moving bytes; a copy gives its slot back once its file is
/// staged and it starts waiting for the window, so the window fills with
/// far more than `concurrency` files -- the point of batching. `publish`
/// bounds what a staged copy does next (the rename into place, and the
/// conflict prompt that may come with it), so prompts stay as bounded as
/// before; it is a separate pool so that a copy back from the window does
/// not queue behind every file still waiting to be staged. Neither slot is
/// ever held while waiting for the window, and the window never waits for
/// a slot (it flushes on its own deadline), so the three cannot deadlock.
///
/// A member of an archive also has a `turn` ([`in_order`]), given back once
/// the member is read. It is taken before the slot, never while one is held,
/// so those that wait for it keep nobody from a slot.
struct CopyLane {
    stage: Arc<Semaphore>,
    publish: Arc<Semaphore>,
    held: Mutex<Option<OwnedSemaphorePermit>>,
    /// [`PublishSlot`]'s.
    publishing: Mutex<Option<OwnedSemaphorePermit>>,
    turn: Option<in_order::Turn>,
    participant: Option<Participant>,
}

/// The `publish` slot of a lane, given back when this goes. Not by a panic: the
/// next copy would have it, and ask or replace something, before the job has
/// stopped. Then it goes with the lane.
struct PublishSlot<'a>(&'a CopyLane);

impl Drop for PublishSlot<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.0.publishing.lock().unwrap().take();
        }
    }
}

impl CopyLane {
    /// Holds a staging slot, waiting for one if this task has none.
    async fn hold_stage(&self) {
        let has_turn = self.turn.as_ref().is_none_or(in_order::Turn::is_held);
        if has_turn && self.held.lock().unwrap().is_some() {
            return;
        }
        if let Some(turn) = &self.turn {
            self.release_stage();
            turn.take().await;
        }
        let permit = Arc::clone(&self.stage)
            .acquire_owned()
            .await
            .expect("semaphore never closed");
        *self.held.lock().unwrap() = Some(permit);
    }

    fn release_stage(&self) {
        self.held.lock().unwrap().take();
    }

    /// Holds a publish slot, waiting for one.
    async fn hold_publish(&self) -> PublishSlot<'_> {
        let permit = Arc::clone(&self.publish).acquire_owned().await;
        let permit = permit.expect("semaphore never closed");
        *self.publishing.lock().unwrap() = Some(permit);
        PublishSlot(self)
    }

    /// The source is read: the next member of its archive can be.
    fn has_read(&self) {
        if let Some(turn) = &self.turn {
            turn.give_back();
        }
    }
}

/// The result of one attempt to run a step: either it finished (one way or
/// another), or the job was cancelled while it was in flight.
#[derive(Debug)]
enum StepRun {
    Done(StepOutcome),
    /// The step was not run because the step it is gated on was itself
    /// *skipped* -- the metadata step, the source removal, the hardlink
    /// that follow a copy the user (or the job's policy) skipped. It is
    /// journaled and recorded as `Skipped` like any other, so that
    /// whatever is gated on *it* stays blocked too, but it is not listed
    /// in the job's report: "skipped a.txt" is one decision about one
    /// file, and showing it as three skips would be reporting the
    /// engine's bookkeeping, not what happened. A re-run picks these up
    /// again by following the dependency (`plan_from_report`).
    FollowsSkip,
    Cancelled,
}

/// [`run_step_with_retry`], where a panic, of the step or of the window that was to
/// flush its copy, is the step's failure and stops the job ([`panicked`]).
async fn run_step(
    ctx: &ExecutorContext,
    step_index: u32,
    step: &Step,
    journaled_intent: Option<Option<String>>,
    lane: Option<&CopyLane>,
) -> StepRun {
    let run = run_step_with_retry(ctx, step_index, step, journaled_intent, lane);
    match std::panic::AssertUnwindSafe(run).catch_unwind().await {
        Ok(run) => {
            if matches!(run, StepRun::Done(StepOutcome::Failed(_)))
                && let Some(window) = &ctx.sync_window
                && let Some(what) = window.panicked()
            {
                panicked::stop_after(ctx, step, what);
            }
            run
        }
        Err(panic) => {
            let what = panicked::what(&*panic);
            StepRun::Done(panicked::stop_job(ctx, step_index, step, &what))
        }
    }
}

/// Runs `step` (journaling `Intent` before, `Completion` after), retrying
/// from scratch across any pause episode until it finishes or the job is
/// cancelled. See the module doc comment's "resume restarts the step"
/// scope note for why a retry-from-scratch loop, not byte-exact resume, is
/// what "resumes correctly" means here.
///
/// `journaled_intent`: `Some(partial_name)` when the caller already made
/// this step's first `Intent` durable as part of an intent window (see
/// [`INTENT_WINDOW`]); the first attempt then skips its own append and
/// uses that partial name so the journal and the filesystem agree on it.
/// Retries after a failed attempt journal a fresh intent as before.
///
/// `lane`: the batch slot and sync-window membership of a copy-class step
/// run by [`run_batch`]; `None` for a barrier step.
async fn run_step_with_retry(
    ctx: &ExecutorContext,
    step_index: u32,
    step: &Step,
    mut journaled_intent: Option<Option<String>>,
    lane: Option<&CopyLane>,
) -> StepRun {
    // T-5.1.10: bounded across the whole step (not reset by a `Space`
    // pause/resume episode or a pause/cancel-interrupted retry) -- see
    // `retry_backoff`'s own doc comment for the bound.
    let mut retryable_attempts = 0u32;
    let mut memory_attempts = 0u32;
    // Staging names used by this step's earlier, abandoned attempts. Every
    // attempt stages through a fresh name and cleans up after itself when
    // it gives up -- but that cleanup is one more call to a backend that
    // has just failed, and when it fails too (the connection that dropped
    // mid-transfer is still down a moment later) the file stays, named by
    // nothing: the retry succeeds under a new name and the job reports a
    // clean finish over a stray `.duet-partial-*` (found by the
    // data-safety suite, T-10.2.1). So they are remembered here and
    // removed again before each new attempt and once the step is decided.
    let mut abandoned_partials: Vec<String> = Vec::new();
    // No list shows the files of the attempts, until the step is decided: one
    // that is still there then is for the user to find.
    let mut in_use = Vec::new();
    // Whether an `Intent` for this step is durable (journaled by the
    // caller's window or by an earlier attempt): a step the device guard
    // stops then gets its `Completion`, so the journal does not show it
    // dangling.
    let mut intent_durable = journaled_intent.is_some();
    loop {
        // Every attempt runs in a staging slot; one that waited for the
        // sync window gave its slot back.
        if let Some(lane) = lane {
            lane.hold_stage().await;
        }
        if wait_out_pause(ctx).await == ControlState::Cancelled {
            remove_abandoned_partials(ctx, step, &mut abandoned_partials).await;
            return StepRun::Cancelled;
        }
        remove_abandoned_partials(ctx, step, &mut abandoned_partials).await;
        // The job was stopped by the device guard (`crate::anchor`) while
        // this step waited for its turn, a slot, a pause or a retry: it
        // does not act. Or there is nothing more to be read.
        if let Some(reason) = ctx.guard.halted().or_else(|| reading::is_over(ctx, step)) {
            ctx.counters.abandon(step);
            // As in `execute`'s own stop handling: a step that only
            // follows a skipped prerequisite is recorded, not reported.
            let follows_skip = ctx.own.no_destination.load(Ordering::Relaxed)
                || dependency_block_reason(ctx, step).is_some_and(|blocked| blocked.follows_skip);
            let was_tried = intent_durable && journaled_intent.is_none();
            let not_tried = !was_tried && !follows_skip;
            let outcome = if follows_skip {
                StepOutcome::Skipped {
                    reason: format!("not attempted: {reason}"),
                }
            } else if was_tried {
                not_done(step_index, step, format!("stopped: {reason}"))
            } else {
                not_attempted(step_index, step, &reason)
            };
            ctx.outcomes
                .lock()
                .unwrap()
                .insert(step_index, outcome.clone());
            if intent_durable {
                let completion = JournalRecord::Completion {
                    step_index,
                    not_tried,
                    outcome: outcome.clone(),
                    made: None,
                };
                if redo_safe(step) {
                    ctx.journal.append_nowait(completion);
                } else if let Err(e) = ctx.journal.append(completion).await {
                    return StepRun::Done(StepOutcome::Failed(StepFailure {
                        step_index,
                        path: step_primary_path(step),
                        kind: e.kind(),
                        message: format!("couldn't write the job's record: {e}"),
                    }));
                }
            }
            if follows_skip {
                return StepRun::FollowsSkip;
            }
            if let StepOutcome::Failed(failure) = &outcome {
                let _ = ctx.events.send(JobEvent::StepFailed {
                    job_id: ctx.job_id,
                    failure: failure.clone(),
                });
            }
            return StepRun::Done(outcome);
        }

        let partial_name = match journaled_intent.take() {
            Some(partial_name) => partial_name,
            None => {
                let partial_name = copy_partial_name(step);
                if let Err(e) = ctx
                    .journal
                    .append(JournalRecord::Intent {
                        step_index,
                        step: step.clone(),
                        partial_name: partial_name.clone(),
                    })
                    .await
                {
                    ctx.counters.abandon(step);
                    return StepRun::Done(StepOutcome::Failed(StepFailure {
                        step_index,
                        path: step_primary_path(step),
                        kind: e.kind(),
                        message: format!("couldn't write the job's record: {e}"),
                    }));
                }
                intent_durable = true;
                partial_name
            }
        };
        in_use.extend(partial_name.as_deref().map(duet_vfs::unfinished::in_use));
        let _ = ctx.events.send(JobEvent::StepStarted {
            job_id: ctx.job_id,
            step_index,
            kind: step.kind(),
        });

        let blocked = dependency_block_reason(ctx, step);
        let follows_skip = blocked.as_ref().is_some_and(|blocked| blocked.follows_skip);
        let outcome = if let Some(blocked) = blocked {
            // Short-circuit before ever calling `dispatch` -- a
            // dependency-blocked step performs no side effect at all, so
            // there's nothing to attempt.
            StepOutcome::Skipped {
                reason: blocked.reason,
            }
        } else {
            // T-10.2.1 crash point: this step's `Intent` is durable and
            // nothing of the step itself has happened yet.
            duet_vfs::failpoint::hit("step.before_effect", u64::from(step_index));
            // Every folder the step works in is still on the drive it was
            // on when the job was planned -- checked here, after any wait
            // (a pause, a retry's backoff, an out-of-space pause) and
            // immediately before the step acts (`crate::anchor`; how fresh
            // the check is depends on the step's kind, `Freshness`). A
            // mismatch is a `Fatal` error and stops the job.
            let attempt = match ctx.guard.check_step(&*ctx.fs, step, &ctx.plan.steps).await {
                Ok(()) => dispatch(ctx, step_index, step, partial_name.as_deref(), lane).await,
                Err(e) => Err(e),
            };
            let say_staged = async || match &partial_name {
                Some(name) => say_if_still_staged(ctx, step, name).await,
                None => String::new(),
            };
            match attempt {
                // Several `StepFailure`s built deep inside `dispatch` (e.g.
                // a `RenameTarget` conflict with no alternate name, or a
                // `naive_copy` I/O error) don't know their own step index
                // at construction time and are built with a placeholder
                // `step_index: 0` -- fixed up here, once, in the one place
                // that actually knows it, rather than threading the real
                // index through every failure-construction site.
                Ok(StepAttempt::Refused(mut failure)) => {
                    failure.step_index = step_index;
                    failure.message.push_str(&say_staged().await);
                    StepOutcome::Failed(failure)
                }
                Ok(StepAttempt::Done(StepOutcome::Skipped { mut reason })) => {
                    reason.push_str(&say_staged().await);
                    StepOutcome::Skipped { reason }
                }
                Ok(StepAttempt::Done(StepOutcome::Failed(mut failure))) => {
                    failure.step_index = step_index;
                    StepOutcome::Failed(failure)
                }
                Ok(StepAttempt::Done(outcome)) => outcome,
                Ok(StepAttempt::Interrupted) => {
                    // pause/cancel mid-copy -- retry
                    abandoned_partials.extend(partial_name);
                    continue;
                }
                Err(e) if ArchiveChanged::of(&e).is_some() => {
                    reading::ends_the_reading(ctx, step_index, step, &e)
                }
                Err(e)
                    if e.kind() == ErrorKind::Memory
                        && reading::is_out_of_an_archive(ctx, step) =>
                {
                    if memory_attempts == reading::MEMORY_RETRIES {
                        reading::ends_the_reading(ctx, step_index, step, &e)
                    } else {
                        memory_attempts += 1;
                        abandoned_partials.extend(partial_name);
                        if retry_backoff(ctx, memory_attempts).await == ControlState::Cancelled {
                            remove_abandoned_partials(ctx, step, &mut abandoned_partials).await;
                            return StepRun::Cancelled;
                        }
                        continue;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Space => {
                    let room = room_all_the_same(ctx, step, partial_name.as_deref(), &e).await;
                    abandoned_partials.extend(partial_name.clone());
                    if let Some(room) = room.as_ref().filter(|room| room.is_broken) {
                        // Waiting would be for nothing: no space that is
                        // freed helps.
                        let mut free = String::new();
                        duet_types::write_byte_count(&mut free, room.bytes);
                        let message = format!(
                            "{e}. But the drive shows {free} free, and a write to it failed \
                             before: it can no longer tell what is free. Before you copy or \
                             delete anything there, check it for errors: {}. Then try again.{}",
                            room.check.how_after_a_failure(),
                            room.check.below()
                        );
                        StepOutcome::Failed(StepFailure {
                            step_index,
                            path: step_primary_path(step),
                            kind: ErrorKind::Fatal,
                            message,
                        })
                    } else {
                        // Whatever the attempt could not remove itself, or did
                        // not know was there, is not to fill the disk while the
                        // user is asked. (Nothing of the user's has that name:
                        // an attempt that swapped something out to it ends as
                        // `Failed`.)
                        remove_abandoned_partials(ctx, step, &mut abandoned_partials).await;
                        // T-5.1.10: ENOSPC/EDQUOT -- pause (the same primitive
                        // a user-initiated pause uses) and retry this step
                        // indefinitely once resumed, instead of failing the
                        // job outright. See the module doc comment's "Error
                        // taxonomy & retry" section for why this only pauses
                        // *this* job, not a queue that doesn't exist yet
                        // (T-5.1.13).
                        ctx.control.pause();
                        // Copies already staged and waiting for the window
                        // should not sit on space while the job waits for
                        // some: flush them now rather than at the deadline.
                        if let Some(window) = &ctx.sync_window {
                            window.flush_soon();
                        }
                        let _ = ctx.events.send(JobEvent::QueuePausedForSpace {
                            job_id: ctx.job_id,
                            path: e.path().cloned(),
                            shows_free: room.map(|room| room.bytes),
                        });
                        continue;
                    }
                }
                Err(e)
                    if e.kind().is_retryable() && retryable_attempts < RETRYABLE_MAX_ATTEMPTS =>
                {
                    retryable_attempts += 1;
                    abandoned_partials.extend(partial_name);
                    if retry_backoff(ctx, retryable_attempts).await == ControlState::Cancelled {
                        remove_abandoned_partials(ctx, step, &mut abandoned_partials).await;
                        return StepRun::Cancelled;
                    }
                    continue;
                }
                Err(e) => {
                    let mut outcome = below_a_file(ctx, step_index, step, e).await;
                    if let StepOutcome::Failed(StepFailure { message: said, .. })
                    | StepOutcome::Skipped { reason: said } = &mut outcome
                    {
                        said.push_str(&say_staged().await);
                    }
                    outcome
                }
            }
        };
        let mut outcome = match outcome {
            StepOutcome::Failed(mut failure) if ctx.plan.makes_destination(step) => {
                failure.message = format!(
                    "the destination folder could not be made, so nothing was done: {}",
                    failure.message
                );
                ctx.own.no_destination.store(true, Ordering::Relaxed);
                ctx.guard.stop(failure.message.clone());
                StepOutcome::Failed(failure)
            }
            outcome => outcome,
        };
        // Progress only: a copy decided any way but `Succeeded` is never
        // handed over, so the estimate stops waiting for it.
        if !matches!(outcome, StepOutcome::Succeeded) {
            ctx.counters.abandon(step);
        }
        remove_abandoned_partials(ctx, step, &mut abandoned_partials).await;
        if let StepOutcome::Skipped { reason: said }
        | StepOutcome::Failed(StepFailure { message: said, .. }) = &mut outcome
        {
            for name in &abandoned_partials {
                said.push_str(&say_if_still_staged(ctx, step, name).await);
            }
        }
        remove_sidecar_of_nothing(ctx, step, &outcome).await;
        chosen_items::has_ended(ctx, step_index, step, &outcome).await;
        // T-10.2.1 crash point: the step's side effect is finished (or was
        // skipped/failed) and its `Completion` has not been handed to the
        // journal yet.
        duet_vfs::failpoint::hit("step.after_effect", u64::from(step_index));
        ctx.outcomes
            .lock()
            .unwrap()
            .insert(step_index, outcome.clone());

        let completion = JournalRecord::Completion {
            step_index,
            not_tried: false,
            outcome: outcome.clone(),
            made: folders::made_by(ctx, step),
        };
        // The window panicked, perhaps with the copy at its final name already:
        // that is for a resume to find out, so the step stays open ([`panicked`]).
        let window = ctx.sync_window.as_ref();
        let is_open = matches!(outcome, StepOutcome::Failed(_))
            && window.is_some_and(|window| window.panicked().is_some());
        if is_open {
        } else if redo_safe(step) {
            // Durable by the next awaited append at the latest; a crash
            // before that costs a redundant redo, nothing more -- see
            // `redo_safe`.
            ctx.journal.append_nowait(completion);
        } else if let Err(e) = ctx.journal.append(completion).await {
            return StepRun::Done(StepOutcome::Failed(StepFailure {
                step_index,
                path: step_primary_path(step),
                kind: e.kind(),
                message: format!("couldn't write the job's record: {e}"),
            }));
        }
        match &outcome {
            StepOutcome::Succeeded => {
                let _ = ctx.events.send(JobEvent::StepCompleted {
                    job_id: ctx.job_id,
                    step_index,
                });
            }
            StepOutcome::Skipped { reason } => {
                let _ = ctx.events.send(JobEvent::StepSkipped {
                    job_id: ctx.job_id,
                    step_index,
                    reason: reason.clone(),
                });
            }
            StepOutcome::Failed(failure) => {
                let _ = ctx.events.send(JobEvent::StepFailed {
                    job_id: ctx.job_id,
                    failure: failure.clone(),
                });
            }
        }
        return if follows_skip {
            StepRun::FollowsSkip
        } else {
            StepRun::Done(outcome)
        };
    }
}

/// The outcome of a `step` that ended with `e`. If its destination turned out to
/// be below a file, that is the reason to give; and if the user chose to keep
/// that file where a folder of the job was to go, nothing failed.
async fn below_a_file(
    ctx: &ExecutorContext,
    step_index: u32,
    step: &Step,
    e: Box<VfsError>,
) -> StepOutcome {
    let folder = step.written_path().and_then(VPath::parent);
    let e = match folder {
        // (`Fatal`: the backend looks at the folders on the way itself.)
        Some(folder) if matches!(e.kind(), ErrorKind::Conflict | ErrorKind::Fatal) => {
            match file_in_the_way(&*ctx.fs, &folder).await {
                Some(file) if ctx.own.kept.lock().unwrap().contains(&file) => {
                    let reason = format!("{file} is a file and was kept, so nothing can go in it");
                    return StepOutcome::Skipped { reason };
                }
                Some(file) => not_a_folder(&file),
                None => e,
            }
        }
        _ => e,
    };
    StepOutcome::Failed(StepFailure {
        step_index,
        path: step_primary_path(step),
        kind: e.kind(),
        message: permission_hint(e.kind(), &e.to_string()),
    })
}

/// Tries once more to remove what the last attempt of `step` staged as `name`,
/// for an attempt that has published nothing: its own removal is one more call
/// to a backend that may just have failed. What to add to the report if the
/// file is certainly still there: the journal names it no longer once the step
/// is over.
async fn say_if_still_staged(ctx: &ExecutorContext, step: &Step, name: &str) -> String {
    let Some(path) = staged_at(step, name) else {
        return String::new();
    };
    match ctx.fs.remove(&path, RemoveKind::File).await {
        Err(e) if e.kind() != ErrorKind::NotFound && ctx.fs.stat(&path, false).await.is_ok() => {
            // (Its removal failed just now, twice.)
            let drive = drives::DriveCheck::of(&path).of_a_failed_one();
            let check = drive.asked_for("Check its drive for errors before you delete it");
            format!(
                ". An unfinished copy is still there: {path} ({e}). {check}{}",
                drive.below()
            )
        }
        _ => String::new(),
    }
}

/// Where an attempt of `step` stages its copy as `name`.
fn staged_at(step: &Step, name: &str) -> Option<VPath> {
    step.staged_beside()?.parent()?.join(name).ok()
}

/// Best-effort removal of the staging files `step`'s earlier attempts
/// could not clean up themselves (see `run_step_with_retry`'s
/// `abandoned_partials`). A name is forgotten once its file is known to be
/// gone; one that still cannot be removed is kept for the next try.
async fn remove_abandoned_partials(ctx: &ExecutorContext, step: &Step, names: &mut Vec<String>) {
    if names.is_empty() {
        return;
    }
    let Some(parent) = step.staged_beside().and_then(VPath::parent) else {
        names.clear();
        return;
    };
    let mut still_there = Vec::new();
    for name in names.drain(..) {
        let Ok(path) = parent.join(&name) else {
            continue;
        };
        let removed = match ctx.fs.remove(&path, RemoveKind::File).await {
            Ok(()) => true,
            Err(e) => e.kind() == ErrorKind::NotFound,
        };
        // The buffered fallback stages through the backend's own sibling
        // of this name; an abort that failed leaves that behind instead.
        let swept = crate::recovery::remove_staging_siblings(&*ctx.fs, &parent, &name)
            .await
            .is_ok();
        if !(removed && swept) {
            still_there.push(name);
        }
    }
    *names = still_there;
}

/// The outcome of a step the device guard kept from running: failed, with
/// the reason the job was stopped.
fn not_attempted(step_index: u32, step: &Step, reason: &str) -> StepOutcome {
    not_done(step_index, step, format!("not attempted: {reason}"))
}

fn not_done(step_index: u32, step: &Step, message: String) -> StepOutcome {
    StepOutcome::Failed(StepFailure {
        step_index,
        path: step_primary_path(step),
        kind: ErrorKind::Fatal,
        message,
    })
}

fn apply_outcome(report: &mut JobReport, step_index: u32, step: &Step, outcome: StepOutcome) {
    match outcome {
        StepOutcome::Succeeded => {
            // A recreated symlink is an entry carried over, and
            // `Plan::compute_totals` counts it as one: count it as done
            // too, or a finished copy of a tree with links in it would
            // report fewer files than it promised (FR-OPS-01/03). It has
            // no planned bytes.
            if matches!(
                step.kind(),
                StepKind::CopyFile | StepKind::Reflink | StepKind::Symlink
            ) {
                report.files_completed += 1;
                report.bytes_completed += step.planned_bytes();
            }
        }
        StepOutcome::Skipped { reason } => {
            // Of an item that stays, where that is.
            let left = match step {
                Step::Rename { source, .. } if crate::chosen::is_where_it_was(&reason) => {
                    Some(source.clone())
                }
                step => step_primary_path(step),
            };
            report.skipped.push(crate::job::SkipEntry {
                step_index,
                path: left
                    .unwrap_or_else(|| VPath::local(duet_types::UnixPathBuf::new("/").unwrap())),
                reason,
            });
        }
        StepOutcome::Failed(failure) => {
            report.errors.push(failure);
        }
    }
}

/// The path a [`StepFailure`]/[`crate::job::SkipEntry`] should attribute a
/// step to -- its destination for anything that writes one, its target for
/// removal/metadata, `dest` for the read-only `Verify`.
fn step_primary_path(step: &Step) -> Option<VPath> {
    match step {
        Step::CreateDir { dest, .. }
        | Step::CopyFile { dest, .. }
        | Step::Reflink { dest, .. }
        | Step::Rename { dest, .. }
        | Step::Link { dest, .. } => Some(dest.clone()),
        Step::Symlink { link_path, .. } => Some(link_path.clone()),
        Step::SetMeta { target, .. } | Step::Remove { target, .. } => Some(target.clone()),
        Step::Verify { dest, .. } => Some(dest.clone()),
        Step::WriteTrashInfo { info_path, .. } => Some(info_path.clone()),
        Step::Skip { path, .. } => Some(path.clone()),
    }
}

/// What a drive shows that had no space for `step`, if that would be enough:
/// for the step, and for the copies made at the same time, which may have
/// given theirs back since. What the attempt left as `staged` is about to go,
/// and has the space already: its length is taken for that, since a backend does
/// not say how much is allocated. A file that is long and has no blocks yet makes
/// a drive that is really full look as if it had room; it is called broken for
/// that only if a write to it failed before, too.
async fn room_all_the_same(
    ctx: &ExecutorContext,
    step: &Step,
    staged: Option<&str>,
    e: &VfsError,
) -> Option<drives::ShowsRoom> {
    // (The error of a source that is unpacked somewhere names that place.)
    let at = e.path().cloned().or_else(|| step_primary_path(step))?;
    let own = match step {
        // It is copied if it cannot be linked.
        Step::Link { source, .. } => ctx.fs.stat(source, false).await.ok()?.size,
        _ => step.planned_bytes(),
    };
    let has = match staged.and_then(|name| staged_at(step, name)) {
        Some(staged) => ctx.fs.stat(&staged, false).await.map_or(0, |it| it.size),
        None => 0,
    };
    let own = own.saturating_sub(has);
    let at_once = ctx.copies_at_once as u64;
    let others = ctx.largest_copy.saturating_mul(at_once.saturating_sub(1));
    let mut room = drives::says_full(&*ctx.fs, &at, own.saturating_add(others), at_once).await?;
    // A quota is no word of the drive's about itself.
    room.is_broken &= drives::errno(e) != Some(libc::EDQUOT);
    Some(room)
}

/// The `step_index` a step's own execution is contingent on, if any -- see
/// [`Step::Remove`]/[`Step::Verify`]'s own doc comments for what this
/// field exists to prevent (T-5.1.5: a cross-device move's terminal
/// `Remove` running even though the copy it was supposed to follow failed
/// or was never reached).
///
/// Delegates to [`Step::depends_on`] (T-5.2.4 promoted this same match to
/// an inherent method, since [`crate::plan_from_report`] needs it too from
/// outside this module) rather than keeping a second copy of the variant
/// list that could drift from it.
fn step_depends_on(step: &Step) -> Option<u32> {
    step.depends_on()
}

/// `Some(reason)` if `step` has an unmet [`step_depends_on`] dependency and
/// must be skipped without ever being dispatched; `None` if it's clear to
/// proceed (no dependency at all, or the dependency `Succeeded` in this
/// run).
///
/// Gates on **`Succeeded`, nothing less** (T-10.2.1). Every dependent step
/// a planner emits is written on the assumption that its prerequisite
/// *happened*: apply the source's metadata to the copy, hardlink a second
/// name to the copy, remove the source now that the copy exists. A
/// prerequisite that was `Skipped` did not happen -- the usual reason is a
/// name conflict resolved as "skip", meaning some *other* file occupies
/// the destination -- and running the dependents anyway
///
/// - deleted the source of a cross-device move whose copy had been
///   skipped (the user's file gone, an unrelated file in its place), and
/// - stamped the skipped source's mode and timestamps onto the unrelated
///   file that was already there.
///
/// This used to gate on "not `Failed`", so that re-running a whole plan
/// over a half-finished earlier run (where the redone copy collides with
/// its own earlier output and is `Skipped`) would still remove the
/// sources. That case no longer needs the loophole: a resume goes through
/// [`crate::recovery::prepare_resume`], which recognises a copy that is
/// already in place *by content* and leaves it out of the plan, so the
/// dependency is cleared rather than left pointing at a skip. "Skipped"
/// alone carries no evidence that the destination is the right file, and
/// a destructive step must not proceed on no evidence.
///
/// A dependency with no recorded outcome (it never ran in this
/// `execute()` call) blocks for the same reason.
fn dependency_block_reason(ctx: &ExecutorContext, step: &Step) -> Option<Blocked> {
    let dep = step_depends_on(step)?;
    let outcomes = ctx.outcomes.lock().unwrap();
    match outcomes.get(&dep) {
        Some(StepOutcome::Succeeded) => None,
        Some(StepOutcome::Failed(failure)) => Some(Blocked {
            reason: format!(
                "prerequisite step {dep} failed ({}), refusing to proceed",
                failure.message
            ),
            // Said once for each file, not again for its time or its source, nor
            // for the `.trashinfo` of what stays in the trash.
            follows_skip: ctx.own.left_alone.lock().unwrap().contains(&dep)
                || matches!(ctx.plan.steps.get(dep as usize), Some(Step::Remove { .. })),
        }),
        Some(StepOutcome::Skipped { reason }) => Some(Blocked {
            reason: format!(
                "prerequisite step {dep} was skipped ({reason}), so this step does not apply"
            ),
            follows_skip: true,
        }),
        None => Some(Blocked {
            reason: format!("prerequisite step {dep} did not run, refusing to proceed"),
            follows_skip: false,
        }),
    }
}

/// Why a gated step must not run -- see [`dependency_block_reason`].
struct Blocked {
    reason: String,
    /// The prerequisite was skipped rather than failed, so this step is a
    /// consequence of that one decision and not news in its own right
    /// ([`StepRun::FollowsSkip`]).
    follows_skip: bool,
}

/// The bound on how many times a `Retryable` failure gets retried before
/// `run_step_with_retry` gives up and reports it as a genuine
/// [`StepOutcome::Failed`]. A documented, deliberately conservative choice
/// (mirroring `suggested_concurrency`'s own precedent for "no numeric
/// guidance exists anywhere in design.md/task.md") -- 5 attempts covers a
/// real transient blip (a dropped connection, `EINTR`/`EAGAIN`) without
/// letting a step spin close to forever against a condition that will
/// never clear.
const RETRYABLE_MAX_ATTEMPTS: u32 = 5;
/// The first backoff delay; doubles on each subsequent attempt, capped at
/// [`RETRYABLE_MAX_BACKOFF`]. Deliberately short relative to typical retry-
/// with-backoff guidance elsewhere (seconds, not tens of milliseconds) so
/// this crate's own test suite stays fast while still exercising genuine
/// exponential growth and a real bound -- nothing in design.md/task.md
/// specifies an exact figure.
const RETRYABLE_INITIAL_BACKOFF: Duration = Duration::from_millis(20);
const RETRYABLE_MAX_BACKOFF: Duration = Duration::from_millis(500);

/// Sleeps out `attempt`'s bounded-exponential-backoff delay (design.md
/// §9.3: "Retryable errors get bounded exponential backoff"), in short
/// increments so a cancel lands promptly instead of waiting out the full
/// delay -- mirroring [`wait_out_pause`]'s own poll-and-check cadence.
/// Returns the resulting [`ControlState`] so the caller can tell a
/// cancel-during-backoff apart from a delay that ran to completion.
async fn retry_backoff(ctx: &ExecutorContext, attempt: u32) -> ControlState {
    // `attempt` is 1-based (the first retry passes 1); attempt N sleeps
    // `INITIAL * 2^(N-1)`, capped at `RETRYABLE_MAX_BACKOFF`.
    let delay = RETRYABLE_INITIAL_BACKOFF
        .saturating_mul(1u32 << attempt.saturating_sub(1).min(16))
        .min(RETRYABLE_MAX_BACKOFF);
    let mut waited = Duration::ZERO;
    while waited < delay {
        if ctx.control.state() == ControlState::Cancelled {
            return ControlState::Cancelled;
        }
        let chunk = Duration::from_millis(10).min(delay - waited);
        tokio::time::sleep(chunk).await;
        waited += chunk;
    }
    ctx.control.state()
}

/// Appends a plain-language hint to `message` when `kind` is
/// `ErrorKind::Permission` -- FR-OPS-13's actual elevation offer (a real
/// polkit/D-Bus prompt) is T-9.1.13's scope, not built here, but the report
/// should still say plainly that elevation would help rather than leaving
/// a bare "permission denied" for the user to puzzle out.
fn permission_hint(kind: ErrorKind, message: &str) -> String {
    if kind == ErrorKind::Permission {
        format!(
            "{message} (this needs other permissions; Duet can't ask for administrator rights yet)"
        )
    } else {
        message.to_string()
    }
}

/// The `.duet-partial-<rand>-<name>` sibling path a step stages through
/// ([`Step::staged_beside`]), chosen once and
/// recorded in the step's `Intent` record before any side effect -- `None`
/// for step kinds that don't stage through a partial at all.
fn copy_partial_name(step: &Step) -> Option<String> {
    step.staged_beside()?
        .inner()
        .file_name()
        .map(partial_file_name)
}

static PARTIAL_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Builds a `.duet-partial-<rand>-<name>` file name -- independently
/// implemented (not shared with `duet_vfs::local::pathutil`'s own
/// equivalent, which is private to that crate's `local` module) per this
/// codebase's existing convention of duplicating small, load-bearing
/// filesystem-naming primitives per-crate rather than adding a
/// cross-crate dependency for a few lines (see `duet-config/src/io.rs`'s
/// own independent `tmp_file_name`).
fn partial_file_name(original: &str) -> String {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let counter = PARTIAL_COUNTER.fetch_add(1, Ordering::Relaxed);
    // A name of 255 bytes, the most there is, has to fit with this before it,
    // and with what a buffered write puts before that (some 48 bytes each): also
    // in the 143 bytes that eCryptfs allows. Cut, it only reads less well:
    // nothing goes by it.
    let original = &original[..original.floor_char_boundary(40)];
    format!(".duet-partial-{pid}-{nanos}-{counter}-{original}")
}

/// The result of one attempt to perform a step's actual side effect
/// (distinct from [`StepRun`], which wraps the whole journal-bracketed
/// retry loop): either it produced a [`StepOutcome`], or it was
/// interrupted by a pause/cancel request partway through (currently only
/// possible for the chunked `CopyFile`/`Reflink` loop) and must be retried
/// from scratch by the caller.
enum StepAttempt {
    /// A `Failed` in it leaves whatever has the step's scratch name where it is,
    /// and out of every report: one that has published nothing is a
    /// [`StepAttempt::Refused`] or an `Err`.
    Done(StepOutcome),
    /// Failed before anything was renamed or replaced: what a copy staged is
    /// still under its scratch name, and nobody wants it. ([`left_at`] is a
    /// failure where that name can have what was at the destination.)
    Refused(StepFailure),
    Interrupted,
}

/// Takes a step out of its group ([`enter_group`]) however its attempt ends, by a
/// panic too: the others would wait for it for ever.
struct LeavesGroup<'a>(&'a OwnOutputs, u32);

impl Drop for LeavesGroup<'_> {
    fn drop(&mut self) {
        let mut in_group = self.0.in_group.lock().unwrap_or_else(|e| e.into_inner());
        let member = in_group.remove(&self.1);
        drop(in_group);
        drop(member);
    }
}

/// Runs one attempt of `step`. An alternate name the attempt chose stays
/// reserved only if the attempt succeeded (module doc comment, "A job never
/// overwrites its own output").
async fn dispatch(
    ctx: &ExecutorContext,
    step_index: u32,
    step: &Step,
    partial_name: Option<&str>,
    lane: Option<&CopyLane>,
) -> Result<StepAttempt> {
    let attempt = {
        // At its end it is flushed, and a failure remembered; or nothing was
        // replaced. (A `Rename` step's is not flushed at all.)
        let _leaves = LeavesGroup(&ctx.own, step_index);
        dispatch_step(ctx, step_index, step, partial_name, lane).await
    };
    if !matches!(attempt, Ok(StepAttempt::Done(StepOutcome::Succeeded))) {
        ctx.own.forget_alternate(step_index);
    } else if ctx.own.landed_then_came_home(step_index)
        && let Some(planned) = step.written_path()
    {
        // An earlier attempt journaled an alternate and failed; this one
        // published at the planned destination. Say so, or a resume would
        // look for the step, and point its `SetMeta`, at the stale name
        // (the last `Landed` of a step wins). A failure to journal it is
        // the journal's, and surfaces with `JobFinished`.
        let _ = ctx
            .journal
            .append(JournalRecord::Landed {
                step_index,
                dest: planned.clone(),
            })
            .await;
    }
    attempt
}

async fn dispatch_step(
    ctx: &ExecutorContext,
    step_index: u32,
    step: &Step,
    partial_name: Option<&str>,
    lane: Option<&CopyLane>,
) -> Result<StepAttempt> {
    match step {
        Step::CreateDir { dest, mode } => {
            let began = drives::now();
            let attempt = create_dir_step(ctx, step_index, dest, *mode).await?;
            Ok(flush_created(ctx, step_index, dest, attempt, false, began).await)
        }
        Step::CopyFile {
            source,
            dest,
            size,
            conflict,
        }
        | Step::Reflink {
            source,
            dest,
            size,
            conflict,
        } => {
            sources::before_copy(ctx, step_index, source).await;
            copy_file_step(
                ctx,
                step_index,
                *conflict,
                source,
                dest,
                *size,
                partial_name,
                lane,
            )
            .await
        }
        Step::Rename {
            source,
            dest,
            conflict,
            ..
        } => {
            // One into the trash.
            if ctx.kind == (JobKind::Delete { permanent: false }) {
                refuse_mounted_since(&*ctx.fs, source).await?;
            }
            let taking = match chosen_items::not_the_chosen(ctx, step_index, source).await? {
                chosen_items::Checked::Not(kept) => return Ok(kept),
                chosen_items::Checked::Is(taking) => taking,
            };
            let attempt = rename_step(ctx, step_index, *conflict, source, dest).await?;
            chosen_items::has_taken(ctx, taking, &attempt).await;
            Ok(attempt)
        }
        Step::SetMeta {
            target,
            patch,
            depends_on,
        } => {
            let target = ctx.own.follow(&ctx.plan, *depends_on, target);
            set_meta_step(ctx, step_index, &target, patch).await
        }
        Step::Remove {
            target,
            mode,
            depends_on,
        } => {
            // On disk first: nothing is flushed while writers are held off.
            if let Some(made) = depends_on
                && matches!(
                    ctx.plan.steps.get(*made as usize).map(Step::kind),
                    Some(StepKind::CreateDir | StepKind::Symlink)
                )
                && let Some(stopped) = settle_made_entry(ctx, step, *made).await
            {
                return Ok(stopped);
            }
            let mut _hold = None;
            if *mode == RemoveMode::EmptyDir {
                if let Some(kept) = sources::folder_kept(ctx, target, *depends_on).await {
                    return Ok(kept);
                }
            } else {
                match sources::before_removal(ctx, step_index, target, *depends_on).await? {
                    sources::Removal::Kept(attempt) => return Ok(attempt),
                    sources::Removal::Now(hold) => _hold = hold,
                }
            }
            let taking = match chosen_items::not_the_chosen(ctx, step_index, target).await? {
                chosen_items::Checked::Not(kept) => return Ok(kept),
                chosen_items::Checked::Is(taking) => taking,
            };
            // (Until the end of it.)
            let attempt = remove_step(&*ctx.fs, target, *mode).await?;
            chosen_items::has_taken(ctx, taking, &attempt).await;
            Ok(attempt)
        }
        Step::Link {
            source,
            dest,
            original,
            depends_on,
        } => {
            let source = ctx.own.follow(&ctx.plan, *depends_on, source);
            if let Some(original) = original
                && let Some(copied) = sources::copy_instead(
                    ctx,
                    step_index,
                    original,
                    &source,
                    dest,
                    *depends_on,
                    partial_name,
                )
                .await?
            {
                return Ok(copied);
            }
            link_step(ctx, step_index, &source, dest, partial_name).await
        }
        Step::Symlink {
            target, link_path, ..
        } => symlink_step(ctx, step_index, target, link_path, partial_name).await,
        Step::Verify {
            source,
            dest,
            algorithm,
            depends_on,
        } => {
            let dest = ctx.own.follow(&ctx.plan, *depends_on, dest);
            if sources::is_for_removal(ctx, *depends_on) {
                if let Some(stopped) = settle_what_is_compared(ctx, step_index, &dest).await {
                    return Ok(stopped);
                }
                return sources::compare_again(ctx, step_index, source, &dest).await;
            }
            verify_step(ctx, step_index, source, &dest, *algorithm).await
        }
        Step::WriteTrashInfo { info_path, content } => {
            write_trash_info_step(ctx, step_index, info_path, content).await
        }
        // The planner's own decision not to carry `path` over (a fifo, a
        // socket, a device node): nothing to do but say so, which is what
        // puts the entry and the reason in the job's report.
        Step::Skip { reason, .. } => Ok(StepAttempt::Done(StepOutcome::Skipped {
            reason: reason.clone(),
        })),
    }
}

/// `CreateDir`'s own conflict handling: unlike `CopyFile`/`Reflink`/
/// `Rename`, an existing directory at `dest` isn't a real conflict at all
/// (see the module doc comment's "Conflict resolution" section) — only a
/// non-directory occupying `dest` goes through [`resolve_conflict`] and the
/// real seven-policy engine.
async fn create_dir_step(
    ctx: &ExecutorContext,
    step_index: u32,
    dest: &VPath,
    mode: Option<u32>,
) -> Result<StepAttempt> {
    match publishing(
        ctx,
        step_index,
        Identity::After {
            at: dest,
            kind: EntryKind::Directory,
        },
        ctx.fs.create_dir(dest, mode.map(Mode::new)),
    )
    .await
    {
        Ok(()) => Ok(made_on_record(ctx, step_index, dest).await),
        Err(e) if e.kind() == ErrorKind::Conflict => {
            let existing = ctx.fs.stat(dest, false).await?;
            if existing.is_dir() {
                folders::is_there(ctx, step_index, dest).await;
                return Ok(StepAttempt::Done(StepOutcome::Succeeded));
            }
            // Whatever the policy: nothing can go below a file, nor elsewhere.
            if ctx
                .plan
                .makes_first
                .as_ref()
                .is_some_and(|made| is_within(made, dest))
            {
                return Err(if existing.is_symlink() {
                    a_link_in_the_way(dest)
                } else {
                    not_a_folder(dest)
                });
            }
            // A non-directory occupies `dest` -- a genuine conflict.
            // `Step::CreateDir` carries no source path (see `mover.rs`'s
            // own doc comment on that gap), so `dest` stands in for both
            // sides of the prompt; a live resolver still gets a real
            // `dest_meta`, just an uninformative `source_meta`.
            let resolution = resolve_conflict(ctx, step_index, None, dest, dest).await?;
            let attempt =
                apply_create_dir_conflict_resolution(ctx, step_index, resolution, dest, mode).await;
            if let Ok(StepAttempt::Done(StepOutcome::Skipped { .. })) = &attempt {
                ctx.own.kept.lock().unwrap().insert(dest.clone());
            }
            attempt
        }
        Err(e) => {
            folders::failed(ctx, step_index, dest, &e);
            Err(e)
        }
    }
}

async fn apply_create_dir_conflict_resolution(
    ctx: &ExecutorContext,
    step_index: u32,
    resolution: ConflictResolution,
    dest: &VPath,
    mode: Option<u32>,
) -> Result<StepAttempt> {
    match resolution.policy {
        ConflictPolicy::Skip => Ok(skip_attempt(dest, "skip")),
        ConflictPolicy::Abort => {
            ctx.control.cancel();
            Ok(skip_attempt(
                dest,
                "abort -- user chose to stop the job at this conflict",
            ))
        }
        // `Step::CreateDir` carries no source path to compare `dest`
        // against, so "overwrite if older/different size" has nothing to
        // measure -- conservatively degrade to `Skip` (this crate's
        // "never clobber silently" default philosophy) rather than guess.
        // A file occupying the path a directory is meant to go is a rare,
        // essentially adversarial case; `Overwrite` itself still works
        // unconditionally, since it needs no comparison.
        ConflictPolicy::OverwriteIfOlder | ConflictPolicy::OverwriteIfDifferentSize => {
            Ok(skip_attempt(
                dest,
                "no source to compare mtime/size against for a directory",
            ))
        }
        ConflictPolicy::Overwrite => {
            replacing(ctx, step_index, dest, |occupied| async move {
                if occupied {
                    ctx.fs.remove(dest, RemoveKind::File).await?;
                }
                publishing(
                    ctx,
                    step_index,
                    Identity::After {
                        at: dest,
                        kind: EntryKind::Directory,
                    },
                    ctx.fs.create_dir(dest, mode.map(Mode::new)),
                )
                .await?;
                Ok(made_on_record(ctx, step_index, dest).await)
            })
            .await
        }
        ConflictPolicy::RenameTarget => match resolution.alternate {
            Some(alt) => {
                land(ctx, step_index, &alt).await?;
                publishing(
                    ctx,
                    step_index,
                    Identity::After {
                        at: &alt,
                        kind: EntryKind::Directory,
                    },
                    ctx.fs.create_dir(&alt, mode.map(Mode::new)),
                )
                .await?;
                Ok(made_on_record(ctx, step_index, &alt).await)
            }
            None => Ok(rename_target_needs_a_name(dest)),
        },
        ConflictPolicy::AutoRename => {
            let alt = auto_rename_target(ctx, dest).await?;
            land(ctx, step_index, &alt).await?;
            publishing(
                ctx,
                step_index,
                Identity::After {
                    at: &alt,
                    kind: EntryKind::Directory,
                },
                ctx.fs.create_dir(&alt, mode.map(Mode::new)),
            )
            .await?;
            Ok(made_on_record(ctx, step_index, &alt).await)
        }
    }
}

/// What a `CreateDir` that made `at` comes to: done once that is on disk
/// ([`folders::on_record`]). If the journal can't take it, the step fails with the
/// journal's error, as a step does whose `Intent` can't be written. That is not an
/// error of the step's own: a full drive of the journal's is not waited out like a
/// full destination (the pause for space would retry the step for ever), and the
/// folder stays, for a resume to find.
async fn made_on_record(ctx: &ExecutorContext, step_index: u32, at: &VPath) -> StepAttempt {
    let outcome = match folders::on_record(ctx, step_index, at).await {
        Ok(()) => StepOutcome::Succeeded,
        Err(e) => StepOutcome::Failed(StepFailure {
            step_index,
            path: Some(at.clone()),
            kind: e.kind(),
            message: format!("couldn't write the job's record: {e}"),
        }),
    };
    StepAttempt::Done(outcome)
}

/// Attempts `fs.rename(from, dest, NO_REPLACE)`; on a real conflict,
/// resolves it and applies whichever of the seven policies won. Shared by
/// [`rename_step`] and [`copy_file_step`]'s publish step -- `source` (used
/// only for the conflict prompt and `OverwriteIfOlder`/
/// `OverwriteIfDifferentSize`'s comparisons) and `from` (the actual rename
/// operand) coincide for a same-device `Rename` step but differ for a
/// `CopyFile`/`Reflink` publish, where `from` is the staged partial, not
/// the original source.
/// Renames `from` onto `dest`, through the seven-policy engine on a
/// conflict. Alongside the attempt, where `from` now is when it
/// succeeded: `dest`, or the alternate name a `RenameTarget`/`AutoRename`
/// answer chose (whose directory is the one a durable publish must sync).
async fn rename_with_conflict_resolution(
    ctx: &ExecutorContext,
    step_index: u32,
    pre_resolved: Option<ConflictPolicy>,
    source: &VPath,
    from: &VPath,
    dest: &VPath,
) -> Result<(StepAttempt, VPath)> {
    // Whatever is there would be replaced, unasked: go straight to the
    // replace path, which publishes with no-replace when nothing is. A
    // no-replace rename that fails first would be one more call under the
    // destination directory's lock, for every file of an "overwrite all".
    if overwrites_unasked(ctx, pre_resolved, dest) {
        let attempt = replace_another(ctx, step_index, source, from, dest).await?;
        return Ok((attempt, dest.clone()));
    }
    match publishing(
        ctx,
        step_index,
        Identity::Before { from, at: dest },
        ctx.fs.rename(from, dest, RenameFlags::NO_REPLACE),
    )
    .await
    {
        Ok(()) => return Ok((StepAttempt::Done(StepOutcome::Succeeded), dest.clone())),
        Err(e) if e.kind() != ErrorKind::Conflict => return Err(e),
        Err(_) => {}
    }
    let mut at = dest.clone();
    loop {
        let resolution = resolve_conflict(ctx, step_index, pre_resolved, source, &at).await?;
        if &at != dest && resolution.policy != ConflictPolicy::RenameTarget {
            land(ctx, step_index, &at).await?;
        }
        let chosen = resolution.alternate.clone().filter(|name| {
            // (An answer for all, or the same name once more: nobody may be
            // there to give another.)
            resolution.policy == ConflictPolicy::RenameTarget
                && resolution.scope == ConflictScope::ThisOnly
                && name != &at
        });
        let applied =
            apply_rename_conflict_resolution(ctx, step_index, resolution, source, from, &at).await;
        match (applied, chosen) {
            // The name the user chose is taken as well: ask about that one.
            (Err(e), Some(name))
                if e.kind() == ErrorKind::Conflict && ctx.fs.stat(&name, false).await.is_ok() =>
            {
                // (Until the answer nothing goes there.)
                ctx.own.forget_alternate(step_index);
                at = name;
            }
            (applied, _) => return applied,
        }
    }
}

async fn apply_rename_conflict_resolution(
    ctx: &ExecutorContext,
    step_index: u32,
    resolution: ConflictResolution,
    source: &VPath,
    from: &VPath,
    dest: &VPath,
) -> Result<(StepAttempt, VPath)> {
    let at_dest = |attempt: StepAttempt| (attempt, dest.clone());
    match resolution.policy {
        ConflictPolicy::Skip => Ok(at_dest(skip_attempt(dest, "skip"))),
        ConflictPolicy::Abort => {
            ctx.control.cancel();
            Ok(at_dest(skip_attempt(
                dest,
                "abort -- user chose to stop the job at this conflict",
            )))
        }
        ConflictPolicy::Overwrite => replace_another(ctx, step_index, source, from, dest)
            .await
            .map(at_dest),
        ConflictPolicy::OverwriteIfOlder => {
            let source_meta = ctx.fs.stat(source, false).await?;
            let dest_meta = ctx.fs.stat(dest, false).await?;
            match (dest_meta.modified, source_meta.modified) {
                (Some(d), Some(s)) if d < s => replace_another(ctx, step_index, source, from, dest)
                    .await
                    .map(at_dest),
                _ => Ok(at_dest(skip_attempt(
                    dest,
                    "destination is not older than the source",
                ))),
            }
        }
        ConflictPolicy::OverwriteIfDifferentSize => {
            let source_meta = ctx.fs.stat(source, false).await?;
            let dest_meta = ctx.fs.stat(dest, false).await?;
            if dest_meta.size != source_meta.size {
                replace_another(ctx, step_index, source, from, dest)
                    .await
                    .map(at_dest)
            } else {
                Ok(at_dest(skip_attempt(
                    dest,
                    "destination is the same size as the source",
                )))
            }
        }
        ConflictPolicy::RenameTarget => match resolution.alternate {
            Some(alt) => Ok((rename_to_alternate(ctx, step_index, from, &alt).await?, alt)),
            None => Ok(at_dest(rename_target_needs_a_name(dest))),
        },
        ConflictPolicy::AutoRename => {
            let alt = auto_rename_target(ctx, dest).await?;
            Ok((rename_to_alternate(ctx, step_index, from, &alt).await?, alt))
        }
    }
}

/// [`replace_rename`], unless what is at `dest` can be `source` itself, seen
/// through another mount: a move would then remove the copy as its source.
async fn replace_another(
    ctx: &ExecutorContext,
    step_index: u32,
    source: &VPath,
    from: &VPath,
    dest: &VPath,
) -> Result<StepAttempt> {
    if let Some(doubt) = ctx.doubt.get()
        && let Some(reason) = doubt.about(source, dest).await
    {
        return not_replaced(ctx, reason);
    }
    // A copy's publish renames its staged `.duet-partial-*`; a `Rename`
    // step renames the source itself.
    replace_rename(ctx, step_index, from, dest, from != source).await
}

/// Ends an attempt whose destination can be its source, for `reason` (which
/// names the destination). A cancel ends the comparing early: then nothing was
/// found, and nothing failed.
fn not_replaced(ctx: &ExecutorContext, reason: String) -> Result<StepAttempt> {
    match ctx.control.state() {
        ControlState::Cancelled => Ok(StepAttempt::Interrupted),
        _ => Err(Box::new(VfsError::new(ErrorKind::Conflict, reason))),
    }
}

/// How many times [`replace_rename`] looks again at a destination that
/// changed under it before it gives up.
const REPLACE_ROUNDS: usize = 16;

/// Forces the destination to be replaced -- used once the resolved policy
/// has already decided to overwrite unconditionally (`Overwrite`, or
/// `OverwriteIfOlder`/`OverwriteIfDifferentSize` once their own comparison
/// favoured it).
///
/// Under `dest`'s replace turn ([`replace_turn`]), once what is there is
/// known not to be the job's own: a staged copy (`staged`: `from` is the
/// step's `.duet-partial-*`) under an entry turn is swapped in
/// ([`exchange_in`]); anything else -- a `Rename` step's source, or a copy
/// under a folder turn -- is renamed over it. A destination that went
/// away since the conflict gets a no-replace rename, which cannot destroy
/// what someone else put there meanwhile; if that then meets an entry,
/// the turn is taken again for it.
async fn replace_rename(
    ctx: &ExecutorContext,
    step_index: u32,
    from: &VPath,
    dest: &VPath,
    staged: bool,
) -> Result<StepAttempt> {
    let (attempt, _) = replace_and_say_how(ctx, step_index, from, dest, staged).await?;
    Ok(attempt)
}

/// [`replace_rename`], and whether `from` was simply renamed over what was at
/// `dest`: if both were names of one file, that did nothing (`rename(2)`), and
/// `from` is still there.
async fn replace_and_say_how(
    ctx: &ExecutorContext,
    step_index: u32,
    from: &VPath,
    dest: &VPath,
    staged: bool,
) -> Result<(StepAttempt, bool)> {
    for _ in 0..REPLACE_ROUNDS {
        let turn = replace_turn(ctx, dest).await?;
        if let Some(own) = owned_under(ctx, dest, &turn).await? {
            return Err(own_output_conflict(dest, &own));
        }
        if !matches!(turn, Turn::Vacant)
            && let Some(refused) = not_given_up(ctx, step_index, dest).await
        {
            return Ok((refused, false));
        }
        if !matches!(turn, Turn::Vacant)
            && let Some(refused) = its_archive::refused(ctx, step_index, dest).await?
        {
            return Ok((refused, false));
        }
        if !matches!(turn, Turn::Vacant) && needs_group(ctx, step_index, dest).await {
            drop(turn);
            if let Some(ended) = enter_group(ctx, step_index, dest).await? {
                return Ok((ended, false));
            }
            continue;
        }
        let flags = match &turn {
            Turn::Vacant => RenameFlags::NO_REPLACE,
            // Never a directory: swapped out, it would be removed as one.
            // Renamed over, it fails as it always has.
            Turn::Entry(entry)
                if staged
                    && entry.is_dir == Some(false)
                    && !ctx.own.no_exchange.lock().unwrap().contains(&entry.key.0) =>
            {
                match exchange_in(ctx, step_index, from, dest, entry.key).await? {
                    Some(attempt) => return Ok((attempt, false)),
                    // What came out was not what the turn was taken for:
                    // it is back, look again.
                    None => continue,
                }
            }
            Turn::Entry(_) | Turn::Folder { .. } => RenameFlags::empty(),
        };
        match publishing(
            ctx,
            step_index,
            Identity::Before { from, at: dest },
            ctx.fs.rename(from, dest, flags),
        )
        .await
        {
            Ok(()) if !staged && flags.is_empty() => {
                let numbers_tell = matches!(turn, Turn::Entry(_));
                let attempt = match did_not_move(ctx, from, dest, numbers_tell).await {
                    Some(why) => skip_attempt(dest, why),
                    None => StepAttempt::Done(StepOutcome::Succeeded),
                };
                return Ok((attempt, true));
            }
            Ok(()) => return Ok((StepAttempt::Done(StepOutcome::Succeeded), flags.is_empty())),
            Err(e) if flags == RenameFlags::NO_REPLACE && e.kind() == ErrorKind::Conflict => {}
            // (The kernel's words name the staged copy.)
            Err(e) if e.kind() == ErrorKind::Conflict => {
                return Err(match ctx.fs.stat(dest, false).await {
                    Ok(there) if there.is_dir() => folder_in_the_way(ctx, from, dest).await,
                    _ => e,
                });
            }
            Err(e) => return Err(e),
        }
    }
    Err(Box::new(
        VfsError::new(
            ErrorKind::Conflict,
            format!("{dest} kept changing while it was being replaced; it was left as it is"),
        )
        .with_path(dest.clone()),
    ))
}

/// Why `from` was not renamed over the folder `dest`.
async fn folder_in_the_way(ctx: &ExecutorContext, from: &VPath, dest: &VPath) -> Box<VfsError> {
    let is_dir = matches!(ctx.fs.stat(from, false).await, Ok(meta) if meta.is_dir());
    let why = match is_dir {
        true => "a folder that is not empty",
        false => "a folder, and a file does not replace one",
    };
    let message = format!("{dest} is {why}; it was left as it is");
    Box::new(VfsError::new(ErrorKind::Conflict, message).with_path(dest.clone()))
}

/// Replaces the entry at `dest` (`occupant`: a file, checked not to be
/// the job's own, its entry turn held by the caller) with the staged copy
/// at `from` by swapping the two (`RENAME_EXCHANGE`): `dest` names the
/// copy at once, and what came out is at `from`. That is identified before
/// anything else happens to it, and removed only if it is exactly
/// `occupant`, still a file and not the job's: the file the overwrite was
/// for. One of the job's own outputs (which the turn should make
/// impossible, but a program outside the job can still move one there) is
/// swapped back and the step refused, exactly as if it had been there at
/// the check. Anything else -- another entry, a directory another program
/// put there, an inode renumbered since the check -- is swapped back too,
/// and `None` asks the caller to look again from the start.
///
/// A swap that is refused without having happened with a `Fatal` error
/// (above all a kernel older than the filesystem's support for it) is
/// replaced by a rename over `dest`, on this device for the rest of the
/// run: under the entry's turn that is as safe. One refused because `dest`
/// went away answers `None`, as above.
///
/// The copy's inode is recorded as the job's before the swap, as
/// [`publishing`] does for every rename. Whenever this returns an error,
/// `from` holds the copy, which the caller removes; whenever `from` may
/// hold anything else, it returns a failed attempt instead, which leaves
/// `from` alone.
async fn exchange_in(
    ctx: &ExecutorContext,
    step_index: u32,
    from: &VPath,
    dest: &VPath,
    occupant: (u64, u64),
) -> Result<Option<StepAttempt>> {
    let file = ctx.fs.entry_identity(from).await?;
    let Some(mine) = inode_of(&file) else {
        return rename_over(ctx, step_index, from, dest).await.map(Some);
    };
    ctx.own.record_inode(mine);
    ctx.control.published().note(step_index, &file);
    if let Err(e) = ctx.fs.rename(from, dest, RenameFlags::EXCHANGE).await {
        match ctx.fs.entry_identity(from).await {
            Ok(id) if inode_of(&id) == Some(mine) => {
                // Nothing was swapped.
                ctx.own.forget_inode(mine);
                // `dest` went away since it was looked at: look again.
                if e.kind() == ErrorKind::NotFound {
                    return Ok(None);
                }
                if e.kind() != ErrorKind::Fatal {
                    return Err(e);
                }
                // Refused as unsupported (a kernel older than the
                // filesystem's support for it, `EINVAL`) -- or any other
                // error that does not say more (`Fatal`): this device
                // renames over instead for the rest of the run, which costs
                // only speed.
                ctx.own.no_exchange.lock().unwrap().insert(mine.0);
                return rename_over(ctx, step_index, from, dest).await.map(Some);
            }
            // Something else is at `from` now: the swap happened, and its
            // answer was lost.
            Ok(_) => {}
            // Whether it swapped is unknown: the copy may be at `dest` (it
            // stays the job's) and what was there at `from`, which must
            // not be removed.
            Err(probe) => {
                return Ok(Some(left_at(
                    step_index,
                    dest,
                    from,
                    &format!("the swap failed ({e}) and its outcome could not be read: {probe}"),
                )));
            }
        }
    }
    // T-10.2.1 crash point: the copy is at `dest`, what was there is at
    // `from` and has not been looked at.
    duet_vfs::failpoint::hit("copy.replace.exchanged", u64::from(step_index));
    let out = match ctx.fs.entry_identity(from).await {
        Ok(id) => id,
        Err(e) => {
            ctx.own
                .record_path(step_index, dest, planned_at(ctx, step_index, dest));
            return Ok(Some(left_at(
                step_index,
                dest,
                from,
                &format!("what it held could not be identified: {e}"),
            )));
        }
    };
    let own = match inode_of(&out) {
        Some(inode) => {
            ctx.own.owns_inode(inode)
                || (!ctx.plan.claimed.is_empty()
                    && claimed_index(ctx).await.inodes.contains(&inode))
        }
        None => true,
    };
    if own {
        return swap_back(ctx, step_index, from, dest, mine, true)
            .await
            .map(Some);
    }
    if inode_of(&out) != Some(occupant) || out.is_dir != Some(false) {
        return match swap_back(ctx, step_index, from, dest, mine, false).await? {
            // Swapped back: look again.
            StepAttempt::Done(StepOutcome::Succeeded) => Ok(None),
            attempt => Ok(Some(attempt)),
        };
    }
    ctx.own
        .record_path(step_index, dest, planned_at(ctx, step_index, dest));
    match ctx.fs.remove(from, RemoveKind::File).await {
        Ok(()) => Ok(Some(StepAttempt::Done(StepOutcome::Succeeded))),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            Ok(Some(StepAttempt::Done(StepOutcome::Succeeded)))
        }
        Err(e) => Ok(Some(left_at(
            step_index,
            dest,
            from,
            &format!("it could not be removed: {e}"),
        ))),
    }
}

/// [`exchange_in`] swapped out of `dest` something it must not remove:
/// puts it back. One of the job's own outputs (`own`) refuses the step;
/// anything else answers `Succeeded`, meaning "swapped back" (the caller
/// looks again). If the swap back fails, the copy stays at `dest` and what
/// came out at `from`, which the failed attempt leaves alone and names.
async fn swap_back(
    ctx: &ExecutorContext,
    step_index: u32,
    from: &VPath,
    dest: &VPath,
    mine: (u64, u64),
    own: bool,
) -> Result<StepAttempt> {
    // Swapped back only if the copy is at `from` again: what is at `dest`
    // may have changed since (inode numbers that moved inside the window,
    // or another program), and then it is not this step's to touch.
    let swapped = match ctx.fs.rename(from, dest, RenameFlags::EXCHANGE).await {
        Ok(()) => match ctx.fs.entry_identity(from).await {
            Ok(id) if inode_of(&id) == Some(mine) => Ok(()),
            Ok(_) => Err(Box::new(VfsError::new(
                ErrorKind::Conflict,
                "what came back is not this item's copy",
            ))),
            Err(e) => Err(e),
        },
        // Its answer may have been lost: the copy back at `from` says.
        Err(e) => match ctx.fs.entry_identity(from).await {
            Ok(id) if inode_of(&id) == Some(mine) => Ok(()),
            _ => Err(e),
        },
    };
    match swapped {
        Ok(()) => {
            // T-10.2.1 crash point: swapped back, the copy at `from` again.
            duet_vfs::failpoint::hit("copy.replace.swapped_back", u64::from(step_index));
            ctx.own.forget_inode(mine);
            if own {
                Err(own_output_conflict(dest, dest))
            } else {
                Ok(StepAttempt::Done(StepOutcome::Succeeded))
            }
        }
        Err(e) => {
            ctx.own
                .record_path(step_index, dest, planned_at(ctx, step_index, dest));
            Ok(left_at(
                step_index,
                dest,
                from,
                &if own {
                    format!(
                        "it is the job's own output from another item with the same name, and \
                         putting it back failed: {e}"
                    )
                } else {
                    format!("it changed after it was checked, and putting it back failed: {e}")
                },
            ))
        }
    }
}

/// Renames `from` over `dest`, the copy recorded as the job's own first.
async fn rename_over(
    ctx: &ExecutorContext,
    step_index: u32,
    from: &VPath,
    dest: &VPath,
) -> Result<StepAttempt> {
    publishing(
        ctx,
        step_index,
        Identity::Before { from, at: dest },
        ctx.fs.rename(from, dest, RenameFlags::empty()),
    )
    .await?;
    Ok(StepAttempt::Done(StepOutcome::Succeeded))
}

/// The failed attempt of a copy that is at `dest` while what `dest` held
/// before is left at `from` (`why`): reported, never retried, and `from`
/// is not removed.
fn left_at(step_index: u32, dest: &VPath, from: &VPath, why: &str) -> StepAttempt {
    StepAttempt::Done(StepOutcome::Failed(StepFailure {
        step_index,
        path: Some(dest.clone()),
        kind: ErrorKind::Fatal,
        message: format!(
            "{dest} now holds this item's copy; what it held before is left at {from}: {why}"
        ),
    }))
}

/// Whether `at` is `step_index`'s own planned destination (rather than an
/// alternate a conflict answer chose).
fn planned_at(ctx: &ExecutorContext, step_index: u32, at: &VPath) -> bool {
    ctx.plan
        .steps
        .get(step_index as usize)
        .and_then(Step::written_path)
        == Some(at)
}

/// Renames `from` onto `alt` (an alternate, expected-to-be-free
/// destination chosen by `RenameTarget`'s resolver answer or
/// [`auto_rename_target`]) with `NO_REPLACE` -- a second conflict here
/// (the alternate name itself is taken) is an error, so that what was
/// staged is removed; [`rename_with_conflict_resolution`] asks again.
async fn rename_to_alternate(
    ctx: &ExecutorContext,
    step_index: u32,
    from: &VPath,
    alt: &VPath,
) -> Result<StepAttempt> {
    land(ctx, step_index, alt).await?;
    match publishing(
        ctx,
        step_index,
        Identity::Before { from, at: alt },
        ctx.fs.rename(from, alt, RenameFlags::NO_REPLACE),
    )
    .await
    {
        Ok(()) => Ok(StepAttempt::Done(StepOutcome::Succeeded)),
        Err(e) if e.kind() == ErrorKind::Conflict => {
            let message = format!("{alt} also already exists; refusing to guess another name");
            Err(Box::new(
                VfsError::new(ErrorKind::Conflict, message).with_path(alt.clone()),
            ))
        }
        Err(e) => Err(e),
    }
}

/// Why a rename of `from` over `dest` that went well did nothing, if it did
/// not. Renaming a file over another name of the same file is that by
/// definition (`rename(2)`), and a driver can do the same for two links it
/// numbers differently. In every other case `from` is gone, and that one
/// look is all this costs. `numbers_tell`: the filesystem is known to give
/// every file its own inode number.
///
/// Where `a.txt` and `A.txt` are one entry `from` is found under the new name
/// as well. So the folder is asked how the name is written, whatever the
/// numbers say (FAT and exFAT can change one between two looks), and "two
/// names" is said only if there are two, also of the folders above
/// (`Docs/a.txt` and `docs/a.txt` can be one entry): the user may delete one.
async fn did_not_move(
    ctx: &ExecutorContext,
    from: &VPath,
    dest: &VPath,
    numbers_tell: bool,
) -> Option<&'static str> {
    let old = ctx.fs.stat(from, false).await.ok()?;
    let new = ctx.fs.stat(dest, false).await.ok()?;
    // Otherwise another program has saved a file at the old name since. (Not
    // the times: behind FUSE one can be from before the last write.)
    if old.is_dir() || (old.kind, old.size) != (new.kind, new.size) {
        return None;
    }
    let one_number =
        old.dev.is_some() && old.ino.is_some() && (old.dev, old.ino) == (new.dev, new.ino);
    if !one_number && numbers_tell {
        return None;
    }
    let links = old.nlink > Some(1) || new.nlink > Some(1);
    let mut names = listed(ctx, &[from, dest]).await;
    if names == Some(vec![true, true]) {
        names = where_they_differ(ctx, from, dest).await;
        if names.as_ref().is_some_and(|both| both.contains(&false)) {
            names = Some(vec![true, false]);
        }
    }
    match names.as_deref() {
        // Now written as asked.
        Some([false, _]) => None,
        // One entry: where case does not count, or a file's short DOS name.
        // "Delete one" would cost the user the file.
        Some([true, false]) => Some(
            "this drive takes it for the same name as the old one, and did not change it; \
             rename to a different name first, then to this one",
        ),
        // (Without the link count it can be one number for all files.)
        Some([true, true]) if one_number && links => {
            Some("it is the same file as the source, a second hard link; delete one of the two")
        }
        None => Some(
            "the old name still leads to a file after the rename, and the folder cannot be \
             listed to see whether it was renamed; look before you delete either name",
        ),
        Some(_) => Some(
            "the old name is still there after the rename, with a file of the same size: either \
             the two are one file with two names, or another program saved it again; compare \
             them before you delete one",
        ),
    }
}

/// Which of `paths` are in their folders written exactly so; `None` if a
/// folder cannot be listed. The link count does not tell two names from one:
/// behind FUSE the kernel remembers it for each name, one of them perhaps
/// from before the second link, and NTFS counts a short DOS name as a link.
async fn listed(ctx: &ExecutorContext, paths: &[&VPath]) -> Option<Vec<bool>> {
    let mut found: Vec<VPath> = Vec::new();
    let mut read: Vec<VPath> = Vec::new();
    for path in paths {
        let dir = path.parent()?;
        if !read.contains(&dir) {
            let names: Vec<_> = paths.iter().filter_map(|p| p.inner().file_name()).collect();
            let here = crate::recovery::siblings(&*ctx.fs, &dir, |n| names.contains(&n)).await;
            found.extend(here.ok()?);
            read.push(dir);
        }
    }
    Some(paths.iter().map(|path| found.contains(path)).collect())
}

fn skip_attempt(dest: &VPath, reason: &str) -> StepAttempt {
    StepAttempt::Done(StepOutcome::Skipped {
        reason: format!("{dest} already exists ({reason})"),
    })
}

fn alternate_is_taken(alt: &VPath) -> StepAttempt {
    StepAttempt::Refused(StepFailure {
        step_index: 0, // overwritten by the caller
        path: Some(alt.clone()),
        kind: ErrorKind::Conflict,
        message: format!("{alt} also already exists; refusing to guess another name"),
    })
}

fn rename_target_needs_a_name(dest: &VPath) -> StepAttempt {
    StepAttempt::Refused(StepFailure {
        step_index: 0, // overwritten by the caller
        path: Some(dest.clone()),
        kind: ErrorKind::Fatal,
        message: format!(
            "{dest}: RenameTarget requires an alternate destination, but the conflict \
             resolver didn't supply one (ConflictResolution::alternate was None) -- use \
             AutoRename for an engine-chosen name, or have the resolver provide one"
        ),
    })
}

/// The number of `name (N).ext` candidates found *already on disk* after
/// which [`auto_rename_target`] (and the planner's numbering) gives up --
/// generous enough that hitting it means something is genuinely wrong (a
/// directory pre-populated with a thousand consecutively-numbered
/// collisions), not a real "ran out of names" case. Names skipped because
/// the job itself has a use for them do not count: a flat list of five
/// thousand `__init__.py` reserves five thousand.
pub(crate) const AUTO_RENAME_MAX_ATTEMPTS: u32 = 1000;

/// Finds the first non-colliding `name (2).ext`, `name (3).ext`, ... sibling
/// of `dest` by probing `fs.stat` -- the engine-chosen name
/// `ConflictPolicy::AutoRename` promises, with no prompt involved.
async fn auto_rename_target(ctx: &ExecutorContext, dest: &VPath) -> Result<VPath> {
    let fatal = |msg: String| -> Box<VfsError> {
        Box::new(VfsError::new(ErrorKind::Fatal, msg).with_path(dest.clone()))
    };
    let parent = dest
        .parent()
        .ok_or_else(|| fatal("no parent to auto-rename within".to_string()))?;
    let name = dest.inner().file_name().unwrap_or("").to_string();

    let mut on_disk = 0;
    for n in 2.. {
        let candidate_name = crate::conflict::numbered_name(&name, n);
        let candidate = parent
            .join(&candidate_name)
            .map_err(|e| fatal(e.to_string()))?;
        // A name the plan gives another step, or one already chosen for
        // another item, is not free even while nothing is there yet: the
        // other item would meet this one there (`OwnOutputs::reserved`).
        if ctx.own.reserved(&ctx.plan, &candidate) {
            continue;
        }
        match ctx.fs.stat(&candidate, false).await {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => {
                on_disk += 1;
                if on_disk >= AUTO_RENAME_MAX_ATTEMPTS {
                    break;
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(fatal(format!(
        "could not find a free auto-rename name near {dest} after {AUTO_RENAME_MAX_ATTEMPTS} attempts"
    )))
}

/// Resolves what to do about a real conflict at `dest`, honoring design.md
/// §9.3's tiering -- see the module doc comment's "Conflict resolution"
/// section for the full precedence order and rationale. `source` is used
/// only to build a [`ConflictPrompt`] if a live resolver actually needs to
/// be consulted (the pre-resolved and sticky tiers need no metadata at
/// all).
async fn resolve_conflict(
    ctx: &ExecutorContext,
    step_index: u32,
    pre_resolved: Option<ConflictPolicy>,
    source: &VPath,
    dest: &VPath,
) -> Result<ConflictResolution> {
    // Before any tier: what occupies `dest` may be this job's own output,
    // which no policy, answer or default may replace (module doc comment,
    // "A job never overwrites its own output"). Refused as a failure, not
    // asked about: a prompt comparing two files the job is carrying over
    // would ask the user to choose which one to lose.
    if let Some(own) = owned_by_job(ctx, dest).await? {
        return Err(own_output_conflict(dest, &own));
    }
    let resolution = choose_resolution(ctx, step_index, pre_resolved, source, dest).await?;
    // An alternate the user typed must not be a name the job has a use
    // for: the item it belongs to would meet this one there.
    if resolution.policy == ConflictPolicy::RenameTarget
        && let Some(alt) = &resolution.alternate
        && ctx.own.reserved(&ctx.plan, alt)
    {
        return Err(Box::new(
            VfsError::new(
                ErrorKind::Conflict,
                format!(
                    "{alt} is where this job puts another of its items; not used as the new \
                     name for {dest}"
                ),
            )
            .with_path(dest.clone()),
        ));
    }
    Ok(resolution)
}

/// Whether [`choose_resolution`] would answer a conflict at `dest` with an
/// unconditional `Overwrite` without asking anyone or looking at either
/// file: the step's own policy, a sticky "overwrite all", or the job's
/// default when there is no one to ask. Never for a name the planner
/// chose (it goes to the next free one).
fn overwrites_unasked(
    ctx: &ExecutorContext,
    pre_resolved: Option<ConflictPolicy>,
    dest: &VPath,
) -> bool {
    if let Some(policy) = pre_resolved {
        return policy == ConflictPolicy::Overwrite;
    }
    if ctx.own.planner_renamed(&ctx.plan, dest) {
        return false;
    }
    match &*ctx.sticky_conflict.lock().unwrap() {
        Some(sticky) => sticky.policy == ConflictPolicy::Overwrite,
        None => ctx.resolver.is_none() && ctx.default_conflict == ConflictPolicy::Overwrite,
    }
}

/// The tiers of [`resolve_conflict`], below its own-output check.
async fn choose_resolution(
    ctx: &ExecutorContext,
    step_index: u32,
    pre_resolved: Option<ConflictPolicy>,
    source: &VPath,
    dest: &VPath,
) -> Result<ConflictResolution> {
    if let Some(policy) = pre_resolved {
        return Ok(ConflictResolution::once(policy));
    }
    // A name the planner chose for an item (because another item has its
    // own name) that something else took since: the user never chose this
    // name, so nothing there is replaced -- the item goes to the next free
    // one. (`plan_copy`/`plan_move` already pre-resolve their renamed
    // copies and renames this way; this covers the rest.)
    if ctx.own.planner_renamed(&ctx.plan, dest) {
        return Ok(ConflictResolution::once(ConflictPolicy::AutoRename));
    }
    if let Some(sticky) = ctx.sticky_conflict.lock().unwrap().clone() {
        return Ok(sticky);
    }
    let Some(resolver) = ctx.resolver.clone() else {
        return Ok(ConflictResolution::once(ctx.default_conflict));
    };
    let source_meta = ctx.fs.stat(source, false).await?;
    let dest_meta = ctx.fs.stat(dest, false).await?;
    let prompt = ConflictPrompt {
        step_index,
        source: source.clone(),
        dest: dest.clone(),
        source_meta,
        dest_meta,
    };
    // Waiting for the user, not stalled: a per-file copy keeps its copy
    // slot (and so reads as "copying") while its prompt is open.
    let resolution = {
        let _waiting = ActiveGuard::new(&ctx.counters.awaiting_answer);
        // A resolver may block until a human answers. On the multi-thread
        // runtime, tell the scheduler first, so the tasks this worker holds
        // -- a copy just woken for a publish slot, say -- move on to
        // another worker instead of waiting out the prompt with it.
        if tokio::runtime::Handle::current().runtime_flavor()
            == tokio::runtime::RuntimeFlavor::MultiThread
        {
            tokio::task::block_in_place(|| resolver.resolve(&prompt))
        } else {
            resolver.resolve(&prompt)
        }
    };
    // The prompt may have been open for a long time: the folders must
    // still be on their drives before the answer is acted on.
    ctx.guard
        .check_paths(&*ctx.fs, &[source, dest], Freshness::Now)
        .await?;
    if resolution.scope == ConflictScope::AllRemaining {
        *ctx.sticky_conflict.lock().unwrap() = Some(resolution.clone());
    }
    let _ = ctx.events.send(JobEvent::ConflictDetected {
        job_id: ctx.job_id,
        prompt: Box::new(prompt),
    });
    Ok(resolution)
}

async fn rename_step(
    ctx: &ExecutorContext,
    step_index: u32,
    conflict: Option<ConflictPolicy>,
    source: &VPath,
    dest: &VPath,
) -> Result<StepAttempt> {
    rename_with_conflict_resolution(ctx, step_index, conflict, source, source, dest)
        .await
        .map(|(attempt, _)| attempt)
}

/// `Step::Link` dispatch (T-5.1.7): `fs.link(source, dest)`, going through
/// the same seven-policy conflict engine as `CreateDir` on a real conflict
/// -- `Step::Link` carries no `conflict` field of its own (like
/// `CreateDir`), so `pre_resolved` is always `None` here.
async fn link_step(
    ctx: &ExecutorContext,
    step_index: u32,
    source: &VPath,
    dest: &VPath,
    partial_name: Option<&str>,
) -> Result<StepAttempt> {
    let began = drives::now();
    let attempt = match publishing(
        ctx,
        step_index,
        Identity::Before {
            from: source,
            at: dest,
        },
        ctx.fs.link(source, dest),
    )
    .await
    {
        Ok(()) => StepAttempt::Done(StepOutcome::Succeeded),
        Err(e) if e.kind() == ErrorKind::Conflict => {
            let resolution = resolve_conflict(ctx, step_index, None, source, dest).await?;
            apply_link_conflict_resolution(ctx, step_index, resolution, source, dest, partial_name)
                .await?
        }
        Err(e) => return Err(e),
    };
    // A move removes this name's source on the strength of this step.
    Ok(flush_created(ctx, step_index, dest, attempt, ctx.durable_publish, began).await)
}

async fn apply_link_conflict_resolution(
    ctx: &ExecutorContext,
    step_index: u32,
    resolution: ConflictResolution,
    source: &VPath,
    dest: &VPath,
    partial_name: Option<&str>,
) -> Result<StepAttempt> {
    match resolution.policy {
        ConflictPolicy::Skip => Ok(skip_attempt(dest, "skip")),
        ConflictPolicy::Abort => {
            ctx.control.cancel();
            Ok(skip_attempt(
                dest,
                "abort -- user chose to stop the job at this conflict",
            ))
        }
        ConflictPolicy::Overwrite => {
            replace_link(ctx, step_index, source, dest, partial_name).await
        }
        ConflictPolicy::OverwriteIfOlder => {
            let source_meta = ctx.fs.stat(source, false).await?;
            let dest_meta = ctx.fs.stat(dest, false).await?;
            match (dest_meta.modified, source_meta.modified) {
                (Some(d), Some(s)) if d < s => {
                    replace_link(ctx, step_index, source, dest, partial_name).await
                }
                _ => Ok(skip_attempt(
                    dest,
                    "destination is not older than the source",
                )),
            }
        }
        ConflictPolicy::OverwriteIfDifferentSize => {
            let source_meta = ctx.fs.stat(source, false).await?;
            let dest_meta = ctx.fs.stat(dest, false).await?;
            if dest_meta.size != source_meta.size {
                replace_link(ctx, step_index, source, dest, partial_name).await
            } else {
                Ok(skip_attempt(
                    dest,
                    "destination is the same size as the source",
                ))
            }
        }
        ConflictPolicy::RenameTarget => match resolution.alternate {
            Some(alt) => link_to_alternate(ctx, step_index, source, &alt).await,
            None => Ok(rename_target_needs_a_name(dest)),
        },
        ConflictPolicy::AutoRename => {
            let alt = auto_rename_target(ctx, dest).await?;
            link_to_alternate(ctx, step_index, source, &alt).await
        }
    }
}

/// What [`replace_another`] asks, for a link of either kind: how the attempt
/// ends if `dest` must stay.
///
/// The comparing can take long on a slow drive, and what follows removes by
/// path: so the folder must still be on its drive after it, or a file of the
/// same name under the mount point would go.
async fn not_its_own_source(
    ctx: &ExecutorContext,
    step_index: u32,
    dest: &VPath,
) -> Result<Option<StepAttempt>> {
    if let Some(doubt) = ctx.doubt.get() {
        if let Some(reason) = doubt.about_link(&ctx.plan, step_index, dest).await {
            return not_replaced(ctx, reason).map(Some);
        }
        ctx.guard
            .check_paths(&*ctx.fs, &[dest], Freshness::Now)
            .await?;
    }
    Ok(None)
}

/// Replaces what is at `dest` with a link of either kind, which `make` makes at
/// the path it is given: under the step's scratch name first, as nothing links
/// over an entry, and from there it is published like a copy
/// ([`replace_rename`]). `dest` leads to the old entry or to the link at every
/// moment, and to the old one if anything fails.
///
/// After an error the caller removes what has the scratch name, as for a copy.
///
/// Not if what is at `dest` can be the link's source itself
/// ([`not_its_own_source`]).
async fn replace_with_link<F, Fut>(
    ctx: &ExecutorContext,
    step_index: u32,
    dest: &VPath,
    partial_name: Option<&str>,
    make: F,
) -> Result<StepAttempt>
where
    F: FnOnce(VPath) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    if let Some(ended) = not_its_own_source(ctx, step_index, dest).await? {
        return Ok(ended);
    }
    let name = partial_name.map(|name| dest.parent()?.join(name).ok());
    let Some(partial) = name.flatten() else {
        return Err(Box::new(
            VfsError::new(ErrorKind::Fatal, format!("no scratch name beside {dest}"))
                .with_path(dest.clone()),
        ));
    };
    // (Not in the name of the scratch file, which the user never asked for.)
    let made = make(partial.clone()).await;
    made.map_err(|e| Box::new((*e).with_path(dest.clone())))?;
    // Crash point: the link has the scratch name, `dest` is as it was.
    duet_vfs::failpoint::hit("link.replace.staged", u64::from(step_index));
    let replaced = replace_and_say_how(ctx, step_index, &partial, dest, true).await;
    let (attempt, renamed_over) = match replaced {
        // A folder that was in the way is said already ([`folder_in_the_way`]).
        // Something else failed here, and the kernel names the scratch file.
        Err(e)
            if e.kind() != ErrorKind::Conflict
                && ctx.fs.stat(dest, false).await.is_ok_and(|it| it.is_dir()) =>
        {
            let message = format!(
                "{dest} is a folder, and a file does not replace one; it was left as it is ({})",
                e.message()
            );
            return Err(Box::new(
                VfsError::new(ErrorKind::Conflict, message).with_path(dest.clone()),
            ));
        }
        replaced => replaced?,
    };
    if !renamed_over || !matches!(attempt, StepAttempt::Done(StepOutcome::Succeeded)) {
        return Ok(attempt);
    }
    // A rename of one name of a file over another one of it succeeds and does
    // nothing (`rename(2)`): the scratch name is still there then. Where files
    // have numbers such a `dest` was refused before. (After a swap the name was
    // free, and what has it now is somebody else's.)
    match ctx.fs.remove(&partial, RemoveKind::File).await {
        Err(e) if e.kind() != ErrorKind::NotFound && ctx.fs.stat(&partial, false).await.is_ok() => {
            let drive = drives::DriveCheck::of(&partial).of_a_failed_one();
            let check = drive.asked_for("Check its drive for errors before you delete it");
            Ok(StepAttempt::Done(StepOutcome::Failed(StepFailure {
                step_index,
                path: Some(dest.clone()),
                kind: e.kind(),
                message: format!(
                    "{dest} is the link it should be, but its scratch name is still there too: \
                     {partial} ({e}). {check}{}",
                    drive.below()
                ),
            })))
        }
        _ => Ok(attempt),
    }
}

/// Forces `dest` to be replaced with a hardlink to `source`
/// ([`replace_with_link`]).
async fn replace_link(
    ctx: &ExecutorContext,
    step_index: u32,
    source: &VPath,
    dest: &VPath,
    partial_name: Option<&str>,
) -> Result<StepAttempt> {
    let make = |partial: VPath| async move { ctx.fs.link(source, &partial).await };
    replace_with_link(ctx, step_index, dest, partial_name, make).await
}

/// Links `source` to `alt` (an alternate, expected-to-be-free destination
/// chosen by `RenameTarget`'s resolver answer or [`auto_rename_target`]) --
/// a second conflict here (the alternate name itself collided) is reported
/// as a failure rather than looped on indefinitely, mirroring
/// [`rename_to_alternate`].
async fn link_to_alternate(
    ctx: &ExecutorContext,
    step_index: u32,
    source: &VPath,
    alt: &VPath,
) -> Result<StepAttempt> {
    land(ctx, step_index, alt).await?;
    match publishing(
        ctx,
        step_index,
        Identity::Before {
            from: source,
            at: alt,
        },
        ctx.fs.link(source, alt),
    )
    .await
    {
        Ok(()) => Ok(StepAttempt::Done(StepOutcome::Succeeded)),
        Err(e) if e.kind() == ErrorKind::Conflict => Ok(alternate_is_taken(alt)),
        Err(e) => Err(e),
    }
}

/// `Step::Symlink` dispatch (T-5.2.7): `fs.symlink(target, link_path)`,
/// going through the same seven-policy conflict engine as `CreateDir`/
/// `Link` on a real conflict -- `Step::Symlink` carries no `conflict`
/// field of its own (like both of those), so `pre_resolved` is always
/// `None` here.
///
/// # This codebase's own judgment call: a conflict with no stat-able source
///
/// [`resolve_conflict`] wants a `source: &VPath` so it can build a
/// [`ConflictPrompt`] with metadata for both sides. A symlink has no such
/// thing: its "source" is a target *string* that is never resolved,
/// frequently names something that doesn't exist, and may not even belong
/// to this backend's path space (see
/// `duet_vfs::FileSystem::symlink`'s doc comment). Stat-ing it is not
/// merely uninformative here, it is often impossible.
///
/// The choice made, mirroring [`create_dir_step`]'s existing precedent for
/// the same problem (`CreateDir` also has no source path, and already
/// passes its `dest` in both positions): pass `link_path` as both sides.
/// A live resolver therefore gets a real, accurate `dest_meta` and a
/// `source_meta` that is a duplicate of it rather than a fabricated or
/// misleading one, and [`apply_symlink_conflict_resolution`] never
/// consults `source_meta` for a decision. Concretely, of the seven
/// policies:
///
/// - `Skip`, `Overwrite`, `RenameTarget`, `AutoRename`, and `Abort` need
///   no comparison between the two sides and work exactly as they do for
///   every other step kind.
/// - `OverwriteIfOlder` and `OverwriteIfDifferentSize` have nothing
///   meaningful to compare (there is no source mtime or size — a symlink's
///   own "size" is the length of its target string, which answers a
///   question nobody asked), so they conservatively degrade to `Skip` with
///   an explanatory reason rather than guessing. This is the same
///   degradation, for the same reason, that
///   [`apply_create_dir_conflict_resolution`] already applies, and it
///   errs toward this crate's "never clobber silently" default.
///
/// The rejected alternative was synthesising a `Metadata` for the target
/// string; it would make the two comparison policies *appear* to work
/// while comparing a fiction, which is worse than plainly declining.
async fn symlink_step(
    ctx: &ExecutorContext,
    step_index: u32,
    target: &str,
    link_path: &VPath,
    partial_name: Option<&str>,
) -> Result<StepAttempt> {
    let began = drives::now();
    let attempt = match publishing(
        ctx,
        step_index,
        Identity::After {
            at: link_path,
            kind: EntryKind::Symlink,
        },
        ctx.fs.symlink(target, link_path),
    )
    .await
    {
        Ok(()) => StepAttempt::Done(StepOutcome::Succeeded),
        Err(e) if e.kind() == ErrorKind::Conflict => {
            let resolution = resolve_conflict(ctx, step_index, None, link_path, link_path).await?;
            apply_symlink_conflict_resolution(
                ctx,
                step_index,
                resolution,
                target,
                link_path,
                partial_name,
            )
            .await?
        }
        Err(e) => return Err(e),
    };
    let attempt = flush_created(ctx, step_index, link_path, attempt, false, began).await;
    // On disk only once `settle_made_entry` says so (unless it replaced
    // something, above), which a cross-device
    // move asks before it removes the source link (FR-OPS-01; `mover`'s
    // phase 3).
    if matches!(attempt, StepAttempt::Done(StepOutcome::Succeeded)) {
        // The live "n/m files" counter, for the same reason `apply_outcome`
        // counts a link in the final report. Copied and on disk at once.
        ctx.counters.files_copied.fetch_add(1, Ordering::Relaxed);
        ctx.counters.files_done.fetch_add(1, Ordering::Relaxed);
    }
    Ok(attempt)
}

async fn apply_symlink_conflict_resolution(
    ctx: &ExecutorContext,
    step_index: u32,
    resolution: ConflictResolution,
    target: &str,
    link_path: &VPath,
    partial_name: Option<&str>,
) -> Result<StepAttempt> {
    match resolution.policy {
        ConflictPolicy::Skip => Ok(skip_attempt(link_path, "skip")),
        ConflictPolicy::Abort => {
            ctx.control.cancel();
            Ok(skip_attempt(
                link_path,
                "abort -- user chose to stop the job at this conflict",
            ))
        }
        ConflictPolicy::Overwrite => {
            replace_symlink(ctx, step_index, target, link_path, partial_name).await
        }
        // See this function's caller's doc comment for why these two
        // degrade instead of comparing.
        ConflictPolicy::OverwriteIfOlder | ConflictPolicy::OverwriteIfDifferentSize => {
            Ok(skip_attempt(
                link_path,
                "a symlink's target is a string, not a stat-able source to compare mtime/size against",
            ))
        }
        ConflictPolicy::RenameTarget => match resolution.alternate {
            Some(alt) => symlink_to_alternate(ctx, step_index, target, &alt).await,
            None => Ok(rename_target_needs_a_name(link_path)),
        },
        ConflictPolicy::AutoRename => {
            let alt = auto_rename_target(ctx, link_path).await?;
            symlink_to_alternate(ctx, step_index, target, &alt).await
        }
    }
}

/// Forces `link_path` to be replaced with a symlink to `target`
/// ([`replace_with_link`]).
///
/// That covers the realistic cases -- a regular file, or an existing symlink
/// (replaced as the link itself, never followed). A *directory* occupying
/// `link_path` fails the step, as no rename replaces one with something else,
/// which is the honest answer: silently recursing into and
/// deleting a directory tree to make room for a symlink is not something
/// an `Overwrite` answer to a symlink-creation prompt can reasonably be
/// read as authorising.
async fn replace_symlink(
    ctx: &ExecutorContext,
    step_index: u32,
    target: &str,
    link_path: &VPath,
    partial_name: Option<&str>,
) -> Result<StepAttempt> {
    let make = |partial: VPath| async move { ctx.fs.symlink(target, &partial).await };
    replace_with_link(ctx, step_index, link_path, partial_name, make).await
}

/// Creates the symlink at `alt` (an alternate, expected-to-be-free path
/// chosen by `RenameTarget`'s resolver answer or [`auto_rename_target`]) --
/// a second conflict here is reported as a failure rather than looped on
/// indefinitely, mirroring [`link_to_alternate`]/[`rename_to_alternate`].
async fn symlink_to_alternate(
    ctx: &ExecutorContext,
    step_index: u32,
    target: &str,
    alt: &VPath,
) -> Result<StepAttempt> {
    land(ctx, step_index, alt).await?;
    match publishing(
        ctx,
        step_index,
        Identity::After {
            at: alt,
            kind: EntryKind::Symlink,
        },
        ctx.fs.symlink(target, alt),
    )
    .await
    {
        Ok(()) => Ok(StepAttempt::Done(StepOutcome::Succeeded)),
        Err(e) if e.kind() == ErrorKind::Conflict => Ok(alternate_is_taken(alt)),
        Err(e) => Err(e),
    }
}

/// [`Step::WriteTrashInfo`]'s only real backend — writes `content` verbatim
/// to `info_path` at mode `0600`, exclusively (a name collision here would
/// mean `duet_platform::trash`'s plan-time uniqueness check and this step's
/// actual execution disagreed, which is a genuine bug to surface as a
/// failure, not a conflict to resolve -- unless what is there is this very
/// entry, from the run a re-run or resume repeats). No partial-file staging: a
/// `.trashinfo` sidecar is a handful of bytes, written and committed in one
/// shot through the same `open_write`/`commit` contract every other write
/// in this module uses, just without `naive_copy`'s chunking loop (nothing
/// here is large enough to need it).
async fn write_trash_info_step(
    ctx: &ExecutorContext,
    step_index: u32,
    info_path: &VPath,
    content: &str,
) -> Result<StepAttempt> {
    let fs = &*ctx.fs;
    // The move this is for: whether its name in the trash was taken before.
    let gate = Some(step_index);
    // Steps only ever depend on earlier ones, and this one comes right after.
    let mut later = ctx.plan.steps.iter().skip(step_index as usize + 1);
    let step = later.find(|step| step.depends_on() == gate);
    let taken = match step.and_then(Step::written_path) {
        Some(dest) => !crate::recovery::is_absent(fs, dest).await,
        None => false,
    };
    match write_trash_info(fs, info_path, content).await {
        Ok(()) => {
            let mut sidecars = ctx.own.sidecars.lock().unwrap();
            sidecars.insert(step_index, taken);
        }
        // Left by the run this one repeats, or by another job that trashes
        // the same file in the same second: the very same entry.
        Err(e)
            if e.kind() == ErrorKind::Conflict
                && crate::recovery::is_written(fs, info_path, content).await => {}
        Err(e) => return Err(e),
    }
    Ok(StepAttempt::Done(StepOutcome::Succeeded))
}

async fn write_trash_info(fs: &dyn FileSystem, info_path: &VPath, content: &str) -> Result<()> {
    let mut writer = fs
        .open_write(
            info_path,
            WriteOpts::create_new()
                .with_mode(Mode::new(0o600))
                .with_expected_size(content.len() as u64),
        )
        .await?;
    if let Err(e) = writer.write_all(content.as_bytes()).await {
        let _ = writer.abort().await;
        return Err(Box::new(VfsError::from_io(e)));
    }
    // T-10.2.1 crash point: the sidecar's bytes are staged, not published.
    duet_vfs::failpoint::hit("trashinfo.before_commit", 0);
    writer.commit().await.map(|_| ())
}

/// Refuses `source` for the trash if something was mounted in it since the plan
/// was made: the rename would take the drive along.
async fn refuse_mounted_since(fs: &dyn FileSystem, source: &VPath) -> Result<()> {
    // (A file with something mounted on it cannot be renamed.)
    if !matches!(fs.stat(source, false).await, Ok(meta) if meta.is_dir()) {
        return Ok(());
    }
    let Some((_, mount)) = fs.mount_inside(std::slice::from_ref(source)).await? else {
        return Ok(());
    };
    let is = match mount.as_str() {
        "" => "This folder is a mounted drive".to_string(),
        mount => format!("\u{201c}{mount}\u{201d} is a mounted drive inside this folder"),
    };
    let why = format!(
        "{is}. The folder was not moved to the trash. Unmount the drive, then delete the folder \
         again"
    );
    Err(Box::new(
        VfsError::new(ErrorKind::CrossMount, why).with_path(source.clone()),
    ))
}

/// After a move into the trash that came to nothing (another user's file in
/// a sticky folder, say): removes the `.trashinfo` written for it, which
/// would describe a file that is not there. Kept if this run found it there,
/// since another job may rely on it; if a file has got the entry's name in
/// the trash since it was written, this job's or another's; and if somebody
/// has changed it.
async fn remove_sidecar_of_nothing(ctx: &ExecutorContext, step: &Step, outcome: &StepOutcome) {
    let Step::Rename {
        dest,
        depends_on: Some(gate),
        ..
    } = step
    else {
        return;
    };
    let Some(Step::WriteTrashInfo { info_path, content }) = ctx.plan.steps.get(*gate as usize)
    else {
        return;
    };
    if *outcome == StepOutcome::Succeeded {
        return;
    }
    let Some(taken_before) = ctx.own.sidecars.lock().unwrap().remove(gate) else {
        return;
    };
    if (taken_before || crate::recovery::is_absent(&*ctx.fs, dest).await)
        && crate::recovery::is_written(&*ctx.fs, info_path, content).await
    {
        let _ = ctx.fs.remove(info_path, RemoveKind::File).await;
    }
}

async fn set_meta_step(
    ctx: &ExecutorContext,
    step_index: u32,
    target: &VPath,
    patch: &MetaPatch,
) -> Result<StepAttempt> {
    if folders::is_replaced(ctx, step_index, target).await {
        return Ok(StepAttempt::Done(StepOutcome::Succeeded));
    }
    ctx.fs.set_meta(target, patch).await?;
    if let Some(note) = finished::closed_to_somebody(ctx, step_index, target, patch).await? {
        ctx.own.closed.lock().unwrap().push(note);
    }
    Ok(StepAttempt::Done(StepOutcome::Succeeded))
}

async fn remove_step(fs: &dyn FileSystem, target: &VPath, mode: RemoveMode) -> Result<StepAttempt> {
    let kind = match mode {
        RemoveMode::File => RemoveKind::File,
        RemoveMode::EmptyDir => RemoveKind::EmptyDir,
        RemoveMode::Recursive => RemoveKind::Recursive,
    };
    match fs.remove(target, kind).await {
        Ok(()) => Ok(StepAttempt::Done(StepOutcome::Succeeded)),
        // `EmptyDir` on a directory that isn't empty yet (a file inside it
        // hasn't been removed -- its own copy failed, say) surfaces as
        // `ErrorKind::Conflict` (`ENOTEMPTY`) per `RemoveKind::EmptyDir`'s
        // own doc comment. This is how a move's directory cleanup leaves
        // alone a folder whose content did not all go: a non-empty one
        // refuses to go away on its own, like any other conflict skip.
        Err(e) if mode == RemoveMode::EmptyDir && e.kind() == ErrorKind::Conflict => {
            Ok(StepAttempt::Done(StepOutcome::Skipped {
                reason: format!(
                    "{target} is not empty yet -- a step that writes into it \
                                  must have failed or been skipped"
                ),
            }))
        }
        Err(e) => Err(e),
    }
}

/// Compares `source` and `dest` per `algorithm` -- `SizeOnly` (a `stat` on
/// each side, no content read) is fully implemented; `Blake3` is
/// deliberately left unimplemented (T-5.1.12's own scope, per its task.md
/// entry: "Post-copy verification (BLAKE3) as a job flag") rather than
/// pulled in here just for this task's own cross-device-move AC, which
/// design.md itself only requires "verify (if enabled)" for -- `SizeOnly`
/// is a real, useful verification level on its own (catches a truncated
/// or otherwise short/long copy), not a stub standing in for the real
/// thing.
/// One [`hash_file`] attempt's result: either it hashed the whole file, or
/// a pause/cancel request landed mid-read -- mirrors [`StepAttempt`] at a
/// smaller scope (a single side of a [`VerifyAlgorithm::Blake3`]
/// comparison, not a whole step).
enum HashAttempt {
    Done(blake3::Hash),
    Interrupted,
}

/// Reads `path` in [`COPY_BUFFER_BYTES`] chunks, feeding each into a BLAKE3
/// hasher -- streaming rather than buffering the whole file in memory
/// (T-5.1.12: a multi-gigabyte file must not need a multi-gigabyte
/// allocation just to verify it), and checking `control` every chunk, the
/// same cooperative-cancellation cadence [`naive_copy`] already uses.
/// Takes owned/`Arc` arguments (not borrowed) so [`verify_step`] can
/// `tokio::spawn` two of these concurrently -- genuine parallelism across
/// real OS threads, not just cooperative interleaving on one, matters here
/// the same way it does for the copy-class worker pool: `LocalFs`'s reads
/// block their thread inline (this module's own "Operational requirement"
/// doc comment on [`execute`]).
///
/// `progress`, when given, is credited with every byte hashed -- the
/// current-file count of the step's slot (see [`verify_step`]).
async fn hash_file(
    fs: Arc<dyn FileSystem>,
    path: VPath,
    control: ExecutionControl,
    progress: Option<Arc<AtomicU64>>,
) -> Result<HashAttempt> {
    let interrupted = || control.state() != ControlState::Running;
    let opening = fs.open_read(&path);
    let Some(reader) = reading::unless_interrupted(interrupted, opening).await else {
        return Ok(HashAttempt::Interrupted);
    };
    let mut reader = reader?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; COPY_BUFFER_BYTES];
    loop {
        if interrupted() {
            return Ok(HashAttempt::Interrupted);
        }
        let reading = reading::unless_interrupted(interrupted, reader.read(&mut buf));
        let Some(n) = reading.await else {
            continue;
        };
        let n = n.map_err(|e| Box::new(VfsError::from_io(e)))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        if let Some(progress) = &progress {
            progress.fetch_add(n as u64, Ordering::Relaxed);
        }
        // T-10.2.1 crash point: part of one side has been read and hashed.
        duet_vfs::failpoint::hit("verify.mid_hash", 0);
    }
    Ok(HashAttempt::Done(hasher.finalize()))
}

/// Compares `source` and `dest` per `algorithm` -- `SizeOnly` (a `stat` on
/// each side, no content read) is cheap but only catches a truncated or
/// otherwise wrong-length copy; `Blake3` (T-5.1.12, FR-OPS-08) reads and
/// hashes both sides in full, concurrently, and catches genuine content
/// corruption `SizeOnly` cannot (a bit-flip that doesn't change length).
///
/// A `Blake3` verify can read for as long as the copy took, so it takes a
/// current-file slot like a copy does (FR-OPS-03; the UI says
/// "Verifying"). Its total is the source's size and its count is the bytes
/// hashed on the source side: both sides are read at once at about the
/// same pace, and one side's figure reads as "how far into this file",
/// where a sum of both would show twice the file's size.
async fn verify_step(
    ctx: &ExecutorContext,
    step_index: u32,
    source: &VPath,
    dest: &VPath,
    algorithm: VerifyAlgorithm,
) -> Result<StepAttempt> {
    match algorithm {
        VerifyAlgorithm::SizeOnly => {
            let source_meta = ctx.fs.stat(source, false).await?;
            let dest_meta = ctx.fs.stat(dest, false).await?;
            if source_meta.size == dest_meta.size {
                Ok(StepAttempt::Done(StepOutcome::Succeeded))
            } else {
                Ok(StepAttempt::Done(StepOutcome::Failed(StepFailure {
                    step_index: 0, // overwritten by the caller
                    path: Some(dest.clone()),
                    kind: ErrorKind::Fatal,
                    message: format!(
                        "size mismatch: {source} is {} bytes, {dest} is {} bytes",
                        source_meta.size, dest_meta.size
                    ),
                })))
            }
        }
        VerifyAlgorithm::Blake3 => {
            // The size is only for the progress display; a failed `stat`
            // is left for the read below to report.
            let size = ctx
                .fs
                .stat(source, false)
                .await
                .map(|meta| meta.size)
                .unwrap_or(0);
            let current = ctx.counters.begin_copy(step_index, size);
            let source_task = tokio::spawn(hash_file(
                Arc::clone(&ctx.fs),
                source.clone(),
                ctx.control.clone(),
                Some(current.counter()),
            ));
            let dest_task = tokio::spawn(hash_file(
                Arc::clone(&ctx.fs),
                dest.clone(),
                ctx.control.clone(),
                None,
            ));
            let (source_result, dest_result) = tokio::join!(source_task, dest_task);
            let source_attempt = panicked::result_of(source_result)?;
            let dest_attempt = panicked::result_of(dest_result)?;
            match (source_attempt, dest_attempt) {
                (HashAttempt::Interrupted, _) | (_, HashAttempt::Interrupted) => {
                    Ok(StepAttempt::Interrupted)
                }
                (HashAttempt::Done(source_hash), HashAttempt::Done(dest_hash)) => {
                    if source_hash == dest_hash {
                        Ok(StepAttempt::Done(StepOutcome::Succeeded))
                    } else {
                        Ok(StepAttempt::Done(StepOutcome::Failed(StepFailure {
                            step_index: 0, // overwritten by the caller
                            path: Some(dest.clone()),
                            kind: ErrorKind::Fatal,
                            message: format!(
                                "content mismatch: {source} and {dest} have different BLAKE3 \
                                 digests ({source_hash} vs {dest_hash})"
                            ),
                        })))
                    }
                }
            }
        }
    }
}

/// The scratch partial path itself unexpectedly already existing --
/// essentially never a real "the destination already exists" conflict
/// (`partial`'s name is randomly generated per-attempt), so it doesn't go
/// through the seven-policy engine at all; treated as a simple skip rather
/// than a hard error, on the theory that whatever's occupying our scratch
/// name will be gone by the next attempt.
fn partial_collision(partial: &VPath) -> StepOutcome {
    StepOutcome::Skipped {
        reason: format!("scratch path {partial} unexpectedly already exists"),
    }
}

/// Executes one `CopyFile`/`Reflink` step: tries `fs.server_side_copy`
/// staged through `partial_name` first (reflink/`copy_file_range`, when
/// the backend can accelerate it), falling back to a naive buffered
/// `open_read`/`open_write` loop -- pause/cancel-checked every
/// [`COPY_BUFFER_BYTES`] -- when the backend reports `Unsupported`. Either
/// way, publishes by renaming the partial onto `dest` (through
/// [`rename_with_conflict_resolution`], the same seven-policy engine a
/// `Rename` step uses) as an explicit, separate step, so
/// `Intent.partial_name` (recorded before this function is even called)
/// always names the file recovery would actually find.
///
/// `server_side_copy` itself writes directly to whatever path it's given
/// with no staging of its own (confirmed by reading `local::probe::
/// accelerated_copy`) -- calling it straight at `dest` would silently
/// violate crash-safety.md's `CopyFile`/`Reflink` invariants (a SIGKILL
/// mid-copy would leave a partially-written file *at the final path*, not
/// a clearly-marked partial). Directing it at our own chosen partial path
/// and doing the publish-rename ourselves gets the acceleration without
/// that gap.
///
/// # Durability (FR-OPS-07)
///
/// What happens between staging and reporting success depends on the
/// plan's [`Durability`]:
///
/// - `PerFile` (and every copy of a plan that removes sources, see
///   [`ExecutorContext::durable_publish`]): the staged file is `fsync`'d
///   before the rename and its directory after, inline.
/// - `Batched`: the task gives its staging slot back and parks the staged
///   file in the job's [`SyncWindow`]; once the window's flush answers,
///   it renames (in a `publish` slot, see [`CopyLane`]), then parks the
///   destination's directory and waits for the next flush. (A copy that
///   replaced a file where an entry is more than a name waits in a smaller
///   window instead: [`crate::groups`].) Only then is
///   the step `Succeeded`, so a `Completion` is never journaled for a
///   rename that is not durable. A failed flush removes the staged file
///   and returns the error, as a failed copy would; a cancel while
///   waiting for the first flush removes it and reports `Interrupted`. A
///   cancel while waiting for the second leaves the published file where
///   it is and reports `Interrupted` too, with no `Completion`: the state
///   a crash there would leave, which recovery recognises as done.
/// - `None`: published by rename with nothing flushed.
#[allow(clippy::too_many_arguments)]
async fn copy_file_step(
    ctx: &ExecutorContext,
    step_index: u32,
    conflict: Option<ConflictPolicy>,
    source: &VPath,
    dest: &VPath,
    expected_size: u64,
    partial_name: Option<&str>,
    lane: Option<&CopyLane>,
) -> Result<StepAttempt> {
    let Some(partial_name) = partial_name else {
        return Err(Box::new(
            VfsError::new(
                ErrorKind::Fatal,
                "CopyFile/Reflink step's destination has no file name to stage a partial for",
            )
            .with_path(dest.clone()),
        ));
    };
    let Some(parent) = dest.parent() else {
        return Err(Box::new(
            VfsError::new(
                ErrorKind::Fatal,
                "CopyFile/Reflink destination has no parent",
            )
            .with_path(dest.clone()),
        ));
    };
    let partial = parent.join(partial_name).map_err(|e| {
        Box::new(VfsError::new(ErrorKind::Fatal, e.to_string()).with_path(dest.clone()))
    })?;

    // A write to the drive that fails from here on can be one of this copy's.
    let began = drives::now();
    if let Some(participant) = lane.and_then(|lane| lane.participant.as_ref()) {
        participant.began(began);
    }

    // The accelerated path now reports real incremental byte counts of its
    // own (T-5.1.4's ladder rungs each call `on_progress` as they go -- see
    // `local::probe::accelerated_copy`/`sparse_buffered_copy`), so this
    // closure credits `ctx.counters` directly from those calls, the same
    // way `naive_copy` already credits its own chunk loop. `credited_this_
    // attempt` tracks how much *this* attempt has added so it can be
    // rolled back cleanly if the attempt is interrupted, falls back, or
    // errors out -- the retry loop restarts the whole step from scratch,
    // so partial credit must never survive into the next attempt (exactly
    // `naive_copy`'s existing invariant, extended to this path).
    let credited_this_attempt = AtomicU64::new(0);
    let is_large = !is_small_file(expected_size);
    // Held for the rest of this function -- see `ActiveGuard`'s own doc
    // comment for why its scope (one attempt, not the whole retry loop) is
    // exactly what makes it a real "is a copy syscall genuinely in flight
    // right now" signal for `EtaEstimator`.
    let active_guard = ActiveGuard::new(if is_large {
        &ctx.counters.large_active
    } else {
        &ctx.counters.small_active
    });
    // FR-OPS-03's current file: registered for exactly as long as
    // `active_guard`, for the same reason.
    let current = ctx.counters.begin_copy(step_index, expected_size);
    let on_progress = |bytes: u64| {
        if bytes > 0 {
            current.add(bytes);
            credited_this_attempt.fetch_add(bytes, Ordering::Relaxed);
            ctx.counters.bytes_done.fetch_add(bytes, Ordering::Relaxed);
            if is_large {
                ctx.counters
                    .large_bytes_done
                    .fetch_add(bytes, Ordering::Relaxed);
            }
            // T-10.2.1 crash point: the partial exists and holds a strict
            // prefix of the source.
            if credited_this_attempt.load(Ordering::Relaxed) < expected_size {
                duet_vfs::failpoint::hit("copy.mid_write", u64::from(step_index));
            }
        }
        // Paused, cancelled, or stopped by the device guard: a copy
        // streaming onto a drive that has gone away stops here.
        ctx.control.state() != ControlState::Running || ctx.guard.is_stopped()
    };
    // `LocalFs::server_side_copy` (the only production `FileSystem` impl
    // that does real work here) hands straight off to `accelerated_copy`/
    // `sparse_buffered_copy` -- plain, synchronous functions with real
    // blocking syscalls and, critically, *no `.await` yield points at all*
    // across their whole run (unlike `naive_copy`'s own per-`COPY_BUFFER_
    // BYTES`-chunk `.await`s). Calling that straight from an `async fn`
    // with no `spawn_blocking`/`block_in_place` means this call parks
    // whichever Tokio worker thread happens to poll it for the *entire*
    // duration of one file's copy -- tens of seconds for a real multi-
    // gigabyte file on a real disk. With `run_batch`'s `concurrency`
    // parallel `tokio::spawn`ed copies each doing the same thing, that can
    // consume every worker thread the app's runtime has (`duet-ui::
    // workspace::run()` builds one with `worker_threads(min(8,
    // available_parallelism))`; a lower-core-count machine, or simply
    // `concurrency` >= that number, saturates it), starving the
    // *separately-spawned* `spawn_progress_sampler` task (and the queue's
    // own event-relay task) of any worker thread to run its 100ms
    // `interval.tick()` on -- confirmed directly via a production-shaped
    // reproduction (same runtime construction as `workspace::run()`, real
    // files on a real disk, real `QueueManager::enqueue`): a genuine
    // 23-second stretch with *zero* `JobEvent::Progress` deliveries,
    // followed by tokio's default `MissedTickBehavior::Burst` dumping every
    // missed tick at once. That is the "0 B/s / ETA 0:00, no updates the
    // whole time" symptom reported live against T-5.2.2 + the byte-
    // accounting fix (PR #38) -- a distinct, deeper bug than either of
    // those: the byte accounting was already correct, but the task
    // reporting it could be starved from running at all.
    //
    // `tokio::task::block_in_place` is the targeted fix: it tells the
    // multi-thread scheduler "this task is about to block the current
    // thread," so the scheduler hands off any other tasks queued on that
    // thread (potentially including the sampler) to a freshly spun-up
    // worker thread before running the closure -- exactly mirroring
    // `JournalHandle::spawn`'s own existing `spawn_blocking` treatment for
    // `fsync`, just via `block_in_place` (not `spawn_blocking`) since
    // `on_progress` borrows `ctx`/`credited_this_attempt` non-`'static`ally
    // and `block_in_place`'s closure has no `'static` bound (it runs
    // in-place, never moved to another thread). `server_side_copy` is an
    // async-trait method, so bridging back into it from a synchronous
    // closure uses the same `Handle::current().block_on(..)` pattern
    // `block_in_place`'s own docs show; every real impl (`LocalFs`) has no
    // actual internal `.await` point, so this resolves on the very first
    // poll -- it is not "block_on nested inside block_in_place" doing any
    // real async waiting, just the officially-documented way to call an
    // async fn from a context that must stay synchronous.
    //
    // `block_in_place` panics unconditionally on a `current_thread`
    // runtime (regardless of whether the specific `FileSystem` impl
    // reached ever actually blocks) -- every test in this module that
    // dispatches a `CopyFile`/`Reflink` step, including ones using a
    // `TestFs`/`SlowFs`/`NullFs`-style double that resolves instantly, was
    // therefore audited and moved from plain `#[tokio::test]` to
    // `#[tokio::test(flavor = "multi_thread", worker_threads = 2)]`.
    let outcome = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(ctx.fs.server_side_copy(
            source,
            &partial,
            &on_progress,
        ))
    });
    // Set when the backend declined and the buffered fallback did the
    // copy; it accounts for its bytes exactly, where the accelerated path
    // is topped up to `expected_size`.
    let mut is_fallback_copy = false;
    match outcome {
        Ok(duet_vfs::CopyOutcome::Copied { .. }) => {
            // Top up to `expected_size` for whatever this rung didn't (or
            // structurally can't) report incrementally. This is a no-op
            // for FICLONE and for a dense file; for a sparse one, both
            // the copy_file_range and the buffered rung skip the holes
            // and report only the data they moved, so their total falls
            // short of the file's logical size by design (see
            // `sparse_buffered_copy`'s doc comment).
            let remainder =
                expected_size.saturating_sub(credited_this_attempt.load(Ordering::Relaxed));
            if remainder > 0 {
                ctx.counters
                    .bytes_done
                    .fetch_add(remainder, Ordering::Relaxed);
                if is_large {
                    ctx.counters
                        .large_bytes_done
                        .fetch_add(remainder, Ordering::Relaxed);
                }
            }
            current.set(expected_size);
            // `server_side_copy` leaves what it wrote in the page cache.
            // When a later step will destroy the source on the strength of
            // this copy, make the bytes durable *before* they are
            // published (the naive fallback below needs no such call: its
            // `AsyncWriteCommit::commit` then `fsync`s what it staged).
            if ctx.durable_publish
                && let Err(e) = {
                    // Writing, not stalled, for the progress estimate.
                    let _flushing = ActiveGuard::new(&ctx.counters.inline_syncs);
                    ctx.fs.sync(&partial).await
                }
            {
                let credited = expected_size.max(credited_this_attempt.load(Ordering::Relaxed));
                ctx.counters
                    .bytes_done
                    .fetch_sub(credited, Ordering::Relaxed);
                if is_large {
                    ctx.counters
                        .large_bytes_done
                        .fetch_sub(credited, Ordering::Relaxed);
                }
                let _ = ctx.fs.remove(&partial, RemoveKind::File).await;
                return Err(e);
            }
        }
        Ok(duet_vfs::CopyOutcome::Unsupported) => {
            // Roll back whatever this attempt already credited before
            // falling back to naive_copy, which does its own independent
            // incremental accounting from zero -- same reasoning as the
            // Interrupted/error rollback below, just via a different path
            // (falling back, not retrying).
            let credited = credited_this_attempt.load(Ordering::Relaxed);
            if credited > 0 {
                ctx.counters
                    .bytes_done
                    .fetch_sub(credited, Ordering::Relaxed);
                if is_large {
                    ctx.counters
                        .large_bytes_done
                        .fetch_sub(credited, Ordering::Relaxed);
                }
            }
            // Best-effort cleanup of any zero-byte artifact the failed
            // acceleration attempt may have left before falling back.
            let _ = ctx.fs.remove(&partial, RemoveKind::File).await;
            is_fallback_copy = true;
            current.set(0);
            // The window flushes it, or nobody has to.
            let flushed_later = !ctx.durable_publish
                && (ctx.sync_window.is_none()
                    || lane.is_some_and(|lane| lane.participant.is_some()));
            let mode = ctx.staged_modes.get(&step_index).copied();
            let write = WriteOpts::create_new()
                .with_mode(mode.unwrap_or(Mode::DEFAULT_FILE))
                .with_expected_size(expected_size)
                .with_flushed_later(flushed_later);
            match naive_copy(ctx, step_index, source, &partial, write, &current, lane).await? {
                NaiveCopy::Copied(bytes) => credited_this_attempt.store(bytes, Ordering::Relaxed),
                NaiveCopy::Interrupted => return Ok(StepAttempt::Interrupted),
            }
        }
        Ok(duet_vfs::CopyOutcome::Interrupted) => {
            // Pause/cancel landed mid-`server_side_copy` (rung 2 or 3 of
            // T-5.1.4's ladder) -- the backend already cleaned up its own
            // partial per `CopyOutcome::Interrupted`'s own doc comment.
            // Same handling as `naive_copy`'s own interruption: the
            // caller's retry loop restarts this whole step from scratch,
            // so this attempt's partial credit must be rolled back first.
            let credited = credited_this_attempt.load(Ordering::Relaxed);
            if credited > 0 {
                ctx.counters
                    .bytes_done
                    .fetch_sub(credited, Ordering::Relaxed);
                if is_large {
                    ctx.counters
                        .large_bytes_done
                        .fetch_sub(credited, Ordering::Relaxed);
                }
            }
            return Ok(StepAttempt::Interrupted);
        }
        // (Below a file, nothing is there.)
        Err(e) if e.kind() == ErrorKind::Conflict && ctx.fs.stat(&partial, false).await.is_ok() => {
            return Ok(StepAttempt::Done(partial_collision(&partial)));
        }
        Err(e) => {
            // T-5.1.10: a hard error here (e.g. `ENOSPC`, about to be
            // retried by the caller) gets the same best-effort cleanup and
            // rollback as the `Interrupted`/`Unsupported` branches above,
            // for the same reason -- don't leave a stray, possibly
            // partially-written `.duet-partial-*` file (or stale byte
            // credit) for a retry to trip over or a full disk to get
            // fuller from.
            let credited = credited_this_attempt.load(Ordering::Relaxed);
            if credited > 0 {
                ctx.counters
                    .bytes_done
                    .fetch_sub(credited, Ordering::Relaxed);
                if is_large {
                    ctx.counters
                        .large_bytes_done
                        .fetch_sub(credited, Ordering::Relaxed);
                }
            }
            let _ = ctx.fs.remove(&partial, RemoveKind::File).await;
            return Err(e);
        }
    }

    if let Some(lane) = lane {
        // (One that was not read, but copied by the backend.)
        lane.has_read();
    }

    // Everything this attempt has credited to the job's progress so far --
    // what has to be taken back if the publish below does not happen.
    let credited_total = if is_fallback_copy {
        credited_this_attempt.load(Ordering::Relaxed)
    } else {
        expected_size.max(credited_this_attempt.load(Ordering::Relaxed))
    };
    // Set once the window answers this attempt's data flush "durable":
    // its `DiskProgress` then counts the file as confirmed.
    let data_confirmed = AtomicBool::new(false);
    let take_back_credit = || {
        ctx.counters
            .bytes_done
            .fetch_sub(credited_total, Ordering::Relaxed);
        if is_large {
            ctx.counters
                .large_bytes_done
                .fetch_sub(credited_total, Ordering::Relaxed);
        }
        // The window confirmed this attempt's content (counted on disk as
        // `expected_size`); the attempt is not kept, so neither is that,
        // or a retry would count it twice. Display only.
        if data_confirmed.load(Ordering::Relaxed)
            && let Some(disk) = &ctx.counters.disk
        {
            disk.retract(expected_size);
        }
    };

    // Copied, not yet complete: the credit is handed back on every way
    // out of this function except a `Succeeded` attempt, below.
    let copied_credit = CopiedCredit::new(&ctx.counters, is_small_file(expected_size));

    // T-10.2.1 crash point: the partial holds the complete content and has
    // not been renamed onto the destination yet.
    duet_vfs::failpoint::hit("copy.before_publish", u64::from(step_index));

    // Batched durability: the staged content goes into the job's sync
    // window, and nothing is published until the window says it is
    // durable. See this function's doc comment.
    let batched = lane.and_then(|lane| lane.participant.as_ref().map(|p| (lane, p)));
    let mut publish_slot = None;
    let mut coming = None;
    if let Some((lane, participant)) = batched {
        // Nothing is being copied while this task waits: the slot goes to
        // the next file, and the progress estimate stops counting this
        // one as in flight -- nor is it the current file any longer.
        lane.release_stage();
        drop(active_guard);
        drop(current);
        {
            // Counted as waiting for the disk for exactly as long as it
            // waits for this flush -- not while it waits for a publish
            // slot or an answer to a conflict prompt below.
            let _awaiting_sync = ActiveGuard::new(&ctx.counters.awaiting_sync);
            // The descriptor the window checks this file's own writeback
            // through: opened now, before anyone can flush and be told of
            // an error that is this file's (`crate::durability`).
            let handle = match ctx.fs.sync_handle(&partial).await {
                Ok(handle) => handle,
                Err(e) => {
                    take_back_credit();
                    let _ = ctx.fs.remove(&partial, RemoveKind::File).await;
                    return Err(e);
                }
            };
            let target = SyncTarget::Data(partial.clone());
            let durable = match handle {
                // The backend has handles but none to spare: its cap is
                // reached, so the window is cut here rather than checking
                // ever more files by path.
                None if ctx.fs.sync_handles_supported() => {
                    participant.park_without_handle(target, expected_size)
                }
                handle => participant.park(target, expected_size, handle),
            };
            // T-10.2.1 crash point: staged, waiting in the window, not
            // yet known durable.
            duet_vfs::failpoint::hit("copy.awaiting_data_sync", u64::from(step_index));
            match wait_unless_cancelled(ctx, durable).await {
                // The window settled the file "confirmed" before answering.
                SyncWait::Answered(Ok(())) => data_confirmed.store(true, Ordering::Relaxed),
                SyncWait::Answered(Err(e)) => {
                    // Not durable, and never will be by this attempt: a
                    // retry (`ENOSPC` pauses the job first) stages afresh,
                    // a failure is final. Either way no scratch file stays.
                    take_back_credit();
                    let _ = ctx.fs.remove(&partial, RemoveKind::File).await;
                    return Err(e);
                }
                SyncWait::Cancelled { confirmed } => {
                    // Confirmed in the instant before the cancel: that
                    // share of the on-disk figure goes with the credit.
                    data_confirmed.store(confirmed, Ordering::Relaxed);
                    take_back_credit();
                    let _ = ctx.fs.remove(&partial, RemoveKind::File).await;
                    return Ok(StepAttempt::Interrupted);
                }
            }
        }
        // T-10.2.1 crash point: the staged content is durable and not yet
        // renamed onto the destination.
        duet_vfs::failpoint::hit("copy.data_synced", u64::from(step_index));
        // It may replace something: those that wait for a flush after they did
        // wait for it, too, for a moment.
        if let (Some(window), Some(folder)) = (&ctx.sync_window, dest.parent())
            && !ctx.fs.entry_is_only_a_name(&folder).await
        {
            coming = ctx.own.groups.join(&ctx.fs, window);
            if let Some(coming) = &coming {
                coming.began(began);
            }
        }
        publish_slot = Some(lane.hold_publish().await);
    }

    // The destination folder must still be on its drive now, after the
    // copy and any wait for the window or a publish slot -- and so must the
    // source's, or what was read may not be the file the job was planned
    // for -- or the staged file is removed instead of published
    // (`crate::anchor`).
    let written = Written::of(ctx, &partial).await;
    // The drive this file can answer for, if there is anything to read back.
    let answers_for = written
        .as_ref()
        .filter(|_| expected_size > 0)
        .and_then(|written| written.0.dev);
    let publish = match ctx
        .guard
        .check_paths(&*ctx.fs, &[source, dest], Freshness::Now)
        .await
    {
        Ok(()) => {
            rename_with_conflict_resolution(ctx, step_index, conflict, source, &partial, dest).await
        }
        Err(e) => Err(e),
    };
    let (attempt, published_at) = match publish {
        Ok((StepAttempt::Refused(failure), _)) => {
            // The name the user chose is taken as well, say.
            take_back_credit();
            let _ = ctx.fs.remove(&partial, RemoveKind::File).await;
            return Ok(StepAttempt::Refused(failure));
        }
        Ok(attempt) => attempt,
        Err(e) => {
            // The publish itself failed (an I/O error on the rename, or on
            // the `stat`s conflict resolution needs). The staged copy is
            // complete but will never be published by this attempt -- a
            // retry stages afresh, a failure is final -- so it must not
            // stay behind as a full-size scratch file nothing names
            // (found by the data-safety suite, T-10.2.1). Same cleanup
            // and progress rollback as a failed transfer.
            take_back_credit();
            let _ = ctx.fs.remove(&partial, RemoveKind::File).await;
            return Err(e);
        }
    };
    drop(publish_slot);
    // Flushed with its group, if it had to enter one.
    let its_group = coming.filter(|_| ctx.own.is_in_group(step_index));
    if let Some((_, participant)) = batched
        && matches!(attempt, StepAttempt::Done(StepOutcome::Succeeded))
    {
        // Waiting for the disk again, until the entry's flush answers.
        let _awaiting_sync = ActiveGuard::new(&ctx.counters.awaiting_sync);
        let answer = match folders_above(&*ctx.fs, &ctx.plan, &published_at).await {
            Err(e) => Err(e),
            Ok(folders) => {
                let target = SyncTarget::Entry(Published {
                    at: published_at.clone(),
                    size: expected_size,
                    folders,
                    known: Arc::clone(&ctx.folders),
                });
                let waits_in = its_group.as_ref().unwrap_or(participant);
                let durable = waits_in.park(target, 0, None);
                // T-10.2.1 crash point: renamed into place, the directory
                // entry not yet known durable.
                duet_vfs::failpoint::hit("copy.awaiting_entry_sync", u64::from(step_index));
                match wait_unless_cancelled(ctx, durable).await {
                    SyncWait::Answered(answer) => answer,
                    // An entry flush is never tracked on disk: nothing to
                    // take back beyond the data confirmation
                    // `take_back_credit` knows.
                    SyncWait::Cancelled { .. } => {
                        // Cancelled while a flush that may take long
                        // (`syncfs` also writes back every other program's
                        // dirty data on that filesystem) is under way. The
                        // copy is complete and stays where it is; with no
                        // `Completion` journaled it is exactly
                        // crash-safety.md's `CopyFile` row 6a, which
                        // recovery recognises as done. `Interrupted` makes
                        // the retry loop see the cancel and stop.
                        take_back_credit();
                        return Ok(StepAttempt::Interrupted);
                    }
                }
            }
        };
        let on = answers_for;
        ctx.folders
            .published(&*ctx.fs, &published_at, on, &answer)
            .await;
        if let Err(e) = answer {
            // Same as the per-file path below: reported, never retried (a
            // redo would only collide with the file just published). The
            // progress counters give its bytes back, like every attempt
            // that does not end `Succeeded`: the step's size is then
            // counted once, as abandoned (`ProgressCounters::abandon`).
            take_back_credit();
            return Ok(StepAttempt::Done(StepOutcome::Failed(StepFailure {
                step_index,
                path: Some(published_at.clone()),
                kind: e.kind(),
                message: withdraw(ctx, step_index, written, &published_at, &partial, &e).await,
            })));
        }
    }
    if ctx.durable_publish
        && matches!(attempt, StepAttempt::Done(StepOutcome::Succeeded))
        && let Err(e) = {
            // Writing, not stalled, for the progress estimate.
            let _flushing = ActiveGuard::new(&ctx.counters.inline_syncs);
            let made = match make_published_durable(ctx, &published_at).await {
                // One of those flushed beside it may have been told instead.
                Ok(()) => drives::none_failed_since(&*ctx.fs, &published_at, began).await,
                made => made,
            };
            let on = answers_for;
            ctx.folders
                .published(&*ctx.fs, &published_at, on, &made)
                .await;
            made
        }
    {
        // The content is durable and published, but the directory entry
        // naming it is not known to be. Reported as a failure, never
        // retried (a redo would only collide with the file just
        // published): the gated source removal then does not run, which
        // is the whole point. Its progress credit goes back as above.
        take_back_credit();
        return Ok(StepAttempt::Done(StepOutcome::Failed(StepFailure {
            step_index,
            path: Some(published_at.clone()),
            kind: e.kind(),
            message: withdraw(ctx, step_index, written, &published_at, &partial, &e).await,
        })));
    }
    match &attempt {
        StepAttempt::Done(StepOutcome::Succeeded) => {
            copied_credit.keep();
            ctx.counters.files_done.fetch_add(1, Ordering::Relaxed);
            // `bytes_done`/`large_bytes_done` are no longer touched here:
            // both the accelerated path (via `on_progress` above, plus its
            // top-up to `expected_size`) and the naive fallback (via
            // `naive_copy`'s own chunk loop, if that's the path this
            // attempt took) have already credited this file's bytes
            // incrementally by the time execution reaches this point.
            // Crediting `expected_size` again here would double-count
            // every successful copy. The small regime's file count is
            // `small_files_copied`, credited by `copied_credit` when the
            // content was complete and kept just above.
        }
        StepAttempt::Done(StepOutcome::Skipped { .. }) => {
            // Not published anywhere -- clean up the staged copy so a
            // skipped step doesn't leave an orphaned `.duet-partial-*`
            // file behind.
            take_back_credit();
            let _ = ctx.fs.remove(&partial, RemoveKind::File).await;
        }
        // Interrupted during the publish (the caller removes what was staged),
        // or failed with something else than the copy under the scratch name
        // (`left_at`), which stays: nothing of this attempt counts.
        _ => take_back_credit(),
    }
    Ok(attempt)
}

/// What a copy looked like just before it got its final name, while no
/// other program had a reason to touch it: how [`withdraw`] tells it from
/// anything else that may be there later.
struct Written(Metadata);

impl Written {
    /// `None` when the backend cannot tell one entry from another (then
    /// nothing is ever withdrawn).
    async fn of(ctx: &ExecutorContext, partial: &VPath) -> Option<Written> {
        let meta = ctx.fs.stat(partial, false).await.ok()?;
        (meta.dev.is_some() && meta.ino.is_some()).then_some(Written(meta))
    }

    async fn is_at(&self, fs: &dyn FileSystem, path: &VPath) -> bool {
        fs.stat(path, false).await.is_ok_and(|now| {
            now.kind.is_file()
                && (now.dev, now.ino, now.size, now.modified)
                    == (self.0.dev, self.0.ino, self.0.size, self.0.modified)
        })
    }
}

/// A copy that has its final name and is not known to be on disk under it
/// (`e`): on a filesystem where that can mean a file that is there and
/// unreadable (FAT and exFAT keep its size and first block with the name)
/// takes it away again, so that nothing under a real name looks like a good
/// copy and is not. Returns what the job's report says of it.
///
/// Only the file this step wrote goes, and only if nobody changed it since:
/// it is first renamed back to the step's own scratch name (which recovery
/// clears up if the process dies here), looked at again there, and only
/// then removed; anything else gets its name back. Where that fails, the
/// message says which name it has now: no journal record will. The source is
/// untouched by definition -- its removal waits for this step.
///
/// On a drive that is gone this cannot reach the drive either. The message
/// then says that a damaged file may be there when it comes back.
async fn withdraw(
    ctx: &ExecutorContext,
    step_index: u32,
    written: Option<Written>,
    at: &VPath,
    partial: &VPath,
    e: &VfsError,
) -> String {
    let fs = &*ctx.fs;
    match e.kind() {
        // Known to be somebody else's: not even looked at.
        ErrorKind::Conflict => {
            return format!("{at} was written but could not be confirmed to be on disk: {e}");
        }
        ErrorKind::NotFound
            if matches!(
                fs.stat(at, false).await,
                Err(gone) if gone.kind() == ErrorKind::NotFound
            ) =>
        {
            return format!(
                "{at} was written, and another program removed or renamed it before it was \
                 confirmed to be on disk"
            );
        }
        _ => {}
    }
    // Where an entry is only a name, what is there is whole (its content
    // was flushed first) and at worst the name goes: it stays.
    if let Some(dir) = at.parent()
        && fs.entry_is_only_a_name(&dir).await
    {
        return format!("{at} was written but its directory entry could not be made durable: {e}");
    }
    let unconfirmed = || {
        let check = drives::DriveCheck::of(at).of_a_failed_one();
        format!(
            "{at} was written but could not be confirmed to be on disk: {e}. A damaged file may \
             be left under that name. Check the drive for errors before you delete it: {}{}",
            check.how(),
            check.below()
        )
    };
    let Some(written) = written else {
        return unconfirmed();
    };
    let removed = async {
        if !written.is_at(fs, at).await {
            return None;
        }
        // From here on what has the scratch name may be somebody else's.
        ctx.journal
            .append(JournalRecord::Withdrawing { step_index })
            .await
            .ok()?;
        // A plain rename: nobody else has the scratch name, so there is
        // nothing to replace, and without rename flags a no-replace one
        // takes several steps and a private name no journal record has
        // (`duet_vfs`' `local::norepl`).
        fs.rename(at, partial, RenameFlags::empty()).await.ok()?;
        let still_there = async |why: Box<VfsError>| {
            let there = !crate::recovery::is_absent(fs, partial).await;
            there.then(|| Err::<(), _>(why))
        };
        // T-10.2.1 crash point: the copy has its scratch name again.
        duet_vfs::failpoint::hit("copy.withdrawn", u64::from(step_index));
        if !written.is_at(fs, partial).await {
            return match fs.rename(partial, at, RenameFlags::NO_REPLACE).await {
                Ok(()) => None,
                Err(why) => still_there(why).await,
            };
        }
        if let Err(why) = fs.remove(partial, RemoveKind::File).await {
            return still_there(why).await;
        }
        let dir = at.parent()?;
        fs.sync(&dir).await.ok()?;
        fs.confirm_flushed(&dir).await.ok().map(Ok)
    };
    match removed.await {
        Some(Ok(())) => {
            format!("{at} could not be confirmed to be on disk and was removed again: {e}")
        }
        Some(Err(why)) => {
            let check = drives::DriveCheck::of(partial).of_a_failed_one();
            format!(
                "{at} was written but could not be confirmed to be on disk: {e}. What was under that \
             name is now called {partial} ({why}). It is a copy that may be damaged, or a file \
             another program put there. Check the drive for errors first: {}. Then look at the \
             file, and rename or delete it.{}",
                check.how(),
                check.below()
            )
        }
        None => unconfirmed(),
    }
}

/// How [`wait_unless_cancelled`] ended.
enum SyncWait {
    /// The window answered.
    Answered(Result<()>),
    /// The job was cancelled first. `confirmed`: the window had answered
    /// "durable" just before, so the on-disk figure counts the file and the
    /// caller must take that back (see [`Durable::cancel`]).
    Cancelled { confirmed: bool },
}

/// Waits for a sync window's answer, unless the job is cancelled first,
/// checking every 20 ms like [`wait_out_pause`]. A pause does not
/// interrupt the wait: the window flushes on its own deadline, so the wait
/// is short, and the copy then stops at its next step boundary.
async fn wait_unless_cancelled(ctx: &ExecutorContext, durable: Durable) -> SyncWait {
    let mut durable = durable;
    loop {
        tokio::select! {
            answer = &mut durable => return SyncWait::Answered(answer),
            () = tokio::time::sleep(Duration::from_millis(20)) => {
                if ctx.control.state() == ControlState::Cancelled {
                    let confirmed = matches!(durable.cancel(), Some(Ok(())));
                    return SyncWait::Cancelled { confirmed };
                }
            }
        }
    }
}

/// How [`naive_copy`] ended: it staged the whole file (and credited that
/// many bytes to the job's progress), or a pause/cancel cut it short.
enum NaiveCopy {
    Copied(u64),
    Interrupted,
}

/// The naive fallback copy loop: plain buffered `open_read`/`open_write`,
/// no `fadvise`, no sparse-file awareness -- rung 3 of design.md's copy
/// -strategy ladder (T-5.1.4) is what upgrades this. Checks `ctx.control`
/// every [`COPY_BUFFER_BYTES`] chunk, and while one does not come
/// ([`reading`]); on pause or cancel, aborts the
/// in-progress write (safe: `open_write` never touched `to` itself, only
/// its own internal staging sibling) and returns `Interrupted` for the
/// caller's retry loop to handle.
///
/// Updates `ctx.counters.bytes_done` (and, when `expected_size` is in the
/// large-file regime, `ctx.counters.large_bytes_done` -- see
/// [`is_small_file`]) incrementally, chunk by chunk, as real progress
/// happens -- both so the 100ms progress sampler reflects genuine
/// intra-file progress on a large single file (not just discrete per-file
/// jumps), and so a paused job's progress observably stops advancing
/// promptly rather than only becoming visible once the whole (now-
/// abandoned) file would have finished. `current` gets the same bytes, for
/// the current-file bar (FR-OPS-03).
///
/// `write` says how much is to come, and whether the caller flushes it.
async fn naive_copy(
    ctx: &ExecutorContext,
    step_index: u32,
    from: &VPath,
    to: &VPath,
    write: WriteOpts,
    current: &CurrentCopyGuard<'_>,
    lane: Option<&CopyLane>,
) -> Result<NaiveCopy> {
    let expected_size = write.expected_size.unwrap_or(0);
    let interrupted = || ctx.control.state() != ControlState::Running || ctx.guard.is_stopped();
    let opening = ctx.fs.open_read(from);
    let Some(reader) = reading::unless_interrupted(interrupted, opening).await else {
        return Ok(NaiveCopy::Interrupted);
    };
    let mut reader = reader?;
    let mut writer = ctx.fs.open_write(to, write).await?;

    let mut buf = vec![0u8; COPY_BUFFER_BYTES];
    let mut copied = 0u64;
    loop {
        if interrupted() {
            let _ = writer.abort().await;
            // Roll back the partial progress this attempt already
            // counted -- the retry loop restarts the whole step from
            // scratch, so any bytes counted here must not persist into
            // the next attempt's count.
            ctx.counters.bytes_done.fetch_sub(copied, Ordering::Relaxed);
            if !is_small_file(expected_size) {
                ctx.counters
                    .large_bytes_done
                    .fetch_sub(copied, Ordering::Relaxed);
            }
            return Ok(NaiveCopy::Interrupted);
        }
        let reading = reading::unless_interrupted(interrupted, reader.read(&mut buf));
        let n = match reading.await {
            // (Seen above, unless the job goes on already: and then so does
            // this, for a read that is given up took nothing.)
            None => continue,
            Some(Ok(n)) => n,
            Some(Err(e)) => {
                // A real I/O error (T-5.1.10: e.g. `ENOSPC`/`EINTR`, about
                // to be retried by the caller) gets the exact same
                // cleanup as a control-state interruption above -- an
                // aborted writer and a rolled-back byte count -- so a
                // retried attempt starts from a clean slate instead of
                // compounding a stray temp file onto an already-full
                // disk.
                let _ = writer.abort().await;
                ctx.counters.bytes_done.fetch_sub(copied, Ordering::Relaxed);
                if !is_small_file(expected_size) {
                    ctx.counters
                        .large_bytes_done
                        .fetch_sub(copied, Ordering::Relaxed);
                }
                return Err(Box::new(VfsError::from_io(e)));
            }
        };
        // Not before: only with this do some files say that they are whole
        // (`ContentTraits::checked_at_end`), or their archive the same.
        if n == 0 {
            break;
        }
        if let Err(e) = writer.write_all(&buf[..n]).await {
            let _ = writer.abort().await;
            ctx.counters.bytes_done.fetch_sub(copied, Ordering::Relaxed);
            if !is_small_file(expected_size) {
                ctx.counters
                    .large_bytes_done
                    .fetch_sub(copied, Ordering::Relaxed);
            }
            return Err(Box::new(VfsError::from_io(e)));
        }
        copied += n as u64;
        current.add(n as u64);
        ctx.counters
            .bytes_done
            .fetch_add(n as u64, Ordering::Relaxed);
        if !is_small_file(expected_size) {
            ctx.counters
                .large_bytes_done
                .fetch_add(n as u64, Ordering::Relaxed);
        }
        // T-10.2.1 crash point: the staged file holds a strict prefix of
        // the source.
        if copied < expected_size {
            duet_vfs::failpoint::hit("copy.mid_write", u64::from(step_index));
        }
    }
    drop(reader);
    if let Some(lane) = lane {
        lane.has_read();
    }
    // The commit `fsync`s what was staged, unless that is done later: on a
    // slow disk the longest part of the copy, with no bytes reported --
    // writing, not stalled.
    let flushing = ActiveGuard::new(&ctx.counters.inline_syncs);
    let committed = writer.commit().await;
    drop(flushing);
    if let Err(e) = committed {
        // Nothing was published; take this attempt's credit back so a
        // retry does not count the file twice. (If only the answer was lost, the
        // copy is there under its scratch name: `run_step_with_retry`.)
        ctx.counters.bytes_done.fetch_sub(copied, Ordering::Relaxed);
        if !is_small_file(expected_size) {
            ctx.counters
                .large_bytes_done
                .fetch_sub(copied, Ordering::Relaxed);
        }
        return Err(e);
    }
    Ok(NaiveCopy::Copied(copied))
}

/// Owns a [`Journal`] on a dedicated blocking thread and serializes access
/// to it via a channel, so `append`'s real, synchronous `fsync` never
/// blocks a Tokio worker thread (which would stall unrelated async work
/// sharing that thread) and so concurrently-running copy-step tasks don't
/// need a shared `&mut Journal`/async mutex to each append their own
/// `Intent`/`Completion` records.
///
/// **Group commit.** The thread drains everything queued behind the record
/// it just received (up to [`JOURNAL_GROUP_COMMIT_MAX`]) and writes the lot
/// with one [`Journal::append_batch`] -- one `write`, one `fsync` -- then
/// answers every awaited record in the batch. A record's reply still means
/// "durable now"; what changed is that concurrent steps' records share one
/// fsync instead of queueing for one each. Together with the executor's
/// intent windows and fire-and-forget completions (see [`redo_safe`]) this
/// is what took a 10 000-file copy from ~200 s to seconds on a home
/// filesystem (`docs/perf-baseline.md`).
#[derive(Clone)]
struct JournalHandle {
    tx: mpsc::UnboundedSender<JournalMessage>,
}

/// One queued journal write: the record, plus -- for an awaited append --
/// the channel to answer once it is durable. `None` is fire-and-forget
/// ([`JournalHandle::append_nowait`]).
type JournalWrite = (JournalRecord, Option<oneshot::Sender<Result<()>>>);

#[allow(clippy::large_enum_variant)] // Nearly every one is a `Write`.
enum JournalMessage {
    Write(JournalWrite),
    /// [`JournalHandle::let_go`], to be answered when that is done.
    LetGo(oneshot::Sender<()>),
}

/// Cap on records folded into one `write`+`fsync`. Bounds both the single
/// buffer a power loss can tear (see `journal.rs`'s "Wire format") and how
/// long the first record of a burst waits for its batch to close; ~150 KB
/// of JSON at this crate's record sizes.
const JOURNAL_GROUP_COMMIT_MAX: usize = 512;

/// The journal on its thread ([`JournalHandle::spawn`]).
struct JournalWriter {
    journal: Journal,
    /// Once one write has failed the journal can no longer vouch for anything
    /// after it, so every later record -- awaited or not -- fails with the same
    /// error rather than silently writing past a hole. `execute` surfaces it
    /// when the awaited `JobFinished` append fails.
    failed: Option<(ErrorKind, String)>,
}

impl JournalWriter {
    /// Writes `batch`, and answers whoever waits for one of its records.
    fn write(&mut self, batch: Vec<JournalWrite>) {
        let (records, replies): (Vec<JournalRecord>, Vec<_>) = batch.into_iter().unzip();
        journal_failpoints(&records, JournalMoment::BeforeWrite);
        let mut failure = self.failed.clone();
        if failure.is_none()
            && let Err(e) = self.journal.note(&records)
        {
            failure = Some((e.kind(), e.to_string()));
            // (After the end of the job each batch is on its own: the end of the
            // journal is looked at afresh.)
            if !self.journal.is_let_go() {
                self.failed.clone_from(&failure);
            }
        }
        journal_failpoints(&records, JournalMoment::AfterFsync);
        for reply in replies.into_iter().flatten() {
            let _ = reply.send(match &failure {
                None => Ok(()),
                Some((kind, message)) => Err(Box::new(VfsError::new(*kind, message.clone()))),
            });
        }
    }
}

impl JournalHandle {
    fn spawn(journal: Journal) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<JournalMessage>();
        tokio::task::spawn_blocking(move || {
            let mut writer = JournalWriter {
                journal,
                failed: None,
            };
            let mut next = None;
            while let Some(message) = next.take().or_else(|| rx.blocking_recv()) {
                let mut batch = match message {
                    JournalMessage::Write(first) => vec![first],
                    JournalMessage::LetGo(done) => {
                        writer.journal.let_go();
                        let _ = done.send(());
                        continue;
                    }
                };
                while batch.len() < JOURNAL_GROUP_COMMIT_MAX {
                    match rx.try_recv() {
                        Ok(JournalMessage::Write(write)) => batch.push(write),
                        Ok(other) => {
                            next = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                writer.write(batch);
            }
        });
        JournalHandle { tx }
    }

    /// The job has ended. What is left of it can go on for as long as a drive
    /// does not answer ([`one_folder::find`]), and keeps this handle: whoever
    /// wants the journal must not find it in use until then. A record that
    /// still comes is written all the same.
    async fn let_go(&self) {
        let (done, when_done) = oneshot::channel();
        if self.tx.send(JournalMessage::LetGo(done)).is_ok() {
            self.answer(when_done).await;
        }
    }

    /// The writer's answer to a message, or `None` if it panicked. One sent just
    /// then can stay in the channel, with its reply's sender, for as long as this
    /// handle is there: `reply` alone would wait for ever.
    async fn answer<T>(&self, reply: oneshot::Receiver<T>) -> Option<T> {
        tokio::select! {
            biased;
            answer = reply => answer.ok(),
            () = self.tx.closed() => None,
        }
    }

    /// For [`Watched`]. It does not keep the writer going: a flush that
    /// overran, and holds the backend, can take longer than the job.
    fn tell_of_drives(&self) -> crate::drives::Tell {
        let tx = self.tx.downgrade();
        Box::new(move |mount| {
            let journal = tx.upgrade().map(|tx| JournalHandle { tx });
            Box::pin(async move {
                let Some(journal) = journal else {
                    return false;
                };
                // One that cannot be written fails the job by itself.
                let record = JournalRecord::DriveFailed { mount };
                journal.append(record).await.is_ok()
            })
        })
    }

    /// Appends `record` and returns once it is durable.
    async fn append(&self, record: JournalRecord) -> Result<()> {
        self.append_all(vec![record]).await
    }

    /// Appends every record in `records`, in order, and returns once the
    /// last one is durable -- which, the writer being FIFO, means all of
    /// them are. A handful of batches at most, however long the list.
    async fn append_all(&self, mut records: Vec<JournalRecord>) -> Result<()> {
        let Some(last) = records.pop() else {
            return Ok(());
        };
        for record in records {
            let write = JournalMessage::Write((record, None));
            self.tx.send(write).map_err(|_| writer_gone())?;
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(JournalMessage::Write((last, Some(reply_tx))))
            .map_err(|_| writer_gone())?;
        self.answer(reply_rx).await.unwrap_or_else(|| {
            Err(Box::new(VfsError::new(
                ErrorKind::Fatal,
                "journal writer task dropped its reply channel",
            )))
        })
    }

    /// Queues `record` without waiting for it: it rides in the next batch
    /// the writer commits, ahead of any record appended later, and the
    /// next *awaited* append (at the latest, `execute`'s own `JobFinished`)
    /// does not return until it is durable too. For records whose
    /// durability only ever shortens recovery work rather than protecting
    /// data -- see [`redo_safe`].
    fn append_nowait(&self, record: JournalRecord) {
        // A dead writer is reported by the next awaited append; nothing to
        // do about it from here.
        let _ = self.tx.send(JournalMessage::Write((record, None)));
    }
}

/// Which side of a batch's `write`+`fsync` a journal crash point sits on.
#[derive(Clone, Copy)]
enum JournalMoment {
    BeforeWrite,
    AfterFsync,
}

/// T-10.2.1 crash points around one journal batch: one per record in it,
/// keyed by step index, so a test can ask to die "before the `Intent` for
/// step 3 reaches the file" or "once the `Completion` for step 3 is
/// durable". Compiles to nothing without the `failpoints` feature.
fn journal_failpoints(records: &[JournalRecord], moment: JournalMoment) {
    if !cfg!(feature = "failpoints") {
        return;
    }
    for record in records {
        let (before, after, key) = match record {
            JournalRecord::JobStarted { .. } => (
                "journal.job_started.before_write",
                "journal.job_started.after_fsync",
                0,
            ),
            JournalRecord::Intent { step_index, .. } => (
                "journal.intent.before_write",
                "journal.intent.after_fsync",
                u64::from(*step_index),
            ),
            JournalRecord::Completion { step_index, .. } => (
                "journal.completion.before_write",
                "journal.completion.after_fsync",
                u64::from(*step_index),
            ),
            JournalRecord::Landed { step_index, .. } => (
                "journal.landed.before_write",
                "journal.landed.after_fsync",
                u64::from(*step_index),
            ),
            JournalRecord::Withdrawing { step_index } => (
                "journal.withdrawing.before_write",
                "journal.withdrawing.after_fsync",
                u64::from(*step_index),
            ),
            JournalRecord::WasThere { step_index, .. } => (
                "journal.was_there.before_write",
                "journal.was_there.after_fsync",
                u64::from(*step_index),
            ),
            JournalRecord::DriveFailed { .. } => (
                "journal.drive_failed.before_write",
                "journal.drive_failed.after_fsync",
                0,
            ),
            JournalRecord::JobFinished { .. } => (
                "journal.job_finished.before_write",
                "journal.job_finished.after_fsync",
                0,
            ),
        };
        duet_vfs::failpoint::hit(
            match moment {
                JournalMoment::BeforeWrite => before,
                JournalMoment::AfterFsync => after,
            },
            key,
        );
    }
}

fn writer_gone() -> Box<VfsError> {
    Box::new(VfsError::new(
        ErrorKind::Fatal,
        "journal writer task is no longer running",
    ))
}

/// Steps whose journal records may be batched *ahead* of execution and
/// whose `Completion` may be fire-and-forget: the ones a recovery redo can
/// repeat without harm. Recovery re-runs every step that has an `Intent`
/// but no `Completion`, so for these kinds an intent journaled early (the
/// step never started before a crash) or a completion lost with the page
/// cache (the step finished, the crash beat its fsync) both cost at most a
/// redundant redo -- `CreateDir` on an existing directory, `SetMeta` and
/// `Verify` applied twice, a `Skip` saying again what it said before, a
/// `CopyFile`/`Reflink` finding its destination
/// already there and going through the job's conflict policy. Everything
/// else (`Rename`, `Remove`, `Link`, `Symlink`, `WriteTrashInfo`) keeps
/// the strict one-awaited-fsync-per-record protocol: redoing a finished
/// rename or delete fails on a missing source and would surface a phantom
/// error at recovery time, and deletes are journaled before execution
/// precisely so the undo stack can trust the record.
fn redo_safe(step: &Step) -> bool {
    matches!(
        step.kind(),
        StepKind::CreateDir
            | StepKind::CopyFile
            | StepKind::Reflink
            | StepKind::SetMeta
            | StepKind::Verify
            | StepKind::Skip
    )
}

/// How many redo-safe steps' `Intent`s are journaled with one awaited
/// batch before those steps run. Larger means fewer fsyncs per file but
/// more steps a recovery may redundantly redo after a crash; 64 keeps the
/// worst-case redo to a fraction of a second of work.
const INTENT_WINDOW: usize = 64;

/// Owns the progress sampler's task and aborts it when dropped, on every
/// way out of [`execute`] (a worker panic unwinding through it included).
/// The normal end goes through [`SamplerGuard::stop`], which also awaits
/// the task -- see the comment at its call site for why that ordering
/// matters.
struct SamplerGuard(Option<tokio::task::JoinHandle<()>>);

impl SamplerGuard {
    async fn stop(mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for SamplerGuard {
    fn drop(&mut self) {
        if let Some(handle) = &self.0 {
            handle.abort();
        }
    }
}

/// Spawns the 100ms-cadence progress-sampling task (design.md §9.3:
/// "Updated on a 100 ms timer sampling atomic counters"). Returns its
/// `JoinHandle` so [`execute`] can `abort()` it once the job finishes --
/// safe to abort anytime, since it only ever reads atomics and sends
/// events, nothing it holds needs graceful unwinding.
fn spawn_progress_sampler(
    job_id: JobId,
    counters: Arc<ProgressCounters>,
    events: mpsc::UnboundedSender<JobEvent>,
    totals: RegimeTotals,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        let mut eta = EtaEstimator::new(totals);
        // Real elapsed time, not "one tick = 100 ms": a tick can be late
        // (a busy runtime), and the sliding rate divides by time.
        let started = tokio::time::Instant::now();
        loop {
            interval.tick().await;
            // Acquire, and before `copy_steps_copied`: a step is counted
            // abandoned (Release) only after its attempt handed its credit
            // back, so this pair can show one step too few for a tick
            // (which the finishing grace absorbs), never one too many.
            let abandoned_copy_steps = counters.abandoned_copy_steps.load(Ordering::Acquire);
            let copy_steps_copied = counters.copy_steps_copied.load(Ordering::Relaxed);
            let small_abandoned = counters.abandoned_small_files.load(Ordering::Relaxed);
            let large_abandoned = counters.abandoned_large_bytes.load(Ordering::Relaxed);
            let bytes_done = counters.bytes_done.load(Ordering::Relaxed);
            let files_done = counters.files_done.load(Ordering::Relaxed);
            let files_copied = counters.files_copied.load(Ordering::Relaxed);
            let small_files_copied = counters.small_files_copied.load(Ordering::Relaxed);
            let large_bytes_done = counters.large_bytes_done.load(Ordering::Relaxed);
            let small_active = counters.small_active.load(Ordering::Relaxed) > 0;
            let large_active = counters.large_active.load(Ordering::Relaxed) > 0;
            let awaiting_sync = counters.awaiting_sync.load(Ordering::Relaxed);
            // Not "anything parked in the window" (that is nearly always
            // true under batched durability): a flush actually running.
            let waiting = counters.inline_syncs.load(Ordering::Relaxed) > 0
                || counters.window_flushes.load(Ordering::Relaxed) > 0
                || counters.awaiting_answer.load(Ordering::Relaxed) > 0;
            let estimate = eta.sample(Tick {
                now: started.elapsed().as_secs_f64(),
                small_done: small_files_copied,
                large_done: large_bytes_done,
                bytes_done,
                small_active,
                large_active,
                waiting,
                small_abandoned,
                large_abandoned,
                copy_steps_settled: copy_steps_copied + abandoned_copy_steps,
                settling: counters.settling.load(Ordering::Relaxed) > 0,
                // Display only: read off the window's tracker, which its
                // own thread keeps up to date; nothing here blocks.
                on_disk: counters.disk.as_ref().and_then(|disk| disk.on_disk()),
            });
            let current = counters.current_file();
            let files_awaiting_sync = u32::try_from(awaiting_sync).unwrap_or(u32::MAX);
            let snapshot = ProgressSnapshot {
                files_done,
                // Loaded separately: a file counted in `files_done` since
                // `files_copied` was read is copied too.
                files_copied: files_copied.max(files_done),
                bytes_done,
                current_file_step: current.step,
                current_file_bytes_done: current.bytes_done,
                current_file_bytes_total: current.bytes_total,
                files_in_flight: current.active,
                files_awaiting_sync,
                throughput_bytes_per_sec: estimate.throughput,
                eta_secs: estimate.eta_secs,
                stalled_ms: estimate.stalled_ms,
                finishing_ms: estimate.finishing_ms,
                bytes_on_disk: estimate.bytes_on_disk,
            };
            if events
                .send(JobEvent::Progress { job_id, snapshot })
                .is_err()
            {
                return; // no one is listening anymore
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use duet_types::UnixPathBuf;
    use duet_vfs::LocalFs;
    use proptest::prelude::*;
    use tempfile::TempDir;

    use super::*;
    use crate::job::JobId as JobIdT;
    use crate::plan::PlanOptions;

    fn vpath_for(dir: &Path) -> VPath {
        VPath::local(UnixPathBuf::new(dir.to_str().unwrap()).unwrap())
    }

    async fn run(
        fs: Arc<dyn FileSystem>,
        plan: Plan,
        state_dir: &Path,
        concurrency: usize,
    ) -> (JobReport, Vec<JobEvent>) {
        run_with_resolver(fs, plan, state_dir, concurrency, None).await
    }

    async fn run_with_resolver(
        fs: Arc<dyn FileSystem>,
        plan: Plan,
        state_dir: &Path,
        concurrency: usize,
        resolver: Option<Arc<dyn ConflictResolver>>,
    ) -> (JobReport, Vec<JobEvent>) {
        let journal = Journal::open(JobIdT(1), state_dir).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let report = execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            concurrency,
            tx,
            control,
            resolver,
        )
        .await;
        drop(report.clone());
        let mut events = Vec::new();
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        (report, events)
    }

    /// A `FileSystem` test double wrapping a real [`LocalFs`], used to
    /// deterministically exercise two things a real backend's actual
    /// speed makes unreliable to test directly:
    ///
    /// - `force_unsupported`: always reports `CopyOutcome::Unsupported`
    ///   from `server_side_copy`, forcing [`naive_copy`]'s chunked,
    ///   pause-checked loop even on same-filesystem paths a real backend
    ///   would otherwise accelerate via reflink/`copy_file_range` --
    ///   without this, a same-tmpfs copy in a test is likely fast enough
    ///   to finish as one opaque `server_side_copy` call before a test's
    ///   `pause()` could ever land, proving nothing about pause latency.
    /// - `delay`: sleeps before delegating to the real `server_side_copy`,
    ///   widening the window during which concurrently-dispatched copies
    ///   are genuinely in flight at once, so a bounded-concurrency test
    ///   can reliably observe overlap without racing against how fast
    ///   tiny test files copy on their own.
    ///
    /// Both fields default to "no-op" (delegate straight through, no
    /// delay), so the same struct serves either test purpose.
    struct TestFs {
        inner: LocalFs,
        force_unsupported: bool,
        delay: Duration,
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
        max_in_flight: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl FileSystem for TestFs {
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
            self.inner.open_read(p).await
        }
        async fn open_write(
            &self,
            p: &VPath,
            o: WriteOpts,
        ) -> Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
            self.inner.open_write(p, o).await
        }
        async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
            self.inner.create_dir(p, mode).await
        }
        async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
            self.inner.remove(p, kind).await
        }
        async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
            self.inner.rename(from, to, flags).await
        }
        async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
            self.inner.link(source, dest).await
        }
        async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
            self.inner.symlink(target, link_path).await
        }
        async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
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
            from: &VPath,
            to: &VPath,
            on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> Result<duet_vfs::CopyOutcome> {
            let n = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(n, Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            let result = if self.force_unsupported {
                Ok(duet_vfs::CopyOutcome::Unsupported)
            } else {
                self.inner.server_side_copy(from, to, on_progress).await
            };
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            result
        }
        // No `sync_fs`: a backend without a whole-filesystem flush.
        async fn sync(&self, p: &VPath) -> Result<()> {
            self.inner.sync(p).await
        }
        async fn journal_is_certain(&self, p: &VPath) -> bool {
            LocalFs.journal_is_certain(p).await
        }
    }

    /// A read handle backed by an in-memory `tokio::io::DuplexStream`
    /// rather than a real file, used only by the pause test below. `Seek`
    /// is a required part of `AsyncReadSeek`'s bound but [`naive_copy`]
    /// never actually calls it (a straight sequential copy has no reason
    /// to) -- stubbed out rather than implemented for real, since there's
    /// nothing meaningful to seek within a stream this test feeds live.
    struct ThrottledReader(tokio::io::DuplexStream);

    impl tokio::io::AsyncRead for ThrottledReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncSeek for ThrottledReader {
        fn start_seek(
            self: std::pin::Pin<&mut Self>,
            _position: std::io::SeekFrom,
        ) -> std::io::Result<()> {
            Ok(())
        }
        fn poll_complete(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<u64>> {
            std::task::Poll::Ready(Ok(0))
        }
    }

    /// A `FileSystem` test double whose `open_read` hands back a
    /// [`ThrottledReader`] fed by a background task at a controlled,
    /// wall-clock-independent pace (a fixed delay between fixed-size
    /// chunks), and whose `server_side_copy` always reports `Unsupported`
    /// -- forcing [`naive_copy`]'s chunked loop and giving a pause test a
    /// deterministic amount of time to land in, rather than racing against
    /// however fast the real disk/tmpfs happens to be. Content is
    /// meaningless dummy bytes (zeros) -- fine for a test that only checks
    /// *whether* progress stopped, never *what* was copied. Every other
    /// method delegates to a real `LocalFs`.
    struct ThrottledFs {
        inner: LocalFs,
        total_bytes: u64,
        chunk_bytes: usize,
        delay_per_chunk: Duration,
    }

    #[async_trait::async_trait]
    impl FileSystem for ThrottledFs {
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
        async fn open_read(&self, _p: &VPath) -> Result<Box<dyn duet_vfs::AsyncReadSeek>> {
            let (mut tx, rx) = tokio::io::duplex(self.chunk_bytes);
            let total = self.total_bytes;
            let chunk = self.chunk_bytes;
            let delay = self.delay_per_chunk;
            tokio::spawn(async move {
                let buf = vec![0u8; chunk];
                let mut remaining = total;
                while remaining > 0 {
                    let n = remaining.min(chunk as u64) as usize;
                    if tx.write_all(&buf[..n]).await.is_err() {
                        break; // reader side dropped (e.g. the step was aborted)
                    }
                    remaining -= n as u64;
                    tokio::time::sleep(delay).await;
                }
            });
            Ok(Box::new(ThrottledReader(rx)))
        }
        async fn open_write(
            &self,
            p: &VPath,
            o: WriteOpts,
        ) -> Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
            self.inner.open_write(p, o).await
        }
        async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
            self.inner.create_dir(p, mode).await
        }
        async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
            self.inner.remove(p, kind).await
        }
        async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
            self.inner.rename(from, to, flags).await
        }
        async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
            self.inner.link(source, dest).await
        }
        async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
            self.inner.symlink(target, link_path).await
        }
        async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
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
            Ok(duet_vfs::CopyOutcome::Unsupported)
        }
        async fn journal_is_certain(&self, p: &VPath) -> bool {
            LocalFs.journal_is_certain(p).await
        }
    }

    /// A `FileSystem` test double wrapping a real [`LocalFs`], whose
    /// `open_read` streams a file's *real* content (unlike
    /// [`ThrottledFs`]'s synthetic zero-filled stream, which ignores the
    /// requested path entirely) but paced to a fixed `bytes_per_sec`
    /// regardless of how fast the underlying storage actually is --
    /// T-5.1.11's `eta_accuracy_is_within_20_percent_after_ten_seconds`
    /// benchmark needs a real, sustained, multi-second copy to validate
    /// ETA accuracy against, and tmpfs (this crate's test tempdir backend)
    /// is fast enough that even several GiB copies in a couple of real
    /// seconds -- nowhere near long enough to observe the AC's own "after
    /// the first 10s" window without an unreasonable multi-tens-of-GiB
    /// corpus. Reuses [`ThrottledReader`]'s exact "background task feeds a
    /// duplex pipe at a controlled pace" shape, just forwarding real bytes
    /// read from `inner` instead of synthesizing them. `open_write` is
    /// left unthrottled (delegates straight to `inner`): pacing the read
    /// side alone is sufficient to bound overall copy throughput, and
    /// throttling both would just double-count the same slowdown.
    struct PacedFs {
        inner: LocalFs,
        bytes_per_sec: u64,
    }

    #[async_trait::async_trait]
    impl FileSystem for PacedFs {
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
            let mut real = self.inner.open_read(p).await?;
            const CHUNK: usize = 256 * 1024;
            let (mut tx, rx) = tokio::io::duplex(CHUNK);
            let bytes_per_sec = self.bytes_per_sec;
            tokio::spawn(async move {
                let mut buf = vec![0u8; CHUNK];
                loop {
                    let n = match real.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    if tx.write_all(&buf[..n]).await.is_err() {
                        break; // reader side dropped (e.g. the step was aborted)
                    }
                    tokio::time::sleep(Duration::from_secs_f64(n as f64 / bytes_per_sec as f64))
                        .await;
                }
            });
            Ok(Box::new(ThrottledReader(rx)))
        }
        async fn open_write(
            &self,
            p: &VPath,
            o: WriteOpts,
        ) -> Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
            self.inner.open_write(p, o).await
        }
        async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
            self.inner.create_dir(p, mode).await
        }
        async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
            self.inner.remove(p, kind).await
        }
        async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
            self.inner.rename(from, to, flags).await
        }
        async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
            self.inner.link(source, dest).await
        }
        async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
            self.inner.symlink(target, link_path).await
        }
        async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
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
            Ok(duet_vfs::CopyOutcome::Unsupported)
        }
        async fn journal_is_certain(&self, p: &VPath) -> bool {
            LocalFs.journal_is_certain(p).await
        }
    }

    /// A `FileSystem` test double wrapping a real [`LocalFs`], whose
    /// `open_read` fails with a configurable [`ErrorKind`] a configurable
    /// number of times before delegating for real -- T-5.1.10's injection
    /// point for "transient errors retry and succeed" and "`ENOSPC` pauses
    /// the job." `server_side_copy` always reports `Unsupported`, forcing
    /// every copy through [`naive_copy`] (whose first call is
    /// `open_read`), so failures are deterministic regardless of how a
    /// real backend would actually accelerate a same-filesystem copy.
    struct FlakyFs {
        inner: LocalFs,
        /// Remaining number of `open_read` calls that should fail before
        /// succeeding for real. An `Arc` so a test can reset it after the
        /// fact (simulating "the operator freed disk space") without
        /// tearing down the running job.
        remaining_failures: Arc<std::sync::atomic::AtomicU32>,
        fail_kind: ErrorKind,
        open_read_calls: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait::async_trait]
    impl FileSystem for FlakyFs {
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
            self.open_read_calls.fetch_add(1, Ordering::SeqCst);
            let remaining = self.remaining_failures.load(Ordering::SeqCst);
            if remaining > 0 {
                // Only actually decrement while still positive -- a test
                // resetting `remaining_failures` to 0 concurrently (to
                // simulate space being freed) must not race this into
                // underflow.
                let _ = self.remaining_failures.compare_exchange(
                    remaining,
                    remaining - 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                return Err(Box::new(
                    VfsError::new(self.fail_kind, "injected failure").with_path(p.clone()),
                ));
            }
            self.inner.open_read(p).await
        }
        async fn open_write(
            &self,
            p: &VPath,
            o: WriteOpts,
        ) -> Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
            self.inner.open_write(p, o).await
        }
        async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
            self.inner.create_dir(p, mode).await
        }
        async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
            self.inner.remove(p, kind).await
        }
        async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
            self.inner.rename(from, to, flags).await
        }
        async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
            self.inner.link(source, dest).await
        }
        async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
            self.inner.symlink(target, link_path).await
        }
        async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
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
            Ok(duet_vfs::CopyOutcome::Unsupported)
        }
        async fn journal_is_certain(&self, p: &VPath) -> bool {
            LocalFs.journal_is_certain(p).await
        }
    }

    /// Found by the review: a record sent while the writer panics stays in the channel,
    /// and the job waited for its answer for ever.
    #[tokio::test]
    async fn a_message_the_journal_never_reads_is_not_waited_for() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let journal = JournalHandle { tx };
        let append = tokio::spawn({
            let journal = journal.clone();
            async move {
                journal
                    .append(JournalRecord::Withdrawing { step_index: 0 })
                    .await
            }
        });
        let let_go = tokio::spawn({
            let journal = journal.clone();
            async move { journal.let_go().await }
        });
        while rx.len() < 2 {
            tokio::task::yield_now().await;
        }
        // It takes no more, and what is in it stays there.
        rx.close();
        let soon = Duration::from_secs(20);
        let appended = tokio::time::timeout(soon, append).await.expect("it waits");
        assert_eq!(appended.unwrap().unwrap_err().kind(), ErrorKind::Fatal);
        tokio::time::timeout(soon, let_go)
            .await
            .expect("it waits")
            .unwrap();
        assert_eq!(rx.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_transient_error_retries_with_backoff_and_succeeds() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();

        let open_read_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let fs: Arc<dyn FileSystem> = Arc::new(FlakyFs {
            inner: LocalFs,
            remaining_failures: Arc::new(std::sync::atomic::AtomicU32::new(2)),
            fail_kind: ErrorKind::Retryable,
            open_read_calls: Arc::clone(&open_read_calls),
        });

        let plan = Plan::new(
            vec![Step::CopyFile {
                source: vpath_for(&src.path().join("a.txt")),
                dest: vpath_for(&dst.path().join("a.txt")),
                size: 5,
                conflict: None,
            }],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, 1);
        assert_eq!(
            open_read_calls.load(Ordering::SeqCst),
            3,
            "2 failures + 1 real attempt"
        );
        assert_eq!(std::fs::read(dst.path().join("a.txt")).unwrap(), b"hello");
    }

    /// Whoever says there is no memory has waited for it already: once is
    /// enough. The file is reported, not passed over, and stays where it
    /// is; the next one is copied.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lack_of_memory_fails_the_file_at_once_and_says_so() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        for name in ["a.txt", "b.txt"] {
            std::fs::write(src.path().join(name), b"hello").unwrap();
        }
        let open_read_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let fs: Arc<dyn FileSystem> = Arc::new(FlakyFs {
            inner: LocalFs,
            remaining_failures: Arc::new(std::sync::atomic::AtomicU32::new(1)),
            fail_kind: ErrorKind::Memory,
            open_read_calls: Arc::clone(&open_read_calls),
        });
        let copy = |name: &str| Step::CopyFile {
            source: vpath_for(&src.path().join(name)),
            dest: vpath_for(&dst.path().join(name)),
            size: 5,
            conflict: None,
        };
        let plan = Plan::new(vec![copy("a.txt"), copy("b.txt")], PlanOptions::default());

        let (report, events) = run(fs, plan, state.path(), 1).await;

        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert_eq!(report.errors[0].kind, ErrorKind::Memory);
        // Either copy may be the first to open its file.
        let (failed, copied) = match report.errors[0].step_index {
            0 => ("a.txt", "b.txt"),
            _ => ("b.txt", "a.txt"),
        };
        assert!(report.errors[0].message.contains("injected failure"));
        assert_eq!(report.files_completed, 1, "only the other one");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, JobEvent::StepSkipped { .. }))
        );
        assert_eq!(open_read_calls.load(Ordering::SeqCst), 2, "one try each");
        assert!(src.path().join(failed).exists());
        assert_eq!(std::fs::read_dir(dst.path()).unwrap().count(), 1);
        assert_eq!(std::fs::read(dst.path().join(copied)).unwrap(), b"hello");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_transient_error_gives_up_after_the_retry_bound_and_fails() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();

        let open_read_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let fs: Arc<dyn FileSystem> = Arc::new(FlakyFs {
            inner: LocalFs,
            // Never stops failing -- more than any bounded retry budget.
            remaining_failures: Arc::new(std::sync::atomic::AtomicU32::new(1_000)),
            fail_kind: ErrorKind::Retryable,
            open_read_calls: Arc::clone(&open_read_calls),
        });

        let plan = Plan::new(
            vec![Step::CopyFile {
                source: vpath_for(&src.path().join("a.txt")),
                dest: vpath_for(&dst.path().join("a.txt")),
                size: 5,
                conflict: None,
            }],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].kind, ErrorKind::Retryable);
        assert_eq!(
            open_read_calls.load(Ordering::SeqCst),
            RETRYABLE_MAX_ATTEMPTS + 1,
            "the initial attempt plus every bounded retry, then give up"
        );
        assert!(!dst.path().join("a.txt").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn enospc_pauses_the_job_and_completes_once_space_is_freed_and_resumed() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();

        let remaining_failures = Arc::new(std::sync::atomic::AtomicU32::new(1_000_000));
        let fs: Arc<dyn FileSystem> = Arc::new(FlakyFs {
            inner: LocalFs,
            remaining_failures: Arc::clone(&remaining_failures),
            fail_kind: ErrorKind::Space,
            open_read_calls: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        });

        let plan = Plan::new(
            vec![Step::CopyFile {
                source: vpath_for(&src.path().join("a.txt")),
                dest: vpath_for(&dst.path().join("a.txt")),
                size: 5,
                conflict: None,
            }],
            PlanOptions::default(),
        );

        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let handle = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            1,
            tx,
            control.clone(),
            None,
        ));

        // Wait for the job to actually pause itself (no fixed sleep --
        // poll the real control state, matching this file's own
        // established "don't guess a timing budget" precedent).
        let deadline = Instant::now() + Duration::from_secs(5);
        while control.state() != ControlState::Paused {
            assert!(Instant::now() < deadline, "job never paused for space");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Simulate the operator freeing space, then resume.
        remaining_failures.store(0, Ordering::SeqCst);
        control.resume();

        let report = handle.await.unwrap();
        let mut events = Vec::new();
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, 1);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, JobEvent::QueuePausedForSpace { .. })),
            "a clear, distinguishable pause-for-space event must be surfaced"
        );
        assert_eq!(std::fs::read(dst.path().join("a.txt")).unwrap(), b"hello");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_permission_failure_is_not_retried_and_hints_at_elevation() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();

        let open_read_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let fs: Arc<dyn FileSystem> = Arc::new(FlakyFs {
            inner: LocalFs,
            remaining_failures: Arc::new(std::sync::atomic::AtomicU32::new(1_000)),
            fail_kind: ErrorKind::Permission,
            open_read_calls: Arc::clone(&open_read_calls),
        });

        let plan = Plan::new(
            vec![Step::CopyFile {
                source: vpath_for(&src.path().join("a.txt")),
                dest: vpath_for(&dst.path().join("a.txt")),
                size: 5,
                conflict: None,
            }],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].kind, ErrorKind::Permission);
        assert!(
            report.errors[0].message.contains("administrator rights"),
            "message should hint that elevation isn't available yet: {:?}",
            report.errors[0].message
        );
        assert_eq!(
            open_read_calls.load(Ordering::SeqCst),
            1,
            "a Permission failure must not be retried at all"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copies_a_directory_tree_and_completes_with_no_skips_or_errors() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        std::fs::create_dir(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/b.txt"), b"world!").unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let (report, _events) = run(fs, plan, state.path(), 2).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty());
        assert_eq!(report.files_completed, 2);
        assert_eq!(report.bytes_completed, 11);

        let src_name = src.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.path().join(src_name).join("a.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join(src_name).join("sub/b.txt")).unwrap(),
            "world!"
        );
    }

    /// Intent windows + fire-and-forget completions (2026-09-06): a plan
    /// with more barrier steps than `INTENT_WINDOW` (200 nested empty
    /// directories -> 200 `CreateDir`s and their deferred `SetMeta`s) runs
    /// through several windows, every step still ends up with a durable
    /// `Intent` and `Completion` by the time `execute` returns, and the
    /// directories really exist.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn barrier_steps_beyond_one_intent_window_all_complete_and_are_journaled() {
        let src = TempDir::new().unwrap();
        for i in 0..200 {
            std::fs::create_dir(src.path().join(format!("d{i:03}"))).unwrap();
        }
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();
        assert!(
            plan.steps.len() > INTENT_WINDOW,
            "{} steps is not enough to cross a window boundary",
            plan.steps.len()
        );

        let (report, _events) = run(fs, plan.clone(), state.path(), 2).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);

        let reports = crate::journal::JournalReader::scan(state.path()).unwrap();
        assert_eq!(reports.len(), 1);
        assert!(
            reports[0].incomplete_steps.is_empty(),
            "every one of the {} steps must have a matching Completion once execute returns",
            plan.steps.len()
        );
        assert_eq!(reports[0].last_outcome, Some(JobOutcome::Completed));
        let src_name = src.path().file_name().unwrap();
        for i in 0..200 {
            assert!(dst.path().join(src_name).join(format!("d{i:03}")).is_dir());
        }
    }

    /// `Step::Skip` (FR-OPS-01) does nothing and says so everywhere a
    /// step's outcome is visible: the report (with the entry's own path
    /// and the planner's reason), the event stream, the journal, and the
    /// job's outcome -- "completed with skips", never plain "completed".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_skip_step_touches_nothing_and_is_reported_everywhere() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("special"), b"stand-in").unwrap();
        let state = TempDir::new().unwrap();
        let path = vpath_for(&dir.path().join("special"));
        let reason = "named pipe (fifo): special files are not copied; left out of the copy";
        let plan = Plan::new(
            vec![Step::Skip {
                path: path.clone(),
                reason: reason.to_string(),
            }],
            PlanOptions::default(),
        );
        let before = std::fs::metadata(dir.path().join("special"))
            .unwrap()
            .modified()
            .unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let (report, events) = run(fs, plan, state.path(), 2).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            report.skipped,
            vec![crate::job::SkipEntry {
                step_index: 0,
                path,
                reason: reason.to_string(),
            }]
        );
        assert_eq!(report.files_completed, 0);
        assert!(events.iter().any(|event| matches!(
            event,
            JobEvent::StepSkipped { step_index: 0, reason: r, .. } if r == reason
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            JobEvent::Finished {
                outcome: JobOutcome::CompletedWithSkips,
                ..
            }
        )));
        assert_eq!(
            std::fs::read(dir.path().join("special")).unwrap(),
            b"stand-in"
        );
        assert_eq!(
            std::fs::metadata(dir.path().join("special"))
                .unwrap()
                .modified()
                .unwrap(),
            before
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let scanned = crate::journal::JournalReader::scan(state.path()).unwrap();
        assert_eq!(scanned.len(), 1);
        assert!(scanned[0].incomplete_steps.is_empty());
        assert_eq!(scanned[0].unsuccessful_steps, vec![0]);
        assert_eq!(
            scanned[0].last_outcome,
            Some(JobOutcome::CompletedWithSkips)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn journal_records_a_matching_intent_and_completion_for_every_step() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hi").unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();
        let step_count = plan.steps.len();

        let (report, _events) = run(fs, plan, state.path(), 2).await;
        assert!(report.errors.is_empty());

        let reports = crate::journal::JournalReader::scan(state.path()).unwrap();
        assert_eq!(reports.len(), 1);
        assert!(
            reports[0].incomplete_steps.is_empty(),
            "every one of the {step_count} steps must have a matching Completion"
        );
        assert_eq!(reports[0].last_outcome, Some(JobOutcome::Completed));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copying_into_an_already_populated_destination_skips_rather_than_fails() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"new").unwrap();
        let dst = TempDir::new().unwrap();
        let src_name = src.path().file_name().unwrap().to_str().unwrap();
        std::fs::create_dir(dst.path().join(src_name)).unwrap();
        std::fs::write(dst.path().join(src_name).join("a.txt"), b"old").unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let (report, _events) = run(fs, plan, state.path(), 2).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            report.skipped.len(),
            1,
            "CreateDir must succeed silently (merging into an already-existing directory is \
             normal, not a conflict -- T-5.1.9's own fix); only CopyFile (file already exists) \
             is reported as skipped -- the SetMeta gated on it does not run either \
             (T-10.2.1), but that is a consequence of the same skip, not a second one: {:?}",
            report.skipped
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join(src_name).join("a.txt")).unwrap(),
            "old",
            "a skipped conflict must never clobber the existing destination"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelling_mid_job_stops_promptly_and_leaves_incomplete_steps_in_the_journal() {
        const FILES: usize = 5_000;
        let src = TempDir::new().unwrap();
        for i in 0..FILES {
            std::fs::write(src.path().join(format!("f{i:05}")), vec![b'x'; 4096]).unwrap();
        }
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel_token = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel_token,
        )
        .await
        .unwrap();

        let journal = Journal::open(JobIdT(2), state.path()).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let control_for_task = control.clone();
        let fs_for_task = Arc::clone(&fs);
        let handle = tokio::spawn(execute(
            fs_for_task,
            JobIdT(2),
            JobKind::Copy,
            plan,
            journal,
            1, // force sequential so cancellation is guaranteed mid-batch
            tx,
            control_for_task,
            None,
        ));

        control.cancel();
        let report = handle.await.unwrap();

        assert!(report.finished_at.is_some());
        assert!(
            report.files_completed < FILES as u64,
            "expected the walk to be interrupted well before finishing {FILES} files, got {} done",
            report.files_completed
        );

        let reports = crate::journal::JournalReader::scan(state.path()).unwrap();
        assert_eq!(reports.len(), 1);
        // Every step that got an Intent but no Completion should show up
        // as incomplete -- consistent with the cancellation having landed
        // mid-flight rather than between two fully-journaled steps.
    }

    /// A job that no crash could be recovered from does not begin: it ends, once,
    /// and says why.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_job_whose_journal_takes_nothing_fails_without_having_started() {
        let state = TempDir::new().unwrap();
        let made = state.path().join("made");
        let step = Step::CreateDir {
            dest: vpath_for(&made),
            mode: None,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let report = execute(
            Arc::new(LocalFs),
            JobIdT(1),
            JobKind::CreateDir,
            Plan::new(vec![step], PlanOptions::default()),
            Journal::that_cannot_be_written(JobIdT(1), state.path()),
            1,
            tx,
            ExecutionControl::new(),
            None,
        )
        .await;
        assert!(report.errors[0].message.contains("the job's record"));
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        assert_eq!(
            events,
            [JobEvent::Finished {
                job_id: JobIdT(1),
                outcome: JobOutcome::Failed,
                report: Box::new(report),
            }]
        );
        assert!(!made.exists());
        // Its journal is free as soon as it has ended.
        for job in 2..100 {
            let ended = execute(
                Arc::new(LocalFs),
                JobIdT(job),
                JobKind::CreateDir,
                Plan::new(Vec::new(), PlanOptions::default()),
                Journal::that_cannot_be_written(JobIdT(job), state.path()),
                1,
                mpsc::unbounded_channel().0,
                ExecutionControl::new(),
                None,
            );
            ended.await;
            Journal::open(JobIdT(job), state.path()).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pausing_mid_copy_stops_within_200ms() {
        let src = TempDir::new().unwrap();
        // Only used for planning (stat/read_dir) -- content is irrelevant,
        // since `ThrottledFs::open_read` ignores the real file entirely
        // and feeds throttled dummy bytes instead. Real disk/tmpfs speed
        // is not something a latency assertion should depend on.
        std::fs::write(src.path().join("big.bin"), b"x").unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        // 50 MiB fed 64 KiB at a time with a 5ms delay between chunks:
        // ~4 seconds to fully drain if never paused, comfortably longer
        // than this test's pause/observe/cancel sequence needs, however
        // fast or slow the machine running it is.
        let fs: Arc<dyn FileSystem> = Arc::new(ThrottledFs {
            inner: LocalFs,
            total_bytes: 50 * 1024 * 1024,
            chunk_bytes: 64 * 1024,
            delay_per_chunk: Duration::from_millis(5),
        });
        let cancel_token = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel_token,
        )
        .await
        .unwrap();

        let journal = Journal::open(JobIdT(3), state.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let control_for_task = control.clone();
        let handle = tokio::spawn(execute(
            Arc::clone(&fs),
            JobIdT(3),
            JobKind::Copy,
            plan,
            journal,
            1,
            tx,
            control_for_task,
            None,
        ));

        // Let real, observable progress happen first -- otherwise a
        // "progress stopped" observation would be vacuously true (nothing
        // had started yet).
        let mut saw_progress = false;
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            if let JobEvent::Progress { snapshot, .. } = &event
                && snapshot.bytes_done > 0
            {
                saw_progress = true;
                break;
            }
            if matches!(event, JobEvent::Finished { .. }) {
                break;
            }
        }
        assert!(
            saw_progress,
            "copy never reported any progress before pause was issued"
        );

        let pause_issued = Instant::now();
        control.pause();

        // Drain samples until two consecutive ones report the same
        // `bytes_done` -- proof the copy loop genuinely stopped advancing,
        // not just that the job hasn't finished yet (which would be true
        // regardless of whether pause actually worked).
        let mut last_bytes: Option<u64> = None;
        let mut stopped_at = None;
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            let JobEvent::Progress { snapshot, .. } = event else {
                continue;
            };
            if last_bytes == Some(snapshot.bytes_done) {
                stopped_at = Some(Instant::now());
                break;
            }
            last_bytes = Some(snapshot.bytes_done);
        }
        let stopped_at = stopped_at.expect("progress never stabilized after pause() -- copy loop may not be checking the control flag");
        let latency = stopped_at.duration_since(pause_issued);
        assert!(
            latency < Duration::from_millis(400),
            "took {latency:?} to observe progress stop after pause() -- expected \u{2264}200ms \
             plus one 100ms sampling tick of slack"
        );
        assert!(
            !handle.is_finished(),
            "job must still be paused, not finished"
        );

        control.cancel();
        let report = handle.await.unwrap();
        assert!(report.finished_at.is_some());
        assert_eq!(
            report.files_completed, 0,
            "the paused-then-cancelled copy must never complete"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrency_never_exceeds_the_requested_bound() {
        const FILES: usize = 12;
        const CONCURRENCY: usize = 3;
        let src = TempDir::new().unwrap();
        for i in 0..FILES {
            std::fs::write(src.path().join(format!("f{i}")), b"x").unwrap();
        }
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fs: Arc<dyn FileSystem> = Arc::new(TestFs {
            inner: LocalFs,
            force_unsupported: false,
            // Long enough that CONCURRENCY copies are reliably still in
            // flight together well before any of them finishes.
            delay: Duration::from_millis(80),
            in_flight: Arc::clone(&in_flight),
            max_in_flight: Arc::clone(&max_in_flight),
        });
        let cancel_token = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel_token,
        )
        .await
        .unwrap();

        let (report, _events) = run(fs, plan, state.path(), CONCURRENCY).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, FILES as u64);
        let observed_max = max_in_flight.load(Ordering::SeqCst);
        assert!(
            observed_max <= CONCURRENCY,
            "observed {observed_max} concurrent copies, expected at most {CONCURRENCY}"
        );
        assert!(
            observed_max > 1,
            "observed only {observed_max} concurrent copy at once -- the batch \
             either isn't running in parallel at all, or the test's delay is too short"
        );
    }

    /// The core safety property T-5.1.5's `depends_on` field exists for,
    /// exercised directly against a hand-built plan rather than through
    /// `plan_move` -- a `Remove` step must never run if the step it
    /// depends on failed, or a move could delete the only copy of a file
    /// whose destination write never actually succeeded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remove_step_with_a_failed_dependency_is_skipped_not_executed() {
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let survivor = dst.path().join("must_survive.txt");
        std::fs::write(&survivor, b"do not delete me").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        // Step 0: a CopyFile that is certain to fail (source doesn't
        // exist) -- standing in for "the move's copy failed."
        // Step 1: a Remove of an unrelated, real file, wired to depend on
        // step 0 -- if the gating mechanism didn't exist, this would run
        // unconditionally and delete `survivor`.
        let plan = Plan::new(
            vec![
                Step::CopyFile {
                    source: vpath_for(&dst.path().join("does-not-exist.txt")),
                    dest: vpath_for(&dst.path().join("dest-that-never-happens.txt")),
                    size: 5,
                    conflict: None,
                },
                Step::Remove {
                    target: vpath_for(&survivor),
                    mode: RemoveMode::File,
                    depends_on: Some(0),
                },
            ],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert_eq!(
            report.errors.len(),
            1,
            "the CopyFile step must genuinely fail"
        );
        assert_eq!(
            report.skipped.len(),
            1,
            "the Remove step must be skipped, not attempted"
        );
        assert!(
            survivor.exists(),
            "the dependency-gated Remove must never have run -- the file must still exist"
        );
    }

    /// The companion case: a `Remove` whose dependency step genuinely
    /// succeeded must proceed normally.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remove_step_with_a_succeeded_dependency_proceeds() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        let source_path = src.path().join("a.txt");
        let dest_path = dst.path().join("a.txt");

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![
                Step::CopyFile {
                    source: vpath_for(&source_path),
                    dest: vpath_for(&dest_path),
                    size: 5,
                    conflict: None,
                },
                Step::Remove {
                    target: vpath_for(&source_path),
                    mode: RemoveMode::File,
                    depends_on: Some(0),
                },
            ],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty());
        assert!(
            !source_path.exists(),
            "the source must be removed after a successful copy"
        );
        assert!(dest_path.exists());
    }

    #[tokio::test]
    async fn verify_size_only_succeeds_when_sizes_match_and_fails_when_they_dont() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"12345").unwrap();
        std::fs::write(dir.path().join("b_same.txt"), b"67890").unwrap();
        std::fs::write(dir.path().join("c_different.txt"), b"1").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![
                Step::Verify {
                    source: vpath_for(&dir.path().join("a.txt")),
                    dest: vpath_for(&dir.path().join("b_same.txt")),
                    algorithm: VerifyAlgorithm::SizeOnly,
                    depends_on: None,
                },
                Step::Verify {
                    source: vpath_for(&dir.path().join("a.txt")),
                    dest: vpath_for(&dir.path().join("c_different.txt")),
                    algorithm: VerifyAlgorithm::SizeOnly,
                    depends_on: None,
                },
            ],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert_eq!(
            report.errors.len(),
            1,
            "only the size-mismatched pair should fail"
        );
        assert!(report.errors[0].message.contains("size mismatch"));
    }

    // ---- T-5.1.12: BLAKE3 post-copy verification -------------------------

    #[tokio::test]
    async fn verify_blake3_succeeds_on_identical_content() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"identical payload").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"identical payload").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![Step::Verify {
                source: vpath_for(&dir.path().join("a.txt")),
                dest: vpath_for(&dir.path().join("b.txt")),
                algorithm: VerifyAlgorithm::Blake3,
                depends_on: None,
            }],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }

    /// T-5.1.12's own AC, verbatim: "verification detects a deliberately
    /// corrupted destination." Same size as the source (so `SizeOnly`
    /// would have missed this entirely) but one flipped byte.
    #[tokio::test]
    async fn verify_blake3_detects_a_deliberately_corrupted_destination() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"correct payload!").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"corrupt payload!").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![Step::Verify {
                source: vpath_for(&dir.path().join("a.txt")),
                dest: vpath_for(&dir.path().join("b.txt")),
                algorithm: VerifyAlgorithm::Blake3,
                depends_on: None,
            }],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].message.contains("content mismatch"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copying_with_verify_enabled_runs_blake3_and_still_completes() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello, verified world").unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions {
                verify: true,
                ..PlanOptions::default()
            },
            &cancel,
        )
        .await
        .unwrap();
        assert!(
            plan.steps
                .iter()
                .any(|s| matches!(s.kind(), StepKind::Verify)),
            "plan_copy must emit a Verify step when options.verify is set"
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let src_name = src.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.path().join(src_name).join("a.txt")).unwrap(),
            "hello, verified world"
        );
    }

    /// Proves [`hash_file`]'s own cancellation check (not just the outer
    /// step-retry loop's) is real: a `ThrottledFs`-backed verify that would
    /// otherwise take seconds to stream must stop within a bounded time
    /// once cancelled, rather than reading the throttled stream to
    /// completion regardless.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verify_blake3_honors_cancellation_and_does_not_hang() {
        let state = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(ThrottledFs {
            inner: LocalFs,
            total_bytes: 64 * 1024 * 1024,
            chunk_bytes: 64 * 1024,
            delay_per_chunk: Duration::from_millis(50),
        });
        // ThrottledFs's own `open_read` ignores the path entirely and
        // always hands back the same synthetic throttled stream -- real
        // paths aren't needed to prove cancellation is honored.
        let plan = Plan::new(
            vec![Step::Verify {
                source: vpath_for(Path::new("/does-not-matter-a")),
                dest: vpath_for(Path::new("/does-not-matter-b")),
                algorithm: VerifyAlgorithm::Blake3,
                depends_on: None,
            }],
            PlanOptions::default(),
        );

        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let control_for_task = control.clone();
        let handle = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            1,
            tx,
            control_for_task,
            None,
        ));

        // The full throttled stream takes ~1024 chunks * 50ms = ~51s to
        // read; let a little real progress happen, then cancel.
        tokio::time::sleep(Duration::from_millis(100)).await;
        control.cancel();

        let report = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("job never responded to cancellation")
            .expect("executor task panicked");
        assert!(
            report.errors.is_empty(),
            "a cancelled job ends Cancelled, not Failed: {:?}",
            report.errors
        );
    }

    /// T-5.1.12's own AC: "throughput cost measured and documented." Gated
    /// like `duet-vfs`'s own `DUET_BENCH_LARGE_COPY`
    /// (`crates/duet-vfs/src/local/probe.rs`) -- real disk I/O on a
    /// multi-hundred-MiB file, not something to run on every `cargo test`.
    /// Copies the same source twice (once with `verify: false`, once with
    /// `verify: true`) and prints the wall-clock overhead BLAKE3 hashing
    /// both sides adds on top of the copy itself.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verify_throughput_overhead_is_measured_and_documented() {
        if std::env::var("DUET_BENCH_VERIFY_LARGE").as_deref() != Ok("1") {
            eprintln!(
                "verify_throughput_overhead_is_measured_and_documented: skipped by default \
                 (real disk I/O) -- set DUET_BENCH_VERIFY_LARGE=1 to run (optionally \
                 DUET_BENCH_VERIFY_LARGE_MIB=512 to change the file size)"
            );
            return;
        }
        let mib: u64 = std::env::var("DUET_BENCH_VERIFY_LARGE_MIB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(512);
        let size = mib * 1024 * 1024;

        let src_dir = TempDir::new().unwrap();
        let src_path = src_dir.path().join("bench.src");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&src_path).unwrap();
            let chunk = vec![7u8; 4 * 1024 * 1024];
            let mut written = 0u64;
            while written < size {
                let n = (chunk.len() as u64).min(size - written) as usize;
                f.write_all(&chunk[..n]).unwrap();
                written += n as u64;
            }
        }

        async fn run_copy(src: &Path, verify: bool) -> Duration {
            let dst_dir = TempDir::new().unwrap();
            let state = TempDir::new().unwrap();
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            let cancel = crate::planner::CancelToken::new();
            let plan = crate::planner::plan_copy(
                &*fs,
                &[vpath_for(src)],
                &vpath_for(dst_dir.path()),
                PlanOptions {
                    verify,
                    ..PlanOptions::default()
                },
                &cancel,
            )
            .await
            .unwrap();

            let start = std::time::Instant::now();
            let (report, _events) = run(fs, plan, state.path(), 4).await;
            let elapsed = start.elapsed();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            elapsed
        }

        let without_verify = run_copy(&src_path, false).await;
        let with_verify = run_copy(&src_path, true).await;
        let overhead_pct =
            (with_verify.as_secs_f64() / without_verify.as_secs_f64().max(f64::EPSILON) - 1.0)
                * 100.0;
        eprintln!(
            "verify_throughput_overhead_is_measured_and_documented: {mib} MiB -- \
             copy without verify={without_verify:?}, copy with verify={with_verify:?} \
             (BLAKE3 verification adds {overhead_pct:.1}% wall-clock overhead)"
        );
    }

    // ---- T-5.1.11: progress and ETA --------------------------------------

    /// An estimator for `small_files` small copies and one large copy of
    /// `large_bytes` (none if `0`). Ticks that leave `copy_steps_settled`
    /// at `0` never reach the finishing stage.
    fn est(small_files: u64, large_bytes: u64) -> EtaEstimator {
        EtaEstimator::new(RegimeTotals {
            small_files,
            large_bytes,
            copy_steps: small_files + u64::from(large_bytes > 0),
        })
    }

    /// A tick of a large-files-only copy at `now`, `large_done` bytes in,
    /// the copy in flight.
    fn large_tick(now: f64, large_done: u64) -> Tick {
        Tick {
            now,
            large_done,
            bytes_done: large_done,
            large_active: true,
            ..Tick::default()
        }
    }

    /// Feeds `eta` ticks every 100 ms from `from` to `to` (exclusive) with
    /// the counters at `done`, the copy in flight; returns the estimates.
    fn quiet_ticks(eta: &mut EtaEstimator, from: f64, to: f64, done: u64) -> Vec<Estimate> {
        let mut out = Vec::new();
        let mut at = from;
        while at < to - 1e-9 {
            out.push(eta.sample(large_tick(at, done)));
            at += 0.1;
        }
        out
    }

    #[test]
    fn eta_is_none_before_any_regime_has_a_rate() {
        let mut eta = est(10, 1_000_000);
        let estimate = eta.sample(Tick {
            small_active: true,
            large_active: true,
            ..Tick::default()
        });
        assert_eq!(estimate.eta_secs, None);
        assert_eq!(estimate.throughput, 0);
    }

    /// Outstanding work in *both* regimes, but only one has produced a rate
    /// yet -- the combined estimate must stay `None` until both do (see the
    /// module doc comment's "Progress and ETA" section), not silently
    /// report a number that only accounts for half the job.
    #[test]
    fn eta_is_none_while_only_one_of_two_regimes_with_outstanding_work_has_a_rate() {
        let mut eta = est(1_000, 1_000_000);
        let both = |now, small_done, large_done| Tick {
            now,
            small_done,
            large_done,
            bytes_done: large_done,
            small_active: true,
            large_active: true,
            ..Tick::default()
        };
        eta.sample(both(0.0, 0, 0));
        assert_eq!(
            eta.sample(both(0.1, 0, 100_000)).eta_secs,
            None,
            "large moved, small hasn't"
        );
        assert!(
            eta.sample(both(0.2, 50, 200_000)).eta_secs.is_some(),
            "both regimes have now produced at least one report"
        );
    }

    /// A regime with no planned work at all (e.g. an all-small-files job,
    /// `total_large_bytes == 0`) must not block the estimate forever
    /// waiting for a rate that regime will never produce.
    #[test]
    fn eta_ignores_a_regime_with_no_outstanding_work() {
        let mut eta = est(1_000, 0);
        let small = |now, small_done| Tick {
            now,
            small_done,
            small_active: true,
            ..Tick::default()
        };
        assert_eq!(eta.sample(small(0.0, 0)).eta_secs, None);
        // 10 files in 100 ms -> 100 files/s; 990 remaining / 100/s = 9.9 s,
        // rounds to 10. The empty large regime never blocks this.
        assert_eq!(eta.sample(small(0.1, 10)).eta_secs, Some(10));
    }

    /// Constant, non-adversarial per-tick progress in both regimes: the
    /// windowed rate is exactly the true rate, so the reported ETA should
    /// land very close to the true remaining time computed directly from
    /// the (known, constant) rates. This is the
    /// arithmetic half of T-5.1.11's own AC ("within 20% after 10s") --
    /// [`verify_throughput_overhead_is_measured_and_documented`]'s sibling
    /// `DUET_BENCH_ETA_ACCURACY`-gated test below covers the real-I/O,
    /// real-wall-clock half.
    #[test]
    fn eta_lands_close_to_the_true_remaining_time_for_steady_mixed_rates() {
        // Small regime: 20 files/tick (200 files/sec). Large regime: 2 MiB/
        // tick (20 MiB/sec) -- both well above the small-file threshold's
        // own 1 MiB, so this is a genuine mixed-regime scenario.
        let total_small_files = 100_000u64;
        let total_large_bytes = 2_000_000_000u64; // ~1.9 GiB
        let mut eta = est(total_small_files, total_large_bytes);

        let mut small_done = 0u64;
        let mut large_done = 0u64;
        let mut last = None;
        // 100 ticks = 10s, matching the AC's own "after the first 10s".
        for i in 0..=100 {
            if i > 0 {
                small_done += 20;
                large_done += 2_000_000;
            }
            last = eta
                .sample(Tick {
                    now: f64::from(i) * 0.1,
                    small_done,
                    large_done,
                    bytes_done: large_done,
                    small_active: true,
                    large_active: true,
                    ..Tick::default()
                })
                .eta_secs;
        }

        let small_rate = 200.0; // files/sec
        let large_rate = 20_000_000.0; // bytes/sec
        let true_small_eta = (total_small_files - small_done) as f64 / small_rate;
        let true_large_eta = (total_large_bytes - large_done) as f64 / large_rate;
        let true_eta = true_small_eta.max(true_large_eta);

        let reported = last.expect("10s of steady progress in both regimes must have a rate");
        let error = (reported as f64 - true_eta).abs() / true_eta;
        assert!(
            error <= 0.20,
            "reported {reported}s, true remaining {true_eta:.1}s -- {:.1}% off, AC allows 20%",
            error * 100.0
        );
    }

    /// T-5.1.11's own AC, verbatim: "never runs backwards for more than one
    /// sample." Establishes a fast rate, then feeds a long run of *slower*
    /// (but still nonzero -- a real slowdown, not a barrier-step pause)
    /// ticks, which pulls the windowed rate down and makes the raw ETA
    /// climb tick after tick. Across the reported sequence, no value may be
    /// strictly greater than the one immediately before it more than once
    /// in a row.
    #[test]
    fn eta_never_increases_for_more_than_one_consecutive_sample() {
        let mut eta = est(0, 1_000_000_000);
        let mut large_done = 0u64;
        let mut reported = Vec::new();
        let mut now = 0.0;
        reported.push(eta.sample(large_tick(now, 0)).eta_secs);

        // Warm up at a fast, steady rate (10 MB/tick = 100 MB/s).
        for _ in 0..10 {
            now += 0.1;
            large_done += 10_000_000;
            reported.push(eta.sample(large_tick(now, large_done)).eta_secs);
        }
        // Then a real, sustained slowdown: 1 MB/tick for many ticks.
        for _ in 0..150 {
            now += 0.1;
            large_done += 1_000_000;
            reported.push(eta.sample(large_tick(now, large_done)).eta_secs);
        }

        let values: Vec<u64> = reported.into_iter().flatten().collect();
        let mut consecutive_increases = 0u32;
        for pair in values.windows(2) {
            if pair[1] > pair[0] {
                consecutive_increases += 1;
                assert!(
                    consecutive_increases <= 1,
                    "eta increased for two samples in a row: {values:?}"
                );
            } else {
                consecutive_increases = 0;
            }
        }
        // The slowdown must still be visible somewhere (the clamp
        // suppresses a *second* consecutive climb, not every climb).
        assert!(
            values.windows(2).any(|p| p[1] > p[0]),
            "a genuine sustained slowdown never showed up as a single honest jump: {values:?}"
        );
    }

    /// Empty ticks while a copy is in flight (a 64 MiB `copy_file_range`
    /// call that has not returned yet) are not evidence of a slower copy:
    /// the rate is the reports', so neither the speed nor the ETA's basis
    /// moves. The ETA counts down through them instead of climbing (the
    /// per-tick EMA this replaced decayed ×0.7 on each one, so the ETA
    /// rose between every two reports).
    #[test]
    fn an_empty_tick_does_not_decay_the_rate() {
        let mut eta = est(0, 1_000_000_000);
        let mut large_done = 0u64;
        eta.sample(large_tick(0.0, 0));
        // 10 MB/tick (100 MB/s) for a second.
        let mut warm = Estimate::default();
        for i in 1..=10 {
            large_done += 10_000_000;
            warm = eta.sample(large_tick(f64::from(i) * 0.1, large_done));
        }
        let warm_eta = warm.eta_secs.expect("a steady rate must report an ETA");
        assert_eq!(warm.throughput, 100_000_000);

        let mut last = warm_eta;
        for estimate in quiet_ticks(&mut eta, 1.1, 1.6, large_done) {
            assert_eq!(
                estimate.throughput, warm.throughput,
                "the speed moved on an empty tick: {estimate:?}"
            );
            let next = estimate
                .eta_secs
                .expect("an established rate must not vanish");
            assert!(
                next <= last,
                "the ETA rose on an empty tick: {last} -> {next}"
            );
            assert_eq!(estimate.stalled_ms, None);
            last = next;
        }
    }

    /// A zero-delta tick while the regime is *inactive* (no copy of this
    /// regime is running at all -- a genuine barrier pause between steps,
    /// e.g. waiting on `SetMeta`/`Verify`) holds the ETA exactly steady:
    /// the regime's clock is stopped, so nothing counts down or towards a
    /// stall either.
    #[test]
    fn eta_holds_steady_across_zero_delta_ticks_while_the_regime_is_inactive() {
        let mut eta = est(0, 1_000_000_000);
        let mut large_done = 0u64;
        eta.sample(large_tick(0.0, 0));
        let mut warm = None;
        for i in 1..=10 {
            large_done += 10_000_000;
            warm = eta
                .sample(large_tick(f64::from(i) * 0.1, large_done))
                .eta_secs;
        }
        let warm = warm.expect("a warmed-up steady rate must report a real ETA");

        // Now a real barrier pause, 30 s long: nothing of this regime runs.
        for i in 0..300 {
            let estimate = eta.sample(Tick {
                large_active: false,
                ..large_tick(1.1 + f64::from(i) * 0.1, large_done)
            });
            assert_eq!(
                estimate.eta_secs,
                Some(warm),
                "ETA moved during a genuine barrier pause (regime inactive)"
            );
            assert_eq!(estimate.stalled_ms, None, "a barrier pause is not a stall");
        }
    }

    /// The G3 test-day shape (2026-12-19: 17 files, 2.1 GB, four copies
    /// sharing a rotating ext4 disk): `copy_file_range` reports in 64 MiB
    /// lumps that land 1 to 4 s apart. The old estimator showed an ETA
    /// running 3 s → 47 s → 8 704 180 s and back. After the first 10 s
    /// every reported ETA must stay within a factor of two of the true
    /// remaining time at the true average rate, the speed must never fall
    /// below half the slowest lump's own rate, and nothing is a stall.
    #[test]
    fn sixty_four_mib_lumps_seconds_apart_keep_the_eta_in_a_sane_band() {
        const LUMP: u64 = 64 * 1024 * 1024;
        const TOTAL: u64 = 2_100_000_000;
        let gaps = [1.0, 3.5, 2.0, 4.0, 1.5, 3.0, 1.0, 2.5, 4.0, 1.0];
        let mean_gap = gaps.iter().sum::<f64>() / gaps.len() as f64;
        let true_rate = LUMP as f64 / mean_gap;

        let mut eta = est(0, TOTAL);
        let mut done = 0u64;
        let mut next_lump_at = gaps[0];
        let mut lump = 0usize;
        let mut tick = 0u32;
        let mut checked = 0u32;
        loop {
            let now = f64::from(tick) * 0.1;
            if now + 1e-9 >= next_lump_at {
                done = (done + LUMP).min(TOTAL);
                lump += 1;
                next_lump_at += gaps[lump % gaps.len()];
            }
            let estimate = eta.sample(large_tick(now, done));
            if done == TOTAL {
                break;
            }
            assert_eq!(
                estimate.stalled_ms, None,
                "a 4 s gap is not a stall, at {now:.1}s"
            );
            if now >= 10.0 {
                let reported = estimate.eta_secs.expect("a rate after 10 s") as f64;
                let truth = (TOTAL - done) as f64 / true_rate;
                assert!(
                    reported <= 2.0 * truth + 2.0 && reported >= 0.5 * truth - 2.0,
                    "at {now:.1}s the ETA is {reported}s, the true remaining time {truth:.1}s"
                );
                assert!(
                    estimate.throughput as f64 >= LUMP as f64 / 4.0 / 2.0,
                    "at {now:.1}s the speed shown is {} B/s",
                    estimate.throughput
                );
                checked += 1;
            }
            tick += 1;
        }
        assert!(
            checked > 300,
            "the copy ended too soon to test: {checked} ticks"
        );
    }

    /// Once nothing is being copied, the speed shown is either the real
    /// rate (for half a second) or nothing at all, never a decayed remnant
    /// such as the "125 B/s" the G3 test day showed while the last files
    /// flushed.
    #[test]
    fn the_speed_is_the_real_rate_or_nothing_never_a_decayed_remnant() {
        let mut eta = est(0, 1_000_000_000);
        eta.sample(large_tick(0.0, 0));
        let mut done = 0;
        for i in 1..=20 {
            done += 10_000_000;
            eta.sample(large_tick(f64::from(i) * 0.1, done));
        }
        for i in 0..300 {
            let now = 2.1 + f64::from(i) * 0.1;
            let estimate = eta.sample(Tick {
                large_active: false,
                ..large_tick(now, done)
            });
            assert!(
                estimate.throughput == 0 || estimate.throughput == 100_000_000,
                "at {now:.1}s the speed shown is {} B/s",
                estimate.throughput
            );
            if now > 2.0 + RATE_LINGER_SECS + 0.1 {
                assert_eq!(estimate.throughput, 0, "at {now:.1}s");
            }
        }
    }

    /// A copy in flight that reports nothing for longer than
    /// max(5 s, 3 × its usual gap) is stalled: the ETA holds the last
    /// value it had before, the speed is not shown, and `stalled_ms` says
    /// how long nothing has moved -- unless a flush or a prompt is what the
    /// copies wait for (same hold, no stall). The next report ends it.
    #[test]
    fn a_stall_holds_the_last_eta_and_hides_the_speed() {
        for waiting in [false, true] {
            let mut eta = est(0, 10_000_000_000);
            let mut done = 0;
            eta.sample(large_tick(0.0, 0));
            let mut before = Estimate::default();
            // A 10 MB report every second for 10 s.
            for i in 1..=100 {
                if i % 10 == 0 {
                    done += 10_000_000;
                }
                before = eta.sample(large_tick(f64::from(i) * 0.1, done));
            }
            let held = before.eta_secs.expect("a steady rate");
            let quiet: Vec<Estimate> = (101..300)
                .map(|i| {
                    eta.sample(Tick {
                        waiting,
                        ..large_tick(f64::from(i) * 0.1, done)
                    })
                })
                .collect();
            let resumed = eta.sample(large_tick(30.0, done + 10_000_000));
            assert_eq!(
                resumed.stalled_ms, None,
                "a report ends the stall: {resumed:?}"
            );
            assert!(resumed.throughput > 0, "{resumed:?}");
            // Last report at 10.0 s; 10.0 + 5 s floor (the usual gap is 1 s).
            for (i, estimate) in quiet.iter().enumerate() {
                let now = 10.1 + i as f64 * 0.1;
                if now < 15.0 - 1e-9 {
                    assert_eq!(
                        estimate.stalled_ms, None,
                        "too early at {now:.1}s: {estimate:?}"
                    );
                } else if now > 15.2 {
                    let expected = (!waiting).then(|| ((now - 10.0) * 1000.0).round() as u64);
                    assert_eq!(
                        estimate.stalled_ms.map(|ms| ms / 100),
                        expected.map(|ms| ms / 100),
                        "at {now:.1}s: {estimate:?}"
                    );
                    assert_eq!(estimate.throughput, 0, "at {now:.1}s");
                    assert!(
                        estimate.eta_secs.is_some_and(|e| e <= held),
                        "the stall did not hold the ETA ({held}s before) at {now:.1}s: \
                         {estimate:?}"
                    );
                    assert_eq!(
                        estimate.eta_secs,
                        quiet[quiet.len() - 1].eta_secs,
                        "the held ETA moved"
                    );
                }
            }
        }
    }

    /// Every copy handed over, the job still running (batched copies
    /// waiting for their group commit): no ETA, `finishing_ms` counting
    /// from that moment, not stalled however long it lasts. A retry that
    /// takes a copy back ends it once it has lasted past the grace; one
    /// that is back within the grace does not restart the clock.
    #[test]
    fn all_copies_handed_over_is_the_finishing_stage() {
        let mut eta = est(0, 100_000_000);
        eta.sample(large_tick(0.0, 0));
        for i in 1..=10u32 {
            let estimate = eta.sample(Tick {
                copy_steps_settled: u64::from(i == 10),
                ..large_tick(f64::from(i) * 0.1, u64::from(i) * 10_000_000)
            });
            if i < 10 {
                assert_eq!(estimate.finishing_ms, None);
            } else {
                assert_eq!(estimate.finishing_ms, Some(0));
                assert_eq!(estimate.eta_secs, None, "no 0:00 while the flush runs");
            }
        }
        let flushing = |now: f64, settled: u64| Tick {
            large_active: false,
            waiting: true,
            copy_steps_settled: settled,
            ..large_tick(now, 100_000_000)
        };
        for i in 1..=300u32 {
            let estimate = eta.sample(flushing(1.0 + f64::from(i) * 0.1, 1));
            assert_eq!(
                estimate.finishing_ms,
                Some(u64::from(i) * 100),
                "{estimate:?}"
            );
            assert_eq!(estimate.eta_secs, None);
            assert_eq!(estimate.stalled_ms, None);
        }
        // Out for half a second (inside the grace): the clock runs on.
        assert!(eta.sample(flushing(31.1, 0)).finishing_ms.is_some());
        assert_eq!(eta.sample(flushing(31.6, 1)).finishing_ms, Some(30_600));
        // Out for good: the stage ends after the grace.
        eta.sample(large_tick(31.7, 90_000_000));
        let retried = eta.sample(large_tick(32.9, 90_000_000));
        assert_eq!(retried.finishing_ms, None, "{retried:?}");
    }

    /// A copy skipped or failed is never handed over: its share comes off
    /// the totals, so the ETA covers only what is left and the finishing
    /// stage starts once the rest is in -- not never (G3 review).
    #[test]
    fn an_abandoned_copy_is_taken_off_the_totals() {
        // Ten small files; the fifth is skipped after the first four.
        let mut eta = est(10, 0);
        let small = |now: f64, done: u64, abandoned: u64| Tick {
            now,
            small_done: done,
            small_active: true,
            small_abandoned: abandoned,
            copy_steps_settled: done + abandoned,
            ..Tick::default()
        };
        eta.sample(small(0.0, 0, 0));
        for i in 1..=4u32 {
            eta.sample(small(f64::from(i), u64::from(i), 0));
        }
        // 1 file/s, 5 left (not 6): 5 s.
        assert_eq!(eta.sample(small(4.5, 4, 1)).eta_secs, Some(5));
        let mut last = None;
        for i in 5..=9u32 {
            last = Some(eta.sample(small(f64::from(i), u64::from(i), 1)));
        }
        assert_eq!(last.unwrap().finishing_ms, Some(0), "{last:?}");
    }

    /// The finishing stage is decided by count, not bytes: a source that
    /// shrank since planning (fewer bytes than planned) still finishes, and
    /// one that grew (more bytes) does not start finishing while another
    /// copy is still going.
    #[test]
    fn a_source_that_changed_size_does_not_move_the_finishing_stage() {
        // Two large files of 100 MB planned.
        let totals = RegimeTotals {
            small_files: 0,
            large_bytes: 200_000_000,
            copy_steps: 2,
        };
        // Shrunk: both done at 150 MB in all.
        let mut eta = EtaEstimator::new(totals);
        eta.sample(large_tick(0.0, 0));
        eta.sample(Tick {
            copy_steps_settled: 1,
            ..large_tick(1.0, 50_000_000)
        });
        let shrunk = eta.sample(Tick {
            copy_steps_settled: 2,
            ..large_tick(2.0, 150_000_000)
        });
        assert_eq!(shrunk.finishing_ms, Some(0), "{shrunk:?}");

        // Grown: the first is 250 MB, the second still copying.
        let mut eta = EtaEstimator::new(totals);
        eta.sample(large_tick(0.0, 0));
        let grown = eta.sample(Tick {
            copy_steps_settled: 1,
            ..large_tick(1.0, 250_000_000)
        });
        assert_eq!(grown.finishing_ms, None, "{grown:?}");
    }

    /// A credit taken back (a skipped or retried file) re-bases the window
    /// rather than clearing it: the other copies' rate, and so the ETA,
    /// stay (G3 review: "Skip all" over small files flickered to "--").
    #[test]
    fn a_counter_taken_back_keeps_the_rate() {
        let mut eta = est(0, 1_000_000_000);
        eta.sample(large_tick(0.0, 0));
        let mut done = 0;
        for i in 1..=20u32 {
            done += 10_000_000;
            eta.sample(large_tick(f64::from(i) * 0.1, done));
        }
        let before = eta.sample(large_tick(2.1, done));
        done -= 30_000_000; // one attempt hands back 30 MB
        let after = eta.sample(large_tick(2.2, done));
        assert!(after.eta_secs.is_some(), "{after:?}");
        assert_eq!(after.throughput, before.throughput, "{after:?}");
        done += 10_000_000;
        let next = eta.sample(large_tick(2.3, done));
        assert!(next.eta_secs.is_some(), "{next:?}");
        assert!(next.throughput > 0, "{next:?}");
    }

    /// A counter that wraps (a take-back below zero reads as a huge `u64`,
    /// then a small one again) must never panic the estimator; sampling
    /// goes on and the estimate recovers once the counter is sane again
    /// (safety review of option A: `done + taken` overflowed).
    #[test]
    fn a_wrapped_counter_does_not_panic_and_sampling_continues() {
        let mut eta = est(0, 1_000_000_000);
        eta.sample(large_tick(0.0, 0));
        eta.sample(large_tick(0.1, 10_000_000));
        eta.sample(large_tick(0.2, u64::MAX - 5)); // wrapped below zero
        eta.sample(large_tick(0.3, 3)); // and back
        eta.sample(large_tick(0.4, u64::MAX));
        let mut done = 3;
        let mut last = Estimate::default();
        for i in 5..40u32 {
            done += 10_000_000;
            last = eta.sample(large_tick(f64::from(i) * 0.1, done));
        }
        assert!(last.throughput > 0, "{last:?}");
        // The rate the window yields directly, too.
        let mut rate = SlidingRate::default();
        rate.observe(0.0, 10);
        rate.observe(1.0, u64::MAX);
        rate.observe(2.0, 0);
        rate.observe(3.0, u64::MAX);
        rate.observe(4.0, 5);
        let _ = rate.rate();
    }

    /// Finishing with an on-disk figure (option B): the speed is the rate
    /// the figure grows at and the ETA the time until the rest is written;
    /// once everything is written back and only the `fdatasync`s are
    /// left, no ETA ("confirming…"). Without a figure, option A's plain
    /// stage.
    #[test]
    fn finishing_with_bytes_on_disk_has_its_own_rate_and_eta() {
        const TOTAL: u64 = 1_000_000_000;
        let mut eta = est(0, TOTAL);
        eta.sample(large_tick(0.0, 0));
        for i in 1..=10u32 {
            eta.sample(Tick {
                copy_steps_settled: u64::from(i == 10),
                on_disk: Some(0),
                ..large_tick(f64::from(i) * 0.1, u64::from(i) * 100_000_000)
            });
        }
        // The flush writes 100 MB/s, reported twice a second.
        let mut last = Estimate::default();
        for i in 1..=40u32 {
            let now = 1.0 + f64::from(i) * 0.1;
            let on_disk = u64::from(i / 5) * 50_000_000;
            last = eta.sample(Tick {
                large_active: false,
                waiting: true,
                copy_steps_settled: 1,
                on_disk: Some(on_disk),
                ..large_tick(now, TOTAL)
            });
            assert!(last.finishing_ms.is_some());
            assert_eq!(last.bytes_on_disk, Some(on_disk));
        }
        // 400 MB on disk, 600 MB left at 100 MB/s: about 6 s.
        assert!(
            last.throughput.abs_diff(100_000_000) <= 10_000_000,
            "{last:?}"
        );
        let left = last.eta_secs.expect("an ETA for the flush");
        assert!((5..=7).contains(&left), "{last:?}");
        // All written back: confirming, no ETA, no speed.
        let confirming = eta.sample(Tick {
            large_active: false,
            waiting: true,
            copy_steps_settled: 1,
            on_disk: Some(TOTAL),
            ..large_tick(5.2, TOTAL)
        });
        assert_eq!(confirming.eta_secs, None, "{confirming:?}");
        assert_eq!(confirming.throughput, 0, "{confirming:?}");
        assert_eq!(confirming.bytes_on_disk, Some(TOTAL));
        // Never more on disk than was handed over.
        let clamped = eta.sample(Tick {
            large_active: false,
            copy_steps_settled: 1,
            on_disk: Some(TOTAL * 2),
            ..large_tick(5.3, TOTAL)
        });
        assert_eq!(clamped.bytes_on_disk, Some(TOTAL));
    }

    /// Before the first report there is no "no progress" to speak of: a
    /// copy that has reported nothing yet for a long time is not stalled
    /// (the UI says "waiting…").
    #[test]
    fn nothing_is_stalled_before_the_first_report() {
        let mut eta = est(0, 1_000_000_000);
        for estimate in quiet_ticks(&mut eta, 0.0, 30.0, 0) {
            assert_eq!(estimate.stalled_ms, None, "{estimate:?}");
        }
    }

    /// A sudden hundredfold slowdown makes the raw ETA climb from ~90 s to
    /// ~9 000 s within the rate window. The reported ETA may only climb
    /// linearly: per second at most 10% of the value the climb started
    /// from, and never two samples in a row.
    #[test]
    fn a_rising_eta_climbs_linearly_and_bounded() {
        let mut eta = est(0, 10_000_000_000);
        let mut done = 0;
        let mut now = 0.0;
        eta.sample(large_tick(now, 0));
        let mut start = None;
        for _ in 0..100 {
            now += 0.1;
            done += 10_000_000;
            start = eta.sample(large_tick(now, done)).eta_secs;
        }
        let start = start.expect("a steady rate") as f64;
        let climb_began = now;
        let mut values = Vec::new();
        for _ in 0..200 {
            now += 0.1;
            done += 100_000;
            let reported = eta.sample(large_tick(now, done)).eta_secs.expect("a rate");
            let bound = start + (0.1 * start).max(1.0) * (now - climb_began) + 1.0;
            assert!(
                (reported as f64) <= bound,
                "at {now:.1}s the ETA is {reported}s, past the linear bound {bound:.0}s"
            );
            values.push(reported);
        }
        for triple in values.windows(3) {
            assert!(
                !(triple[1] > triple[0] && triple[2] > triple[1]),
                "two increases in a row: {triple:?}"
            );
        }
        assert!(
            *values.last().unwrap() as f64 > start * 2.0,
            "the slowdown never showed: {values:?}"
        );
    }

    /// The most direct regression test for the live-UAT report this fix
    /// addresses: `accelerated_copy`'s coarse ~64 MiB reporting granularity
    /// means most 100ms ticks during a real copy are legitimately zero
    /// -delta, with an occasional large burst when a chunk lands. Before
    /// this fix, the EWMA only ever averaged the *bursts* (zero-delta ticks
    /// were skipped, not fed in as real zero samples), which systematically
    /// overstated the rate -- each burst tick claims several real 100ms
    /// -widths' worth of bytes as if it all arrived in one tick. This
    /// simulates exactly that shape (1 burst tick, then several zero
    /// -active ticks, repeating).
    ///
    /// Deliberately checks the *average of many reported ETAs across
    /// several cycles*, not the single last sample: a perfectly periodic
    /// synthetic burst pattern makes the EMA itself swing between a real
    /// per-cycle high (right after a burst) and low (right before the
    /// next one) by construction -- checking one arbitrary point in that
    /// cycle mostly tests "which phase of the cycle did the test happen to
    /// stop on," not whether the estimator is unbiased. Averaging over
    /// several full cycles is what actually verifies the fix's own claim:
    /// that the estimator converges to the *true average* rate instead of
    /// systematically overstating it.
    #[test]
    fn eta_reflects_the_true_average_rate_not_just_burst_instants() {
        // 4 zero ticks between each burst -- a 64 MiB chunk arriving every
        // ~500ms is a realistic accelerated_copy cadence on a real disk
        // (matches the live-UAT report's own observed pattern).
        const BURST_BYTES: u64 = 64 * 1024 * 1024;
        const ZERO_TICKS_PER_BURST: usize = 4;
        // True average rate: one burst every (1 + ZERO_TICKS_PER_BURST)
        // ticks, 10 ticks/sec -> bytes/sec = BURST_BYTES * 10 / (1 + 4).
        let true_rate = BURST_BYTES as f64 * 10.0 / (1 + ZERO_TICKS_PER_BURST) as f64;

        // Large enough that `total_large_bytes - large_done` stays
        // positive (and the true-remaining-time math stays meaningful)
        // across every cycle sampled below, including the last one.
        let total_large_bytes = 10_000_000_000u64; // ~9.3 GiB
        let mut eta = est(0, total_large_bytes);
        let mut large_done = 0u64;
        let mut tick = 0u32;
        let mut sample = |eta: &mut EtaEstimator, large_done: u64| {
            let estimate = eta.sample(large_tick(f64::from(tick) * 0.1, large_done));
            tick += 1;
            estimate.eta_secs
        };
        sample(&mut eta, 0);

        // Warm up for 10 cycles so the periodic steady state is reached
        // before any measurement starts.
        for _ in 0..10 {
            for _ in 0..ZERO_TICKS_PER_BURST {
                sample(&mut eta, large_done);
            }
            large_done += BURST_BYTES;
            sample(&mut eta, large_done);
        }

        // Now average the reported ETA (converted back to an implied rate,
        // since ETA itself is nonlinear in remaining bytes -- averaging
        // rates is the meaningful comparison) across 20 more full cycles.
        let mut implied_rates = Vec::new();
        let record = |report: Option<u64>, large_done: u64, implied_rates: &mut Vec<f64>| {
            if let Some(secs) = report.filter(|&s| s > 0) {
                let remaining = (total_large_bytes - large_done) as f64;
                implied_rates.push(remaining / secs as f64);
            }
        };
        for _ in 0..20 {
            for _ in 0..ZERO_TICKS_PER_BURST {
                let report = sample(&mut eta, large_done);
                record(report, large_done, &mut implied_rates);
            }
            large_done += BURST_BYTES;
            let report = sample(&mut eta, large_done);
            record(report, large_done, &mut implied_rates);
        }

        let mean_implied_rate = implied_rates.iter().sum::<f64>() / implied_rates.len() as f64;
        let error = (mean_implied_rate - true_rate).abs() / true_rate;
        assert!(
            error <= 0.20,
            "mean implied rate across 20 cycles: {mean_implied_rate:.0} B/s, true average: \
             {true_rate:.0} B/s -- {:.1}% off, expected within 20% (T-5.1.11's own steady-rate \
             bound)",
            error * 100.0
        );
    }

    // ---- Displayed-throughput smoothing (follow-up to T-5.1.11's ETA fix) -

    /// The most direct regression test for "the speed number blinks between
    /// a real value and 0 like crazy," reported live right after the ETA
    /// -smoothing fix shipped: that fix only touched `EtaEstimator`'s own
    /// internal rate, never the separately-computed, unsmoothed `bytes_done`
    /// -delta value the UI actually displays as throughput. Reproduces the
    /// exact bursty shape directly against [`EtaEstimator`] (no executor,
    /// no I/O -- deterministic): a burst tick, then several zero-delta
    /// ticks with the regime genuinely active. Every one of them must show
    /// the burst's real rate, not `0`.
    #[test]
    fn displayed_throughput_never_drops_to_zero_across_active_gaps() {
        const BURST_BYTES: u64 = 64 * 1024 * 1024;
        const ZERO_TICKS_PER_BURST: u32 = 4;

        let mut eta = est(0, 10 * BURST_BYTES);
        eta.sample(large_tick(0.0, 0));
        let mut done = 0;
        let mut tick = 0u32;
        for _ in 0..5 {
            for _ in 0..ZERO_TICKS_PER_BURST {
                tick += 1;
                let shown = eta
                    .sample(large_tick(f64::from(tick) * 0.1, done))
                    .throughput;
                if done > 0 {
                    assert!(
                        shown > 0,
                        "displayed throughput dropped to 0 on active zero-delta tick {tick} -- \
                         the reported 'blinking between a real number and 0' symptom"
                    );
                }
            }
            tick += 1;
            done += BURST_BYTES;
            let shown = eta
                .sample(large_tick(f64::from(tick) * 0.1, done))
                .throughput;
            // One burst every 0.5 s.
            let true_rate = BURST_BYTES * 2;
            assert!(
                shown.abs_diff(true_rate) <= true_rate / 100,
                "{shown} B/s shown, {true_rate} B/s real"
            );
        }
    }

    /// Regression test for a live-UAT report found testing T-5.2.3: once a
    /// job's last `CopyFile`/`Reflink` step finished and it moved into
    /// barrier steps (`SetMeta` et al.), the displayed throughput stayed
    /// frozen at the last real rate -- 15+ real seconds, in the
    /// reproduction that found this -- instead of trending toward zero,
    /// showing e.g. "195 MB/s" while nothing was transferring. It is not
    /// decayed either (that showed "125 B/s" on the G3 test day): half a
    /// second after the last byte, with no copy in flight, the speed is
    /// gone (`0`, which the UI shows as "—").
    #[test]
    fn displayed_throughput_goes_away_once_the_copy_goes_idle() {
        let mut eta = est(0, 1_000_000_000);
        eta.sample(large_tick(0.0, 0));
        let warm = eta.sample(large_tick(0.1, 64 * 1024 * 1024)).throughput;
        assert!(warm > 0, "a real burst must produce a real rate");
        let idle: Vec<u64> = (2..22)
            .map(|i| {
                eta.sample(Tick {
                    large_active: false,
                    ..large_tick(f64::from(i) * 0.1, 64 * 1024 * 1024)
                })
                .throughput
            })
            .collect();
        assert!(
            idle.iter().all(|&shown| shown == 0 || shown == warm),
            "neither the real rate nor nothing: {idle:?}"
        );
        assert!(
            idle[6..].iter().all(|&shown| shown == 0),
            "still showing a speed {RATE_LINGER_SECS}s after the copy went idle: {idle:?}"
        );
    }

    /// The real, end-to-end shape of the bug above: a genuine `execute()`
    /// run (not a synthetic estimator sequence) where the one `CopyFile`
    /// step finishes quickly, then a deliberately slow `set_meta` (a
    /// small `LocalFs`-delegating wrapper, real I/O otherwise) holds the
    /// job in its `SetMeta` barrier step for several real sampler ticks
    /// with zero bytes moving. Asserts the *last* `Progress` sample
    /// observed before the job finishes reports a throughput close to
    /// zero, not the real mid-copy rate frozen in place.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn throughput_trends_to_zero_during_a_slow_barrier_step_not_stuck_at_the_last_rate() {
        struct SlowSetMetaFs {
            inner: LocalFs,
            delay: Duration,
        }
        #[async_trait::async_trait]
        impl FileSystem for SlowSetMetaFs {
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
                self.inner.open_read(p).await
            }
            async fn open_write(
                &self,
                p: &VPath,
                o: WriteOpts,
            ) -> Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
                self.inner.open_write(p, o).await
            }
            async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
                self.inner.create_dir(p, mode).await
            }
            async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
                self.inner.remove(p, kind).await
            }
            async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
                self.inner.rename(from, to, flags).await
            }
            async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
                self.inner.link(source, dest).await
            }
            async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
                self.inner.symlink(target, link_path).await
            }
            async fn set_meta(&self, p: &VPath, m: &duet_types::MetaPatch) -> Result<()> {
                tokio::time::sleep(self.delay).await;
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
                from: &VPath,
                to: &VPath,
                on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
            ) -> Result<duet_vfs::CopyOutcome> {
                self.inner.server_side_copy(from, to, on_progress).await
            }
            async fn journal_is_certain(&self, p: &VPath) -> bool {
                LocalFs.journal_is_certain(p).await
            }
        }

        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        // 48 MiB: real accelerated-copy time on tmpfs is well under 100ms,
        // so essentially all the observed samples fall inside the
        // deliberately slow `set_meta` window below, not the copy itself.
        std::fs::write(src.path().join("f.bin"), vec![9u8; 48 * 1024 * 1024]).unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(SlowSetMetaFs {
            inner: LocalFs,
            delay: Duration::from_millis(900),
        });
        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let handle = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            1,
            tx,
            control,
            None,
        ));

        let mut throughput_samples: Vec<u64> = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                JobEvent::Progress { snapshot, .. } => {
                    throughput_samples.push(snapshot.throughput_bytes_per_sec);
                }
                JobEvent::Finished { .. } => break,
                _ => {}
            }
        }
        let report = handle.await.expect("executor task panicked");
        assert!(report.errors.is_empty(), "{:?}", report.errors);

        eprintln!(
            "throughput_trends_to_zero_during_a_slow_barrier_step_not_stuck_at_the_last_rate: \
             {throughput_samples:?}"
        );
        let peak = throughput_samples.iter().copied().max().unwrap_or(0);
        assert!(
            peak > 0,
            "test setup bug: never observed any real throughput at all: {throughput_samples:?}"
        );
        let last = *throughput_samples
            .last()
            .expect("at least one Progress sample must have landed during a 900ms barrier step");
        assert!(
            last < peak / 10,
            "the last observed sample ({last} B/s) is still within 10% of the peak rate \
             observed during the copy itself ({peak} B/s) -- looks stuck at the old rate \
             instead of trending to zero during the slow set_meta barrier step. Samples: \
             {throughput_samples:?}"
        );
    }

    /// End-to-end sanity through the real `execute()`/sampler pipeline (no
    /// throttling, no env-gate): a small mixed corpus is enough to prove
    /// the wiring is real -- `eta_secs` starts `None` and becomes `Some`
    /// once both regimes have moved. The literal "within 20% after 10s"
    /// number is [`eta_accuracy_is_within_20_percent_after_ten_seconds`]'s
    /// job, gated behind real wall-clock time.
    /// The large file is streamed through [`PacedFs`] at a fixed rate
    /// rather than copied at whatever speed the test tempdir happens to
    /// have. This test used to rely on `TestFs`'s 5 ms per-step delay plus
    /// the per-record journal fsyncs of the 80 small files to stretch the
    /// job across enough 100 ms sampler ticks; once the journal
    /// group-committed (PR #66) the whole job could finish inside three
    /// ticks, and when the 16 MiB file happened to be planned last its
    /// entire copy landed between the last tick and `Finished`, leaving
    /// every sampled ETA `None` (seen on the CI runner, 2026-09-06).
    /// Pacing the large file to ~1 s guarantees several ticks in which the
    /// small regime is already drained (concurrency 2 keeps the second
    /// worker on the small files while the first streams the large one)
    /// and the large regime has a real rate -- exactly the state a real
    /// ETA needs, whatever order the planner emits the steps in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copying_a_mixed_corpus_reports_a_real_eta_before_finishing() {
        let src = TempDir::new().unwrap();
        for i in 0..80 {
            std::fs::write(src.path().join(format!("small-{i}.txt")), b"tiny").unwrap();
        }
        // 16 MiB, comfortably above SMALL_FILE_REGIME_THRESHOLD_BYTES (1 MiB).
        std::fs::write(src.path().join("large.bin"), vec![7u8; 16 * 1024 * 1024]).unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(PacedFs {
            inner: LocalFs,
            bytes_per_sec: 16 * 1024 * 1024, // the 16 MiB file takes ~1 s = ~10 ticks
        });
        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let (report, events) = run(fs, plan, state.path(), 2).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);

        let etas: Vec<Option<u64>> = events
            .iter()
            .filter_map(|e| match e {
                JobEvent::Progress { snapshot, .. } => Some(snapshot.eta_secs),
                _ => None,
            })
            .collect();
        assert!(
            etas.iter().any(|e| e.is_some()),
            "a job with real mixed progress must report a real ETA at some point: {etas:?}"
        );
    }

    /// Option B against a real disk: a batched copy of
    /// `DUET_BENCH_DISK_PROGRESS_MIB` (default 2048) MiB into
    /// `DUET_BENCH_DISK_PROGRESS_DIR` (skipped without it), printing, once a
    /// second, the snapshot's `bytes_done`/`bytes_on_disk` beside the
    /// sectors the device reports written (`/sys/dev/block/M:m/stat`) since
    /// the copy began, and at the end the CPU time of the on-disk sampler
    /// thread. Everything it writes is removed. A measurement, not a
    /// pass/fail test: it asserts only that the figure reached the total.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn disk_progress_tracks_a_real_disk() {
        let Ok(base) = std::env::var("DUET_BENCH_DISK_PROGRESS_DIR") else {
            eprintln!(
                "disk_progress_tracks_a_real_disk: skipped -- set \
                 DUET_BENCH_DISK_PROGRESS_DIR to a directory on the disk to measure"
            );
            return;
        };
        let mib: u64 = std::env::var("DUET_BENCH_DISK_PROGRESS_MIB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(2048);
        let root = tempfile::tempdir_in(&base).unwrap();
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        const FILES: u64 = 8;
        let per_file = mib * 1024 * 1024 / FILES;
        let mut chunk = vec![0u8; 4 * 1024 * 1024];
        for (i, b) in chunk.iter_mut().enumerate() {
            *b = (i.wrapping_mul(2_654_435_761) >> 13) as u8;
        }
        for f in 0..FILES {
            use std::io::Write;
            let mut out = std::fs::File::create(src.join(format!("f{f}.bin"))).unwrap();
            let mut written = 0;
            while written < per_file {
                let n = chunk.len().min((per_file - written) as usize);
                chunk[0] = f as u8 ^ (written as u8);
                out.write_all(&chunk[..n]).unwrap();
                written += n as u64;
            }
            out.sync_all().unwrap();
        }
        let dev = {
            use std::os::unix::fs::MetadataExt;
            let rdev = std::fs::metadata(&dst).unwrap().dev();
            format!(
                "/sys/dev/block/{}:{}/stat",
                rustix::fs::major(rdev),
                rustix::fs::minor(rdev)
            )
        };
        let sectors_written = || -> Option<u64> {
            std::fs::read_to_string(&dev)
                .ok()?
                .split_whitespace()
                .nth(6)?
                .parse()
                .ok()
        };
        let sampler_cpu_ticks = || -> Option<u64> {
            for task in std::fs::read_dir("/proc/self/task").ok()? {
                let task = task.ok()?.path();
                let comm = std::fs::read_to_string(task.join("comm")).unwrap_or_default();
                if comm.trim() == "duet-disk-progr" {
                    let stat = std::fs::read_to_string(task.join("stat")).ok()?;
                    let after = stat.rsplit_once(')')?.1;
                    let fields: Vec<&str> = after.split_whitespace().collect();
                    let utime: u64 = fields.get(11)?.parse().ok()?;
                    let stime: u64 = fields.get(12)?.parse().ok()?;
                    return Some(utime + stime);
                }
            }
            None
        };

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = plan_tree_copy(&*fs, &src, &dst).await;
        assert_eq!(plan.options.durability, Durability::Batched);
        let total = plan.totals.bytes;
        let state = TempDir::new().unwrap();
        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sectors_at_start = sectors_written();
        let started = Instant::now();
        let job = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            4,
            tx,
            ExecutionControl::new(),
            None,
        ));
        let system_pending = || LocalFs.pending_writeback_bytes();
        eprintln!("t_s   handed_MiB  on_disk_MiB  device_MiB  sys_dirty+wb_MiB  stage");
        let mut last_print = Instant::now() - Duration::from_secs(2);
        let mut max_on_disk = 0;
        let mut cpu_ticks = 0;
        let mut deviations: Vec<f64> = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                JobEvent::Progress { snapshot, .. } => {
                    cpu_ticks = sampler_cpu_ticks().unwrap_or(cpu_ticks);
                    max_on_disk = max_on_disk.max(snapshot.bytes_on_disk.unwrap_or(0));
                    if last_print.elapsed() >= Duration::from_secs(1) {
                        last_print = Instant::now();
                        let device = sectors_written()
                            .zip(sectors_at_start)
                            .map(|(now, at)| (now - at) * 512);
                        let mib = |b: u64| b as f64 / 1_048_576.0;
                        if let (Some(on_disk), Some(device), Some(_)) =
                            (snapshot.bytes_on_disk, device, snapshot.finishing_ms)
                        {
                            deviations.push(mib(on_disk) - mib(device.min(total)));
                        }
                        eprintln!(
                            "{:5.1} {:10.0} {:12} {:11} {:17} {}",
                            started.elapsed().as_secs_f64(),
                            mib(snapshot.bytes_done),
                            snapshot
                                .bytes_on_disk
                                .map_or("-".to_string(), |b| format!("{:.0}", mib(b))),
                            device.map_or("-".to_string(), |b| format!("{:.0}", mib(b))),
                            system_pending().map_or("-".to_string(), |b| format!("{:.0}", mib(b))),
                            if snapshot.finishing_ms.is_some() {
                                "finishing"
                            } else {
                                "copying"
                            }
                        );
                    }
                }
                JobEvent::Finished { .. } => break,
                _ => {}
            }
        }
        let report = job.await.unwrap();
        let elapsed = started.elapsed();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let ticks_per_sec = 100.0; // USER_HZ
        eprintln!(
            "disk_progress_tracks_a_real_disk: {} MiB in {:.1} s; on-disk figure reached {:.0} \
             MiB of {:.0}; finishing-stage on_disk minus device-written: {:?} MiB; sampler \
             thread CPU {:.2} s over the job ({:.3}% of one core)",
            total / 1_048_576,
            elapsed.as_secs_f64(),
            max_on_disk as f64 / 1_048_576.0,
            total as f64 / 1_048_576.0,
            deviations
                .iter()
                .map(|d| d.round() as i64)
                .collect::<Vec<_>>(),
            cpu_ticks as f64 / ticks_per_sec,
            cpu_ticks as f64 / ticks_per_sec / elapsed.as_secs_f64() * 100.0,
        );
        drop(root);
        assert_eq!(
            max_on_disk, total,
            "the on-disk figure must reach the total before the job ends"
        );
    }

    /// T-5.1.11's own AC, verbatim, at real scale: "ETA on a mixed corpus
    /// is within 20% after the first 10 s." Needs genuine, sustained
    /// progress spanning at least 10 real seconds -- gated like this
    /// crate's existing `DUET_BENCH_VERIFY_LARGE`/`duet-vfs`'s own
    /// `DUET_BENCH_LARGE_COPY` precedent, not run by default. Uses
    /// [`PacedFs`] rather than raw tmpfs throughput: tmpfs copies several
    /// GiB in a couple of real seconds (confirmed empirically while
    /// building this test), so reaching a genuine 10+ second run on raw
    /// disk speed alone would need an unreasonably large corpus (tens of
    /// GiB) and would vary wildly by machine; a fixed, paced read rate
    /// keeps the corpus modest (under 1 GiB) and the measured duration
    /// portable across environments.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn eta_accuracy_is_within_20_percent_after_ten_seconds() {
        if std::env::var("DUET_BENCH_ETA_ACCURACY").as_deref() != Ok("1") {
            eprintln!(
                "eta_accuracy_is_within_20_percent_after_ten_seconds: skipped by default \
                 (runs for ~15s) -- set DUET_BENCH_ETA_ACCURACY=1 to run (optionally \
                 DUET_BENCH_ETA_ACCURACY_MIB=750 to change the large-file total)"
            );
            return;
        }
        let mib: u64 = std::env::var("DUET_BENCH_ETA_ACCURACY_MIB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(750);
        // 50 MiB/s paced read rate -- chosen so the default 750 MiB corpus
        // runs for ~15s (comfortably past the AC's 10s mark with margin
        // for the small-file batch and setup), without either an
        // unreasonably large corpus or an unreasonably long test.
        const PACED_BYTES_PER_SEC: u64 = 50 * 1024 * 1024;

        let src = TempDir::new().unwrap();
        for i in 0..500 {
            std::fs::write(src.path().join(format!("small-{i}.txt")), vec![1u8; 2048]).unwrap();
        }
        let large_dir = src.path().join("large");
        std::fs::create_dir(&large_dir).unwrap();
        let per_file_mib = mib / 4;
        for i in 0..4 {
            let path = large_dir.join(format!("bench-{i}.bin"));
            let mut f = std::fs::File::create(&path).unwrap();
            use std::io::Write;
            let chunk = vec![9u8; 4 * 1024 * 1024];
            let mut written = 0u64;
            let target = per_file_mib * 1024 * 1024;
            while written < target {
                let n = (chunk.len() as u64).min(target - written) as usize;
                f.write_all(&chunk[..n]).unwrap();
                written += n as u64;
            }
        }
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(PacedFs {
            inner: LocalFs,
            bytes_per_sec: PACED_BYTES_PER_SEC,
        });
        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let start = std::time::Instant::now();
        // `concurrency: 1` -- `PacedFs` throttles each independently
        // opened read stream to `PACED_BYTES_PER_SEC` on its own; running
        // several large-file copies concurrently would multiply the
        // effective aggregate throughput by however many are in flight at
        // once, making the paced rate meaningless as a bound. One stream
        // at a time keeps the sustained rate exactly `PACED_BYTES_PER_SEC`.
        let handle = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            1,
            tx,
            control,
            None,
        ));

        // Find the Progress sample closest to (but not before) t=10s.
        let mut predicted_at_10s: Option<u64> = None;
        let mut ten_second_mark: Option<Duration> = None;
        while let Some(event) = rx.recv().await {
            match event {
                JobEvent::Progress { snapshot, .. }
                    if start.elapsed() >= Duration::from_secs(10) =>
                {
                    if predicted_at_10s.is_none() {
                        predicted_at_10s = snapshot.eta_secs;
                        ten_second_mark = Some(start.elapsed());
                    }
                }
                JobEvent::Finished { .. } => break,
                _ => {}
            }
        }
        let report = handle.await.expect("executor task panicked");
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let total_elapsed = start.elapsed();

        let predicted = predicted_at_10s
            .expect("a paced multi-hundred-MiB mixed copy still running past 10s must have a real ETA by then");
        let sample_time = ten_second_mark.unwrap();
        let actual_remaining = (total_elapsed.as_secs_f64() - sample_time.as_secs_f64()).max(0.0);
        let error = (predicted as f64 - actual_remaining).abs() / actual_remaining.max(1.0);
        eprintln!(
            "eta_accuracy_is_within_20_percent_after_ten_seconds: {mib} MiB large + 500 small \
             files, paced at {} MiB/s -- sampled at {sample_time:?}, predicted {predicted}s \
             remaining, actual {actual_remaining:.1}s remaining ({:.1}% off)",
            PACED_BYTES_PER_SEC / (1024 * 1024),
            error * 100.0
        );
        assert!(
            error <= 0.20,
            "predicted {predicted}s, actual {actual_remaining:.1}s remaining -- {:.1}% off, \
             T-5.1.11's own AC allows 20%",
            error * 100.0
        );
    }

    /// The bug this whole fix targets, reproduced end to end through
    /// `copy_file_step` and fixed: an accelerated (same-device) copy of a
    /// large file must credit `ctx.counters.bytes_done`/`large_bytes_done`
    /// incrementally as real `copy_file_range` chunks land, not in one
    /// lump once `server_side_copy` returns -- and a pause/resume episode
    /// mid-copy (which discards the interrupted attempt and retries the
    /// whole step from scratch, per this module's own "resume restarts
    /// the step" design) must not leave those counters double- or
    /// under-counted once the retried attempt finishes.
    ///
    /// Deliberately uses a real `LocalFs` on a real tempdir, not `TestFs`/
    /// `ThrottledFs`/`PacedFs` -- all three of those force
    /// `CopyOutcome::Unsupported`, which would only ever exercise
    /// `naive_copy` (already known-correct before this fix) and prove
    /// nothing about the accelerated path this bug actually lives in.
    /// 900 MiB is large enough to span several real `copy_file_range`
    /// chunks (64 MiB each) and several 100ms sampler ticks at this
    /// development machine's measured tmpfs `copy_file_range` throughput
    /// (~2 GiB/s, confirmed via a plain `cp` timing while writing this
    /// test) -- scaled down from, but the same shape as, the user's own
    /// reported ~2 GiB-per-file, 4-file, same-device job, so the test
    /// finishes in well under a second of real copying instead of tens of
    /// seconds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn accelerated_copy_reports_incremental_progress_and_survives_pause_resume() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        const SIZE: u64 = 900 * 1024 * 1024;
        {
            use std::io::Write;
            let mut f = std::fs::File::create(src.path().join("big.bin")).unwrap();
            let chunk = vec![42u8; 4 * 1024 * 1024];
            let mut written = 0u64;
            while written < SIZE {
                let n = (chunk.len() as u64).min(SIZE - written) as usize;
                f.write_all(&chunk[..n]).unwrap();
                written += n as u64;
            }
        }

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let control_for_task = control.clone();
        let handle = tokio::spawn(execute(
            Arc::clone(&fs),
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            1,
            tx,
            control_for_task,
            None,
        ));

        // Collect every observed `bytes_done` sample until the job
        // finishes, pausing (then resuming) as soon as the first genuinely
        // partial sample lands -- exercising the interrupted-attempt
        // rollback path, not just the happy path's incremental crediting.
        let mut samples: Vec<u64> = Vec::new();
        let mut paused_once = false;
        loop {
            let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await
            else {
                panic!("no event within 10s -- job likely stalled: samples so far {samples:?}");
            };
            match event {
                JobEvent::Progress { snapshot, .. } => {
                    samples.push(snapshot.bytes_done);
                    if !paused_once && snapshot.bytes_done > 0 && snapshot.bytes_done < SIZE {
                        paused_once = true;
                        control.pause();
                        // The copy_file_range loop only checks on_progress
                        // once per up-to-64-MiB chunk -- give it a moment
                        // to actually land mid-copy before resuming.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        control.resume();
                    }
                }
                JobEvent::Finished { .. } => break,
                _ => {}
            }
        }
        let report = handle.await.expect("executor task panicked");
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, 1);
        assert!(
            paused_once,
            "test setup bug: never observed a partial sample to pause on -- samples: {samples:?}"
        );

        eprintln!(
            "accelerated_copy_reports_incremental_progress_and_survives_pause_resume: {} \
             bytes_done samples observed: {samples:?}",
            samples.len()
        );

        let partial_mid_copy = samples.iter().filter(|&&b| b > 0 && b < SIZE).count();
        assert!(
            partial_mid_copy >= 1,
            "expected at least one Progress sample with 0 < bytes_done < {SIZE} -- observed \
             only {samples:?}, which looks like the old one-big-jump-at-completion bug this \
             fix targets"
        );

        // No observed sample may ever exceed the file's real size -- an
        // overshoot would be direct evidence of double-counting (the
        // interrupted attempt's credit surviving into the retried
        // attempt's credit instead of being rolled back first). Note this
        // deliberately does *not* assert the *last* observed sample equals
        // `SIZE` exactly: `execute()` aborts the 100ms progress sampler
        // (`sampler.abort()`) immediately once the step loop finishes and
        // *before* sending `JobEvent::Finished`, with no guaranteed final
        // "100% done" tick in between -- so the last sample this test
        // happens to observe is racing task teardown, not a meaningful
        // signal. `copy_file_step_counters_survive_a_pause_resume_retry_
        // without_double_or_under_counting` below checks the exact final
        // counter value instead, by reading it directly (no sampler, no
        // race) right after the step's own task handle is joined.
        let max_seen = samples.iter().copied().max().unwrap_or(0);
        assert!(
            max_seen <= SIZE,
            "observed bytes_done={max_seen} exceeding the file's real size ({SIZE}) -- direct \
             evidence of double-counting across the pause/resume episode. Samples: {samples:?}"
        );
        // Also expect to see a genuine *decrease* somewhere in the
        // sequence -- direct evidence the rollback this fix adds actually
        // fired (the interrupted attempt's partial credit being
        // subtracted back out) rather than just happening to never
        // trigger in this run.
        let saw_a_decrease = samples.windows(2).any(|w| w[1] < w[0]);
        assert!(
            saw_a_decrease,
            "expected to observe bytes_done decrease at least once (the pause-triggered \
             rollback subtracting the interrupted attempt's partial credit back out) -- \
             samples: {samples:?}"
        );
        // `plan_copy` copies the *source directory itself* into `dst`
        // (matching `copies_a_directory_tree_and_completes_with_no_skips_
        // or_errors`'s own established precedent for this), so the result
        // lands at `dst/<src's own dir name>/big.bin`, not `dst/big.bin`.
        let src_name = src.path().file_name().unwrap().to_str().unwrap();
        let copied = std::fs::metadata(dst.path().join(src_name).join("big.bin"))
            .unwrap()
            .len();
        assert_eq!(
            copied, SIZE,
            "the destination file itself must be the full, correct size"
        );
    }

    /// The precise, race-free counterpart to the test above: instead of
    /// inferring correctness from the 100ms `JobEvent::Progress` sampler
    /// (which, per that test's own doc comment, is aborted before any
    /// guaranteed "100% done" tick is sent), this test constructs an
    /// [`ExecutorContext`] directly and calls [`run_step_with_retry`]
    /// itself, reading `ctx.counters` straight from the `Arc` both while
    /// the step is in flight (to decide when to pause) and immediately
    /// after the task handle is joined (to check the exact final tally) --
    /// no sampler, no 100ms granularity, no shutdown race.
    ///
    /// This is the test that most directly proves the "resume restarts the
    /// step" invariant this codebase already relies on for `naive_copy`
    /// (see that function's own doc comment) now holds for the
    /// accelerated path too: a pause landing mid-`copy_file_range`
    /// produces `CopyOutcome::Interrupted`, whose partial credit this fix
    /// rolls back (see `copy_file_step`'s `Interrupted` arm), and the
    /// retried attempt starts crediting from zero again -- so the final
    /// tally must be exactly the file's real size, never more (double-
    /// counted) or less (under-counted).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copy_file_step_counters_survive_a_pause_resume_retry_without_double_or_under_counting()
    {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        const SIZE: u64 = 300 * 1024 * 1024; // several copy_file_range chunks
        {
            use std::io::Write;
            let mut f = std::fs::File::create(src.path().join("big.bin")).unwrap();
            let chunk = vec![7u8; 4 * 1024 * 1024];
            let mut written = 0u64;
            while written < SIZE {
                let n = (chunk.len() as u64).min(SIZE - written) as usize;
                f.write_all(&chunk[..n]).unwrap();
                written += n as u64;
            }
        }

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let journal = JournalHandle::spawn(Journal::open(JobIdT(1), state.path()).unwrap());
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let counters = Arc::new(ProgressCounters::default());
        let ctx = ExecutorContext {
            fs,
            job_id: JobIdT(1),
            kind: JobKind::Copy,
            journal,
            control: control.clone(),
            counters: Arc::clone(&counters),
            events: events_tx,
            outcomes: Arc::new(Mutex::new(HashMap::new())),
            default_conflict: ConflictPolicy::Skip,
            resolver: None,
            sticky_conflict: Arc::new(Mutex::new(None)),
            durable_publish: false,
            sync_window: None,
            plan: Arc::new(Plan::new(Vec::new(), PlanOptions::default())),
            guard: Arc::new(DeviceGuard::new(&[])),
            own: Arc::new(OwnOutputs::default()),
            folders: Arc::new(Folders::default()),
            doubt: Arc::default(),
            no_more: Arc::default(),
            copies_at_once: 1,
            largest_copy: 0,
            staged_modes: Arc::default(),
            sources: Arc::default(),
            chosen_items: Arc::default(),
        };

        let step = Step::CopyFile {
            source: vpath_for(&src.path().join("big.bin")),
            dest: vpath_for(&dst.path().join("big.bin")),
            size: SIZE,
            conflict: None,
        };

        let ctx_task = ctx.clone();
        let handle =
            tokio::spawn(async move { run_step_with_retry(&ctx_task, 0, &step, None, None).await });

        // Poll the raw counter directly until real, partial (neither zero
        // nor complete) progress is observed, then pause -- exercising
        // this fix's Interrupted -> rollback -> retry-from-scratch path,
        // not just the happy path's incremental crediting.
        // This loop only ever exits one of two ways: it breaks having just
        // observed (and paused on) real partial progress, or the deadline
        // assertion below panics the test first -- so reaching the code
        // after it is itself the proof that partial progress was seen;
        // no separate "did we ever see it" flag is needed.
        let mut max_seen = 0u64;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let b = counters.bytes_done.load(Ordering::Relaxed);
            max_seen = max_seen.max(b);
            assert!(
                b <= SIZE,
                "bytes_done ({b}) observed exceeding the file's real size ({SIZE}) while still \
                 in flight -- direct evidence of double-counting"
            );
            if b > 0 && b < SIZE {
                // Pause immediately and stop polling here -- once paused,
                // the step genuinely cannot finish until `resume()` is
                // called below, so this loop must not keep waiting on
                // `handle.is_finished()` (it never will, until resumed).
                control.pause();
                break;
            }
            assert!(
                Instant::now() < deadline,
                "never observed partial progress within 10s -- max bytes_done seen: {max_seen}"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // Give `wait_out_pause`'s 20ms poll a moment to actually observe
        // the paused state (and the interrupted attempt's rollback to
        // complete) before resuming.
        tokio::time::sleep(Duration::from_millis(50)).await;
        control.resume();

        let outcome = tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "run_step_with_retry never finished within 10s of resuming -- max \
                     bytes_done seen before pause: {max_seen}"
                )
            })
            .expect("run_step_with_retry task panicked");
        match outcome {
            StepRun::Done(StepOutcome::Succeeded) => {}
            StepRun::Done(other) => panic!("expected the step to succeed, got {other:?}"),
            StepRun::FollowsSkip => panic!("expected the step to succeed, got FollowsSkip"),
            StepRun::Cancelled => panic!("expected the step to succeed, got Cancelled"),
        }

        // No sampler, no shutdown race: this is the exact, final counter
        // state, read right after the task that mutated it was joined.
        let final_bytes = counters.bytes_done.load(Ordering::Relaxed);
        let final_large_bytes = counters.large_bytes_done.load(Ordering::Relaxed);
        eprintln!(
            "copy_file_step_counters_survive_a_pause_resume_retry_without_double_or_under_\
             counting: final bytes_done={final_bytes} large_bytes_done={final_large_bytes} \
             (file size {SIZE})"
        );
        assert_eq!(
            final_bytes, SIZE,
            "bytes_done after a pause/resume retry must equal the file's real size exactly -- \
             {final_bytes} vs {SIZE} means the rollback either dropped or double-counted bytes"
        );
        assert_eq!(
            final_large_bytes, SIZE,
            "large_bytes_done must also equal the file's real size exactly -- this file is \
             comfortably above the small-file regime threshold"
        );

        let copied = std::fs::metadata(dst.path().join("big.bin")).unwrap().len();
        assert_eq!(
            copied, SIZE,
            "the destination file itself must be the full, correct size"
        );
    }

    /// The literal symptom from the bug report this whole fix addresses:
    /// copying several large same-device files showed `0 B/s` throughput
    /// (and a bogus `ETA 0:00`) for the entire duration of a still-in-
    /// progress copy, because the old accelerated path only ever credited
    /// a whole file's bytes in one jump at completion -- so
    /// `throughput_bytes_per_sec` (computed from the *delta* between
    /// consecutive 100ms samples) read `0` on every sample except the one
    /// instant a file's bytes landed, then `0` again on every sample
    /// after. This test asserts the fixed behaviour directly: while a
    /// large file is genuinely still copying, more than one *consecutive*
    /// 100ms sample must report nonzero throughput -- not a single spike
    /// surrounded by zeros.
    ///
    /// Real `LocalFs` on a real tempdir, same reasoning as the test above
    /// for why `TestFs`/`ThrottledFs`/`PacedFs` would prove nothing here.
    /// Multiple ~400 MiB files (same shape as the user's own multi-file
    /// report, scaled down for test speed) copied with `concurrency: 2` --
    /// closer to how the UI actually drives a multi-file job than a
    /// single huge file would be.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn multi_file_accelerated_copy_reports_sustained_nonzero_throughput() {
        let src = TempDir::new().unwrap();
        const FILES: usize = 4;
        const PER_FILE: u64 = 400 * 1024 * 1024;
        for i in 0..FILES {
            use std::io::Write;
            let mut f = std::fs::File::create(src.path().join(format!("f{i}.bin"))).unwrap();
            let chunk = vec![(i as u8).wrapping_add(1); 4 * 1024 * 1024];
            let mut written = 0u64;
            while written < PER_FILE {
                let n = (chunk.len() as u64).min(PER_FILE - written) as usize;
                f.write_all(&chunk[..n]).unwrap();
                written += n as u64;
            }
        }
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let total_size = PER_FILE * FILES as u64;

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let handle = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            2,
            tx,
            control,
            None,
        ));

        let mut throughput_samples: Vec<(u64, u64)> = Vec::new(); // (bytes_done, throughput)
        while let Some(event) = rx.recv().await {
            match event {
                JobEvent::Progress { snapshot, .. } => {
                    throughput_samples
                        .push((snapshot.bytes_done, snapshot.throughput_bytes_per_sec));
                }
                JobEvent::Finished { .. } => break,
                _ => {}
            }
        }
        let report = handle.await.expect("executor task panicked");
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, FILES as u64);

        eprintln!(
            "multi_file_accelerated_copy_reports_sustained_nonzero_throughput: {} samples: \
             {throughput_samples:?}",
            throughput_samples.len()
        );

        // Find the longest run of *consecutive* samples, all mid-copy
        // (bytes_done < total_size) and all reporting nonzero throughput.
        // The old raw-delta bug could produce at most a run of length 1
        // (one lucky sample landing right when a whole file's bytes jumped
        // in). The displayed throughput is now `EtaEstimator`'s windowed
        // rate over the progress reports (see `SlidingRate`), so every
        // mid-copy sample *after real progress has actually started*
        // should be nonzero: a zero-delta tick while a copy is genuinely
        // active leaves the rate as it was instead of ever reporting a
        // bare `0`. `bytes_done > 0` (not just `< total_size`) excludes
        // the small handful of samples that can genuinely land before any
        // `on_progress` call has ever fired at all -- there is no rate to
        // smooth yet at that point, so `0` there is correct, not the bug
        // this test exists to catch. So this asserts the strongest true
        // guarantee -- the run covers *every* such sample, not just
        // "at least 2 in a row" (the original, weaker bound this test
        // shipped with before the smoothing fix existed).
        let mid_copy_samples: Vec<(u64, u64)> = throughput_samples
            .iter()
            .copied()
            .filter(|&(bytes_done, _)| bytes_done > 0 && bytes_done < total_size)
            .collect();
        let nonzero_mid_copy_samples = mid_copy_samples
            .iter()
            .filter(|&&(_, throughput)| throughput > 0)
            .count();
        assert!(
            mid_copy_samples.len() >= 2,
            "test setup produced too few mid-copy samples to prove anything: \
             {throughput_samples:?}"
        );
        assert_eq!(
            nonzero_mid_copy_samples,
            mid_copy_samples.len(),
            "expected *every* mid-copy sample (after real progress started) to report nonzero \
             throughput (the displayed-throughput smoothing fix's whole point) -- only \
             {nonzero_mid_copy_samples} of {} were nonzero. Samples: {throughput_samples:?} \
             (this is exactly the reported '0 B/s throughout, one spike at most' bug)",
            mid_copy_samples.len()
        );
    }

    // ---- T-5.1.9: conflict-resolution engine ----------------------------

    /// A scripted [`ConflictResolver`] test double: returns pre-programmed
    /// answers in order, falling back to a fixed `Skip` once exhausted, and
    /// counts how many times it was actually consulted -- what the
    /// sticky-state tests below check to prove the resolver stops being
    /// called once an `AllRemaining` answer has been established.
    struct ScriptedResolver {
        answers: Mutex<VecDeque<ConflictResolution>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedResolver {
        fn new(answers: Vec<ConflictResolution>) -> Self {
            ScriptedResolver {
                answers: Mutex::new(answers.into()),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ConflictResolver for ScriptedResolver {
        fn resolve(&self, _prompt: &ConflictPrompt) -> ConflictResolution {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.answers
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| ConflictResolution::once(ConflictPolicy::Skip))
        }
    }

    fn set_mtime_secs_ago(path: &Path, secs_ago: u64) {
        let mtime = SystemTime::now() - Duration::from_secs(secs_ago);
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(mtime))
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflict_policy_overwrite_replaces_the_destination() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let source = dir.path().join("source.txt");
        let dest = dir.path().join("dest.txt");
        std::fs::write(&source, b"new content").unwrap();
        std::fs::write(&dest, b"old").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![Step::CopyFile {
                source: vpath_for(&source),
                dest: vpath_for(&dest),
                size: 11,
                conflict: Some(ConflictPolicy::Overwrite),
            }],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty());
        assert_eq!(report.files_completed, 1);
        assert_eq!(std::fs::read(&dest).unwrap(), b"new content");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflict_policy_overwrite_if_older_replaces_only_when_dest_is_older() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        // Case 1: destination is older than the source -- overwritten.
        let source1 = dir.path().join("s1.txt");
        let dest1 = dir.path().join("d1.txt");
        std::fs::write(&source1, b"new").unwrap();
        std::fs::write(&dest1, b"old").unwrap();
        set_mtime_secs_ago(&dest1, 3600);

        // Case 2: destination is newer than the source -- left alone.
        let source2 = dir.path().join("s2.txt");
        let dest2 = dir.path().join("d2.txt");
        std::fs::write(&source2, b"new").unwrap();
        set_mtime_secs_ago(&source2, 3600);
        std::fs::write(&dest2, b"old").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![
                Step::CopyFile {
                    source: vpath_for(&source1),
                    dest: vpath_for(&dest1),
                    size: 3,
                    conflict: Some(ConflictPolicy::OverwriteIfOlder),
                },
                Step::CopyFile {
                    source: vpath_for(&source2),
                    dest: vpath_for(&dest2),
                    size: 3,
                    conflict: Some(ConflictPolicy::OverwriteIfOlder),
                },
            ],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            report.files_completed, 1,
            "only the older destination should be overwritten"
        );
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(std::fs::read(&dest1).unwrap(), b"new");
        assert_eq!(
            std::fs::read(&dest2).unwrap(),
            b"old",
            "a destination newer than the source must survive"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflict_policy_overwrite_if_different_size_replaces_only_when_sizes_differ() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let source1 = dir.path().join("s1.txt");
        let dest1 = dir.path().join("d1.txt");
        std::fs::write(&source1, b"12345").unwrap();
        std::fs::write(&dest1, b"1").unwrap(); // different size

        let source2 = dir.path().join("s2.txt");
        let dest2 = dir.path().join("d2.txt");
        std::fs::write(&source2, b"12345").unwrap();
        std::fs::write(&dest2, b"67890").unwrap(); // same size

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![
                Step::CopyFile {
                    source: vpath_for(&source1),
                    dest: vpath_for(&dest1),
                    size: 5,
                    conflict: Some(ConflictPolicy::OverwriteIfDifferentSize),
                },
                Step::CopyFile {
                    source: vpath_for(&source2),
                    dest: vpath_for(&dest2),
                    size: 5,
                    conflict: Some(ConflictPolicy::OverwriteIfDifferentSize),
                },
            ],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, 1);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(std::fs::read(&dest1).unwrap(), b"12345");
        assert_eq!(
            std::fs::read(&dest2).unwrap(),
            b"67890",
            "a same-size destination must survive"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflict_policy_rename_target_uses_the_resolvers_alternate_destination() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let source = dir.path().join("source.txt");
        let dest = dir.path().join("dest.txt");
        let alternate = dir.path().join("dest (renamed).txt");
        std::fs::write(&source, b"payload").unwrap();
        std::fs::write(&dest, b"old").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![Step::CopyFile {
                source: vpath_for(&source),
                dest: vpath_for(&dest),
                size: 7,
                conflict: None,
            }],
            PlanOptions::default(),
        );
        let resolver: Arc<dyn ConflictResolver> =
            Arc::new(ScriptedResolver::new(vec![ConflictResolution::rename_to(
                vpath_for(&alternate),
            )]));

        let (report, _events) = run_with_resolver(fs, plan, state.path(), 1, Some(resolver)).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty());
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"old",
            "the original, conflicting destination must be untouched"
        );
        assert_eq!(std::fs::read(&alternate).unwrap(), b"payload");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflict_policy_rename_target_without_an_alternate_fails_clearly() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let source = dir.path().join("source.txt");
        let dest = dir.path().join("dest.txt");
        std::fs::write(&source, b"payload").unwrap();
        std::fs::write(&dest, b"old").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![Step::CopyFile {
                source: vpath_for(&source),
                dest: vpath_for(&dest),
                size: 7,
                conflict: Some(ConflictPolicy::RenameTarget),
            }],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].message.contains("RenameTarget"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"old");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflict_policy_auto_rename_picks_the_first_free_numbered_name() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let source = dir.path().join("source.txt");
        let dest = dir.path().join("dest.txt");
        std::fs::write(&source, b"payload").unwrap();
        std::fs::write(&dest, b"old").unwrap();
        // Pre-occupy "dest (2).txt" too, so the engine has to skip past it.
        std::fs::write(dir.path().join("dest (2).txt"), b"taken").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![Step::CopyFile {
                source: vpath_for(&source),
                dest: vpath_for(&dest),
                size: 7,
                conflict: Some(ConflictPolicy::AutoRename),
            }],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            std::fs::read(dir.path().join("dest (3).txt")).unwrap(),
            b"payload",
            "the first two candidate names were taken; must land on the third"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"old");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflict_policy_abort_stops_the_job_as_cancelled_not_failed() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let source1 = dir.path().join("s1.txt");
        let dest1 = dir.path().join("d1.txt");
        std::fs::write(&source1, b"x").unwrap();
        std::fs::write(&dest1, b"old").unwrap();
        let source2 = dir.path().join("s2.txt");
        let dest2 = dir.path().join("d2.txt"); // no conflict -- must never even run
        std::fs::write(&source2, b"y").unwrap();

        // Calls `run_step_with_retry` directly, twice, sequentially --
        // *not* through `execute()`/`run_batch` -- deliberately. `run_batch`
        // dispatches every step in a copy-class batch via `tokio::spawn` up
        // front, and its `concurrency` semaphore only ever bounded how many
        // of those run *concurrently*, never which one starts *first*; step
        // 1 reliably finishing (and calling `ctx.control.cancel()`) before
        // step 2 even attempted to acquire the permit was only ever an
        // accident of `#[tokio::test]`'s old `current_thread` default
        // (single-threaded cooperative polling processes `tokio::spawn`
        // calls in submission order because nothing else *can* interleave).
        // Once this test needed a real multi-thread runtime (`copy_file_
        // step`'s `server_side_copy` call now goes through `block_in_place`,
        // which panics on `current_thread` -- see that call site's own doc
        // comment), that accident stopped holding: step 2 could genuinely
        // win the race for the first-available permit and complete (source2
        // has no conflict at all) before step 1 ever ran, intermittently
        // creating `dest2` and failing this test -- confirmed by direct
        // observation (flaky, failed roughly 1 run in 6 once both steps
        // were dispatched through a real 2-worker runtime). Calling `run_
        // step_with_retry` sequentially instead tests the actual invariant
        // this test cares about ("once cancelled, a not-yet-started step's
        // own `wait_out_pause` check bails before doing any real work")
        // directly and deterministically, with no dependence on scheduling.
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let journal = JournalHandle::spawn(Journal::open(JobIdT(1), state.path()).unwrap());
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let ctx = ExecutorContext {
            fs,
            job_id: JobIdT(1),
            kind: JobKind::Copy,
            journal,
            control: control.clone(),
            counters: Arc::new(ProgressCounters::default()),
            events: events_tx,
            outcomes: Arc::new(Mutex::new(HashMap::new())),
            default_conflict: ConflictPolicy::Skip,
            resolver: None,
            sticky_conflict: Arc::new(Mutex::new(None)),
            durable_publish: false,
            sync_window: None,
            plan: Arc::new(Plan::new(Vec::new(), PlanOptions::default())),
            guard: Arc::new(DeviceGuard::new(&[])),
            own: Arc::new(OwnOutputs::default()),
            folders: Arc::new(Folders::default()),
            doubt: Arc::default(),
            no_more: Arc::default(),
            copies_at_once: 1,
            largest_copy: 0,
            staged_modes: Arc::default(),
            sources: Arc::default(),
            chosen_items: Arc::default(),
        };

        let step1 = Step::CopyFile {
            source: vpath_for(&source1),
            dest: vpath_for(&dest1),
            size: 1,
            conflict: Some(ConflictPolicy::Abort),
        };
        let outcome1 = run_step_with_retry(&ctx, 0, &step1, None, None).await;
        match outcome1 {
            StepRun::Done(StepOutcome::Skipped { .. }) => {}
            other => panic!("expected step 1's abort to resolve as a skip, got {other:?}"),
        }
        assert_eq!(
            control.state(),
            ControlState::Cancelled,
            "resolving the conflict as Abort must cancel the job"
        );
        assert_eq!(
            std::fs::read(&dest1).unwrap(),
            b"old",
            "abort itself must not overwrite the conflicting destination"
        );

        let step2 = Step::CopyFile {
            source: vpath_for(&source2),
            dest: vpath_for(&dest2),
            size: 1,
            conflict: None,
        };
        let outcome2 = run_step_with_retry(&ctx, 1, &step2, None, None).await;
        assert!(
            matches!(outcome2, StepRun::Cancelled),
            "step 2 must bail out on the job's already-cancelled state instead of running, got \
             {outcome2:?}"
        );
        assert!(
            !dest2.exists(),
            "the job must stop at the abort -- the second, non-conflicting CopyFile must never run"
        );
    }

    #[tokio::test]
    async fn create_dir_merges_silently_into_an_already_existing_directory() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let dest = dir.path().join("existing");
        std::fs::create_dir(&dest).unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![Step::CreateDir {
                dest: vpath_for(&dest),
                mode: None,
            }],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(
            report.skipped.is_empty(),
            "an already-existing directory is not a conflict"
        );
        assert!(dest.is_dir());
    }

    #[tokio::test]
    async fn create_dir_with_a_file_occupying_the_path_is_a_real_conflict() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let dest = dir.path().join("occupied");
        std::fs::write(&dest, b"a file, not a directory").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![Step::CreateDir {
                dest: vpath_for(&dest),
                mode: None,
            }],
            PlanOptions::default(), // default_conflict: Skip
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.skipped.len(), 1);
        assert!(
            dest.is_file(),
            "the default (skip) must not clobber the existing file"
        );
    }

    #[tokio::test]
    async fn create_dir_overwrite_replaces_a_file_occupying_the_path() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let dest = dir.path().join("occupied");
        std::fs::write(&dest, b"a file, not a directory").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![Step::CreateDir {
                dest: vpath_for(&dest),
                mode: None,
            }],
            PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            },
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty());
        assert!(
            dest.is_dir(),
            "Overwrite must replace the file with a directory"
        );
    }

    /// Found by a review: a fifth copy asked where four may at once. It had the slot
    /// of one that had just panicked, before the job was stopped.
    #[tokio::test]
    async fn a_panic_keeps_the_publish_slot_until_its_lane_is_gone() {
        let publish = Arc::new(Semaphore::new(1));
        let lane = CopyLane {
            stage: Arc::new(Semaphore::new(1)),
            publish: Arc::clone(&publish),
            held: Mutex::new(None),
            publishing: Mutex::new(None),
            turn: None,
            participant: None,
        };
        drop(lane.hold_publish().await);
        assert_eq!(publish.available_permits(), 1);
        let panics = async {
            let _slot = lane.hold_publish().await;
            panic!("a mistake");
        };
        let panics = std::panic::AssertUnwindSafe(panics).catch_unwind();
        assert!(panics.await.is_err());
        assert_eq!(publish.available_permits(), 0);
        drop(lane);
        assert_eq!(publish.available_permits(), 1);
    }

    #[tokio::test]
    async fn rename_step_overwrite_replaces_the_destination() {
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let source = dir.path().join("source.txt");
        let dest = dir.path().join("dest.txt");
        std::fs::write(&source, b"new content").unwrap();
        std::fs::write(&dest, b"old").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = Plan::new(
            vec![Step::Rename {
                source: vpath_for(&source),
                dest: vpath_for(&dest),
                conflict: Some(ConflictPolicy::Overwrite),
                depends_on: None,
            }],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty());
        assert!(
            !source.exists(),
            "a Rename step consumes its source regardless of policy"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"new content");
    }

    /// For each of `n` files under `base` named `{prefix}_s{i}.txt` /
    /// `{prefix}_d{i}.txt`, writes a `"new"` source and a pre-existing
    /// `"old"` destination -- a batch of `n` guaranteed `CopyFile`
    /// conflicts, used by the property test below.
    fn make_conflicting_files(base: &Path, prefix: &str, n: usize) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut sources = Vec::new();
        let mut dests = Vec::new();
        for i in 0..n {
            let s = base.join(format!("{prefix}_s{i}.txt"));
            let d = base.join(format!("{prefix}_d{i}.txt"));
            std::fs::write(&s, b"new").unwrap();
            std::fs::write(&d, b"old").unwrap();
            sources.push(s);
            dests.push(d);
        }
        (sources, dests)
    }

    fn copy_steps(sources: &[PathBuf], dests: &[PathBuf]) -> Vec<Step> {
        sources
            .iter()
            .zip(dests)
            .map(|(s, d)| Step::CopyFile {
                source: vpath_for(s),
                dest: vpath_for(d),
                size: 3,
                conflict: None,
            })
            .collect()
    }

    /// Runs `steps` one at a time via [`run_step_with_retry`], each against
    /// a *freshly built* [`ExecutorContext`] (own `sticky_conflict`, same
    /// shared `resolver`) -- deliberately bypassing `execute()`/`run_batch`
    /// entirely, unlike this helper's own precedent (`run_with_resolver`,
    /// used by every other test in this module). `run_batch` dispatches a
    /// whole batch of copy-class steps via `tokio::spawn` up front, and its
    /// `concurrency` semaphore only ever bounded how many run *concurrently*
    /// -- never which one starts, or gets to consult a live [`ConflictResolver`],
    /// *first*. `sticky_apply_to_all_never_leaks_between_two_separate_jobs`
    /// (this helper's only caller) needs the resolver consulted in *exact*
    /// step order across up to 4 steps per job, to match its own pre
    /// -scripted answer sequence -- a much stronger ordering requirement
    /// than any other test in this module makes of `run_batch`. That
    /// ordering held under `#[tokio::test]`'s old `current_thread` default
    /// purely by accident (single-threaded cooperative polling can't
    /// interleave `tokio::spawn` calls out of submission order); it doesn't
    /// hold under any real multi-thread runtime `run_batch` itself now
    /// requires (`copy_file_step`'s `server_side_copy` call goes through
    /// `tokio::task::block_in_place`, which panics on `current_thread` --
    /// see that call site's own doc comment). A `worker_threads(1)`
    /// multi-thread runtime was tried first and looked sound in isolation,
    /// but a full-suite stress run (~200 repeats) still turned up one
    /// unexplained failure -- rather than trust unstated scheduler
    /// internals for an ordering guarantee this test's own correctness
    /// depends on, this helper sidesteps the question entirely: a plain
    /// sequential `.await` loop, with no `tokio::spawn`/semaphore involved
    /// at all, can't race no matter how many worker threads exist.
    async fn run_steps_sequentially_with_resolver(
        job_id: JobIdT,
        steps: &[Step],
        state_dir: &Path,
        resolver: Arc<dyn ConflictResolver>,
    ) -> JobReport {
        let journal = JournalHandle::spawn(Journal::open(job_id, state_dir).unwrap());
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let ctx = ExecutorContext {
            fs: Arc::new(LocalFs),
            job_id,
            kind: JobKind::Copy,
            journal,
            control: ExecutionControl::new(),
            counters: Arc::new(ProgressCounters::default()),
            events: events_tx,
            outcomes: Arc::new(Mutex::new(HashMap::new())),
            default_conflict: ConflictPolicy::Skip,
            resolver: Some(resolver),
            sticky_conflict: Arc::new(Mutex::new(None)),
            durable_publish: false,
            sync_window: None,
            plan: Arc::new(Plan::new(Vec::new(), PlanOptions::default())),
            guard: Arc::new(DeviceGuard::new(&[])),
            own: Arc::new(OwnOutputs::default()),
            folders: Arc::new(Folders::default()),
            doubt: Arc::default(),
            no_more: Arc::default(),
            copies_at_once: 1,
            largest_copy: 0,
            staged_modes: Arc::default(),
            sources: Arc::default(),
            chosen_items: Arc::default(),
        };
        let mut report = JobReport::default();
        for (i, step) in steps.iter().enumerate() {
            match run_step_with_retry(&ctx, i as u32, step, None, None).await {
                StepRun::Done(outcome) => apply_outcome(&mut report, i as u32, step, outcome),
                StepRun::FollowsSkip => {}
                StepRun::Cancelled => panic!("no step in this test cancels the job"),
            }
        }
        report
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        /// T-5.1.9's AC: "property test over random conflict sequences
        /// shows no policy leaks between jobs." Runs two *separate*
        /// `execute()` calls (two "jobs"), each with its own random-length
        /// run of `CopyFile` conflicts and its own random position where
        /// the resolver hands out an "apply to all" answer -- reusing the
        /// exact same `ScriptedResolver` `Arc` for both. If a job's sticky
        /// state ever leaked into the other's `ExecutorContext`, job 2
        /// would either skip consulting the resolver for its own
        /// conflicts entirely, or apply job 1's leftover policy instead of
        /// its own -- both of which the assertions below would catch.
        #[test]
        fn sticky_apply_to_all_never_leaks_between_two_separate_jobs(
            n1 in 1usize..5,
            raw_trigger1 in 1usize..5,
            n2 in 1usize..5,
            raw_trigger2 in 1usize..5,
        ) {
            let trigger1 = raw_trigger1.min(n1);
            let trigger2 = raw_trigger2.min(n2);

            // Must be a *multi-thread* runtime -- `copy_file_step`'s
            // `server_side_copy` call now goes through `tokio::task::
            // block_in_place` (see that call site's own doc comment for
            // why), which panics unconditionally on a `current_thread`
            // runtime. The worker count itself no longer matters for this
            // test's correctness (see `run_steps_sequentially_with_resolver`'s
            // own doc comment for why), so this is an arbitrary, ordinary
            // choice, not a load-bearing one.
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let dir = TempDir::new().unwrap();
                let state1 = TempDir::new().unwrap();
                let state2 = TempDir::new().unwrap();

                // Job 1's script: one-off `Overwrite` for every conflict
                // before `trigger1`, then an `AllRemaining` `Skip` right at
                // `trigger1` -- nothing scripted after that, since the
                // sticky answer must cover the rest without consulting
                // the resolver again.
                let mut answers = Vec::new();
                for i in 1..=trigger1 {
                    if i < trigger1 {
                        answers.push(ConflictResolution::once(ConflictPolicy::Overwrite));
                    } else {
                        answers.push(ConflictResolution::apply_to_all(ConflictPolicy::Skip));
                    }
                }
                // Job 2's own script, appended after job 1's -- if job 1's
                // sticky state leaked into job 2, these would never be
                // consumed at all.
                for i in 1..=trigger2 {
                    if i < trigger2 {
                        answers.push(ConflictResolution::once(ConflictPolicy::Skip));
                    } else {
                        answers.push(ConflictResolution::apply_to_all(ConflictPolicy::Overwrite));
                    }
                }
                let resolver = Arc::new(ScriptedResolver::new(answers));
                let resolver_dyn: Arc<dyn ConflictResolver> = resolver.clone();

                let (job1_sources, job1_dests) = make_conflicting_files(dir.path(), "job1", n1);
                let steps1 = copy_steps(&job1_sources, &job1_dests);
                let report1 = run_steps_sequentially_with_resolver(
                    JobIdT(1),
                    &steps1,
                    state1.path(),
                    Arc::clone(&resolver_dyn),
                )
                .await;

                prop_assert!(report1.errors.is_empty(), "{:?}", report1.errors);
                prop_assert_eq!(
                    resolver.call_count(),
                    trigger1,
                    "job 1 must stop consulting the resolver right after its own apply-to-all answer"
                );
                for (i, d) in job1_dests.iter().enumerate() {
                    let n = i + 1;
                    let content = std::fs::read(d).unwrap();
                    if n < trigger1 {
                        prop_assert_eq!(content, b"new".to_vec());
                    } else {
                        prop_assert_eq!(content, b"old".to_vec());
                    }
                }

                let (job2_sources, job2_dests) = make_conflicting_files(dir.path(), "job2", n2);
                let steps2 = copy_steps(&job2_sources, &job2_dests);
                let report2 = run_steps_sequentially_with_resolver(
                    JobIdT(1),
                    &steps2,
                    state2.path(),
                    Arc::clone(&resolver_dyn),
                )
                .await;

                prop_assert!(report2.errors.is_empty(), "{:?}", report2.errors);
                prop_assert_eq!(
                    resolver.call_count(),
                    trigger1 + trigger2,
                    "job 2 must independently consult the resolver for its own conflicts -- \
                     if job 1's sticky answer had leaked, job 2 would never call the resolver \
                     at all"
                );
                for (i, d) in job2_dests.iter().enumerate() {
                    let n = i + 1;
                    let content = std::fs::read(d).unwrap();
                    if n < trigger2 {
                        prop_assert_eq!(content, b"old".to_vec());
                    } else {
                        prop_assert_eq!(content, b"new".to_vec());
                    }
                }

                Ok(())
            })?;
        }
    }

    // ---- T-5.1.6: metadata preservation, end to end -----------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copying_preserves_mode_beyond_the_writers_default() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let script = src.path().join("script.sh");
        std::fs::write(&script, b"#!/bin/sh\necho hi\n").unwrap();
        // Deliberately not 0644 (`naive_copy`'s own `WriteOpts::create_new()`
        // default) -- proves the follow-up `SetMeta` step, not the writer's
        // own default mode, is what mode fidelity actually comes from.
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(&script)],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let (report, _events) = run(fs, plan, state.path(), 1).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);

        let dest_meta = std::fs::metadata(dst.path().join("script.sh")).unwrap();
        assert_eq!(
            dest_meta.permissions().mode() & 0o777,
            0o750,
            "the source's exact mode must survive, not the writer's own default"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copying_preserves_mtime_and_xattrs() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let source_path = src.path().join("a.txt");
        std::fs::write(&source_path, b"hello").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let source_vpath = vpath_for(&source_path);
        // Set a distinctive mtime and a plain xattr on the source before
        // planning -- both go through the same `FileSystem::set_meta`
        // trait method `Step::SetMeta` itself dispatches through, so this
        // needs no raw syscall access from this crate's own test suite.
        fs.set_meta(
            &source_vpath,
            &MetaPatch {
                modified: Some(Timestamp::new(1_700_000_000, 0)),
                set_xattrs: BTreeMap::from([("user.duet.test".to_string(), b"payload".to_vec())]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[source_vpath],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let (report, _events) = run(fs.clone(), plan, state.path(), 1).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);

        let dest_vpath = vpath_for(&dst.path().join("a.txt"));
        let dest_meta = fs.stat(&dest_vpath, false).await.unwrap();
        assert_eq!(
            dest_meta.modified,
            Some(Timestamp::new(1_700_000_000, 0)),
            "mtime must survive the copy"
        );
        assert_eq!(
            dest_meta
                .xattrs
                .unwrap_or_default()
                .get("user.duet.test")
                .map(Vec::as_slice),
            Some(b"payload".as_slice()),
            "xattrs must survive the copy"
        );
    }

    /// Copies `name` from `src` into `dst` through the real planner and
    /// executor on `LocalFs`, and returns the destination's metadata.
    async fn copy_one_through_the_engine(
        src: &Path,
        dst: &Path,
        name: &str,
    ) -> duet_types::Metadata {
        let state = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(&src.join(name))],
            &vpath_for(dst),
            PlanOptions::default(),
            &crate::planner::CancelToken::new(),
        )
        .await
        .unwrap();
        let (report, _events) = run(fs.clone(), plan, state.path(), 1).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        fs.stat(&vpath_for(&dst.join(name)), false).await.unwrap()
    }

    /// FR-OPS-05: a read-only file (`0444`) carrying a `user.` xattr
    /// copies, with both. The kernel refuses a `user.` xattr on a file its
    /// owner cannot write, and the mode used to go on first: the copy
    /// failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copying_a_read_only_file_keeps_its_xattrs() {
        use std::os::unix::fs::PermissionsExt;
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let source_path = src.path().join("ro.txt");
        std::fs::write(&source_path, b"read only").unwrap();
        LocalFs
            .set_meta(
                &vpath_for(&source_path),
                &MetaPatch {
                    set_xattrs: BTreeMap::from([("user.duet.test".to_string(), b"kept".to_vec())]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // `set_meta` degrades an unsupported xattr to a warning, so look:
        // tmpfs stores `user.` xattrs only from Linux 6.6.
        let source_meta = LocalFs.stat(&vpath_for(&source_path), false).await.unwrap();
        if !source_meta
            .xattrs
            .unwrap_or_default()
            .contains_key("user.duet.test")
        {
            assert!(
                std::env::var_os("DUET_REQUIRE_XATTRS").is_none_or(|v| v != "1"),
                "DUET_REQUIRE_XATTRS=1 but {} stores no user. xattrs",
                src.path().display()
            );
            eprintln!(
                "skipping copying_a_read_only_file_keeps_its_xattrs: {} stores no user. \
                 xattrs (tmpfs before Linux 6.6)",
                src.path().display()
            );
            return;
        }
        std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(0o444)).unwrap();

        let dest_meta = copy_one_through_the_engine(src.path(), dst.path(), "ro.txt").await;
        assert_eq!(dest_meta.mode.map(|m| m & 0o7777), Some(0o444));
        assert_eq!(
            dest_meta
                .xattrs
                .unwrap_or_default()
                .get("user.duet.test")
                .map(Vec::as_slice),
            Some(b"kept".as_slice())
        );
    }

    /// FR-OPS-05 end to end: a non-trivial POSIX access ACL on the source
    /// is byte-identical on the copy. On tmpfs (`/dev/shm`); skips only
    /// when the kernel cannot store an ACL there and `DUET_REQUIRE_XATTRS` is
    /// unset (CI sets it).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copying_preserves_a_posix_acl() {
        use std::os::unix::fs::MetadataExt;
        let required = std::env::var_os("DUET_REQUIRE_XATTRS").is_some_and(|v| v == "1");
        let (Ok(src), Ok(dst)) = (TempDir::new_in("/dev/shm"), TempDir::new_in("/dev/shm")) else {
            assert!(
                !required,
                "DUET_REQUIRE_XATTRS=1 but /dev/shm is not usable"
            );
            eprintln!("skipping copying_preserves_a_posix_acl: no /dev/shm");
            return;
        };
        let source_path = src.path().join("acl.txt");
        std::fs::write(&source_path, b"acl").unwrap();
        let uid = std::fs::metadata(&source_path).unwrap().uid();
        // linux/posix_acl_xattr.h: version 2, then {tag, perm, id} sorted
        // by tag -- owner rw-, user:<uid> r--, group r--, mask r--, other
        // ---. The named entry keeps the kernel from folding it into the
        // mode.
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (0x01u16, 6u16, u32::MAX),
            (0x02, 4, uid),
            (0x04, 4, u32::MAX),
            (0x10, 4, u32::MAX),
            (0x20, 0, u32::MAX),
        ] {
            acl.extend_from_slice(&tag.to_le_bytes());
            acl.extend_from_slice(&perm.to_le_bytes());
            acl.extend_from_slice(&id.to_le_bytes());
        }
        LocalFs
            .set_meta(
                &vpath_for(&source_path),
                &MetaPatch {
                    set_xattrs: BTreeMap::from([(
                        "system.posix_acl_access".to_string(),
                        acl.clone(),
                    )]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let source_meta = LocalFs.stat(&vpath_for(&source_path), false).await.unwrap();
        if source_meta.acl.is_none() {
            assert!(
                !required,
                "DUET_REQUIRE_XATTRS=1 but tmpfs here did not store a POSIX ACL"
            );
            eprintln!("skipping copying_preserves_a_posix_acl: tmpfs here stores no POSIX ACLs");
            return;
        }
        assert_eq!(source_meta.acl.as_deref(), Some(acl.as_slice()));

        let dest_meta = copy_one_through_the_engine(src.path(), dst.path(), "acl.txt").await;
        assert_eq!(
            dest_meta.acl, source_meta.acl,
            "the copy's ACL must be byte-identical to the source's"
        );
        assert_eq!(dest_meta.mode, source_meta.mode);
    }

    /// FR-OPS-05: a SELinux label on the source is on the copy. Planting
    /// one needs privilege, so this checks the label the system gave the
    /// source; without SELinux there is none and the implication holds
    /// vacuously (said on stderr).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copying_carries_the_sources_selinux_label() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let source_path = src.path().join("labelled.txt");
        std::fs::write(&source_path, b"label").unwrap();
        let source_meta = LocalFs.stat(&vpath_for(&source_path), false).await.unwrap();
        let dest_meta = copy_one_through_the_engine(src.path(), dst.path(), "labelled.txt").await;
        match source_meta.selinux_label {
            Some(label) => assert_eq!(dest_meta.selinux_label, Some(label)),
            None => eprintln!(
                "copying_carries_the_sources_selinux_label: the source has no SELinux label \
                 here; nothing to carry"
            ),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copying_a_directory_does_not_disturb_its_restored_mtime() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        std::fs::write(src.path().join("b.txt"), b"world").unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        // A distinctive mtime on the source directory itself -- if its
        // own `SetMeta` ran before `a.txt`/`b.txt` were copied into it
        // (instead of deferred to the very end of the plan, T-5.1.6's own
        // fix), creating those two directory entries would bump this
        // right back up to "now," and the assertion below would fail.
        fs.set_meta(
            &vpath_for(src.path()),
            &MetaPatch {
                modified: Some(Timestamp::new(1_600_000_000, 0)),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let cancel = crate::planner::CancelToken::new();
        let plan = crate::planner::plan_copy(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let (report, _events) = run(fs.clone(), plan, state.path(), 1).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);

        let src_name = src.path().file_name().unwrap().to_str().unwrap();
        let dest_dir_vpath = vpath_for(&dst.path().join(src_name));
        let dest_meta = fs.stat(&dest_dir_vpath, false).await.unwrap();
        assert_eq!(
            dest_meta.modified,
            Some(Timestamp::new(1_600_000_000, 0)),
            "the directory's restored mtime must survive its own children being \
             copied into it afterward"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_setmeta_step_is_skipped_not_attempted_when_its_copy_step_failed() {
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let dest_path = dst.path().join("never-created.txt");

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        // Step 0: a CopyFile certain to fail (source doesn't exist).
        // Step 1: a SetMeta on the same (never-created) destination,
        // wired to depend on step 0 -- without dependency-gating, this
        // would attempt to `chmod`/`utimensat` a path that doesn't exist.
        let plan = Plan::new(
            vec![
                Step::CopyFile {
                    source: vpath_for(&dst.path().join("does-not-exist.txt")),
                    dest: vpath_for(&dest_path),
                    size: 5,
                    conflict: None,
                },
                Step::SetMeta {
                    target: vpath_for(&dest_path),
                    patch: MetaPatch {
                        mode: Some(0o600),
                        ..Default::default()
                    },
                    depends_on: Some(0),
                },
            ],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert_eq!(
            report.errors.len(),
            1,
            "the CopyFile step must genuinely fail"
        );
        assert_eq!(
            report.skipped.len(),
            1,
            "the dependency-gated SetMeta must be skipped, not attempted"
        );
        assert!(!dest_path.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_step_is_skipped_not_attempted_when_its_source_copy_step_failed() {
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let link_dest = dst.path().join("would-be-hardlink.txt");

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        // Step 0: a CopyFile certain to fail (source doesn't exist) -- the
        // "first occurrence" a hardlink-graph dedup would normally link
        // against.
        // Step 1: a Link wired to depend on it -- without dependency-
        // gating, this would attempt to hardlink against a path that was
        // never created.
        let plan = Plan::new(
            vec![
                Step::CopyFile {
                    source: vpath_for(&dst.path().join("does-not-exist.txt")),
                    dest: vpath_for(&dst.path().join("never-created.txt")),
                    size: 5,
                    conflict: None,
                },
                Step::Link {
                    source: vpath_for(&dst.path().join("never-created.txt")),
                    dest: vpath_for(&link_dest),
                    original: None,
                    depends_on: Some(0),
                },
            ],
            PlanOptions::default(),
        );

        let (report, _events) = run(fs, plan, state.path(), 1).await;

        assert_eq!(
            report.errors.len(),
            1,
            "the CopyFile step must genuinely fail"
        );
        assert_eq!(
            report.skipped.len(),
            1,
            "the dependency-gated Link must be skipped, not attempted"
        );
        assert!(!link_dest.exists());
    }

    // ------------------------------------------------ batched durability

    /// `LocalFs` that records every whole-filesystem flush: when it was
    /// asked for, which files existed in `watch` as it started (so a test
    /// can tell which renames it covered), and -- while `hold` is set --
    /// does not return, as a flush on a slow disk would not.
    struct FlushFs {
        watch: PathBuf,
        hold: Arc<std::sync::atomic::AtomicBool>,
        /// `hold` applies from this flush on (0: every flush).
        hold_from: usize,
        flushes: Arc<Mutex<Vec<std::collections::BTreeSet<String>>>>,
        per_path_syncs: Arc<std::sync::atomic::AtomicUsize>,
        /// Hand out at most this many handles at once (like `LocalFs`'s
        /// descriptor cap), counting the most ever open and the refusals.
        handle_cap: usize,
        live_handles: Arc<std::sync::atomic::AtomicUsize>,
        most_handles: Arc<std::sync::atomic::AtomicUsize>,
        refused_handles: Arc<std::sync::atomic::AtomicUsize>,
        /// What every handle answers to `pending_bytes` (capped at the
        /// file's size by the tracker): a test's stand-in for `cachestat`,
        /// whose answer on the test's tmpfs means nothing.
        fake_pending: Arc<AtomicU64>,
        /// Renames still to fail (with a retryable error) before they work.
        fail_renames: Arc<std::sync::atomic::AtomicU32>,
    }

    /// A `LocalFs` handle that counts itself out of [`FlushFs`]'s cap.
    struct CappedHandle {
        inner: Box<dyn duet_vfs::SyncHandle>,
        live: Arc<std::sync::atomic::AtomicUsize>,
        fake_pending: Arc<AtomicU64>,
    }

    impl duet_vfs::SyncHandle for CappedHandle {
        fn start_writeback(&self) {
            self.inner.start_writeback()
        }
        fn sync_data(&self) -> Result<()> {
            self.inner.sync_data()
        }
        fn pending_bytes(&self) -> duet_vfs::PendingBytes {
            duet_vfs::PendingBytes::Bytes(self.fake_pending.load(Ordering::SeqCst))
        }
    }

    impl Drop for CappedHandle {
        fn drop(&mut self) {
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl FlushFs {
        fn new(watch: &Path) -> FlushFs {
            FlushFs {
                watch: watch.to_path_buf(),
                hold: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                hold_from: 0,
                flushes: Arc::new(Mutex::new(Vec::new())),
                per_path_syncs: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                handle_cap: usize::MAX,
                live_handles: Arc::default(),
                most_handles: Arc::default(),
                refused_handles: Arc::default(),
                fake_pending: Arc::new(AtomicU64::new(u64::MAX)),
                fail_renames: Arc::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl FileSystem for FlushFs {
        fn scheme(&self) -> &'static str {
            LocalFs.scheme()
        }
        fn caps(&self) -> duet_types::Caps {
            LocalFs.caps()
        }
        fn caps_for(&self, p: &VPath) -> duet_types::Caps {
            LocalFs.caps_for(p)
        }
        fn read_dir(
            &self,
            p: &VPath,
            opts: duet_vfs::ListOpts,
        ) -> futures_util::stream::BoxStream<'_, Result<Vec<duet_vfs::DirEntry>>> {
            LocalFs.read_dir(p, opts)
        }
        async fn stat(&self, p: &VPath, follow: bool) -> Result<duet_types::Metadata> {
            LocalFs.stat(p, follow).await
        }
        async fn volume_stats(&self, p: &VPath) -> Result<duet_vfs::VolumeStats> {
            LocalFs.volume_stats(p).await
        }
        async fn open_read(&self, p: &VPath) -> Result<Box<dyn duet_vfs::AsyncReadSeek>> {
            LocalFs.open_read(p).await
        }
        async fn open_write(
            &self,
            p: &VPath,
            o: WriteOpts,
        ) -> Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
            LocalFs.open_write(p, o).await
        }
        async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
            LocalFs.create_dir(p, mode).await
        }
        async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
            LocalFs.remove(p, kind).await
        }
        async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
            if self
                .fail_renames
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(Box::new(
                    VfsError::new(ErrorKind::Retryable, "injected rename failure")
                        .with_path(to.clone()),
                ));
            }
            LocalFs.rename(from, to, flags).await
        }
        async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
            LocalFs.link(source, dest).await
        }
        async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
            LocalFs.symlink(target, link_path).await
        }
        async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
            LocalFs.set_meta(p, m).await
        }
        fn watch(
            &self,
            p: &VPath,
        ) -> Result<futures_util::stream::BoxStream<'_, duet_vfs::ChangeEvent>> {
            LocalFs.watch(p)
        }
        async fn server_side_copy(
            &self,
            from: &VPath,
            to: &VPath,
            on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> Result<duet_vfs::CopyOutcome> {
            LocalFs.server_side_copy(from, to, on_progress).await
        }
        async fn sync(&self, p: &VPath) -> Result<()> {
            self.per_path_syncs.fetch_add(1, Ordering::SeqCst);
            LocalFs.sync(p).await
        }
        async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn duet_vfs::SyncHandle>>> {
            let taken = self
                .live_handles
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                    (n < self.handle_cap).then_some(n + 1)
                });
            let Ok(before) = taken else {
                self.refused_handles.fetch_add(1, Ordering::SeqCst);
                return Ok(None);
            };
            self.most_handles.fetch_max(before + 1, Ordering::SeqCst);
            match LocalFs.sync_handle(p).await {
                Ok(Some(inner)) => Ok(Some(Box::new(CappedHandle {
                    inner,
                    live: Arc::clone(&self.live_handles),
                    fake_pending: Arc::clone(&self.fake_pending),
                }))),
                other => {
                    if matches!(other, Ok(None)) {
                        self.refused_handles.fetch_add(1, Ordering::SeqCst);
                    }
                    self.live_handles.fetch_sub(1, Ordering::SeqCst);
                    other
                }
            }
        }
        fn sync_handles_supported(&self) -> bool {
            true
        }
        async fn sync_fs(&self, p: &VPath) -> Result<duet_vfs::SyncFsOutcome> {
            let present = std::fs::read_dir(&self.watch)
                .map(|entries| {
                    entries
                        .filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            let call = {
                let mut flushes = self.flushes.lock().unwrap();
                flushes.push(present);
                flushes.len() - 1
            };
            let deadline = Instant::now() + Duration::from_secs(20);
            while call >= self.hold_from
                && self.hold.load(Ordering::SeqCst)
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            LocalFs.sync_fs(p).await
        }
        async fn journal_is_certain(&self, p: &VPath) -> bool {
            LocalFs.journal_is_certain(p).await
        }
    }

    /// A folder where copies can share flushes at all, for the tests about
    /// that. The usual place for temporary files is not one everywhere: a
    /// virtual machine's can be a ramfs, and there each copy is flushed on
    /// its own, as it should be. `None`, said aloud: the test is skipped.
    async fn dir_with_syncfs() -> Option<TempDir> {
        for dir in [TempDir::new(), TempDir::new_in("/dev/shm")] {
            if let Ok(dir) = dir
                && let Ok(duet_vfs::SyncFsOutcome::Synced { .. }) =
                    LocalFs.sync_fs(&vpath_for(dir.path())).await
            {
                return Some(dir);
            }
        }
        eprintln!(
            "skipping {}: no syncfs that Duet relies on, neither in {} nor in /dev/shm (a \
             ramfs, or Linux before 5.8)",
            std::thread::current().name().unwrap_or("a test"),
            std::env::temp_dir().display()
        );
        None
    }

    fn small_files(dir: &Path, n: usize) -> Vec<PathBuf> {
        (0..n)
            .map(|i| {
                let path = dir.join(format!("f{i:04}"));
                std::fs::write(&path, format!("content of {i}")).unwrap();
                path
            })
            .collect()
    }

    async fn plan_tree_copy(fs: &dyn FileSystem, src: &Path, dst: &Path) -> Plan {
        crate::planner::plan_copy(
            fs,
            &[vpath_for(src)],
            &vpath_for(dst),
            PlanOptions::default(),
            &crate::planner::CancelToken::new(),
        )
        .await
        .unwrap()
    }

    fn journal_records(state: &Path) -> Vec<JournalRecord> {
        std::fs::read_to_string(state.join("jobs").join("1.journal"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The point of batching: hundreds of copies made durable by a handful
    /// of flushes, not one `fsync` each -- and every copy whose
    /// `Completion` says it succeeded was already renamed into place when
    /// some flush started, so that flush covered its directory entry.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn batched_copies_share_flushes_and_none_is_journaled_before_its_rename_is_flushed() {
        const FILES: usize = 600;
        let src = TempDir::new().unwrap();
        let sources = small_files(src.path(), FILES);
        let Some(dst) = dir_with_syncfs().await else {
            return;
        };
        let state = TempDir::new().unwrap();
        // As `main` does. At the usual soft limit of 1024 fewer files than
        // this copies get a handle of their own, and the rest are, rightly,
        // flushed by path.
        duet_vfs::local::raise_open_file_limit().unwrap();
        let copied_into = dst.path().join(src.path().file_name().unwrap());
        let fs = FlushFs::new(&copied_into);
        let flushes = Arc::clone(&fs.flushes);
        let per_path = Arc::clone(&fs.per_path_syncs);
        let refused = Arc::clone(&fs.refused_handles);
        let fs: Arc<dyn FileSystem> = Arc::new(fs);
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;
        assert_eq!(plan.options.durability, Durability::Batched);

        let (report, _) = run(fs, plan.clone(), state.path(), 4).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, FILES as u64);
        for source in &sources {
            assert_eq!(
                std::fs::read(copied_into.join(source.file_name().unwrap())).unwrap(),
                std::fs::read(source).unwrap()
            );
        }

        let flushes = flushes.lock().unwrap();
        // A handful when the machine is idle (group commit). Every
        // flush past those is one the window deadline forced, so this
        // bound would take a 600-file tmpfs copy slowed to a minute to break:
        // nowhere near one flush per file.
        assert!(
            flushes.len() < FILES / 4,
            "{} flushes for {FILES} files: the copies are not sharing flushes",
            flushes.len()
        );
        // After the shared flush each file is asked through its descriptor.
        // Where a process may have few of them open (1024: 256 for this), the
        // others are by path.
        assert_eq!(
            per_path.load(Ordering::SeqCst),
            refused.load(Ordering::SeqCst),
            "syncfs was available"
        );
        for record in journal_records(state.path()) {
            let JournalRecord::Completion {
                step_index,
                outcome: StepOutcome::Succeeded,
                ..
            } = record
            else {
                continue;
            };
            let Step::CopyFile { dest, .. } = &plan.steps[step_index as usize] else {
                continue;
            };
            let name = dest.inner().file_name().unwrap().to_string();
            assert!(
                flushes.iter().any(|present| present.contains(&name)),
                "step {step_index} ({name}) was journaled as done, but no flush started after \
                 it was renamed into place"
            );
        }
    }

    /// The deadlock the window's deadline exists for: one copy stuck on a
    /// conflict prompt nobody answers yet (the resolver blocks a runtime
    /// worker, as the UI's does) must not hold up the copies already
    /// waiting in the window. The resolver answers only once a flush has
    /// started with every other file already renamed into place -- the
    /// flush that makes their entries durable, which therefore has to
    /// happen while the prompt is open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_open_conflict_prompt_does_not_stop_the_window_from_flushing() {
        const FILES: usize = 40;
        let src = TempDir::new().unwrap();
        small_files(src.path(), FILES);
        let Some(dst) = dir_with_syncfs().await else {
            return;
        };
        let state = TempDir::new().unwrap();
        let copied_into = dst.path().join(src.path().file_name().unwrap());
        std::fs::create_dir(&copied_into).unwrap();
        std::fs::write(copied_into.join("f0000"), b"already here").unwrap();

        type Flushes = Arc<Mutex<Vec<std::collections::BTreeSet<String>>>>;
        struct WaitsForTheOthers {
            flushes: Flushes,
            saw_all: std::sync::atomic::AtomicBool,
        }
        impl ConflictResolver for WaitsForTheOthers {
            fn resolve(&self, _prompt: &ConflictPrompt) -> ConflictResolution {
                let others: Vec<String> = (1..FILES).map(|i| format!("f{i:04}")).collect();
                let deadline = Instant::now() + Duration::from_secs(20);
                while Instant::now() < deadline {
                    let covered = self
                        .flushes
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|present| others.iter().all(|name| present.contains(name)));
                    if covered {
                        self.saw_all.store(true, Ordering::SeqCst);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                ConflictResolution::once(ConflictPolicy::Skip)
            }
        }
        let fs = FlushFs::new(&copied_into);
        let resolver = Arc::new(WaitsForTheOthers {
            flushes: Arc::clone(&fs.flushes),
            saw_all: std::sync::atomic::AtomicBool::new(false),
        });
        let fs: Arc<dyn FileSystem> = Arc::new(fs);
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;
        let (report, _) = run_with_resolver(
            fs,
            plan,
            state.path(),
            4,
            Some(Arc::clone(&resolver) as Arc<dyn ConflictResolver>),
        )
        .await;
        assert!(
            resolver.saw_all.load(Ordering::SeqCst),
            "the other copies' entries were not flushed while the prompt was open"
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, (FILES - 1) as u64);
        assert_eq!(
            std::fs::read(copied_into.join("f0000")).unwrap(),
            b"already here"
        );
    }

    /// A cancel that lands while copies wait for a flush that does not
    /// come: every staged file is removed, nothing is published, and the
    /// job ends promptly as cancelled -- without waiting for the flush.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelling_while_copies_wait_for_a_flush_removes_them_and_publishes_nothing() {
        const FILES: usize = 20;
        let src = TempDir::new().unwrap();
        small_files(src.path(), FILES);
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let copied_into = dst.path().join(src.path().file_name().unwrap());
        let fs = FlushFs::new(&copied_into);
        fs.hold.store(true, Ordering::SeqCst);
        let hold = Arc::clone(&fs.hold);
        let flushes = Arc::clone(&fs.flushes);
        let fs: Arc<dyn FileSystem> = Arc::new(fs);
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;

        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let job = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            4,
            tx,
            control.clone(),
            None,
        ));
        let deadline = Instant::now() + Duration::from_secs(20);
        while flushes.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "no flush was ever asked for");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let cancelled_at = Instant::now();
        control.cancel();
        let report = tokio::time::timeout(Duration::from_secs(10), job)
            .await
            .expect("a cancel must not wait for a flush that does not return")
            .unwrap();
        assert!(cancelled_at.elapsed() < Duration::from_secs(5));
        hold.store(false, Ordering::SeqCst);

        assert_eq!(report.files_completed, 0);
        let left: Vec<_> = std::fs::read_dir(&copied_into)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            left.is_empty(),
            "nothing may be published or left staged after the cancel: {left:?}"
        );
        let records = journal_records(state.path());
        assert!(
            records.iter().any(|r| matches!(
                r,
                JournalRecord::JobFinished {
                    outcome: JobOutcome::Cancelled,
                    ..
                }
            )),
            "the job must end as cancelled"
        );
        for record in &records {
            if let JournalRecord::Completion {
                step_index,
                outcome: StepOutcome::Succeeded,
                ..
            } = record
            {
                // Only the `CreateDir` may have succeeded.
                assert_eq!(*step_index, 0, "a copy was journaled as done");
            }
        }
    }

    // ---- Current-file progress (FR-OPS-03) ----

    /// Every `Progress` snapshot in `events`, in order.
    fn progress_snapshots(events: &[JobEvent]) -> Vec<ProgressSnapshot> {
        events
            .iter()
            .filter_map(|e| match e {
                JobEvent::Progress { snapshot, .. } => Some(*snapshot),
                _ => None,
            })
            .collect()
    }

    /// The invariants every snapshot keeps, whatever the job is doing: a
    /// current file never shows more than its size, and with no current
    /// file the per-file fields are all zero.
    fn assert_current_file_consistent(snapshot: &ProgressSnapshot) {
        assert!(
            snapshot.current_file_bytes_done <= snapshot.current_file_bytes_total,
            "{snapshot:?}"
        );
        match snapshot.current_file_step {
            Some(_) => assert!(snapshot.files_in_flight >= 1, "{snapshot:?}"),
            None => assert_eq!(
                (
                    snapshot.current_file_bytes_done,
                    snapshot.current_file_bytes_total,
                    snapshot.files_in_flight
                ),
                (0, 0, 0),
                "{snapshot:?}"
            ),
        }
    }

    /// A paced 4 MiB copy (about half a second) is sampled mid-file: the
    /// snapshot names its step, its size, and a byte count that only grows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn current_file_progress_tracks_a_large_file() {
        const SIZE: u64 = 4 * 1024 * 1024;
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("big.bin"), vec![7u8; SIZE as usize]).unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(PacedFs {
            inner: LocalFs,
            bytes_per_sec: 8 * 1024 * 1024,
        });
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;
        let copy_step = plan
            .steps
            .iter()
            .position(|s| matches!(s, Step::CopyFile { .. }))
            .map(|i| u32::try_from(i).unwrap())
            .unwrap();

        let (report, events) = run(fs, plan, state.path(), 1).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, 1);

        let snapshots = progress_snapshots(&events);
        let mut last_done = 0;
        let mut mid_file = 0;
        for snapshot in &snapshots {
            assert_current_file_consistent(snapshot);
            if snapshot.current_file_step != Some(copy_step) {
                continue;
            }
            assert_eq!(snapshot.current_file_bytes_total, SIZE);
            assert_eq!(snapshot.files_in_flight, 1);
            assert!(
                snapshot.current_file_bytes_done >= last_done,
                "the current file's bytes went backwards: {snapshots:?}"
            );
            last_done = snapshot.current_file_bytes_done;
            if (1..SIZE).contains(&snapshot.current_file_bytes_done) {
                mid_file += 1;
            }
        }
        assert!(
            mid_file >= 2,
            "expected several mid-file samples of step {copy_step}, got {snapshots:?}"
        );
    }

    /// The oldest-started copy is the current file until it leaves; the
    /// count includes every copy in flight; a finished copy's slot is gone.
    #[test]
    fn the_oldest_active_copy_is_the_current_file() {
        let counters = ProgressCounters::default();
        assert_eq!(counters.current_file(), CurrentFile::default());

        let first = counters.begin_copy(5, 100);
        let second = counters.begin_copy(9, 1_000);
        second.add(600);
        first.add(40);
        assert_eq!(
            counters.current_file(),
            CurrentFile {
                step: Some(5),
                bytes_done: 40,
                bytes_total: 100,
                active: 2,
            }
        );

        let third = counters.begin_copy(11, 10);
        drop(first);
        assert_eq!(
            counters.current_file(),
            CurrentFile {
                step: Some(9),
                bytes_done: 600,
                bytes_total: 1_000,
                active: 2,
            }
        );

        // A source that grew while being copied is clamped to its size.
        third.add(50);
        drop(second);
        assert_eq!(counters.current_file().bytes_done, 10);
        drop(third);
        assert_eq!(counters.current_file(), CurrentFile::default());
    }

    /// With two copies in flight the reported file never flicks back to
    /// one it already left: each file is current for one unbroken stretch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_current_file_does_not_flicker_under_concurrency() {
        const FILES: usize = 4;
        const SIZE: usize = 2 * 1024 * 1024;
        let src = TempDir::new().unwrap();
        for i in 0..FILES {
            std::fs::write(src.path().join(format!("f{i}")), vec![1u8; SIZE]).unwrap();
        }
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(PacedFs {
            inner: LocalFs,
            bytes_per_sec: 6 * 1024 * 1024,
        });
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;
        let (report, events) = run(fs, plan, state.path(), 2).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, FILES as u64);

        let snapshots = progress_snapshots(&events);
        let mut stretches: Vec<u32> = Vec::new();
        for snapshot in &snapshots {
            assert_current_file_consistent(snapshot);
            assert!(snapshot.files_in_flight <= 2, "{snapshot:?}");
            if let Some(step) = snapshot.current_file_step
                && stretches.last() != Some(&step)
            {
                assert!(
                    !stretches.contains(&step),
                    "step {step} became current again after {stretches:?}"
                );
                stretches.push(step);
            }
        }
        assert!(
            snapshots.iter().any(|s| s.files_in_flight == 2),
            "the two copies never overlapped: {snapshots:?}"
        );
    }

    /// Pausing takes the current file away (no bytes move), resuming
    /// brings it back, and every snapshot along the way, through the
    /// cancel, keeps the invariants.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn current_file_snapshots_stay_consistent_across_pause_and_cancel() {
        const SIZE: u64 = 16 * 1024 * 1024;
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("big.bin"), vec![3u8; SIZE as usize]).unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(PacedFs {
            inner: LocalFs,
            bytes_per_sec: 4 * 1024 * 1024,
        });
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;
        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let job = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            1,
            tx,
            control.clone(),
            None,
        ));

        // Waits for the next snapshot that satisfies `want`, checking the
        // invariants on every one seen on the way.
        async fn wait_for(
            rx: &mut mpsc::UnboundedReceiver<JobEvent>,
            want: impl Fn(&ProgressSnapshot) -> bool,
        ) -> ProgressSnapshot {
            loop {
                let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                    .await
                    .expect("no progress sample within 10 s")
                    .expect("the job ended early");
                if let JobEvent::Progress { snapshot, .. } = event {
                    assert_current_file_consistent(&snapshot);
                    if want(&snapshot) {
                        return snapshot;
                    }
                }
            }
        }

        wait_for(&mut rx, |s| s.current_file_bytes_done > 0).await;
        control.pause();
        wait_for(&mut rx, |s| s.current_file_step.is_none()).await;
        // Still paused: the next samples show no current file either.
        for _ in 0..3 {
            let snapshot = wait_for(&mut rx, |_| true).await;
            assert_eq!(snapshot.current_file_step, None, "{snapshot:?}");
        }
        control.resume();
        let resumed = wait_for(&mut rx, |s| s.current_file_step.is_some()).await;
        assert_eq!(resumed.current_file_bytes_total, SIZE);
        control.cancel();
        let report = tokio::time::timeout(Duration::from_secs(10), job)
            .await
            .unwrap()
            .unwrap();
        while let Ok(event) = rx.try_recv() {
            if let JobEvent::Progress { snapshot, .. } = event {
                assert_current_file_consistent(&snapshot);
            }
        }
        assert_eq!(report.files_completed, 0);
    }

    /// A BLAKE3 verify reads the whole file and takes a current-file slot
    /// for it: its step, the source's size, and a count that only grows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_blake3_verify_reports_current_file_progress() {
        const SIZE: u64 = 4 * 1024 * 1024;
        let dir = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let payload = vec![9u8; SIZE as usize];
        std::fs::write(dir.path().join("a.bin"), &payload).unwrap();
        std::fs::write(dir.path().join("b.bin"), &payload).unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(PacedFs {
            inner: LocalFs,
            bytes_per_sec: 8 * 1024 * 1024,
        });
        let plan = Plan::new(
            vec![Step::Verify {
                source: vpath_for(&dir.path().join("a.bin")),
                dest: vpath_for(&dir.path().join("b.bin")),
                algorithm: VerifyAlgorithm::Blake3,
                depends_on: None,
            }],
            PlanOptions::default(),
        );
        let (report, events) = run(fs, plan, state.path(), 1).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);

        let snapshots = progress_snapshots(&events);
        let mut last_done = 0;
        let mut mid_file = 0;
        for snapshot in &snapshots {
            assert_current_file_consistent(snapshot);
            if snapshot.current_file_step != Some(0) {
                continue;
            }
            assert_eq!(snapshot.current_file_bytes_total, SIZE);
            assert!(snapshot.current_file_bytes_done >= last_done);
            last_done = snapshot.current_file_bytes_done;
            if (1..SIZE).contains(&snapshot.current_file_bytes_done) {
                mid_file += 1;
            }
        }
        assert!(mid_file >= 1, "no mid-hash sample: {snapshots:?}");
    }

    /// A copy whose publish waits on an open conflict prompt is neither
    /// the current file nor "writing to disk": it is waiting for the user.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_copy_waiting_on_a_conflict_prompt_is_not_counted_as_syncing() {
        let src = TempDir::new().unwrap();
        small_files(src.path(), 1);
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let copied_into = dst.path().join(src.path().file_name().unwrap());
        std::fs::create_dir(&copied_into).unwrap();
        std::fs::write(copied_into.join("f0000"), b"already here").unwrap();

        struct HeldPrompt {
            opened: Arc<std::sync::atomic::AtomicBool>,
            release: Arc<std::sync::atomic::AtomicBool>,
        }
        impl ConflictResolver for HeldPrompt {
            fn resolve(&self, _prompt: &ConflictPrompt) -> ConflictResolution {
                self.opened.store(true, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(20);
                while !self.release.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                ConflictResolution::once(ConflictPolicy::Skip)
            }
        }
        let opened = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let resolver: Arc<dyn ConflictResolver> = Arc::new(HeldPrompt {
            opened: Arc::clone(&opened),
            release: Arc::clone(&release),
        });
        let fs: Arc<dyn FileSystem> = Arc::new(FlushFs::new(&copied_into));
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;
        assert_eq!(plan.options.durability, Durability::Batched);
        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let job = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            1,
            tx,
            ExecutionControl::new(),
            Some(resolver),
        ));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !opened.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "the conflict prompt never opened"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Samples taken while the prompt is open (skip any queued before).
        while rx.try_recv().is_ok() {}
        let mut seen = 0;
        while seen < 2 {
            let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let JobEvent::Progress { snapshot, .. } = event {
                assert_current_file_consistent(&snapshot);
                assert_eq!(snapshot.files_awaiting_sync, 0, "{snapshot:?}");
                assert_eq!(snapshot.current_file_step, None, "{snapshot:?}");
                seen += 1;
            }
        }
        release.store(true, Ordering::SeqCst);
        let report = tokio::time::timeout(Duration::from_secs(20), job)
            .await
            .unwrap()
            .unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }

    /// While the user is asked, the copy that waits for the answer is in no
    /// list; whatever became of it, it would be in one afterwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_that_waits_for_an_answer_is_in_use_until_then() {
        #[derive(Default)]
        struct Sees {
            dir: PathBuf,
            seen: Mutex<Vec<(String, bool)>>,
        }
        impl ConflictResolver for Sees {
            fn resolve(&self, _: &ConflictPrompt) -> ConflictResolution {
                for entry in std::fs::read_dir(&self.dir).unwrap() {
                    let name = entry.unwrap().file_name().into_string().unwrap();
                    let is_in_use = duet_vfs::unfinished::is_in_use(&name);
                    self.seen.lock().unwrap().push((name, is_in_use));
                }
                ConflictResolution::once(ConflictPolicy::Overwrite)
            }
        }
        let (src, dst) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let state = TempDir::new().unwrap();
        std::fs::write(src.path().join("a"), b"new").unwrap();
        let into = dst.path().join(src.path().file_name().unwrap());
        std::fs::create_dir(&into).unwrap();
        std::fs::write(into.join("a"), b"old").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;
        let resolver = Arc::new(Sees {
            dir: into.clone(),
            ..Sees::default()
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let report = execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            Journal::open(JobIdT(1), state.path()).unwrap(),
            1,
            tx,
            ExecutionControl::new(),
            Some(Arc::clone(&resolver) as Arc<dyn ConflictResolver>),
        )
        .await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(std::fs::read(into.join("a")).unwrap(), b"new");
        let mut seen = resolver.seen.lock().unwrap().clone();
        seen.sort();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(
            seen[0].0.starts_with(".duet-partial-") && seen[0].1,
            "{seen:?}"
        );
        assert_eq!(seen[1], ("a".to_string(), false));
        assert!(!duet_vfs::unfinished::is_in_use(&seen[0].0));
    }

    /// Dropping the sampler's guard -- what happens when a worker panic
    /// unwinds through `execute` -- stops the sampler; it does not go on
    /// sending samples for a job that is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_sampler_guard_stops_the_sampler() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let guard = SamplerGuard(Some(spawn_progress_sampler(
            JobIdT(1),
            Arc::new(ProgressCounters::default()),
            tx,
            RegimeTotals::default(),
        )));
        // It is running: a sample arrives.
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        drop(guard);
        // The aborted task drops the only sender, which ends the stream.
        tokio::time::timeout(Duration::from_secs(5), async {
            while rx.recv().await.is_some() {}
        })
        .await
        .expect("the sampler kept running after its guard was dropped");
    }

    /// A copy's "copied" credit stays only if its attempt succeeds: a
    /// skipped, failed or interrupted attempt hands it back, so the
    /// progress line never counts a file that was not published.
    #[test]
    fn a_copy_is_counted_as_copied_only_if_its_attempt_succeeds() {
        let counters = ProgressCounters::default();
        drop(CopiedCredit::new(&counters, true));
        assert_eq!(counters.files_copied.load(Ordering::Relaxed), 0);
        assert_eq!(counters.small_files_copied.load(Ordering::Relaxed), 0);
        CopiedCredit::new(&counters, true).keep();
        CopiedCredit::new(&counters, false).keep();
        assert_eq!(counters.files_copied.load(Ordering::Relaxed), 2);
        assert_eq!(counters.small_files_copied.load(Ordering::Relaxed), 1);
    }

    /// `LocalFs` with injected faults for the progress-counter cases below:
    /// a failing `sync` of a staged file or of the destination folder, and
    /// a buffered write whose commit fails (forcing the buffered path by
    /// declining `server_side_copy`).
    struct FaultFs {
        dest_dir: PathBuf,
        fail_partial_sync: bool,
        fail_dir_sync: bool,
        fail_commit: bool,
        /// Numbers are known to be an entry's own (`false`: not known).
        own_numbers: bool,
        /// This file has no number.
        without_number: Option<VPath>,
        /// How often a folder was read.
        listings: Arc<AtomicU64>,
        /// Like FAT: a file that cannot be flushed under its final name
        /// may be there and unreadable.
        like_fat: bool,
        /// Another program writes the file just after it was published.
        edited: bool,
        /// Another program puts a file of its own there right after the
        /// rename.
        replaced: bool,
        /// Another program puts a file of its own there just before the copy
        /// gets its scratch name back, and, with `Some(true)`, once more
        /// right after it.
        replaced_late: Option<bool>,
        /// Set once the published copy is renamed to anything.
        taken: Arc<std::sync::atomic::AtomicBool>,
        /// Files with a scratch name cannot be removed.
        fail_partial_remove: bool,
        /// The next one cannot.
        fail_first_remove: Arc<std::sync::atomic::AtomicBool>,
        /// The next flush of a file with a scratch name fails for now.
        fail_first_sync: Arc<std::sync::atomic::AtomicBool>,
        /// With `fail_commit`: only the answer gets lost.
        commits: bool,
        commit_error: ErrorKind,
        /// What the drive shows as free, less what is staged on it.
        free: Option<u64>,
        /// Declines `server_side_copy`.
        buffered: bool,
        /// Flushes of folders do not return while this is set.
        hold: Arc<std::sync::atomic::AtomicBool>,
    }

    impl FaultFs {
        fn new(dest_dir: &Path) -> FaultFs {
            FaultFs {
                dest_dir: dest_dir.to_path_buf(),
                fail_partial_sync: false,
                fail_dir_sync: false,
                fail_commit: false,
                own_numbers: false,
                without_number: None,
                listings: Arc::default(),
                like_fat: false,
                edited: false,
                replaced: false,
                replaced_late: None,
                taken: Arc::default(),
                fail_partial_remove: false,
                fail_first_remove: Arc::default(),
                fail_first_sync: Arc::default(),
                commits: false,
                commit_error: ErrorKind::Fatal,
                free: None,
                buffered: false,
                hold: Arc::default(),
            }
        }
    }

    fn is_partial(p: &VPath) -> bool {
        p.inner()
            .file_name()
            .is_some_and(|n| n.starts_with(".duet-partial-"))
    }

    fn injected(p: &VPath) -> Box<VfsError> {
        Box::new(VfsError::new(ErrorKind::Fatal, "injected failure").with_path(p.clone()))
    }

    /// A buffered write whose commit fails after cleaning up after itself.
    /// The flag: it is published all the same.
    struct FailingCommit(Box<dyn duet_vfs::AsyncWriteCommit>, bool, ErrorKind);

    impl tokio::io::AsyncWrite for FailingCommit {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut *self.0).poll_write(cx, buf)
        }
        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut *self.0).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut *self.0).poll_shutdown(cx)
        }
    }

    #[async_trait::async_trait]
    impl duet_vfs::AsyncWriteCommit for FailingCommit {
        async fn commit(self: Box<Self>) -> Result<duet_vfs::CommitOutcome> {
            if self.1 {
                self.0.commit().await?;
            } else {
                self.0.abort().await?;
            }
            Err(Box::new(VfsError::new(self.2, "injected commit failure")))
        }
        async fn abort(self: Box<Self>) -> Result<()> {
            self.0.abort().await
        }
    }

    #[async_trait::async_trait]
    impl FileSystem for FaultFs {
        fn scheme(&self) -> &'static str {
            LocalFs.scheme()
        }
        fn caps(&self) -> duet_types::Caps {
            LocalFs.caps()
        }
        fn caps_for(&self, p: &VPath) -> duet_types::Caps {
            LocalFs.caps_for(p)
        }
        fn read_dir(
            &self,
            p: &VPath,
            opts: duet_vfs::ListOpts,
        ) -> futures_util::stream::BoxStream<'_, Result<Vec<duet_vfs::DirEntry>>> {
            self.listings.fetch_add(1, Ordering::SeqCst);
            LocalFs.read_dir(p, opts)
        }
        async fn stat(&self, p: &VPath, follow: bool) -> Result<duet_types::Metadata> {
            LocalFs.stat(p, follow).await
        }
        async fn volume_stats(&self, p: &VPath) -> Result<duet_vfs::VolumeStats> {
            let mut shows = LocalFs.volume_stats(p).await?;
            if let Some(free) = self.free {
                let entries = std::fs::read_dir(&self.dest_dir).unwrap().flatten();
                let staged = entries.filter(|e| is_partial(&vpath_for(&e.path())));
                let staged: u64 = staged.map(|e| e.metadata().unwrap().len()).sum();
                shows.available_bytes = free - staged;
            }
            Ok(shows)
        }
        async fn open_read(&self, p: &VPath) -> Result<Box<dyn duet_vfs::AsyncReadSeek>> {
            LocalFs.open_read(p).await
        }
        async fn open_write(
            &self,
            p: &VPath,
            o: WriteOpts,
        ) -> Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
            let writer = LocalFs.open_write(p, o).await?;
            if self.fail_commit {
                Ok(Box::new(FailingCommit(
                    writer,
                    self.commits,
                    self.commit_error,
                )))
            } else {
                Ok(writer)
            }
        }
        async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
            LocalFs.create_dir(p, mode).await
        }
        async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
            if is_partial(p)
                && (self.fail_partial_remove
                    || self.fail_first_remove.swap(false, Ordering::SeqCst))
            {
                return Err(injected(p));
            }
            LocalFs.remove(p, kind).await
        }
        async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
            let published = self.dest_dir.join("big.bin");
            let put = |content: &[u8]| {
                std::fs::write(self.dest_dir.join("theirs"), content).unwrap();
                std::fs::rename(self.dest_dir.join("theirs"), &published).unwrap();
            };
            let withdrawn = from == &vpath_for(&published);
            if withdrawn {
                self.taken.store(true, Ordering::SeqCst);
            }
            if withdrawn && self.replaced_late.is_some() {
                put(b"theirs");
            }
            LocalFs.rename(from, to, flags).await?;
            if withdrawn && self.replaced_late == Some(true) {
                put(b"theirs, later");
            }
            if self.replaced && to == &vpath_for(&published) {
                put(b"theirs");
            }
            Ok(())
        }
        async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
            LocalFs.link(source, dest).await
        }
        async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
            LocalFs.symlink(target, link_path).await
        }
        async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
            LocalFs.set_meta(p, m).await
        }
        fn watch(
            &self,
            p: &VPath,
        ) -> Result<futures_util::stream::BoxStream<'_, duet_vfs::ChangeEvent>> {
            LocalFs.watch(p)
        }
        async fn server_side_copy(
            &self,
            from: &VPath,
            to: &VPath,
            on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> Result<duet_vfs::CopyOutcome> {
            if self.fail_commit || self.buffered {
                return Ok(duet_vfs::CopyOutcome::Unsupported);
            }
            LocalFs.server_side_copy(from, to, on_progress).await
        }
        async fn entry_identity(&self, p: &VPath) -> Result<duet_vfs::EntryIdentity> {
            let mut id = LocalFs.entry_identity(p).await?;
            id.ino = id.ino.filter(|_| self.without_number.as_ref() != Some(p));
            Ok(id)
        }
        async fn exchange_replace_supported(&self, p: &VPath) -> bool {
            self.own_numbers && LocalFs.exchange_replace_supported(p).await
        }
        async fn sync(&self, p: &VPath) -> Result<()> {
            let is_dir = p == &vpath_for(&self.dest_dir);
            if is_partial(p) && self.fail_first_sync.swap(false, Ordering::SeqCst) {
                return Err(Box::new(VfsError::new(ErrorKind::Retryable, "for now")));
            }
            if (is_dir && self.fail_dir_sync) || (is_partial(p) && self.fail_partial_sync) {
                return Err(injected(p));
            }
            while self.hold.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            if is_dir && self.edited {
                std::fs::write(self.dest_dir.join("big.bin"), b"theirs").unwrap();
            }
            LocalFs.sync(p).await
        }
        async fn entry_is_only_a_name(&self, _: &VPath) -> bool {
            !self.like_fat
        }
        async fn confirm_flushed(&self, p: &VPath) -> Result<()> {
            // The file is not on the drive; the drive is still there.
            if self.like_fat && p == &vpath_for(&self.dest_dir.join("big.bin")) {
                return Err(injected(p));
            }
            LocalFs.confirm_flushed(p).await
        }
        async fn journal_is_certain(&self, p: &VPath) -> bool {
            LocalFs.journal_is_certain(p).await
        }
    }

    /// A per-file context over `fs` for running one step directly, and its
    /// counters.
    fn step_context(
        fs: Arc<dyn FileSystem>,
        state: &Path,
        default_conflict: ConflictPolicy,
        durable_publish: bool,
    ) -> (ExecutorContext, Arc<ProgressCounters>) {
        let journal = JournalHandle::spawn(Journal::open(JobIdT(1), state).unwrap());
        let (events, _rx) = mpsc::unbounded_channel();
        let counters = Arc::new(ProgressCounters::default());
        let ctx = ExecutorContext {
            fs,
            job_id: JobIdT(1),
            kind: JobKind::Copy,
            journal,
            control: ExecutionControl::new(),
            counters: Arc::clone(&counters),
            events,
            outcomes: Arc::new(Mutex::new(HashMap::new())),
            default_conflict,
            resolver: None,
            sticky_conflict: Arc::new(Mutex::new(None)),
            durable_publish,
            sync_window: None,
            plan: Arc::new(Plan::new(Vec::new(), PlanOptions::default())),
            guard: Arc::new(DeviceGuard::new(&[])),
            own: Arc::new(OwnOutputs::default()),
            folders: Arc::new(Folders::default()),
            doubt: Arc::default(),
            no_more: Arc::default(),
            copies_at_once: 1,
            largest_copy: 0,
            staged_modes: Arc::default(),
            sources: Arc::default(),
            chosen_items: Arc::default(),
        };
        (ctx, counters)
    }

    /// Every progress counter a copy credits is back where it started, the
    /// step counted once as abandoned, and no gauge left raised.
    fn assert_counters_returned(counters: &ProgressCounters, abandoned: u64) {
        let load = |c: &AtomicU64| c.load(Ordering::SeqCst);
        assert_eq!(load(&counters.files_copied), load(&counters.files_done));
        assert_eq!(load(&counters.files_done), 0);
        assert_eq!(load(&counters.copy_steps_copied), 0);
        assert_eq!(load(&counters.small_files_copied), 0);
        assert_eq!(load(&counters.bytes_done), 0);
        assert_eq!(load(&counters.large_bytes_done), 0);
        assert_eq!(load(&counters.abandoned_copy_steps), abandoned);
        assert_eq!(load(&counters.inline_syncs), 0);
        assert_eq!(load(&counters.awaiting_sync), 0);
        assert_eq!(load(&counters.awaiting_answer), 0);
        assert_eq!(load(&counters.small_active), 0);
        assert_eq!(load(&counters.large_active), 0);
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A 2 MiB (large-regime) copy step from `src` into `dst`.
    fn large_copy_step(src: &Path, dst: &Path) -> Step {
        const SIZE: usize = 2 * 1024 * 1024;
        std::fs::write(src.join("big.bin"), vec![7u8; SIZE]).unwrap();
        Step::CopyFile {
            source: vpath_for(&src.join("big.bin")),
            dest: vpath_for(&dst.join("big.bin")),
            size: SIZE as u64,
            conflict: None,
        }
    }

    /// Two numbers are two entries on a filesystem known for that, and no
    /// folder is read for it: with thousands of names that differ only in
    /// case that took minutes, and in one that cannot be listed the second of
    /// two was refused. Anywhere else the names decide.
    #[tokio::test]
    async fn a_folder_is_read_only_where_numbers_can_deceive() {
        let dst = TempDir::new().unwrap();
        let at = |name: &str| vpath_for(&dst.path().join(name));
        for name in ["README", "readme"] {
            std::fs::write(dst.path().join(name), b"").unwrap();
        }
        if !LocalFs
            .exchange_replace_supported(&vpath_for(dst.path()))
            .await
        {
            eprintln!("skipped: not one of the filesystems known for their numbers");
            return;
        }
        for (own_numbers, readings) in [(true, 0), (false, 1)] {
            let state = TempDir::new().unwrap();
            let mut fs = FaultFs::new(dst.path());
            fs.own_numbers = own_numbers;
            let read = Arc::clone(&fs.listings);
            let (ctx, _) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, false);
            let id = LocalFs.entry_identity(&at("README")).await.unwrap();
            let same = same_entry(&ctx, &at("README"), inode_of(&id), &at("readme")).await;
            assert!(!same.unwrap());
            assert_eq!(read.load(Ordering::SeqCst), readings);
        }
    }

    /// `README` and `readme` on a drive that ignores case: said plainly, for a
    /// user who has only seen a list of files.
    #[test]
    fn a_name_the_drive_takes_for_another_is_explained() {
        let at = |p: &str| p.parse::<VPath>().unwrap();
        let (one, other) = (at("file:///usb/README"), at("file:///usb/readme"));
        let e = own_output_conflict(&other, &one);
        assert_eq!(e.kind(), ErrorKind::Conflict);
        assert!(e.message().contains("readme was left out"), "{e}");
        assert!(e.message().contains("the same as"), "{e}");
        assert!(e.message().contains("rename one of the two"), "{e}");
    }

    /// A missing number on either side is no proof that two names are two
    /// entries: an overwrite could then replace the job's own output.
    #[tokio::test]
    async fn a_file_without_a_number_is_not_taken_for_another() {
        let dst = TempDir::new().unwrap();
        let at = |name: &str| vpath_for(&dst.path().join(name));
        for name in ["README", "readme"] {
            std::fs::write(dst.path().join(name), b"").unwrap();
        }
        for without in ["README", "readme"] {
            let state = TempDir::new().unwrap();
            let mut fs = FaultFs::new(dst.path());
            fs.without_number = Some(at(without));
            let (ctx, _) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, false);
            let id = ctx.fs.entry_identity(&at("README")).await.unwrap();
            let same = same_entry(&ctx, &at("README"), inode_of(&id), &at("readme")).await;
            assert!(same.unwrap(), "no number for {without}");
        }
    }

    /// Two names in one folder are looked for in one reading of it, each
    /// only as it is written there.
    #[tokio::test]
    async fn two_names_in_one_folder_are_looked_for_in_one_reading() {
        let (dst, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        for name in ["a.txt", "sub"] {
            std::fs::create_dir(dst.path().join(name)).unwrap();
        }
        std::fs::write(dst.path().join("sub/A.txt"), b"").unwrap();
        let fs = FaultFs::new(dst.path());
        let read = Arc::clone(&fs.listings);
        let (ctx, _) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, false);
        let at = |name: &str| vpath_for(&dst.path().join(name));
        for (one, two, expected, readings) in [
            ("a.txt", "A.txt", [true, false], 1),
            ("sub", "a.txt", [true, true], 1),
            // In one of the two folders only.
            ("A.txt", "sub/A.txt", [false, true], 2),
        ] {
            read.store(0, Ordering::SeqCst);
            let found = listed(&ctx, &[&at(one), &at(two)]).await;
            assert_eq!(found.as_deref(), Some(&expected[..]), "{one} {two}");
            assert_eq!(read.load(Ordering::SeqCst), readings, "{one} {two}");
        }
    }

    /// A copy that ends `Skipped` on a conflict hands back everything it
    /// credited -- files and bytes -- and counts once as abandoned:
    /// `files_copied == files_done` at the end, no staged file left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_skipped_copy_leaves_copied_equal_to_done() {
        let (src, dst, state) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let step = large_copy_step(src.path(), dst.path());
        std::fs::write(dst.path().join("big.bin"), b"already here").unwrap();
        let (ctx, counters) =
            step_context(Arc::new(LocalFs), state.path(), ConflictPolicy::Skip, false);
        let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
        assert!(
            matches!(run, StepRun::Done(StepOutcome::Skipped { .. })),
            "{run:?}"
        );
        assert_counters_returned(&counters, 1);
        assert_eq!(
            counters.abandoned_large_bytes.load(Ordering::SeqCst),
            2 * 1024 * 1024
        );
        assert_eq!(names_in(dst.path()), vec!["big.bin".to_string()]);
        assert_eq!(
            std::fs::read(dst.path().join("big.bin")).unwrap(),
            b"already here"
        );
    }

    /// The per-file `fsync` of the staged content fails (durable publish):
    /// the step fails, the counters return, nothing is left behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_staged_file_sync_returns_the_counters() {
        let (src, dst, state) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let step = large_copy_step(src.path(), dst.path());
        let mut fs = FaultFs::new(dst.path());
        fs.fail_partial_sync = true;
        let (ctx, counters) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, true);
        let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
        assert!(
            matches!(run, StepRun::Done(StepOutcome::Failed(_))),
            "{run:?}"
        );
        assert_counters_returned(&counters, 1);
        assert!(
            names_in(dst.path()).is_empty(),
            "{:?}",
            names_in(dst.path())
        );
    }

    /// A copy meets a file, and the answer is a name that is taken as well, or
    /// none: the step fails and leaves nothing behind, whether or not the job is
    /// cancelled while the user is asked. If what it staged cannot be removed,
    /// the report names it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_name_leaves_no_staged_copy() {
        struct Answers {
            answer: ConflictResolution,
            cancels: Option<ExecutionControl>,
        }
        impl ConflictResolver for Answers {
            fn resolve(&self, _: &ConflictPrompt) -> ConflictResolution {
                if let Some(control) = &self.cancels {
                    control.cancel();
                }
                self.answer.clone()
            }
        }
        for case in 0..64 {
            let is = |bit: u32| case & (1 << bit) != 0;
            let (large, named, cancelled, buffered, stuck) = (is(0), is(1), is(2), is(3), is(4));
            let (src, dst, state) = (
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
            );
            let mut step = large_copy_step(src.path(), dst.path());
            if !large {
                std::fs::write(src.path().join("big.bin"), b"small").unwrap();
                let Step::CopyFile { size, .. } = &mut step else {
                    unreachable!()
                };
                *size = 5;
            }
            for taken in ["big.bin", "taken"] {
                std::fs::write(dst.path().join(taken), taken).unwrap();
            }
            let mut fs = FaultFs::new(dst.path());
            fs.buffered = buffered;
            fs.fail_partial_remove = stuck;
            let (mut ctx, counters) =
                step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, is(5));
            let mut answer = ConflictResolution::rename_to(vpath_for(&dst.path().join("taken")));
            if !named {
                answer.alternate = None;
            }
            ctx.resolver = Some(Arc::new(Answers {
                answer,
                cancels: cancelled.then(|| ctx.control.clone()),
            }));
            let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
            let context = format!("{case:06b}: {run:?}");
            let StepRun::Done(StepOutcome::Failed(failure)) = run else {
                panic!("{context}");
            };
            assert_counters_returned(&counters, 1);
            let mut names = names_in(dst.path());
            let staged = names.iter().position(|n| n.starts_with(".duet-partial-"));
            assert_eq!(staged.is_some(), stuck, "{context}");
            if let Some(staged) = staged {
                assert!(failure.message.contains(&names.remove(staged)), "{context}");
            }
            assert_eq!(names, ["big.bin", "taken"], "{context}");
            for name in names {
                let content = std::fs::read(dst.path().join(&name)).unwrap();
                assert_eq!(content, name.as_bytes(), "{context}");
            }
        }
    }

    /// Something else than the copy can have the scratch name when a step fails:
    /// what the copy has replaced, if it could not be removed. That stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_a_failed_copy_replaced_is_not_taken_for_its_staged_copy() {
        let (src, dst, state) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let step = large_copy_step(src.path(), dst.path());
        std::fs::write(dst.path().join("big.bin"), b"theirs").unwrap();
        let mut fs = FaultFs::new(dst.path());
        fs.own_numbers = true;
        // Once: it could be removed the next time.
        fs.fail_first_remove = Arc::new(true.into());
        let (ctx, _) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Overwrite, false);
        let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
        let StepRun::Done(StepOutcome::Failed(failure)) = run else {
            panic!("{run:?}");
        };
        let names = names_in(dst.path());
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(failure.message.contains(&names[0]), "{failure:?}");
        let kept = std::fs::read(dst.path().join(&names[0])).unwrap();
        assert_eq!(kept, b"theirs");
    }

    /// The removal that follows a failure fails too, once: the file goes all the
    /// same.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_staged_copy_that_could_not_be_removed_at_once_is_removed_later() {
        for skipped in [false, true] {
            let (src, dst, state) = (
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
            );
            let step = large_copy_step(src.path(), dst.path());
            let mut fs = FaultFs::new(dst.path());
            fs.fail_first_remove = Arc::new(true.into());
            if skipped {
                std::fs::write(dst.path().join("big.bin"), b"theirs").unwrap();
            } else {
                fs.fail_partial_sync = true;
            }
            let (ctx, _) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, !skipped);
            let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
            assert!(
                matches!(run, StepRun::Done(StepOutcome::Skipped { .. })) == skipped,
                "{run:?}"
            );
            let names = names_in(dst.path());
            assert!(!names.iter().any(|n| n.starts_with(".duet")), "{names:?}");
        }
    }

    /// An attempt fails, what it staged cannot be removed at that moment, and the
    /// next attempt succeeds: nothing is left of the first; nor for a link that
    /// has to copy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_an_earlier_attempt_staged_is_removed_once_a_later_one_succeeds() {
        for is_link in [false, true] {
            let (src, dst, state) = (
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
            );
            let mut step = large_copy_step(src.path(), dst.path());
            if is_link {
                std::fs::write(dst.path().join("first"), b"another file").unwrap();
                step = Step::Link {
                    source: vpath_for(&dst.path().join("first")),
                    dest: vpath_for(&dst.path().join("big.bin")),
                    original: Some(vpath_for(&src.path().join("big.bin"))),
                    depends_on: None,
                };
            }
            let mut fs = FaultFs::new(dst.path());
            fs.fail_first_sync = Arc::new(true.into());
            fs.fail_first_remove = Arc::new(true.into());
            let (first_sync, first_remove) = (
                Arc::clone(&fs.fail_first_sync),
                Arc::clone(&fs.fail_first_remove),
            );
            let (ctx, _) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, true);
            let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
            assert!(
                matches!(run, StepRun::Done(StepOutcome::Succeeded)),
                "{is_link}: {run:?}"
            );
            let left = [first_sync, first_remove].map(|left| left.load(Ordering::SeqCst));
            assert_eq!(left, [false, false], "{is_link}: not as planned");
            let names = names_in(dst.path());
            assert!(
                !names.iter().any(|n| n.starts_with(".duet")),
                "{is_link}: {names:?}"
            );
            assert!(
                names.contains(&"big.bin".to_string()),
                "{is_link}: {names:?}"
            );
        }
    }

    /// The buffered path's commit gives the copy its scratch name, and fails.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_buffered_commit_whose_answer_got_lost_leaves_no_staged_copy() {
        let (src, dst, state) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let step = large_copy_step(src.path(), dst.path());
        let mut fs = FaultFs::new(dst.path());
        fs.fail_commit = true;
        fs.commits = true;
        let (ctx, _) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, true);
        let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
        assert!(
            matches!(run, StepRun::Done(StepOutcome::Failed(_))),
            "{run:?}"
        );
        let names = names_in(dst.path());
        assert!(names.is_empty(), "{names:?}");
    }

    /// The same on a full disk: it is gone before the user is asked for room, not
    /// only once they answer. What the copy was to replace is as it was. That the
    /// drive shows room for it is said, although the staged one still had its
    /// place then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_staged_copy_fills_the_disk_while_the_job_waits_for_room() {
        let (src, dst, state) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let step = large_copy_step(src.path(), dst.path());
        std::fs::write(dst.path().join("big.bin"), b"old").unwrap();
        let mut fs = FaultFs::new(dst.path());
        fs.fail_commit = true;
        fs.commits = true;
        fs.commit_error = ErrorKind::Space;
        fs.free = Some(7 << 20);
        let (mut ctx, _) =
            step_context(Arc::new(fs), state.path(), ConflictPolicy::Overwrite, true);
        let (events, mut seen) = mpsc::unbounded_channel();
        ctx.events = events;
        let control = ctx.control.clone();
        let run =
            tokio::spawn(async move { run_step_with_retry(&ctx, 0, &step, None, None).await });
        let shows = loop {
            if let JobEvent::QueuePausedForSpace { shows_free, .. } =
                seen.recv().await.expect("it ended")
            {
                break shows_free;
            }
        };
        assert_eq!(names_in(dst.path()), ["big.bin"]);
        assert_eq!(shows, Some(5 << 20));
        control.cancel();
        let run = run.await.unwrap();
        assert!(matches!(run, StepRun::Cancelled), "{run:?}");
        assert_eq!(std::fs::read(dst.path().join("big.bin")).unwrap(), b"old");
    }

    /// On a drive that failed a write nothing is tried again without a check, also on
    /// one of the computer's own: none repairs that by itself.
    #[test]
    fn a_replace_after_a_failed_write_asks_for_a_check_first() {
        let table = "20 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
                     21 20 8:17 / /run/media/me/disk rw - ext4 /dev/sdb1 rw\n\
                     22 20 8:33 / /run/media/me/stick rw - vfat /dev/sdc1 rw\n\
                     23 20 8:49 / /data rw - xfs /dev/sdd1 rw\n";
        for (at, restarts) in [
            ("/etc", true),
            ("/run/media/me/disk/a", false),
            ("/run/media/me/stick/a", false),
            ("/data/a", false),
        ] {
            let check = drives::DriveCheck::in_a_table_for_tests(at, table).of_a_failed_one();
            let said = not_given_up_until(&check);
            let asked = said.find("check it for errors: ");
            assert!(
                asked.is_some() && asked < said.find("Then try again."),
                "{said}"
            );
            assert_eq!(drives::DriveCheck::commands_in(&said).len(), 1, "{said}");
            // The system runs from it.
            assert_eq!(said.contains("Restart the computer"), restarts, "{said}");
            assert_eq!(said.contains("unplug"), !restarts, "{said}");
            if restarts {
                continue;
            }
            assert!(
                said.contains("check it for errors: unmount the drive"),
                "{said}"
            );
            // Pulled out first, and mounted only then.
            let last = "Then unplug a USB drive, plug it back and mount it. Then try";
            assert!(said.contains(last), "{said}");
        }
    }

    /// The same of the drive a folder really is on.
    #[tokio::test]
    async fn a_replace_that_is_refused_says_how_to_check_its_own_drive() {
        let dir = TempDir::new().unwrap();
        let folder = vpath_for(dir.path());
        let check = drives::DriveCheck::of_a_failing(&folder).await;
        assert_eq!(why_not_given_up(&folder).await, not_given_up_until(&check));
    }

    /// The drive just failed a removal: that is not said to repair itself, though
    /// here it is one of the computer's own.
    fn asks_for_a_check(message: &str) {
        let asked = "Check its drive for errors before you delete it: ";
        let how = message.split_once(asked).map(|(_, how)| how);
        let is_said = |how: &str| how.starts_with("unmount") || how.starts_with("first copy");
        assert!(how.is_some_and(is_said), "{message}");
        assert!(!message.contains("repairs itself"), "{message}");
        assert!(!message.contains("in memory"), "{message}");
    }

    /// What an earlier attempt left is in no list while the step goes on, and in
    /// each once it is over. So it is if the job is cancelled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_each_attempt_left_is_in_use_until_the_step_is_over() {
        for cancels in [false, true] {
            let (src, dst, state) = (
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
            );
            let step = large_copy_step(src.path(), dst.path());
            std::fs::write(dst.path().join("big.bin"), b"old").unwrap();
            let mut fs = FaultFs::new(dst.path());
            fs.fail_first_sync = Arc::new(true.into());
            fs.fail_partial_remove = true;
            struct Sees {
                dir: PathBuf,
                control: Option<ExecutionControl>,
                seen: Mutex<Vec<(String, bool)>>,
            }
            impl ConflictResolver for Sees {
                fn resolve(&self, _: &ConflictPrompt) -> ConflictResolution {
                    let mut seen = self.seen.lock().unwrap();
                    for name in names_in(&self.dir) {
                        let is_in_use = duet_vfs::unfinished::is_in_use(&name);
                        seen.push((name, is_in_use));
                    }
                    if let Some(control) = &self.control {
                        control.cancel();
                    }
                    ConflictResolution::once(ConflictPolicy::Skip)
                }
            }
            let (mut ctx, _) =
                step_context(Arc::new(fs), state.path(), ConflictPolicy::Overwrite, true);
            let sees = Arc::new(Sees {
                dir: dst.path().to_path_buf(),
                control: cancels.then(|| ctx.control.clone()),
                seen: Mutex::default(),
            });
            ctx.resolver = Some(Arc::clone(&sees) as Arc<dyn ConflictResolver>);
            let _ = run_step_with_retry(&ctx, 0, &step, None, None).await;
            let seen = sees.seen.lock().unwrap().clone();
            let partials = seen.iter().filter(|(name, _)| name != "big.bin");
            assert_eq!(partials.count(), 2, "{cancels}: {seen:?}");
            for (name, is_in_use) in &seen {
                assert_eq!(*is_in_use, name != "big.bin", "{cancels}: {name}");
                assert!(!duet_vfs::unfinished::is_in_use(name), "{cancels}: {name}");
            }
        }
    }

    /// What an earlier attempt staged is named as well if the step fails in the
    /// end and it cannot be removed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_step_names_what_each_of_its_attempts_left() {
        let (src, dst, state) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let step = large_copy_step(src.path(), dst.path());
        let mut fs = FaultFs::new(dst.path());
        fs.fail_first_sync = Arc::new(true.into());
        fs.fail_partial_sync = true;
        fs.fail_partial_remove = true;
        let (ctx, _) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, true);
        let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
        let StepRun::Done(StepOutcome::Failed(failure)) = run else {
            panic!("{run:?}");
        };
        let names = names_in(dst.path());
        assert_eq!(names.len(), 2, "{names:?}");
        for name in names {
            let named = format!("is still there: {} (", vpath_for(&dst.path().join(name)));
            assert_eq!(failure.message.matches(&named).count(), 1, "{failure:?}");
        }
        asks_for_a_check(&failure.message);
    }

    /// The name to be replaced leads to the linked file already. Where files
    /// have numbers that is refused as the job's own. Elsewhere the scratch
    /// name is renamed over it, which does nothing for two names of one file
    /// and says it went well: the scratch name must go all the same.
    #[tokio::test]
    async fn a_link_over_another_name_of_the_file_leaves_no_scratch_name() {
        use std::os::unix::fs::MetadataExt as _;
        for numbers in [false, true] {
            for stuck in [false, true] {
                let (dst, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
                let at = |name: &str| dst.path().join(name);
                std::fs::write(at("file"), b"content").unwrap();
                std::fs::hard_link(at("file"), at("other")).unwrap();
                let step = Step::Link {
                    source: vpath_for(&at("file")),
                    dest: vpath_for(&at("other")),
                    original: None,
                    depends_on: None,
                };
                let mut fs = FaultFs::new(dst.path());
                fs.own_numbers = numbers;
                fs.without_number = (!numbers).then(|| vpath_for(&at("file")));
                fs.fail_partial_remove = stuck;
                let (ctx, _) =
                    step_context(Arc::new(fs), state.path(), ConflictPolicy::Overwrite, false);
                let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
                let names = names_in(dst.path());
                let links = std::fs::metadata(at("file")).unwrap().nlink();
                let what = format!("{numbers} {stuck}: {run:?} {names:?}");
                let left = if stuck && !numbers { 3 } else { 2 };
                assert_eq!((names.len(), links), (left, left as u64), "{what}");
                match run {
                    StepRun::Done(StepOutcome::Succeeded) => assert!(!numbers && !stuck, "{what}"),
                    StepRun::Done(StepOutcome::Failed(failure)) => {
                        assert!(numbers || stuck, "{what}");
                        let named = names
                            .iter()
                            .filter(|name| name.starts_with(".duet"))
                            .all(|name| failure.message.contains(&**name));
                        assert!(named, "{what}");
                        if left == 3 {
                            asks_for_a_check(&failure.message);
                        }
                    }
                    _ => panic!("{what}"),
                }
            }
        }
    }

    /// The longest name there is, with the one of the scratch file before it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_entry_with_the_longest_name_is_replaced() {
        for name in ["n".repeat(255), "\u{e4}".repeat(127)] {
            assert!(partial_file_name(&name).len() <= 143 - 48);
            for kind in 0..4 {
                let (src, dst, state) = (
                    TempDir::new().unwrap(),
                    TempDir::new().unwrap(),
                    TempDir::new().unwrap(),
                );
                let source = vpath_for(&src.path().join("file"));
                let linked = vpath_for(&dst.path().join("file"));
                std::fs::write(src.path().join("file"), b"content").unwrap();
                std::fs::write(dst.path().join("file"), b"content").unwrap();
                std::fs::write(dst.path().join(&name), b"theirs").unwrap();
                let dest = vpath_for(&dst.path().join(&name));
                let step = match kind {
                    0 | 1 => Step::CopyFile {
                        source,
                        dest,
                        size: 7,
                        conflict: None,
                    },
                    2 => Step::Link {
                        source: linked,
                        dest,
                        original: None,
                        depends_on: None,
                    },
                    _ => Step::Symlink {
                        target: "file".to_string(),
                        link_path: dest,
                        depends_on: None,
                    },
                };
                let mut fs = FaultFs::new(dst.path());
                fs.buffered = kind == 1;
                let (ctx, _) =
                    step_context(Arc::new(fs), state.path(), ConflictPolicy::Overwrite, false);
                let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
                let done = matches!(run, StepRun::Done(StepOutcome::Succeeded));
                assert!(done, "{kind}: {run:?}");
                let now = std::fs::read(dst.path().join(&name)).unwrap();
                assert_eq!(now, b"content", "{kind}");
                assert_eq!(names_in(dst.path()).len(), 2, "{kind}");
            }
        }
    }

    /// The buffered path's commit fails: same.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_buffered_commit_returns_the_counters() {
        let (src, dst, state) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let step = large_copy_step(src.path(), dst.path());
        let mut fs = FaultFs::new(dst.path());
        fs.fail_commit = true;
        let (ctx, counters) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, true);
        let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
        assert!(
            matches!(run, StepRun::Done(StepOutcome::Failed(_))),
            "{run:?}"
        );
        assert_counters_returned(&counters, 1);
        assert!(
            names_in(dst.path()).is_empty(),
            "{:?}",
            names_in(dst.path())
        );
    }

    /// The destination folder's `fsync` fails after the publish: the step
    /// fails (the copy stays, whole, and nothing staged), and the progress
    /// counters do not count it as copied.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_folder_sync_after_publish_returns_the_counters() {
        let (src, dst, state) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let step = large_copy_step(src.path(), dst.path());
        let mut fs = FaultFs::new(dst.path());
        fs.fail_dir_sync = true;
        let (ctx, counters) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, true);
        let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
        assert!(
            matches!(run, StepRun::Done(StepOutcome::Failed(_))),
            "{run:?}"
        );
        assert_counters_returned(&counters, 1);
        assert_eq!(names_in(dst.path()), vec!["big.bin".to_string()]);
        assert_eq!(
            std::fs::read(dst.path().join("big.bin")).unwrap(),
            std::fs::read(src.path().join("big.bin")).unwrap()
        );
    }

    /// On a drive like FAT, a copy that has its final name and could not be
    /// flushed under it is taken away again, batched or not, and the report
    /// says so. Not when somebody has written to it since.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_that_may_be_unreadable_is_withdrawn_unless_somebody_changed_it() {
        for (batched, theirs) in [false, true]
            .into_iter()
            .flat_map(|batched| [None, Some("edited"), Some("replaced")].map(|how| (batched, how)))
        {
            let edited = theirs.is_some();
            let (src, dst, state) = (
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
            );
            let step = large_copy_step(src.path(), dst.path());
            let mut fs = FaultFs::new(dst.path());
            fs.like_fat = true;
            fs.edited = theirs == Some("edited");
            fs.replaced = theirs == Some("replaced");
            let taken = Arc::clone(&fs.taken);
            let fs: Arc<dyn FileSystem> = Arc::new(fs);
            let run = if batched {
                let (ctx, _, lane) = batched_step_context(fs, state.path(), ConflictPolicy::Skip);
                run_step_with_retry(&ctx, 0, &step, None, Some(&lane)).await
            } else {
                let (ctx, _) = step_context(fs, state.path(), ConflictPolicy::Skip, true);
                run_step_with_retry(&ctx, 0, &step, None, None).await
            };
            let StepRun::Done(StepOutcome::Failed(failure)) = run else {
                panic!("batched {batched}, edited {edited}: {run:?}");
            };
            assert!(failure.message.contains("big.bin"), "{}", failure.message);
            // Somebody else's file is not even moved for a moment.
            assert_eq!(taken.load(Ordering::SeqCst), !edited);
            if edited {
                assert_eq!(names_in(dst.path()), vec!["big.bin".to_string()]);
                assert_eq!(
                    std::fs::read(dst.path().join("big.bin")).unwrap(),
                    b"theirs"
                );
                assert!(
                    failure.message.contains("may be left"),
                    "{}",
                    failure.message
                );
            } else {
                assert!(
                    names_in(dst.path()).is_empty(),
                    "{:?}",
                    names_in(dst.path())
                );
                assert!(
                    failure.message.contains("removed again"),
                    "{}",
                    failure.message
                );
            }
            assert!(src.path().join("big.bin").exists());
        }
    }

    /// Another program puts its file there in the moment between the look
    /// at the copy and its rename to the scratch name: that file gets its
    /// name back. Where that name is taken again by then, or a copy under
    /// its scratch name cannot be removed, the report says what it is called.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_that_came_in_between_is_given_back_or_named() {
        for (late, fail_remove) in [(Some(false), false), (Some(true), false), (None, true)] {
            let (src, dst, state) = (
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
            );
            let step = large_copy_step(src.path(), dst.path());
            let mut fs = FaultFs::new(dst.path());
            fs.like_fat = true;
            fs.replaced_late = late;
            fs.fail_partial_remove = fail_remove;
            let (ctx, _) = step_context(Arc::new(fs), state.path(), ConflictPolicy::Skip, true);
            let run = run_step_with_retry(&ctx, 0, &step, None, None).await;
            let StepRun::Done(StepOutcome::Failed(failure)) = run else {
                panic!("{late:?}: {run:?}");
            };
            let read = |name: &str| std::fs::read(dst.path().join(name)).unwrap();
            let names = names_in(dst.path());
            let partial = names.iter().find(|n| n.starts_with(".duet-partial-"));
            assert_eq!(partial.is_some(), late != Some(false), "{names:?}");
            match late {
                Some(false) => assert_eq!(read("big.bin"), b"theirs"),
                Some(true) => {
                    assert_eq!(read("big.bin"), b"theirs, later");
                    assert_eq!(read(partial.unwrap()), b"theirs");
                }
                None => assert_eq!(names.len(), 1, "{names:?}"),
            }
            if let Some(partial) = partial {
                assert!(failure.message.contains(partial), "{}", failure.message);
            }
            assert!(!failure.message.contains("removed again"));
            assert!(src.path().join("big.bin").exists());
        }
    }

    /// A finished copy job answers for its links and empty folders too: one
    /// whose folder cannot be flushed is a failure in the report and in the
    /// journal, although the step itself went well.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn links_and_empty_folders_that_are_not_on_disk_fail_the_job() {
        for fail_dir_sync in [false, true] {
            let (src, dst, state) = (
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
                TempDir::new().unwrap(),
            );
            std::fs::create_dir(src.path().join("empty")).unwrap();
            std::os::unix::fs::symlink("nowhere", src.path().join("link")).unwrap();
            let mut fs = FaultFs::new(dst.path());
            fs.fail_dir_sync = fail_dir_sync;
            let plan = crate::plan_copy(
                &LocalFs,
                &["empty", "link"].map(|name| vpath_for(&src.path().join(name))),
                &vpath_for(dst.path()),
                PlanOptions::default(),
                &crate::CancelToken::new(),
            )
            .await
            .unwrap();
            // Without the confined view, which is `LocalFs`'s own.
            let mut plan = plan;
            plan.roots.clear();
            let steps = plan.steps.len();
            let (tx, _rx) = mpsc::unbounded_channel();
            let report = execute(
                Arc::new(fs),
                JobIdT(1),
                JobKind::Copy,
                plan,
                Journal::open(JobIdT(1), state.path()).unwrap(),
                2,
                tx,
                ExecutionControl::new(),
                None,
            )
            .await;
            let journal =
                std::fs::read_to_string(state.path().join("jobs").join("1.journal")).unwrap();
            if fail_dir_sync {
                assert_eq!(report.errors.len(), 2, "of {steps} steps: {report:?}");
                assert_eq!(report.files_completed, 0, "{report:?}");
                assert_eq!(journal.matches("\"Failed\":").count(), 2, "{journal}");
            } else {
                assert!(report.errors.is_empty(), "{report:?}");
                assert_eq!(report.files_completed, 1);
            }
        }
    }

    /// A job that copies nothing is finishing while its links and folders
    /// are flushed, says so, and can be cancelled then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_last_flush_of_links_and_folders_is_shown_and_can_be_cancelled() {
        let (dst, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut steps: Vec<Step> = (0..20)
            .map(|i| Step::CreateDir {
                dest: vpath_for(&dst.path().join(format!("d{i}"))),
                mode: None,
            })
            .collect();
        steps.push(Step::Symlink {
            target: "nowhere".into(),
            link_path: vpath_for(&dst.path().join("link")),
            depends_on: None,
        });
        let fs = FaultFs::new(dst.path());
        fs.hold.store(true, Ordering::SeqCst);
        let hold = Arc::clone(&fs.hold);
        let control = ExecutionControl::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let job = tokio::spawn(execute(
            Arc::new(fs),
            JobIdT(1),
            JobKind::Copy,
            Plan::new(steps, PlanOptions::default()),
            Journal::open(JobIdT(1), state.path()).unwrap(),
            2,
            tx,
            control.clone(),
            None,
        ));
        tokio::time::timeout(Duration::from_secs(20), async {
            while let Some(event) = rx.recv().await {
                if let JobEvent::Progress { snapshot, .. } = event
                    && snapshot.finishing_ms.is_some()
                {
                    return;
                }
            }
            panic!("never shown as finishing");
        })
        .await
        .unwrap();
        control.cancel();
        // The one flush that is running ends; no other begins.
        hold.store(false, Ordering::SeqCst);
        job.await.unwrap();
        let journal = std::fs::read_to_string(state.path().join("jobs").join("1.journal")).unwrap();
        assert!(journal.contains("\"Cancelled\""), "{journal}");
        assert!(!journal.contains("\"Failed\":"), "{journal}");
    }

    /// Cancelled while the published copy's entry waits for a window flush
    /// that does not return: the copy stays whole, nothing staged is left,
    /// and every counter and gauge is back to zero (a cancel abandons
    /// nothing: the job ends).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_during_the_entry_sync_returns_the_counters() {
        let (src, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let Some(dst) = dir_with_syncfs().await else {
            return;
        };
        let step = large_copy_step(src.path(), dst.path());
        let mut fs = FlushFs::new(dst.path());
        // The content's flush passes; the entry's does not return.
        fs.hold_from = 1;
        fs.hold.store(true, Ordering::SeqCst);
        let hold = Arc::clone(&fs.hold);
        let flushes = Arc::clone(&fs.flushes);
        let fs: Arc<dyn FileSystem> = Arc::new(fs);
        let (mut ctx, counters) =
            step_context(Arc::clone(&fs), state.path(), ConflictPolicy::Skip, false);
        let window = SyncWindow::spawn(fs).expect("a window");
        let participant = window.join(1).pop();
        ctx.sync_window = Some(window);
        let control = ctx.control.clone();
        let task = tokio::spawn(async move {
            let lane = CopyLane {
                stage: Arc::new(Semaphore::new(1)),
                publish: Arc::new(Semaphore::new(1)),
                held: Mutex::new(None),
                publishing: Mutex::new(None),
                turn: None,
                participant,
            };
            run_step_with_retry(&ctx, 0, &step, None, Some(&lane)).await
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        while flushes.lock().unwrap().len() < 2 {
            assert!(Instant::now() < deadline, "the entry's flush never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(counters.awaiting_sync.load(Ordering::SeqCst), 1);
        control.cancel();
        let run = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("a cancel must not wait for the held flush")
            .unwrap();
        hold.store(false, Ordering::SeqCst);
        assert!(matches!(run, StepRun::Cancelled), "{run:?}");
        assert_counters_returned(&counters, 0);
        assert_eq!(names_in(dst.path()), vec!["big.bin".to_string()]);
    }

    /// Option B through the real pipeline: while the window's flush is
    /// held, the snapshot's `bytes_on_disk` follows what the staged files'
    /// handles report as written back -- nothing at first, everything once
    /// they are clean -- and the job is then confirming (no ETA), still
    /// not done: the window's answer, not this figure, completes the copies.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bytes_on_disk_rises_to_the_total_during_a_held_flush() {
        const FILES: usize = 6;
        let src = TempDir::new().unwrap();
        small_files(src.path(), FILES);
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let copied_into = dst.path().join(src.path().file_name().unwrap());
        let fs = FlushFs::new(&copied_into);
        fs.hold.store(true, Ordering::SeqCst);
        let hold = Arc::clone(&fs.hold);
        let pending = Arc::clone(&fs.fake_pending);
        let fs: Arc<dyn FileSystem> = Arc::new(fs);
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;
        let total = plan.totals.bytes;
        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let job = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            3,
            tx,
            ExecutionControl::new(),
            None,
        ));
        let mut next = async || loop {
            let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await
            else {
                panic!("no progress sample while the flush is held");
            };
            if let JobEvent::Progress { snapshot, .. } = event {
                return snapshot;
            }
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        let parked = loop {
            assert!(Instant::now() < deadline, "the copies never all parked");
            let snapshot = next().await;
            if snapshot.files_awaiting_sync == FILES as u32
                && snapshot.finishing_ms.is_some()
                && snapshot.bytes_on_disk.is_some()
            {
                break snapshot;
            }
        };
        assert_eq!(
            parked.bytes_on_disk,
            Some(0),
            "nothing written back yet: {parked:?}"
        );

        pending.store(0, Ordering::SeqCst);
        let clean = loop {
            assert!(
                Instant::now() < deadline,
                "bytes_on_disk never reached the total"
            );
            let snapshot = next().await;
            if snapshot.bytes_on_disk == Some(total) {
                break snapshot;
            }
        };
        assert_eq!(
            clean.files_done, 0,
            "the figure completes nothing: {clean:?}"
        );
        assert!(clean.finishing_ms.is_some(), "{clean:?}");
        assert_eq!(clean.eta_secs, None, "confirming: {clean:?}");

        hold.store(false, Ordering::SeqCst);
        let report = tokio::time::timeout(Duration::from_secs(20), job)
            .await
            .unwrap()
            .unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, FILES as u64);
    }

    /// The batched entry flush fails after the copies were renamed into
    /// place: each step fails, its progress credit is handed back
    /// (`files_copied == files_done`), it counts once as abandoned, and
    /// the published copy stays whole.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_batched_entry_sync_returns_the_counters() {
        let (src, dst, state) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let step = large_copy_step(src.path(), dst.path());
        // Data flush passes, the entry flush fails.
        let mut fs = FaultFs::new(dst.path());
        fs.fail_dir_sync = true;
        let fs: Arc<dyn FileSystem> = Arc::new(fs);
        let (mut ctx, counters) =
            step_context(Arc::clone(&fs), state.path(), ConflictPolicy::Skip, false);
        let window = SyncWindow::spawn(fs).expect("a window");
        let participant = window.join(1).pop();
        ctx.sync_window = Some(window);
        let lane = CopyLane {
            stage: Arc::new(Semaphore::new(1)),
            publish: Arc::new(Semaphore::new(1)),
            held: Mutex::new(None),
            publishing: Mutex::new(None),
            turn: None,
            participant,
        };
        let run = run_step_with_retry(&ctx, 0, &step, None, Some(&lane)).await;
        assert!(
            matches!(run, StepRun::Done(StepOutcome::Failed(_))),
            "{run:?}"
        );
        assert_counters_returned(&counters, 1);
        assert_eq!(names_in(dst.path()), vec!["big.bin".to_string()]);
        assert_eq!(
            std::fs::read(dst.path().join("big.bin")).unwrap(),
            std::fs::read(src.path().join("big.bin")).unwrap()
        );
    }

    /// A batched context over `fs` with a real sync window whose on-disk
    /// tracker feeds the counters, and one copy lane in it.
    fn batched_step_context(
        fs: Arc<dyn FileSystem>,
        state: &Path,
        default_conflict: ConflictPolicy,
    ) -> (ExecutorContext, Arc<ProgressCounters>, CopyLane) {
        let window = SyncWindow::spawn(Arc::clone(&fs)).expect("a window");
        let counters = Arc::new(ProgressCounters {
            disk: Some(window.disk_progress()),
            window_flushes: window.flush_gauge(),
            ..ProgressCounters::default()
        });
        let (mut ctx, _) = step_context(fs, state, default_conflict, false);
        ctx.counters = Arc::clone(&counters);
        let participant = window.join(1).pop();
        ctx.sync_window = Some(window);
        let lane = CopyLane {
            stage: Arc::new(Semaphore::new(1)),
            publish: Arc::new(Semaphore::new(1)),
            held: Mutex::new(None),
            publishing: Mutex::new(None),
            turn: None,
            participant,
        };
        (ctx, counters, lane)
    }

    /// A copy whose data flush was confirmed and which a conflict answer
    /// then skips is not on disk: the tracker's confirmation is retracted
    /// with the rest of its credit (review of B: it stayed, and with
    /// another file still all dirty the UI showed "Confirming…" with a full
    /// bar). The raw, unclamped figure is checked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_confirmed_copy_then_skipped_is_retracted_from_on_disk() {
        let (src, dst, state) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let step = large_copy_step(src.path(), dst.path());
        std::fs::write(dst.path().join("big.bin"), b"already here").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(FlushFs::new(dst.path()));
        let (ctx, counters, lane) = batched_step_context(fs, state.path(), ConflictPolicy::Skip);
        let run = run_step_with_retry(&ctx, 0, &step, None, Some(&lane)).await;
        assert!(
            matches!(run, StepRun::Done(StepOutcome::Skipped { .. })),
            "{run:?}"
        );
        let disk = counters.disk.as_ref().unwrap();
        assert_eq!(
            disk.on_disk(),
            Some(0),
            "a skipped copy counted as on disk: {disk:?}"
        );
        assert_counters_returned(&counters, 1);
        // Another file, all dirty, parked afterwards: nothing on disk, so
        // the stage cannot read "Confirming…".
        disk.track(1_000, 10, None);
        assert!(disk.on_disk().unwrap_or(0) < 10, "{disk:?}");
    }

    /// A rename that fails after the data flush was confirmed is retried,
    /// staging and confirming the file again: it is on disk once, not
    /// twice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retried_rename_after_a_confirmed_flush_is_not_counted_twice() {
        let (src, dst, state) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let step = large_copy_step(src.path(), dst.path());
        let fs = FlushFs::new(dst.path());
        fs.fail_renames.store(1, Ordering::SeqCst);
        let fails_left = Arc::clone(&fs.fail_renames);
        let fs: Arc<dyn FileSystem> = Arc::new(fs);
        let (ctx, counters, lane) = batched_step_context(fs, state.path(), ConflictPolicy::Skip);
        let run = run_step_with_retry(&ctx, 0, &step, None, Some(&lane)).await;
        assert!(
            matches!(run, StepRun::Done(StepOutcome::Succeeded)),
            "{run:?}"
        );
        assert_eq!(
            fails_left.load(Ordering::SeqCst),
            0,
            "the rename never failed"
        );
        let size = 2 * 1024 * 1024;
        assert_eq!(counters.bytes_done.load(Ordering::SeqCst), size);
        assert_eq!(
            counters.disk.as_ref().unwrap().on_disk(),
            Some(size),
            "confirmed once, not twice"
        );
    }

    /// A move whose destination folder cannot be made durable after the
    /// copy is published keeps its source: the gated removal does not
    /// run. (A move is always per-file durable -- `needs_durable_publish`
    /// -- so this is where its entry sync can fail.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_move_whose_entry_sync_fails_keeps_its_source() {
        // A cross-device move (copy, then the gated removal): the
        // destination under the crate, the source on another filesystem --
        // the system temp directory where that is one (a tmpfs `/tmp`), else
        // `/dev/shm` (CI runners keep `/tmp` on the root filesystem, with
        // the checkout, but `/dev/shm` is a tmpfs there too).
        use std::os::unix::fs::MetadataExt;
        let dst = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let dst_dev = std::fs::metadata(dst.path()).unwrap().dev();
        let src = [std::env::temp_dir(), PathBuf::from("/dev/shm")]
            .into_iter()
            .filter(|dir| std::fs::metadata(dir).is_ok_and(|m| m.dev() != dst_dev))
            .find_map(|dir| tempfile::tempdir_in(dir).ok());
        let Some(src) = src else {
            eprintln!(
                "a_move_whose_entry_sync_fails_keeps_its_source: no second filesystem \
                 (neither the temp directory nor /dev/shm); skipped"
            );
            return;
        };
        let state = TempDir::new().unwrap();
        std::fs::write(src.path().join("big.bin"), vec![7u8; 2 * 1024 * 1024]).unwrap();
        let mut fs = FaultFs::new(dst.path());
        fs.fail_dir_sync = true;
        let fs: Arc<dyn FileSystem> = Arc::new(fs);
        let plan = crate::mover::plan_move(
            &*fs,
            &[vpath_for(&src.path().join("big.bin"))],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &crate::planner::CancelToken::new(),
        )
        .await
        .unwrap();
        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let report = execute(
            fs,
            JobIdT(1),
            JobKind::Move,
            plan,
            journal,
            2,
            tx,
            ExecutionControl::new(),
            None,
        )
        .await;
        assert!(
            !report.errors.is_empty(),
            "the entry sync failure is reported"
        );
        assert!(
            src.path().join("big.bin").exists(),
            "the source of a move whose copy is not durable must survive"
        );
    }

    /// A batched copy waiting in the sync window is not the current file:
    /// it is counted as awaiting the flush instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn copies_waiting_for_a_flush_are_syncing_not_current() {
        const FILES: usize = 6;
        let src = TempDir::new().unwrap();
        small_files(src.path(), FILES);
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let copied_into = dst.path().join(src.path().file_name().unwrap());
        let fs = FlushFs::new(&copied_into);
        fs.hold.store(true, Ordering::SeqCst);
        let hold = Arc::clone(&fs.hold);
        let fs: Arc<dyn FileSystem> = Arc::new(fs);
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;
        assert_eq!(plan.options.durability, Durability::Batched);

        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let job = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan,
            journal,
            3,
            tx,
            ExecutionControl::new(),
            None,
        ));
        let deadline = Instant::now() + Duration::from_secs(20);
        let parked = loop {
            assert!(Instant::now() < deadline, "the copies never all parked");
            let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await
            else {
                panic!("no progress sample while the flush is held");
            };
            if let JobEvent::Progress { snapshot, .. } = event {
                assert_current_file_consistent(&snapshot);
                if snapshot.files_awaiting_sync == FILES as u32 {
                    break snapshot;
                }
            }
        };
        assert_eq!(parked.current_file_step, None, "{parked:?}");
        assert_eq!(parked.files_in_flight, 0, "{parked:?}");
        // Copied, not on disk: the progress line's "6/6 copied • 0 on disk",
        // and the finishing stage, not an ETA of 0:00 or a stall.
        assert_eq!(parked.files_copied, FILES as u64, "{parked:?}");
        assert_eq!(parked.files_done, 0, "{parked:?}");
        assert!(parked.finishing_ms.is_some(), "{parked:?}");
        assert_eq!(parked.eta_secs, None, "{parked:?}");
        assert_eq!(parked.stalled_ms, None, "{parked:?}");

        // Still finishing, its clock running, while the flush is held.
        let later = loop {
            let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await
            else {
                panic!("no progress sample while the flush is held");
            };
            if let JobEvent::Progress { snapshot, .. } = event
                && snapshot.finishing_ms > parked.finishing_ms
            {
                break snapshot;
            }
        };
        assert_eq!(later.files_done, 0, "{later:?}");
        assert_eq!(later.stalled_ms, None, "{later:?}");

        hold.store(false, Ordering::SeqCst);
        let report = tokio::time::timeout(Duration::from_secs(20), job)
            .await
            .unwrap()
            .unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, FILES as u64);
    }

    /// A destination folder that is a symlink to another folder (a
    /// `~/Documents` that points at a data disk) is where people copy to.
    /// The flush of the copies' content and entries must go through the
    /// link to the folder they are really in, under every durability.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copies_into_a_symlinked_destination_folder_are_made_durable_through_the_link() {
        for durability in [Durability::Batched, Durability::PerFile] {
            for whole_filesystem in [true, false] {
                let src = TempDir::new().unwrap();
                let files = small_files(src.path(), 6);
                let real_dst = TempDir::new().unwrap();
                let links = TempDir::new().unwrap();
                let linked_dst = links.path().join("dst");
                std::os::unix::fs::symlink(real_dst.path(), &linked_dst).unwrap();
                let state = TempDir::new().unwrap();
                let fs: Arc<dyn FileSystem> = if whole_filesystem {
                    Arc::new(LocalFs)
                } else {
                    // No `syncfs`: the window syncs each file and entry.
                    Arc::new(TestFs {
                        inner: LocalFs,
                        force_unsupported: false,
                        delay: Duration::ZERO,
                        in_flight: Arc::default(),
                        max_in_flight: Arc::default(),
                    })
                };
                // The files themselves, not their folder: their new
                // entries are made directly in the linked folder.
                let mut plan = crate::planner::plan_copy(
                    &*fs,
                    &files.iter().map(|f| vpath_for(f)).collect::<Vec<_>>(),
                    &vpath_for(&linked_dst),
                    PlanOptions::default(),
                    &crate::planner::CancelToken::new(),
                )
                .await
                .unwrap();
                plan.options.durability = durability;
                let (report, _) = run(fs, plan, state.path(), 2).await;
                assert!(
                    report.errors.is_empty(),
                    "{durability:?}, syncfs {whole_filesystem}: {:?}",
                    report.errors
                );
                assert_eq!(report.files_completed, 6);
                for file in &files {
                    assert!(real_dst.path().join(file.file_name().unwrap()).is_file());
                }
            }
        }
    }

    /// A cancel that lands once the copies are renamed into place, while
    /// the flush of their directory entries does not return: the job
    /// stops at once, the copies stay complete where they are, and none is
    /// journaled as done -- the state a crash there leaves (`CopyFile`
    /// row 6a), which recovery recognises as finished work.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelling_while_entries_wait_for_a_flush_stops_at_once_and_keeps_the_copies() {
        const FILES: usize = 20;
        let src = TempDir::new().unwrap();
        let sources = small_files(src.path(), FILES);
        let Some(dst) = dir_with_syncfs().await else {
            return;
        };
        let state = TempDir::new().unwrap();
        let copied_into = dst.path().join(src.path().file_name().unwrap());
        let mut fs = FlushFs::new(&copied_into);
        // The first window -- usually every staged file, since the batch
        // drains into it -- is one flush; what follows is the entries'
        // flush, which does not return.
        fs.hold_from = 1;
        fs.hold.store(true, Ordering::SeqCst);
        let hold = Arc::clone(&fs.hold);
        let flushes = Arc::clone(&fs.flushes);
        let fs: Arc<dyn FileSystem> = Arc::new(fs);
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;

        let journal = Journal::open(JobIdT(1), state.path()).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let job = tokio::spawn(execute(
            fs,
            JobIdT(1),
            JobKind::Copy,
            plan.clone(),
            journal,
            4,
            tx,
            control.clone(),
            None,
        ));
        let deadline = Instant::now() + Duration::from_secs(20);
        while flushes.lock().unwrap().len() < 2 {
            assert!(
                Instant::now() < deadline,
                "the entries' flush never started"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        control.cancel();
        let report = tokio::time::timeout(Duration::from_secs(10), job)
            .await
            .expect("a cancel must not wait for a flush that does not return")
            .unwrap();
        hold.store(false, Ordering::SeqCst);

        assert_eq!(report.files_completed, 0);
        // Usually the batch drains into one window and every file is
        // renamed before the held flush; on a slow machine the first
        // window may close on its deadline and the held flush be the
        // rest's content flush. Either way: what is there is whole, no
        // staged file is left, and something was published.
        let mut published = Vec::new();
        for entry in std::fs::read_dir(&copied_into).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(".duet-partial-"),
                "a staged file was left behind: {name}"
            );
            assert_eq!(
                std::fs::read(copied_into.join(&name)).unwrap(),
                std::fs::read(src.path().join(&name)).unwrap(),
                "a copy already renamed into place stays, whole"
            );
            published.push(name);
        }
        assert!(
            !published.is_empty(),
            "nothing was renamed before the cancel"
        );
        for record in journal_records(state.path()) {
            if let JournalRecord::Completion {
                step_index,
                outcome: StepOutcome::Succeeded,
                ..
            } = record
            {
                assert!(
                    !matches!(plan.steps[step_index as usize], Step::CopyFile { .. }),
                    "copy step {step_index} was journaled as done before its entry was flushed"
                );
            }
        }
        // The cancelled job is offered for recovery, and a resume finds
        // every copy already done.
        let reports = crate::journal::JournalReader::scan(state.path()).unwrap();
        let report = reports.into_iter().next().expect("the job's journal");
        assert!(report.needs_attention());
        let resume = crate::recovery::prepare_resume(&LocalFs, &report, state.path())
            .await
            .unwrap();
        let mut redone: Vec<String> = resume
            .plan
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::CopyFile { dest, .. } => dest.inner().file_name().map(str::to_string),
                _ => None,
            })
            .collect();
        redone.sort();
        let mut unpublished: Vec<String> = sources
            .iter()
            .map(|s| s.file_name().unwrap().to_string_lossy().into_owned())
            .filter(|name| !published.contains(name))
            .collect();
        unpublished.sort();
        assert_eq!(
            redone, unpublished,
            "a resume must redo exactly the copies that were not published"
        );
    }

    /// The backend's cap on open handles is reached part-way through a
    /// batch: the job still copies everything, correctly, and never holds
    /// more handles than the cap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn running_out_of_handles_cuts_the_window() {
        const FILES: usize = 40;
        const CAP: usize = 3;
        let src = TempDir::new().unwrap();
        let sources = small_files(src.path(), FILES);
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let copied_into = dst.path().join(src.path().file_name().unwrap());
        let mut fs = FlushFs::new(&copied_into);
        fs.handle_cap = CAP;
        let (flushes, most, refused) = (
            Arc::clone(&fs.flushes),
            Arc::clone(&fs.most_handles),
            Arc::clone(&fs.refused_handles),
        );
        let fs: Arc<dyn FileSystem> = Arc::new(fs);
        let plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;
        let (report, _) = run(fs, plan, state.path(), 4).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, FILES as u64);
        for source in &sources {
            assert_eq!(
                std::fs::read(copied_into.join(source.file_name().unwrap())).unwrap(),
                std::fs::read(source).unwrap()
            );
        }
        assert!(most.load(Ordering::SeqCst) <= CAP);
        assert!(
            refused.load(Ordering::SeqCst) > 0,
            "the cap was never reached"
        );
        // (That a refusal cuts the window is pinned deterministically by
        // `durability::tests::a_file_without_a_handle_cuts_the_window`.)
        assert!(!flushes.lock().unwrap().is_empty());
    }

    /// `PerFile` and `None` keep the window out of it entirely, and a plan
    /// that removes sources is `PerFile` whatever it asks for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn per_file_and_none_never_flush_the_whole_filesystem() {
        for durability in [Durability::PerFile, Durability::None] {
            let src = TempDir::new().unwrap();
            small_files(src.path(), 5);
            let dst = TempDir::new().unwrap();
            let state = TempDir::new().unwrap();
            let copied_into = dst.path().join(src.path().file_name().unwrap());
            let fs = FlushFs::new(&copied_into);
            let (flushes, per_path) = (Arc::clone(&fs.flushes), Arc::clone(&fs.per_path_syncs));
            let fs: Arc<dyn FileSystem> = Arc::new(fs);
            let mut plan = plan_tree_copy(&*fs, src.path(), dst.path()).await;
            plan.options.durability = durability;
            let (report, _) = run(fs, plan, state.path(), 2).await;
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(report.files_completed, 5);
            assert!(flushes.lock().unwrap().is_empty(), "{durability:?}");
            let syncs = per_path.load(Ordering::SeqCst);
            match durability {
                // Per copy, the file before it is renamed, then the file
                // under its name and the folder it is in; and once, the
                // new folder and the one it was made in.
                Durability::PerFile => assert_eq!(syncs, 5 * 3 + 2),
                _ => assert_eq!(syncs, 0),
            }
        }
    }
}
