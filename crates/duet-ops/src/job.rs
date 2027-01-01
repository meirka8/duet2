// SPDX-License-Identifier: MIT
//! `Job` — the queued unit wrapping a [`Plan`] with state (design.md §9.3).
//!
//! "Jobs are queued, not fire-and-forget... The job never dies silently: it
//! ends `Completed`, `CompletedWithSkips`, `Cancelled`, or `Failed`, always
//! with a report." [`JobState::Terminal`] encodes that "always with a
//! report" as a type-level fact rather than a convention every call site
//! has to remember: there is no way to construct a terminal `JobState`
//! without also supplying a [`JobReport`].
//!
//! Note on atomics (design.md §9.3: "Updated on a 100 ms timer sampling
//! atomic counters"): those atomics are an executor-internal implementation
//! detail (T-5.1.3) — `Arc<AtomicU64>` counters shared between worker
//! threads and the progress-sampling timer. `Job` itself is the
//! queue-visible *snapshot* type (what a queue manager UI lists, what could
//! be persisted/inspected), so its progress-shaped data lives in plain
//! non-atomic counters, populated by sampling the real atomics — see
//! [`crate::event::ProgressSnapshot`], which is exactly that sample.

use std::sync::Arc;

use duet_types::{ErrorKind, Timestamp, VPath};
use serde::{Deserialize, Serialize};

use crate::plan::Plan;

/// Identifies a single queued or running job. Unique within one running
/// `duet` process's queue (and within `~/.local/state/duet/jobs/`, since
/// the journal file name is derived from it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct JobId(pub u64);

/// What kind of user-facing operation a [`Job`] represents. Distinct from
/// the `Step` kinds a `Plan` is made of: one `JobKind::Copy` job's plan may
/// contain `CreateDir`, `CopyFile`, *and* `Link` steps, but it is still one
/// conceptual "copy" the queue manager shows as a single row (design.md
/// §9.3: "a tray in the status bar showing aggregate progress").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum JobKind {
    Copy,
    Move,
    /// `permanent: false` -> trash (FR-CFG-07); `true` -> permanent delete,
    /// bypassing trash (Shift+Del).
    Delete {
        permanent: bool,
    },
    CreateDir,
    CreateSymlink,
    CreateHardlink,
    /// T-5.2.8's `Ctrl+A` attributes/permissions change (FR-OPS-12) —
    /// a plan of nothing but [`crate::Step::SetMeta`] steps, one per
    /// affected path, produced by [`crate::plan_attributes`]. One variant
    /// covers both the non-recursive and recursive cases, and both the
    /// permission and the timestamp halves: they differ only in how many
    /// steps the plan has and which `MetaPatch` fields are `Some`, not in
    /// what the queue manager should call the job.
    ChangeAttributes,
    /// T-5.3.2 phase 1's `trash.restore` — moves one or more trashed
    /// entries back to their original paths (recreating a deleted parent
    /// directory if needed) and removes their now-stale `.trashinfo`
    /// sidecars. See [`crate::trash_restore::plan_trash_restore`].
    RestoreFromTrash,
    /// T-5.3.2 phase 1's `trash.empty` and `trash.delete_selected` —
    /// permanently removes one or more trashed entries' content and
    /// `.trashinfo` sidecar. One variant covers both commands: they differ
    /// only in which entries [`crate::trash_restore::plan_trash_purge`] was
    /// given (every entry in the trash, or a caller-chosen subset), not in
    /// what the queue manager should call the job — the same "one variant,
    /// several closely-related shapes" precedent `ChangeAttributes` above
    /// already set.
    PurgeTrash,
}

impl JobKind {
    /// Whether it removes for good what the user chose. Once interrupted, such a job
    /// deletes nothing more: gone on with, it lists what is left
    /// ([`JobReport::lists_what_is_left`]).
    pub fn deletes_for_good(self) -> bool {
        matches!(self, Self::Delete { permanent: true } | Self::PurgeTrash)
    }
}

/// A queued job: a `Plan` plus its current lifecycle state and queue
/// position. This is the type a queue manager (T-5.1.13) lists, reorders,
/// and drives pause/resume/cancel through.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: JobId,
    pub kind: JobKind,
    /// Shared, not owned: [`crate::QueueManager::snapshot`] hands out a
    /// `Job` per render of the operation manager, and a plan can hold a
    /// step per file of the job. Cloning a `Job` copies a pointer.
    pub plan: Arc<Plan>,
    pub state: JobState,
    /// Manual queue ordering weight (T-5.1.13: "job ordering, priorities,
    /// reordering"). Lower runs first; ties broken by queue-insertion
    /// order. Plain `i32` rather than an enum: reordering needs an
    /// unbounded, densely-comparable space to insert between two existing
    /// priorities without renumbering the whole queue.
    pub priority: i32,
}

/// A [`Job`]'s lifecycle state.
// (A queue holds a few dozen of them, each in a `Job` with its plan: boxing the
// report would change every match on it for a few hundred bytes.)
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum JobState {
    /// Waiting in the queue; not yet planning or running.
    Queued,
    /// The async, cancellable source walk (T-5.1.1) is in progress; totals
    /// are not yet final.
    Planning,
    /// Executing `plan.steps[current_step]` (or about to — the boundary
    /// between "about to run step N" and "running step N" is exactly what
    /// the journal's `Intent` record for step N marks, see
    /// [`crate::journal`]).
    Running { current_step: u32 },
    /// Paused mid-plan by the user or by an `ErrorKind::Space` queue-wide
    /// pause (design.md §9.3's error taxonomy: "ENOSPC/EDQUOT -> pause the
    /// whole queue"). `current_step` is where it will resume.
    Paused { current_step: u32 },
    /// The job reached one of its four possible ends. See [`JobOutcome`]
    /// for which; a `JobReport` is *always* attached, by construction.
    Terminal {
        outcome: JobOutcome,
        report: JobReport,
    },
}

impl JobState {
    /// `true` for any of the three states that still occupy a worker/queue
    /// slot (as opposed to `Terminal`, which does not).
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            JobState::Queued | JobState::Planning | JobState::Running { .. }
        )
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, JobState::Terminal { .. })
    }
}

/// The four ways a [`Job`] can end (design.md §9.3, verbatim list).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum JobOutcome {
    /// Every step succeeded.
    Completed,
    /// Every step either succeeded or was deliberately skipped by a
    /// conflict policy (`ConflictPolicy::Skip` and friends) — distinct from
    /// `Completed` because the destination tree is not byte-identical to
    /// what a naive "copy everything" would have produced, and the UI
    /// should say so rather than claiming an unqualified success.
    CompletedWithSkips,
    /// The user (or an `Abort` conflict answer) stopped the job before it
    /// finished. Not an error.
    Cancelled,
    /// A step failed with an error the job could not recover from or the
    /// user chose not to retry/skip past.
    Failed,
}

/// The report every terminal [`Job`] carries (design.md §9.3: "always with
/// a report"). Feeds both the operation-manager summary UI and, for
/// `errors`, the "50 permission errors -> one actionable list" view
/// (T-5.2.4).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JobReport {
    pub files_completed: u64,
    pub bytes_completed: u64,
    pub skipped: Vec<SkipEntry>,
    pub errors: Vec<StepFailure>,
    pub started_at: Option<Timestamp>,
    pub finished_at: Option<Timestamp>,
    /// Items that were carried over under another name because another
    /// item of the same job has the same one ([`crate::Plan::renamed`]):
    /// one entry per such item whose step succeeded. Not a skip and not
    /// an error -- the item is at its destination -- but the user has to
    /// be told where. Absent from reports serialized before the field
    /// existed.
    #[serde(default)]
    pub renamed: Vec<RenamedEntry>,
    /// Steps whose output a conflict answer (`AutoRename`, `RenameTarget`)
    /// put under another name than the planned one, by step index of the
    /// plan that ran. What "re-run failed" needs so that the rebuilt job
    /// neither overwrites those outputs nor applies their metadata to the
    /// file that was at the planned name (`crate::plan_from_report`).
    #[serde(default)]
    pub landed: Vec<crate::plan::Landing>,
    /// The destination folder could not be made ([`crate::Plan::makes_first`]),
    /// and so nothing else was tried. That folder's step is in `errors`; one
    /// that is there because the folder was made and then could not be confirmed
    /// to be on disk does not set this: everything else was done.
    #[serde(default)]
    pub no_destination: bool,
    /// Whose the folders are that the job's steps were to make: a re-run takes only those
    /// for the job's own that this says are ([`crate::plan_from_report`]).
    #[serde(default)]
    pub folders: crate::plan::Folders<u32>,
    /// What was carried over, but lets in fewer people than its source, as its
    /// group or access list could not be kept. Neither a skip nor an error, and
    /// nothing that running it again would change: [`crate::plan_from_report`]
    /// leaves it alone.
    #[serde(default)]
    pub noted: Vec<SkipEntry>,
    /// Folders to look at, as others may be unable to read what is in them: one that
    /// gives new files an access of its own, which copies do not get (at most one per
    /// job), and any whose permissions were left as they are since it is not known
    /// whose it is ([`crate::plan::Folders::unsure`]).
    #[serde(default)]
    pub remarks: Vec<SkipEntry>,
    /// The number of a journal that was left open: Duet offers to go on with
    /// that job. So whoever runs this one again has to go on with it instead
    /// ([`crate::run_again`]). Otherwise its work would be offered a second time,
    /// when something new can have the names it was about.
    #[serde(default)]
    pub left_open: Option<JobId>,
    /// The user cancelled it. Its journal may not say so, if it could not be
    /// written, and then it looks as after a crash; but what was not begun is not
    /// wanted any more ([`crate::run_again`]).
    #[serde(default)]
    pub was_cancelled: bool,
    /// What the job finished on a drive that is not certain to keep a journal
    /// and that a write to failed during the job, or had failed before and was
    /// not mounted again since ([`crate::drives`]): such a drive can have lost
    /// it although every flush of it succeeded. NTFS rewrites a folder's index
    /// in place, and the kernel's driver has been seen to lose files that were
    /// finished, flushed and renamed when the drive failed while more were
    /// written to the same folder. Not an error -- each of them was done -- and
    /// not run again (`crate::run_again`): the user checks them first
    /// ([`IN_QUESTION_WHY`] says why, once). Those whose own step is among
    /// `errors` are not here; an error of a later step about the same file (its
    /// metadata) does not take it out. Absent from reports serialized before the
    /// field existed, and ignored by a Duet from before it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub in_question: Vec<InQuestion>,
    /// What to do about them, each text once: a drive has thousands of files
    /// that one check of it does for ([`InQuestion::reason`]). With
    /// `in_question`, or absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub in_question_reasons: Vec<String>,
}

/// Why the files of [`JobReport::in_question`] are there, for whoever shows them.
pub const IN_QUESTION_WHY: &str = "A write to the drive failed, and it keeps no journal. Files \
     already finished in folders the job wrote to there can be lost. Until it has been checked \
     and mounted again, it can still show them as fine.";

impl JobReport {
    /// Whether it is that of a job which only named what an interrupted delete left
    /// ([`JobKind::deletes_for_good`]), with what the user had kept from the start.
    pub fn lists_what_is_left(&self) -> bool {
        let mut skipped = self.skipped.iter();
        self.errors.is_empty()
            && skipped.any(|skip| crate::recovery::is_left_by_a_delete(&skip.reason))
    }

    /// What to do about `entry`, one of [`Self::in_question`]; empty if this
    /// report does not have it.
    pub fn reason_of(&self, entry: &InQuestion) -> &str {
        let reasons = &self.in_question_reasons;
        reasons
            .get(entry.reason as usize)
            .map_or("", String::as_str)
    }
}

/// One item of a finished job that was carried over under another name
/// than its own -- see [`JobReport::renamed`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenamedEntry {
    /// The step that produced `dest`.
    pub step_index: u32,
    pub source: VPath,
    pub dest: VPath,
    /// What to show, e.g. "/p/b/mod.rs was copied as "mod (2).rs":
    /// another item in this job is also named "mod.rs"".
    pub reason: String,
}

/// One file a job finished that may not be on its drive any more -- see
/// [`JobReport::in_question`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InQuestion {
    /// The step that made it.
    pub step_index: u32,
    /// Where it is, under the name it got.
    pub path: VPath,
    /// What it was made from, if the job left that where it was: the user
    /// compares the two. `None`: moved, so that only the drive has it now, or
    /// not known (a symlink).
    pub source: Option<VPath>,
    /// What to do about it: the index of the text in
    /// [`JobReport::in_question_reasons`] ([`JobReport::reason_of`]).
    pub reason: u32,
}

/// One step a [`ConflictPolicy`](crate::ConflictPolicy) caused to be
/// skipped rather than executed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkipEntry {
    pub step_index: u32,
    pub path: VPath,
    /// Human-readable reason (e.g. "destination newer than source" for
    /// `OverwriteIfOlder`), not just the policy name, since the report is
    /// meant to be read directly by a user reviewing what happened.
    pub reason: String,
}

/// A single step's failure, classified through `duet_types::ErrorKind` per
/// design.md §9.3's error taxonomy ("reuse it, don't redefine" — T-2.3.1's
/// brief). This is a serializable *summary* of a failure, not the full
/// `VfsError` (which carries a `Box<dyn Error>` source that generally can't
/// round-trip through serde) — enough to drive the error-report UI
/// (T-5.2.4) and to journal a step's outcome (T-2.3.2/[`crate::journal`]),
/// which is all either consumer needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepFailure {
    /// [`u32::MAX`]: no step's, but the job's own.
    pub step_index: u32,
    pub path: Option<VPath>,
    pub kind: ErrorKind,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A report serialized before `renamed` and `landed` existed loads with
    /// both empty.
    #[test]
    fn a_report_from_before_renamed_and_landed_loads_with_both_empty() {
        let json = r#"{"files_completed":3,"bytes_completed":12,"skipped":[],"errors":[],"started_at":null,"finished_at":null}"#;
        let report: JobReport = serde_json::from_str(json).expect("an old report still loads");
        assert_eq!(report.files_completed, 3);
        assert!(report.renamed.is_empty() && report.landed.is_empty());
        assert!(report.noted.is_empty());
        assert!(report.in_question.is_empty());
    }

    /// A report with files in question loads in a Duet from before them, which
    /// knows nothing of the field, and one without them is written as before.
    #[test]
    fn files_in_question_are_a_field_an_older_duet_ignores() {
        #[derive(Deserialize)]
        struct Older {
            files_completed: u64,
            errors: Vec<StepFailure>,
        }
        let at = VPath::local(duet_types::UnixPathBuf::new("/mnt/stick/a").unwrap());
        let report = JobReport {
            files_completed: 1,
            in_question: vec![InQuestion {
                step_index: 0,
                path: at.clone(),
                source: Some(at),
                reason: 0,
            }],
            in_question_reasons: vec!["why".to_string()],
            ..JobReport::default()
        };
        let json = serde_json::to_string(&report).unwrap();
        let older: Older = serde_json::from_str(&json).expect("an older Duet reads it");
        assert_eq!(older.files_completed, 1);
        assert!(older.errors.is_empty());
        let again = serde_json::from_str::<JobReport>(&json).unwrap();
        assert_eq!(again, report);
        assert_eq!(again.reason_of(&again.in_question[0]), "why");
        let plain = serde_json::to_string(&JobReport::default()).unwrap();
        assert!(!plain.contains("in_question"), "{plain}");
        // One that names a text it does not have shows none.
        let mut broken = report;
        broken.in_question_reasons.clear();
        assert_eq!(broken.reason_of(&broken.in_question[0]), "");
    }
}
