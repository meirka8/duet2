// SPDX-License-Identifier: MIT
//! `JobEvent` — the stream a UI subscribes to (design.md §9.3, §8.2).
//!
//! §8.2: "Message flow is one-directional: UI -> command -> core service
//! (async task) -> event stream -> UI applies a diff. No core component
//! holds a UI handle; the UI subscribes." `JobEvent` is that event stream
//! for the operation engine specifically. §9.3: "Updated on a 100 ms timer
//! sampling atomic counters — decoupled from I/O chunk size so throughput
//! never distorts the refresh rate."

use duet_types::VPath;
use serde::{Deserialize, Serialize};

use crate::conflict::ConflictPrompt;
use crate::job::{JobId, JobOutcome, JobReport, StepFailure};
use crate::plan::PlanTotals;
use crate::step::StepKind;

/// A point-in-time sample of a job's progress counters, taken by the
/// executor's 100 ms timer (design.md §9.3). Deliberately plain `u64`
/// fields, not `AtomicU64` — this is a *copy* taken off the live atomics at
/// sample time, cheap to clone and send across the event channel to the UI
/// thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProgressSnapshot {
    /// Files whose step has completed: copied *and*, under batched
    /// durability, flushed and published -- "on disk".
    pub files_done: u64,
    /// Files whose content has been handed over in full, `files_done`
    /// included: a batched copy counts here as soon as its last byte is
    /// written and in `files_done` only once its flushes have answered.
    /// Never less than `files_done`; `0` from a sender that predates it.
    #[serde(default)]
    pub files_copied: u64,
    pub bytes_done: u64,
    /// The `plan.steps` index of the file currently being copied — the
    /// "current file" half of FR-OPS-03's "two-level progress (current
    /// file + total)". With several copies in flight (`concurrency > 1`)
    /// it is the one that started first, so the name shown does not flick
    /// between files every sample; `files_in_flight` says how many others
    /// run beside it. `None` when no bytes are moving: between steps,
    /// while paused, or while every staged file is only waiting for its
    /// durability flush (`files_awaiting_sync`). A `Step::Verify` with
    /// `Blake3` is current while it hashes; its count is the source side's
    /// bytes read.
    #[serde(default)]
    pub current_file_step: Option<u32>,
    /// Bytes of `current_file_step` copied so far (never more than
    /// `current_file_bytes_total`); both `0` when there is no current file.
    pub current_file_bytes_done: u64,
    /// `current_file_step`'s planned size.
    pub current_file_bytes_total: u64,
    /// How many copies are moving bytes right now, the current file
    /// included.
    #[serde(default)]
    pub files_in_flight: u32,
    /// Staged copies parked in the job's batched-durability window
    /// (`Durability::Batched`), waiting for a flush before or after they
    /// are published. They are done copying, not yet done.
    #[serde(default)]
    pub files_awaiting_sync: u32,
    /// The speed over the last few seconds of copying; `0` when there is
    /// none to show (nothing reported yet, stalled, or nothing copying for
    /// more than half a second).
    pub throughput_bytes_per_sec: u64,
    /// `None` until the dual-regime estimate (design.md §9.3) has a rate
    /// for every regime with work left, and again once the job is
    /// finishing (`finishing_ms`); never negative, and the executor is
    /// responsible for the "never runs backwards for more than one sample"
    /// AC (T-5.1.11), not this type. Held at its last value while
    /// `stalled_ms` is set.
    pub eta_secs: Option<u64>,
    /// A copy is in flight, something was reported before, and nothing
    /// has been for several times the usual gap between reports (at least
    /// 5 s) with no flush or conflict prompt to wait for: milliseconds
    /// since anything moved. `eta_secs` is then the last estimate before
    /// the stall, not a new one. `None` otherwise.
    #[serde(default)]
    pub stalled_ms: Option<u64>,
    /// Every copy has been handed over in full (or will never be: skipped,
    /// failed) and the job is still running -- batched copies waiting for
    /// their flush, metadata steps, the flush of its links and folders
    /// (also in a job that copies nothing): milliseconds since then. `None`
    /// while there is copying left. Keeps counting while the job is paused: the
    /// flush a pause starts runs on.
    #[serde(default)]
    pub finishing_ms: Option<u64>,
    /// Of `bytes_done`, how much the kernel has written to disk -- for a
    /// batched copy, from each staged file's page cache (`cachestat`), or
    /// from the system's Dirty+Writeback when that cannot be asked. While
    /// `finishing_ms` is set, `throughput_bytes_per_sec` and `eta_secs`
    /// then describe this figure. A lower bound: it may lag what is on
    /// disk, never exceed it. **Display only**: written back is not
    /// known durable; a file is durable once the window's `fdatasync` says
    /// so. `None` without a source (per-file durability, or no way to
    /// tell); never more than `bytes_done`.
    #[serde(default)]
    pub bytes_on_disk: Option<u64>,
}

/// An event a running/queued [`Job`](crate::Job) emits, for the UI (or any
/// other subscriber — the queue manager, a headless test harness) to
/// observe without polling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum JobEvent {
    /// The job was accepted into the queue.
    Queued {
        job_id: JobId,
    },
    /// The async source walk (T-5.1.1) began.
    PlanningStarted {
        job_id: JobId,
    },
    /// The source walk finished; `totals` are now final and progress
    /// reporting can be honest from this point on (FR-OPS-03).
    Planned {
        job_id: JobId,
        totals: PlanTotals,
    },
    /// Execution of `plan.steps` begins, and the job's journal has it on disk
    /// (`JobStarted`).
    Started {
        job_id: JobId,
    },
    /// A 100 ms-cadence progress sample.
    Progress {
        job_id: JobId,
        snapshot: ProgressSnapshot,
    },
    /// Step `step_index` began executing — the moment that corresponds to
    /// the step's journal `Intent` record becoming durable.
    StepStarted {
        job_id: JobId,
        step_index: u32,
        kind: StepKind,
    },
    /// Step `step_index` finished successfully.
    StepCompleted {
        job_id: JobId,
        step_index: u32,
    },
    /// Step `step_index` was skipped by a conflict policy (not an error).
    StepSkipped {
        job_id: JobId,
        step_index: u32,
        reason: String,
    },
    /// Step `step_index` failed. Does not necessarily end the job —
    /// `ErrorKind::Retryable` failures retry with backoff before this event
    /// is even emitted; `Permission`/`Fatal` failures emit this and then
    /// either skip-and-continue or end the job, per the active
    /// `ConflictPolicy`/user choice.
    StepFailed {
        job_id: JobId,
        failure: StepFailure,
    },
    /// A conflict was detected and needs a user answer (or the job-level
    /// default already resolved it — see `PlanOptions::default_conflict`;
    /// this event fires only when interactive resolution is actually
    /// needed). The UI responds out-of-band (through a command, not
    /// modelled in this crate), which the executor consumes as a
    /// `ConflictResolution`.
    /// `prompt` is boxed: it carries two full `Metadata` values (xattr
    /// maps, ACL bytes, ...), which would otherwise make every other, far
    /// more common `JobEvent` variant pay for stack space it never uses
    /// (`clippy::large_enum_variant`).
    ConflictDetected {
        job_id: JobId,
        prompt: Box<ConflictPrompt>,
    },
    /// The whole queue paused because a step hit `ErrorKind::Space`
    /// (design.md §9.3: "pause the whole queue, not just the job").
    /// `path` is the path the failing operation reported, when it
    /// reported one: what the UI names as the full filesystem.
    /// `shows_free`: the bytes it shows as free, if that is enough for the
    /// step, so that it is not the obvious kind of full (a quota, a folder that
    /// takes no more names).
    QueuePausedForSpace {
        job_id: JobId,
        path: Option<VPath>,
        shows_free: Option<u64>,
    },
    Paused {
        job_id: JobId,
    },
    Resumed {
        job_id: JobId,
    },
    /// It waits for an answer or for its drive ([`crate::JobState::Held`]). Again
    /// whenever what it waits for changes.
    Held {
        job_id: JobId,
        why: crate::HeldFor,
    },
    /// It does not any more, and is queued. (Before it starts, all is looked at
    /// again: it can be held once more. One that is cancelled only says
    /// `Finished`.)
    Released {
        job_id: JobId,
    },
    /// The job reached a terminal state. Always carries the same
    /// `JobReport` that ends up in `JobState::Terminal`.
    Finished {
        job_id: JobId,
        outcome: JobOutcome,
        report: JobReport,
    },
}

impl JobEvent {
    /// The job this event pertains to, common to every variant — lets a
    /// subscriber route events to per-job UI state without a big `match`.
    pub fn job_id(&self) -> JobId {
        match self {
            JobEvent::Queued { job_id }
            | JobEvent::PlanningStarted { job_id }
            | JobEvent::Planned { job_id, .. }
            | JobEvent::Started { job_id }
            | JobEvent::Progress { job_id, .. }
            | JobEvent::StepStarted { job_id, .. }
            | JobEvent::StepCompleted { job_id, .. }
            | JobEvent::StepSkipped { job_id, .. }
            | JobEvent::StepFailed { job_id, .. }
            | JobEvent::ConflictDetected { job_id, .. }
            | JobEvent::QueuePausedForSpace { job_id, .. }
            | JobEvent::Paused { job_id }
            | JobEvent::Resumed { job_id }
            | JobEvent::Held { job_id, .. }
            | JobEvent::Released { job_id }
            | JobEvent::Finished { job_id, .. } => *job_id,
        }
    }
}
