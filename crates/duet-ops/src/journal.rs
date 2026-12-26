// SPDX-License-Identifier: MIT
//! `Journal` — the crash-safety backbone (design.md §9.3, FR-OPS-07).
//!
//! "Each job appends to `~/.local/state/duet/jobs/<id>.journal`, an fsync'd
//! append-only record of intended and completed steps." Guarantees:
//!
//! - "Destination files are written to `.duet-partial-<rand>` and renamed
//!   into place only when complete and (optionally) verified. A SIGKILL
//!   therefore leaves the old destination intact and a visible partial
//!   file."
//! - "On next launch, incomplete journals surface as '3 interrupted
//!   operations — review'. The user can resume ..., discard partials, or
//!   inspect."
//! - "Deletes are journaled before execution so the undo stack (FR-OPS-14)
//!   has something to work from for trash operations."
//!
//! `docs/crash-safety.md` (T-2.3.2) is the authoritative interruption-point
//! -by-interruption-point proof this module's shape has to satisfy; see
//! its "Mechanism common to every step" section for the exact
//! fsync-before-side-effect / fsync-before-Completion ordering every
//! [`Journal::append`] call has to uphold.
//!
//! # Wire format
//!
//! Newline-delimited JSON: one [`JournalRecord`] per line, `\n`-terminated.
//! Chosen over a binary/length-prefixed format for two reasons: it matches
//! this crate's existing "JSON is the obvious choice" precedent (`Plan`'s
//! own round-trip tests), and it makes [`JournalReader::scan`]'s hardest
//! requirement — treating a torn trailing record (the expected artifact of
//! a `SIGKILL` landing mid-`write()`) as *absent*, not a scan-ending error —
//! trivial: a torn tail -- a final line with no trailing `\n`, or a run of
//! unparseable lines at the very end -- just gets dropped. Records are
//! appended in *batches* ([`Journal::append_batch`]: one `write`, one
//! `fsync`). A batch is **not** all-or-nothing, even under `SIGKILL`: the
//! kernel copies a large `write(2)` into the page cache a page at a time
//! and a fatal signal arriving partway cuts it short, leaving a prefix of
//! the batch that ends mid-record (this was assumed impossible until the
//! data-safety suite, T-10.2.1, produced it); a power loss mid-writeback
//! does the same. Nothing in a torn batch was acknowledged -- its reply
//! is only sent after the whole batch is fsync'd -- so no step ever
//! proceeded on it. Either way the damage is confined to the tail, and
//! [`Journal::open`] cuts a torn tail off before anything is appended
//! after it: [`JournalReader::scan`] treats an unparseable line
//! *followed by a valid one* as real corruption (a hard error), never as a
//! recoverable gap, because an append-only file cannot produce that shape
//! by crashing. Nor a whole JSON value that is no record: that was written by
//! a newer Duet, and is neither passed over nor cut off, wherever it is.
//!
//! # Directory-entry durability
//!
//! [`Journal::open`], the first time it creates a job's journal file (not
//! on every reopen), also `fsync`s the containing `jobs/` directory once.
//! `docs/crash-safety.md`'s 45 rows are about `SIGKILL` specifically (the
//! process dies, the page cache does not), which can't by itself lose a
//! directory entry that `write`+`fsync` already made it past — but
//! FR-OPS-07/NFR-08's stated threat model also names power loss, where an
//! un-fsync'd directory entry genuinely can vanish on some filesystems even
//! though the file's own content fsync succeeded. Cheap (one extra `fsync`
//! per job, not per record) and closes a real gap `crash-safety.md`
//! doesn't test for but design.md's own NFR-08 scope covers.
//!
//! # One writer
//!
//! A [`Journal`] holds a lock on its file for as long as it is open ([`lock`]).
//! Whoever wants to append to one another job left behind has to take it
//! first ([`Interrupted::take`]), and only then looks at its end.
//!
//! # Scope: what this module does *not* do
//!
//! Per `documentation/task.md`'s own sequencing note ("the data-safety
//! suite is written during Phase 5, not Phase 10... T-10.2.1 is where it
//! is *completed and gated*"), this module does not attempt
//! `crash-safety.md`'s full 45-point injection matrix — that is
//! `T-10.2.1`'s explicit, separately-scoped job, one named test per row.
//! What this module's own tests *do* establish: the journal format is
//! genuinely torn-write-tolerant (a deterministic truncation test) and a
//! *real* `SIGKILL` against a real child process actually writing through
//! [`Journal::append`] produces a journal [`JournalReader::scan`] can
//! recover cleanly (not a simulated crash) — proof the mechanism the full
//! matrix will exercise 45 times actually works, once, for real. Precise
//! per-syscall-boundary injection (landing a kill exactly between
//! `fsync()` and `rename()`, say) needs deeper tooling than a process-level
//! `SIGKILL` can give from user space (crash-safety.md's own rows note the
//! *filesystem's* atomicity is what does that work) — `dm-flakey`-class
//! block-device fault injection is explicitly T-10.2.1's own tool for that,
//! not this module's.

mod lock;

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duet_types::{ErrorKind, Result, Timestamp, VPath, VfsError};
use serde::{Deserialize, Serialize};

use crate::job::{JobId, JobKind, JobOutcome, StepFailure};
use crate::plan::Plan;
use crate::step::Step;
use lock::Lock;

/// One line in a job's append-only journal file.
///
/// Every [`Step`] produces exactly one [`JournalRecord::Intent`] before it
/// starts and a [`JournalRecord::Completion`] after it ends
/// (successfully, skipped, or failed). There can be a second one: a link or
/// folder that was made, and that the flush at the end of the job could not
/// confirm to be on disk, is then `Failed`, and the last one counts. A
/// recovery reader replays the sequence, and any `Intent` without a
/// matching `Completion` is exactly the crash window FR-OPS-07 has to
/// cover: "an interrupted operation leaves either the old file intact or a
/// clearly-marked partial file, never a silently truncated destination."
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum JournalRecord {
    /// First record in the file: the job started, with the full plan it is
    /// about to execute. Persisting the whole `Plan` (not just its id)
    /// means a recovery reader needs nothing beyond this one journal file
    /// to reconstruct the job — no dependency on the queue's in-memory
    /// state having survived the crash too.
    JobStarted {
        job_id: JobId,
        started_at: Timestamp,
        plan: Plan,
        /// What kind of user-facing operation this job represents
        /// ([`JobKind`]) — persisted here (T-5.2.5) so a recovery scan can
        /// reconstruct a [`RecoveryReport`] with enough context to label
        /// "3 interrupted operations" by kind ("2 copies, 1 move") without
        /// needing the queue's in-memory `Job` to have survived the crash
        /// too, matching this record's existing "the whole `Plan`, not
        /// just its id" precedent one field over.
        kind: JobKind,
    },
    /// Declares intent to execute `step` (at `step_index` in the job's
    /// plan) before any side effect of it happens. This record must be
    /// durable (fsync'd) *before* the executor does anything the step
    /// implies — that ordering is the whole crash-safety contract.
    Intent {
        step_index: u32,
        step: Step,
        /// For steps that stage a destination through a temp sibling
        /// (`CopyFile`/`Reflink`), the exact `.duet-partial-<rand>` name
        /// chosen, so recovery can find (and offer to discard or resume)
        /// the orphaned file without re-deriving the random suffix or
        /// globbing the directory and guessing which partial belongs to
        /// which step.
        partial_name: Option<String>,
    },
    /// `step_index` finished, one way or another. The only record that can
    /// retire an `Intent` — see [`StepOutcome`].
    Completion {
        step_index: u32,
        outcome: StepOutcome,
    },
    /// `step_index` is about to publish its output under `dest` instead of
    /// its planned destination: a conflict answer (`AutoRename`,
    /// `RenameTarget`) chose that name. Appended, and `fsync`'d, before the
    /// entry is created, so after a crash the name is known: the recovery
    /// scan folds these into [`Plan::landed`] of the reported plan, and a
    /// resume or re-run never overwrites what is there, checks the step at
    /// that name, and points the steps that follow it there
    /// (`docs/crash-safety.md`, "Alternate names"). A `Landed` with no
    /// entry behind it (a crash before the publish) is harmless: nothing
    /// is there to protect or to find. Not paired with anything; the
    /// step's own `Intent`/`Completion` say whether it finished. Last one
    /// for a step wins.
    Landed { step_index: u32, dest: VPath },
    /// The copy of `step_index` had its final name, could not be confirmed on
    /// the drive under it, and is about to be renamed back to the partial
    /// name of its `Intent` (`executor::withdraw`). Another program can have
    /// put its own file there in that moment, which then gets the partial
    /// name: after this record recovery no longer takes that for Duet's
    /// without comparing it ([`RecoveryReport::withdrawn`]). A new `Intent`
    /// of the step ends that.
    Withdrawing { step_index: u32 },
    /// A write to a drive that is not certain to have a journal failed, or a
    /// flush of it: no copy there is evidence enough to remove its source, in
    /// this job or another, until the drive is mounted again (`crate::drives`).
    /// Not of a step, and it can come after a [`JournalRecord::JobFinished`].
    DriveFailed { mount: crate::drives::Mount },
    /// The job reached a terminal state; no further records follow for
    /// this job id (the journal file itself is retained for audit/undo
    /// history per FR-OPS-14, not deleted).
    JobFinished {
        outcome: JobOutcome,
        finished_at: Timestamp,
    },
}

/// What `records` are, for the log: nothing of their content, since that names
/// files, and a file in an archive with encrypted names is nobody's business.
fn kinds(records: &[JournalRecord]) -> String {
    let kinds: Vec<&str> = records
        .iter()
        .map(|record| match record {
            JournalRecord::JobStarted { .. } => "JobStarted",
            JournalRecord::Intent { .. } => "Intent",
            JournalRecord::Completion { .. } => "Completion",
            JournalRecord::Landed { .. } => "Landed",
            JournalRecord::Withdrawing { .. } => "Withdrawing",
            JournalRecord::DriveFailed { .. } => "DriveFailed",
            JournalRecord::JobFinished { .. } => "JobFinished",
        })
        .collect();
    kinds.join(", ")
}

/// How a journaled step ended, recorded in its [`JournalRecord::Completion`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StepOutcome {
    Succeeded,
    /// A `ConflictPolicy` caused the step to be skipped rather than
    /// executed.
    Skipped {
        reason: String,
    },
    Failed(StepFailure),
}

/// What a recovery scan found for one job's journal — enough to drive the
/// startup "N interrupted operations — review" UI (T-5.2.5) and its
/// resume/discard/inspect actions, without either action needing to
/// re-parse the raw journal file itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub job_id: JobId,
    /// This job's [`JobKind`], carried straight from its [`JournalRecord::
    /// JobStarted`] record — see that field's own doc comment.
    pub kind: JobKind,
    pub plan: Plan,
    /// Steps whose `Intent` has no matching `Completion` — the exact
    /// remaining work (design.md §9.3: "resume (re-plan the remainder ...)").
    /// Sorted ascending (natural resume order).
    pub incomplete_steps: Vec<u32>,
    /// `(step_index, partial_name)` pairs an `Intent` recorded that
    /// "discard" should clean up and "resume" should either continue
    /// writing to or replace.
    pub orphaned_partials: Vec<(u32, String)>,
    /// Those of these steps whose partial name may have been given to
    /// another program's file ([`JournalRecord::Withdrawing`]).
    #[serde(default)]
    pub withdrawn: Vec<u32>,
    /// Steps whose durable `Completion` is [`StepOutcome::Failed`] or
    /// [`StepOutcome::Skipped`]: finished as far as Intent/Completion
    /// pairing goes, so absent from `incomplete_steps`, but *without having
    /// had their effect*. Sorted ascending.
    ///
    /// A resume must know these. A step still dangling at the crash may be
    /// gated (`depends_on`) on one of them -- the `Remove` of a
    /// cross-device move's source, whose copy failed a moment before the
    /// process died. Treating that dependency as satisfied merely because
    /// it has a `Completion` would delete a source that was never copied;
    /// see [`crate::recovery::prepare_resume`].
    ///
    /// `#[serde(default)]`: reports serialised before this field existed
    /// deserialise as "none", which is what they could express.
    #[serde(default)]
    pub unsuccessful_steps: Vec<u32>,
    /// Steps of `plan` the journal holds no record for at all -- neither
    /// `Intent` nor `Completion`: the part of the job that had not been
    /// reached when the journal ends. Sorted ascending.
    ///
    /// For a job with no `JobFinished` record this is most of "the exact
    /// remaining work": a process killed at file 300 of 10 000 has a few
    /// dozen dangling intents and nine thousand steps it never got to.
    /// `incomplete_steps` alone names only the former, so a resume built
    /// from it alone would finish the in-flight handful and report the job
    /// done. See [`Self::remaining_steps`].
    ///
    /// For a job that *did* reach `JobFinished` (cancelled, aborted on a
    /// conflict) these are steps it deliberately never ran, and they are
    /// not remaining work.
    #[serde(default)]
    pub not_started_steps: Vec<u32>,
    /// `None` if the journal has no `JobFinished` record at all (the job
    /// was mid-execution when the process died); `Some` if it reached a
    /// terminal state but, e.g., a `Completion` for the last step and the
    /// `JobFinished` record were written non-atomically and only one
    /// landed before the crash.
    pub last_outcome: Option<JobOutcome>,
}

impl RecoveryReport {
    /// `true` when the journal has no `JobFinished` record: the process
    /// died (or the journal became unwritable) while the job was running.
    pub fn was_interrupted(&self) -> bool {
        self.last_outcome.is_none()
    }

    /// Every step that still has to run for the job to be what its plan
    /// says, ascending: the dangling intents, plus -- for a job that never
    /// reached `JobFinished` -- everything it had not got to yet *and*
    /// everything that had failed or been skipped. Those last ones were
    /// only ever reported in the job's in-memory report, which died with
    /// the process; unless they count as outstanding, a job that hit an
    /// error and was then killed would look finished and nobody would
    /// ever be told about the error.
    pub fn remaining_steps(&self) -> Vec<u32> {
        let mut remaining = self.incomplete_steps.clone();
        if self.was_interrupted() {
            remaining.extend(self.not_started_steps.iter().copied());
            remaining.extend(self.unsuccessful_steps.iter().copied());
        }
        remaining.sort_unstable();
        remaining.dedup();
        remaining
    }

    /// Whether a startup recovery pass has anything to offer for this job:
    /// work left to finish, or scratch files left to clean up. A job that
    /// ran to a terminal state and left nothing dangling does not.
    pub fn needs_attention(&self) -> bool {
        !self.remaining_steps().is_empty() || !self.orphaned_partials.is_empty()
    }
}

/// Handle to a single job's append-only, fsync'd journal file, conventionally
/// at `~/.local/state/duet/jobs/<id>.journal` (design.md §9.3).
#[derive(Debug)]
pub struct Journal {
    job_id: JobId,
    path: PathBuf,
    file: std::fs::File,
    /// [`Journal::let_go`].
    is_let_go: bool,
    /// How many more batches it takes.
    #[cfg(test)]
    takes: Option<usize>,
}

impl Drop for Journal {
    // (Closing the file is not enough: `lock::give_back`.)
    fn drop(&mut self) {
        lock::give_back(&self.file);
    }
}

/// `state_dir/jobs` — the one place both [`Journal::open`] and
/// [`JournalReader::scan`] need to agree on, kept as a single private
/// helper so the two can't drift apart.
fn jobs_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("jobs")
}

fn io_error(err: std::io::Error) -> Box<VfsError> {
    Box::new(VfsError::from_io(err))
}

/// Builds a `Fatal`-classified error for journal content that isn't a
/// truncated-trailing-record (the one *expected* parse failure) but is
/// genuinely malformed — a parse failure anywhere but the last line, or a
/// journal whose first record isn't `JobStarted`.
fn corrupt(path: &Path, detail: impl std::fmt::Display) -> Box<VfsError> {
    Box::new(VfsError::new(
        ErrorKind::Fatal,
        format!("corrupt journal {}: {detail}", path.display()),
    ))
}

/// What a line of a journal is.
enum Line {
    Record(Box<JournalRecord>),
    /// Whole, but not of this version's: no crash leaves that.
    Unknown,
    Torn,
}

impl Line {
    fn parse(line: &[u8]) -> Line {
        match serde_json::from_slice(line) {
            Ok(record) => Line::Record(Box::new(record)),
            Err(_) if serde_json::from_slice::<serde_json::Value>(line).is_ok() => Line::Unknown,
            Err(_) => Line::Torn,
        }
    }
}

/// Whether the job of a journal goes on with an earlier one.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Of {
    /// It does not, or it never began.
    New,
    Later(JobId),
    /// That cannot be told.
    Unknown,
}

impl Of {
    /// From the first record alone, and only what is asked for: a newer Duet can
    /// have written the rest of the record, and the others, in a way this one
    /// does not know.
    fn read(contents: &[u8]) -> Of {
        let mut lines = contents.split(|byte| *byte == b'\n');
        let mut lines = lines.by_ref().filter(|line| !line.is_empty());
        let Some(first) = lines.next() else {
            return Of::New;
        };
        // (Text first: what is skipped is not looked at for that.)
        let started = std::str::from_utf8(first).map(serde_json::from_str::<FirstRecord>);
        if let Ok(Ok(FirstRecord { started })) = started {
            return match started.plan.goes_on_with {
                // (From before the field, too.)
                None => Of::New,
                Some(job) => serde_json::from_value(job).map_or(Of::Unknown, Of::Later),
            };
        }
        // Torn: it did nothing yet, unless something follows.
        let is_torn = |line| matches!(Line::parse(line), Line::Torn);
        if is_torn(first) && lines.all(is_torn) {
            Of::New
        } else {
            Of::Unknown
        }
    }
}

/// What [`Of::read`] asks for of a [`JournalRecord::JobStarted`]: its plan can
/// have a hundred thousand steps, which are skipped, not kept.
#[derive(Deserialize)]
struct FirstRecord {
    #[serde(rename = "JobStarted")]
    started: Started,
}

#[derive(Deserialize)]
struct Started {
    plan: StartedPlan,
}

#[derive(Deserialize)]
struct StartedPlan {
    goes_on_with: Option<serde_json::Value>,
}

/// A journal someone else has open.
fn in_use(path: &Path) -> Box<VfsError> {
    let path = path.display();
    Box::new(VfsError::new(
        ErrorKind::Retryable,
        format!("{path}: another job, or another Duet, is writing to it"),
    ))
}

/// How long a journal is waited for that someone else has for a moment: a new
/// one ([`Journal::create`]), and that of a job that has ended, to note
/// something in it ([`Journal::note`]).
const WAITS_FOR_TURN: Duration = Duration::from_secs(2);

/// [`corrupt`] for [`Line::Unknown`].
fn unknown(path: &Path) -> Box<VfsError> {
    corrupt(
        path,
        "it holds a record this version of Duet does not know (a newer one wrote it)",
    )
}

impl Journal {
    fn on(job_id: JobId, path: PathBuf, file: std::fs::File) -> Journal {
        Journal {
            job_id,
            path,
            file,
            is_let_go: false,
            #[cfg(test)]
            takes: None,
        }
    }

    /// Opens (creating if necessary) the journal file for `job_id` under
    /// `state_dir`, positioned to append. Does not itself write a
    /// `JobStarted` record — callers append that explicitly as the first
    /// call to [`Journal::append`], keeping "what the first record is" a
    /// visible decision at the call site rather than implicit in `open`.
    ///
    /// It is this one's alone until it is dropped (module docs, "One writer").
    ///
    /// # Errors
    /// - `Retryable`: someone else has it. Nothing was touched.
    /// - `Permission`/`Space`/`Fatal` — as for any local file creation,
    ///   classified via [`duet_types::ErrorKind::from_io_error`].
    pub fn open(job_id: JobId, state_dir: &Path) -> Result<Self> {
        let dir = jobs_dir(state_dir);
        std::fs::create_dir_all(&dir).map_err(io_error)?;
        let path = dir.join(format!("{}.journal", job_id.0));

        crate::drives::journals_are_in(state_dir);
        let existed = path.exists();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(io_error)?;
        let mut journal = Journal::on(job_id, path, file);
        if !journal.lock()? {
            return Err(in_use(&journal.path));
        }
        journal.repair_torn_tail()?;
        if !existed {
            // See the module doc comment's "Directory-entry durability"
            // section: only needed once, the first time this job's journal
            // file is created.
            let dir_handle = std::fs::File::open(&dir).map_err(io_error)?;
            dir_handle.sync_all().map_err(io_error)?;
        }

        Ok(journal)
    }

    /// Before anything else is done with the file. `false`: someone else has it.
    fn lock(&self) -> Result<bool> {
        match lock::take(&self.file).map_err(io_error)? {
            Lock::Taken => Ok(true),
            Lock::Held => Ok(false),
            Lock::NoLocks => {
                tracing::warn!(
                    "{:?} cannot be locked: another Duet could take this job for an interrupted one",
                    self.path
                );
                Ok(true)
            }
        }
    }

    /// The job has ended: whoever wants the journal can have it, although
    /// something of the job may live on (a call to a drive that does not
    /// answer) and have something to add ([`Journal::note`]).
    pub(crate) fn let_go(&mut self) {
        self.is_let_go = true;
        lock::give_back(&self.file);
    }

    pub(crate) fn is_let_go(&self) -> bool {
        self.is_let_go
    }

    /// Waits for the lock for up to [`WAITS_FOR_TURN`].
    ///
    /// # Errors
    /// `Retryable`: someone else has had it for as long.
    fn wait_for_turn(&self) -> Result<()> {
        let began = std::time::Instant::now();
        while !self.lock()? {
            if began.elapsed() > WAITS_FOR_TURN {
                return Err(in_use(&self.path));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// [`Journal::append_batch`], also after [`Journal::let_go`]: it is then
    /// this one's again until they are written. Nobody may be left to be told
    /// that they cannot be, so the log says it.
    ///
    /// # Errors
    /// As there; `Retryable` if someone else has it.
    pub(crate) fn note(&mut self, records: &[JournalRecord]) -> Result<()> {
        if !self.is_let_go {
            return self.append_batch(records);
        }
        let written = self.wait_for_turn().and_then(|()| {
            let written = self
                .repair_torn_tail()
                .and_then(|()| self.append_batch(records));
            lock::give_back(&self.file);
            written
        });
        if let Err(e) = &written {
            tracing::warn!(
                "{:?}: what came after the end of the job could not be written, and is forgotten \
                 when Duet is closed: {}: {e}",
                self.path,
                kinds(records)
            );
        }
        written
    }

    /// Makes the journal of a new job. One of that number that is there already
    /// is another job's, and is not touched: the new one gets the next number
    /// that is free ([`Journal::job_id`]), and records it. Never a lower one:
    /// [`JournalReader::look`] relies on that.
    ///
    /// # Errors
    /// As for [`Journal::open`].
    pub fn create(job_id: JobId, state_dir: &Path) -> Result<Self> {
        let dir = jobs_dir(state_dir);
        std::fs::create_dir_all(&dir).map_err(io_error)?;
        crate::drives::journals_are_in(state_dir);
        let mut number = job_id.0;
        let journal = loop {
            let path = dir.join(format!("{number}.journal"));
            let mut options = std::fs::OpenOptions::new();
            match options.read(true).append(true).create_new(true).open(&path) {
                Ok(file) => {
                    #[cfg(test)]
                    tests::looked_at(&path);
                    let journal = Journal::on(JobId(number), path, file);
                    // At once: whoever opens it in between has it for a moment.
                    journal.wait_for_turn()?;
                    if journal.file.metadata().map_err(io_error)?.len() == 0 {
                        break journal;
                    }
                    // Somebody wrote into it: it is not this job's alone.
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(io_error(e)),
            }
            number = number.checked_add(1).ok_or_else(|| {
                VfsError::new(ErrorKind::Fatal, "there is no number left for a new job")
            })?;
        };
        // As in `open`.
        let dir_handle = std::fs::File::open(&dir).map_err(io_error)?;
        dir_handle.sync_all().map_err(io_error)?;
        Ok(journal)
    }

    /// One whose file takes nothing.
    #[cfg(test)]
    pub(crate) fn that_cannot_be_written(job_id: JobId, state_dir: &Path) -> Journal {
        Self::that_takes(0, job_id, state_dir)
    }

    /// One whose file takes so many batches, and then nothing more.
    #[cfg(test)]
    pub(crate) fn that_takes(batches: usize, job_id: JobId, state_dir: &Path) -> Journal {
        let mut journal = Self::open(job_id, state_dir).unwrap();
        journal.takes = Some(batches);
        journal
    }

    /// Notes in the journal of `job_id`, which is not running, that a write to
    /// `mount` failed while Duet dealt with what the job had left. For who has
    /// no [`Interrupted`].
    ///
    /// # Errors
    /// As for [`Journal::append`]; `NotFound` if there is no such journal: one
    /// that began with this record could not be read.
    #[cfg(any(test, feature = "failpoints"))]
    pub(crate) fn drive_failed(
        job_id: JobId,
        state_dir: &Path,
        mount: crate::drives::Mount,
    ) -> Result<()> {
        let path = jobs_dir(state_dir).join(format!("{}.journal", job_id.0));
        std::fs::symlink_metadata(&path).map_err(io_error)?;
        Self::open(job_id, state_dir)?.append(&JournalRecord::DriveFailed { mount })
    }

    /// Makes an existing journal safe to append to.
    ///
    /// A crash can leave the file ending mid-record: a `SIGKILL` that
    /// lands while `write(2)` is copying a large batch into the page cache
    /// interrupts it with part of the buffer written (observed by the
    /// data-safety suite, T-10.2.1 -- a batch is *not* all-or-nothing
    /// under `SIGKILL`), and a power loss can persist a prefix of one.
    /// [`JournalReader::scan`] reads past such a tail. But appending to it
    /// -- which is what [`Journal::resolve`] does to close an interrupted
    /// job out -- would glue the first new record onto the fragment,
    /// producing an unparseable line *followed by valid ones*: exactly the
    /// shape the reader rejects as corruption, and one corrupt journal
    /// fails the whole startup scan.
    ///
    /// So before the first append: a trailing run of unparseable lines is
    /// cut off (none of it was ever acknowledged as durable -- the batch
    /// it belonged to never got its reply), and a final record that is
    /// whole but lost only its newline gets the newline. A bad line that
    /// already has valid records after it is real corruption, not a crash
    /// artifact, and is left exactly as found for the reader to report. A
    /// record of a newer version is an error: such a journal is not written to.
    ///
    /// Only under the lock: what someone is writing just now looks like a torn
    /// tail too.
    fn repair_torn_tail(&mut self) -> Result<()> {
        let contents = self.contents().map_err(io_error)?;
        let mut valid_end = 0usize;
        let mut offset = 0usize;
        let mut unparseable_from: Option<usize> = None;
        let mut missing_newline = false;
        for line in contents.split_inclusive(|byte| *byte == b'\n') {
            let terminated = line.ends_with(b"\n");
            let body = if terminated {
                &line[..line.len() - 1]
            } else {
                line
            };
            let parses = body.is_empty()
                || match Line::parse(body) {
                    Line::Record(_) => true,
                    Line::Unknown => return Err(unknown(&self.path)),
                    Line::Torn => false,
                };
            if parses {
                if unparseable_from.is_some() {
                    // Valid data after bad data: not a torn tail.
                    return Ok(());
                }
                valid_end = offset + line.len();
                missing_newline = !terminated && !body.is_empty();
            } else {
                unparseable_from.get_or_insert(offset);
            }
            offset += line.len();
        }
        if unparseable_from.is_none() && !missing_newline {
            return Ok(());
        }
        self.file.set_len(valid_end as u64).map_err(io_error)?;
        if missing_newline {
            self.file.write_all(b"\n").map_err(io_error)?;
        }
        self.file.sync_all().map_err(io_error)
    }

    /// Read through the descriptor that has the lock: where locks are not only
    /// advice (some SMB mounts) no other one may read.
    fn contents(&self) -> std::io::Result<Vec<u8>> {
        use std::io::Seek as _;
        let mut file = &self.file;
        let mut contents = Vec::new();
        file.rewind()?;
        file.read_to_end(&mut contents)?;
        Ok(contents)
    }

    /// The path this journal is (or will be) written at.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The number this journal has, which its first record repeats.
    pub fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Appends `record`, fsync'ing before returning. FR-OPS-07's guarantee
    /// depends entirely on this call not returning until `record` is
    /// durable on disk, not merely written to the page cache — a crash
    /// immediately after a successful `append()` call must never lose that
    /// record.
    ///
    /// # Errors
    /// - `Space` — `ENOSPC`/`EDQUOT` writing or extending the journal file
    ///   itself (distinct from the job's own data running out of space,
    ///   but handled identically: pause the queue).
    /// - `Retryable`/`Fatal` — as for any local file I/O.
    pub fn append(&mut self, record: &JournalRecord) -> Result<()> {
        self.append_batch(std::slice::from_ref(record))
    }

    /// Appends every record in `records`, in order, with **one** `write`
    /// and **one** `fsync` for the whole batch -- the group commit that
    /// makes many-small-file jobs affordable (a 10 000-file copy writes
    /// ~40 000 records; at one fsync each on a typical home filesystem that
    /// was minutes of pure journal time, see `docs/perf-baseline.md`).
    /// The durability contract is unchanged: when this returns `Ok`, every
    /// record in the batch is on disk.
    ///
    /// Crash semantics of a batch: the bytes go down in a single `write`,
    /// but neither a `SIGKILL` landing mid-`write` nor a power loss
    /// mid-writeback is all-or-nothing -- either can leave a *prefix* of
    /// the batch, ending in a torn line. [`JournalReader::scan`] tolerates
    /// that as long as nothing parseable follows it, and [`Journal::open`]
    /// removes it before the next append (see the module doc comment's
    /// "Wire format" section).
    ///
    /// # Errors
    /// As [`Self::append`]. On error nothing about the batch is promised;
    /// callers treat the journal as unusable from then on.
    pub fn append_batch(&mut self, records: &[JournalRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        #[cfg(test)]
        if let Some(left) = &mut self.takes {
            *left = left
                .checked_sub(1)
                .ok_or_else(|| io_error(std::io::ErrorKind::StorageFull.into()))?;
        }
        let mut buf = Vec::with_capacity(records.len() * 256);
        for record in records {
            serde_json::to_writer(&mut buf, record)
                .map_err(|e| corrupt(&self.path, format!("failed to serialize record: {e}")))?;
            buf.push(b'\n');
        }
        self.file.write_all(&buf).map_err(io_error)?;
        self.file.sync_all().map_err(io_error)?;
        Ok(())
    }

    /// Durably resolves every one of `report`'s still-dangling intents as
    /// deliberately abandoned (never completed, and not going to be —
    /// either because their remaining work was just handed off to a fresh
    /// job's own journal via T-5.2.5's resume, or because the operator
    /// just discarded the orphaned partials via T-5.2.5's discard), then
    /// closes the job out as `Cancelled`. After this call, this exact
    /// `RecoveryReport` will never again appear in a [`JournalReader::
    /// scan`] — every previously-dangling `Intent` now has a matching
    /// `Completion`, so `fold`'s Intent/Completion pairing no longer finds
    /// anything incomplete, and `last_outcome` becomes
    /// `Some(JobOutcome::Cancelled)`.
    ///
    /// `self` is consumed (not `&mut self`) because nothing should append
    /// to this handle again afterward — the caller re-opens fresh if it
    /// ever needs to touch this job's journal again, matching
    /// [`Journal::open`]'s own "reopening an existing journal appends,
    /// never truncates" contract.
    ///
    /// # Errors
    /// Same as [`Journal::append`] — a `Completion`/`JobFinished` record
    /// failing to durably write. A caller that gets an error here cannot
    /// assume the job was actually closed out; re-scanning is the only way
    /// to know how far this call got.
    pub fn resolve(mut self, report: &RecoveryReport, reason: &str) -> Result<()> {
        self.close(report, reason)
    }

    /// The folder it is in belongs to.
    pub(crate) fn state_dir(&self) -> &Path {
        let jobs = self.path.parent().unwrap_or(&self.path);
        jobs.parent().unwrap_or(jobs)
    }

    fn close(&mut self, report: &RecoveryReport, reason: &str) -> Result<()> {
        // Nothing else knows of a drive the job was cut off from.
        crate::drives::cut::before_closing(self.state_dir(), report)?;
        for &step_index in &report.incomplete_steps {
            self.append(&JournalRecord::Completion {
                step_index,
                outcome: StepOutcome::Skipped {
                    reason: reason.to_string(),
                },
            })?;
        }
        self.append(&JournalRecord::JobFinished {
            outcome: JobOutcome::Cancelled,
            finished_at: Timestamp::from(std::time::SystemTime::now()),
        })?;
        crate::drives::cut::closed(self.state_dir(), self.job_id);
        Ok(())
    }
}

/// An interrupted job that is this process' to go on with or to discard: its
/// journal is held from the first look at what it left until it is closed, so
/// that no other Duet does the same meanwhile.
#[derive(Debug)]
pub struct Interrupted {
    report: RecoveryReport,
    journal: Arc<Mutex<Journal>>,
}

/// Why an interrupted job is not this process' ([`Interrupted::take`]).
/// Nothing was touched.
#[derive(Debug)]
pub enum NotTaken {
    /// It runs, or is gone on with or discarded just now: by another Duet, or by
    /// this one, where a call to a drive that does not answer can take as long.
    InUse,
    /// Nothing is left of it to do: another Duet did it, or it is a later
    /// job's.
    Closed,
    /// Its journal, or the folder with the journals, cannot be read or written.
    Journal(Box<VfsError>),
    /// The journal at this path cannot be read, and can be of a job that goes on
    /// with this one: then its work would be done twice.
    Unclear(PathBuf, String),
}

impl std::fmt::Display for NotTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotTaken::InUse => f.write_str("it is still being worked on"),
            NotTaken::Closed => f.write_str("another Duet has taken care of it"),
            NotTaken::Journal(e) => e.fmt(f),
            NotTaken::Unclear(path, e) => write!(
                f,
                "whether a later job already goes on with it can't be told from {}: {e}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for NotTaken {}

/// A call about the job can outlast it (a flush of a drive that does not
/// answer, which was given up on), and keeps [`Interrupted::tell_of_drives`]:
/// whoever wants the job next must not find it in use until then.
impl Drop for Interrupted {
    fn drop(&mut self) {
        if let Ok(mut journal) = self.journal.lock() {
            journal.let_go();
        }
    }
}

impl Interrupted {
    /// Takes the interrupted job `job_id`, whose journal is under `state_dir`,
    /// and looks at it again: what was offered may be long ago.
    ///
    /// # Errors
    /// [`NotTaken`].
    pub fn take(job_id: JobId, state_dir: &Path) -> std::result::Result<Self, NotTaken> {
        let path = jobs_dir(state_dir).join(format!("{}.journal", job_id.0));
        let io = |e| NotTaken::Journal(io_error(e));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .map_err(io)?;
        let mut journal = Journal::on(job_id, path, file);
        if !journal.lock().map_err(NotTaken::Journal)? {
            return Err(NotTaken::InUse);
        }
        journal.repair_torn_tail().map_err(NotTaken::Journal)?;
        // All of them: one of the others can be going on with this job.
        let (mut found, unclear) =
            JournalReader::look(state_dir, Some(&journal), false).map_err(NotTaken::Journal)?;
        let unreadable = |(path, _): &(PathBuf, _)| *path == journal.path;
        if let Some(at) = found.unreadable.iter().position(unreadable) {
            return Err(NotTaken::Journal(found.unreadable.swap_remove(at).1));
        }
        let mut reports = found.reports.into_iter();
        let report = reports
            .find(|report| report.job_id == job_id && report.needs_attention())
            .ok_or(NotTaken::Closed)?;
        if let Some((path, e)) = unclear {
            return Err(NotTaken::Unclear(path, e));
        }
        Ok(Interrupted {
            report,
            journal: Arc::new(Mutex::new(journal)),
        })
    }

    /// What it left, as its journal says now.
    pub fn report(&self) -> &RecoveryReport {
        &self.report
    }

    /// Where its journal is.
    pub(crate) fn state_dir(&self) -> PathBuf {
        self.journal.lock().unwrap().state_dir().to_path_buf()
    }

    /// Closes it for good ([`Journal::resolve`]).
    ///
    /// # Errors
    /// As there.
    pub fn resolve(self, reason: &str) -> Result<()> {
        self.journal.lock().unwrap().close(&self.report, reason)
    }

    /// For [`crate::drives::Watched`].
    pub(crate) fn tell_of_drives(&self) -> crate::drives::Tell {
        let journal = Arc::clone(&self.journal);
        Box::new(move |mount| {
            let record = JournalRecord::DriveFailed { mount };
            let journal = Arc::clone(&journal);
            // If it can't be written, the next failure is told again; and the
            // job that goes on cannot begin without a journal either.
            let note = move || journal.lock().unwrap().note(&[record]).is_ok();
            Box::pin(async move { tokio::task::spawn_blocking(note).await.unwrap_or(false) })
        })
    }
}

/// What [`JournalReader::scan_each`] found.
#[derive(Debug, Default)]
pub struct Scanned {
    pub reports: Vec<RecoveryReport>,
    /// The journals that could not be read, and why. Nothing is known of their
    /// jobs, not even whether they were finished.
    pub unreadable: Vec<(PathBuf, Box<VfsError>)>,
    /// The journals somebody is writing to: jobs that run, or that another Duet
    /// goes on with. In neither of the others.
    pub running: Vec<PathBuf>,
    /// The file that says where else failed drives are mounted could not be
    /// read, and why: a move can trust such a drive until the computer is
    /// restarted.
    pub unreadable_drives: Option<(PathBuf, Box<VfsError>)>,
    /// Interrupted jobs whose journals were not read again.
    known: Vec<JobId>,
}

/// The job whose journal is at `path`.
fn job_of(path: &Path) -> Option<JobId> {
    path.file_stem()?.to_str()?.parse().ok().map(JobId)
}

/// What an earlier look found in a journal that nobody writes to.
#[derive(Clone, Copy)]
enum Before {
    /// Its job finished and left nothing. The earlier job it goes on with.
    Finished(Option<JobId>),
    /// Its job was interrupted, and left something.
    Interrupted,
}

/// By the journal: it is only ever appended to. But one can be deleted, and the next
/// can get its number, so a longer file is not all that tells it is another one.
type Seen = HashMap<PathBuf, (Version, Before)>;

/// Its length, inode, and the time of its last change.
type Version = (u64, u64, (i64, i64));

fn version(path: &Path) -> Option<Version> {
    use std::os::unix::fs::MetadataExt;
    let there = std::fs::metadata(path).ok()?;
    let changed = (there.ctime(), there.ctime_nsec());
    Some((there.len(), there.ino(), changed))
}

fn seen<T>(with: impl FnOnce(&mut Seen) -> T) -> T {
    static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    with(seen.get_or_insert_default())
}

/// Reads journal files back for crash recovery. A separate type from
/// [`Journal`] (rather than a method on it) because a startup recovery scan
/// is read-only and needs no write access to the state directory — it runs
/// *before* any job resumes and potentially before the queue even exists.
#[derive(Debug, Default)]
pub struct JournalReader;

impl JournalReader {
    /// Enumerates every `*.journal` file under `state_dir` and replays each
    /// into a [`RecoveryReport`]. A journal ending in a `JobFinished` record
    /// (successful or not) still produces a report — the startup UI reads
    /// `last_outcome`/`incomplete_steps` to decide whether "N interrupted
    /// operations" even needs mentioning it, rather than this method
    /// silently filtering finished jobs out (a filtered-out finished job
    /// with an *orphaned partial* — journal wrote `Completion` but a crash
    /// hit right after, before the partial's rename — would otherwise be
    /// invisible to recovery, exactly the kind of gap FR-OPS-07 rules out).
    ///
    /// A `state_dir` with no `jobs/` directory yet (nothing has ever run)
    /// yields an empty `Vec`, not an error.
    ///
    /// An interrupted job that another one goes on with ([`Plan::goes_on_with`])
    /// is left out if its own journal was never closed. So is a job that is not
    /// interrupted but runs ([`Scanned::running`]).
    ///
    /// What is not a regular file is no journal, whatever its name: opening a
    /// pipe would wait for ever.
    ///
    /// A journal that cannot be read is left as it is, and the others are
    /// reported all the same: see [`Scanned::unreadable`]. (One merely
    /// truncated mid-record, the *expected* SIGKILL artifact, is read; the
    /// partial record at its end counts as absent.)
    ///
    /// # Errors
    /// `Permission`/`Fatal`: `state_dir` itself could not be read.
    pub fn scan_each(state_dir: &Path) -> Result<Scanned> {
        Ok(Self::look(state_dir, None, false)?.0)
    }

    /// Looks for the jobs nobody has finished, and where they write to
    /// ([`crate::drives::cut::found`]). A journal is read again only if something was
    /// added to it since, and not while its job runs.
    /// Returns those that can still be gone on with, or of which that is not known.
    ///
    /// # Errors
    /// As [`Self::scan_each`].
    pub(crate) fn look_at_open(state_dir: &Path) -> Result<Vec<JobId>> {
        let scanned = Self::look(state_dir, None, true)?.0;
        let unreadable = scanned.unreadable.iter().map(|(path, _)| path);
        let by_path = scanned.running.iter().chain(unreadable);
        let mut jobs: Vec<JobId> = by_path.filter_map(|path| job_of(path)).collect();
        let left = scanned.reports.iter();
        let left = left.filter(|report| report.was_interrupted() || report.needs_attention());
        jobs.extend(left.map(|report| report.job_id));
        jobs.extend(scanned.known);
        Ok(jobs)
    }

    /// `mine`: held by who asks. Also one of the journals of which it cannot be
    /// told whether their job goes on with that of `mine`, if there are any. (Not
    /// one with a lower number: a job that goes on with another has a higher one,
    /// `queue::spawn_job`.) `only_open`: without the reports of finished jobs that
    /// left nothing and of those whose drives are known, as far as they are from an
    /// earlier look.
    fn look(
        state_dir: &Path,
        mine: Option<&Journal>,
        only_open: bool,
    ) -> Result<(Scanned, Option<(PathBuf, String)>)> {
        let dir = jobs_dir(state_dir);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
            Err(e) => return Err(io_error(e)),
        };

        let mut scanned = Scanned::default();
        crate::drives::journals_are_in(state_dir);
        if let Err((path, e)) = crate::drives::remember_learned(state_dir) {
            scanned.unreadable_drives = Some((path, io_error(e)));
        }
        let mut taken_over = Vec::new();
        let mut unclear = None;
        let (mut held, mut held_and_read) = (Vec::new(), Vec::new());
        for entry in entries {
            let entry = entry.map_err(io_error)?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("journal") {
                continue;
            }
            let job = job_of(&path);
            let can_go_on = match (mine, job) {
                (Some(mine), Some(job)) => mine.job_id < job,
                _ => true,
            };
            let mine = mine.filter(|mine| mine.path == path);
            match entry.file_type() {
                Ok(kind) if !kind.is_file() => continue,
                Ok(_) => {}
                Err(e) => {
                    let e = io_error(e);
                    if can_go_on {
                        unclear = Some((path.clone(), e.to_string()));
                    }
                    scanned.unreadable.push((path, e));
                    continue;
                }
            }
            let now = version(&path);
            // Asked on both sides of the reading: it can begin or end meanwhile.
            let runs =
                || mine.is_none() && std::fs::File::open(&path).is_ok_and(|f| lock::is_held(&f));
            let before = seen(|seen| seen.get(&path).copied()).filter(|_| only_open);
            let before = before.and_then(|(then, before)| (now == Some(then)).then_some(before));
            if let Some(Before::Finished(goes_on_with)) = before {
                taken_over.extend(goes_on_with);
                continue;
            }
            let mut running = runs();
            if only_open
                && let Some(job) = job
                && let Some(goes_on_with) = crate::drives::cut::known(state_dir, job)
                && (running || matches!(before, Some(Before::Interrupted)))
            {
                taken_over.extend(goes_on_with);
                if running {
                    held.push(job);
                    scanned.running.push(path);
                } else {
                    scanned.known.push(job);
                }
                continue;
            }
            #[cfg(test)]
            tests::looked_at(&path);
            // (Bytes: what a power cut leaves at the end need not be UTF-8.)
            let contents = match mine {
                Some(mine) => mine.contents(),
                None => std::fs::read(&path),
            };
            running = running || runs();
            let of = contents.as_ref().map_or(Of::Unknown, |all| Of::read(all));
            let read = contents
                .map_err(io_error)
                .and_then(|contents| Self::replay(&path, &contents));
            if !running
                && let (Some(now), Ok(Some(report))) = (now, &read)
                && report.was_interrupted() == report.needs_attention()
                && of != Of::Unknown
            {
                let goes_on_with = match of {
                    Of::Later(job) => Some(job),
                    _ => None,
                };
                let before = match report.was_interrupted() {
                    true => Before::Interrupted,
                    false => Before::Finished(goes_on_with),
                };
                seen(|seen| seen.insert(path.clone(), (now, before)));
            }
            match (of, &read) {
                (Of::Later(job), _) => taken_over.push(job),
                (Of::Unknown, Err(e)) if can_go_on => unclear = Some((path.clone(), e.to_string())),
                _ => {}
            }
            // Not a copy somebody made of a journal: the job would be offered twice,
            // and once more after it was closed. Nor does it say, while a program
            // holds it, that a drive the job wrote to was cut off.
            let is_its_own = |report: &RecoveryReport| {
                entry.file_name() == *format!("{}.journal", report.job_id.0)
            };
            match read {
                read if running => {
                    held.extend(job);
                    held_and_read.extend(read.ok().flatten().filter(is_its_own));
                    scanned.running.push(path);
                }
                Ok(report) => scanned.reports.extend(report.filter(is_its_own)),
                Err(e) => scanned.unreadable.push((path, e)),
            }
        }
        scanned
            .reports
            .retain(|report| !taken_over.contains(&report.job_id) || !report.needs_attention());
        scanned.known.retain(|job| !taken_over.contains(job));
        held.extend(&scanned.known);
        crate::drives::cut::found(state_dir, &scanned.reports, &held, &held_and_read);
        Ok((scanned, unclear))
    }

    /// [`JournalReader::scan_each`] for a caller that wants all or nothing.
    ///
    /// # Errors
    /// Also if one of the journals, or what is known of failed drives, could not
    /// be read.
    pub fn scan(state_dir: &Path) -> Result<Vec<RecoveryReport>> {
        let mut scanned = Self::scan_each(state_dir)?;
        match scanned.unreadable.pop().or(scanned.unreadable_drives) {
            Some((_, e)) => Err(e),
            None => Ok(scanned.reports),
        }
    }

    /// Replays a single journal file. `None` means the file contained no
    /// recoverable records at all (e.g. a `SIGKILL` landed before even the
    /// first `JobStarted` record's `fsync` completed) — not an error, just
    /// nothing to report.
    fn replay(path: &Path, contents: &[u8]) -> Result<Option<RecoveryReport>> {
        if contents.is_empty() {
            return Ok(None);
        }

        // Records are appended in batches written by one `write` and one
        // `fsync` (see the module doc comment's "Wire format" section), so
        // the crash artifact to tolerate is a torn *tail*: the file's last
        // batch may end in a partial line, or (power loss mid-writeback) in
        // a run of partial/garbage lines. What is never tolerated is a bad
        // line *followed by a good one* -- bytes that failed to parse with
        // durable records after them cannot be a crash artifact of an
        // append-only file, so that is real corruption and a hard error.
        let lines: Vec<&[u8]> = contents
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .collect();
        let mut records = Vec::with_capacity(lines.len());
        let mut torn_from: Option<usize> = None;
        for (i, line) in lines.iter().enumerate() {
            match Line::parse(line) {
                Line::Record(record) => {
                    if let Some(first_bad) = torn_from {
                        return Err(corrupt(
                            path,
                            format!(
                                "unparseable record {:?} is followed by a valid one -- not a torn tail",
                                String::from_utf8_lossy(lines[first_bad])
                            ),
                        ));
                    }
                    records.push(*record);
                }
                Line::Unknown => return Err(unknown(path)),
                Line::Torn => {
                    torn_from.get_or_insert(i);
                }
            }
        }

        Self::fold(path, records)
    }

    /// Turns an ordered, already-parsed record list into a
    /// [`RecoveryReport`], pairing each `Intent` with its `Completion` (if
    /// any).
    fn fold(path: &Path, records: Vec<JournalRecord>) -> Result<Option<RecoveryReport>> {
        let Some(first) = records.first() else {
            return Ok(None);
        };
        let JournalRecord::JobStarted {
            job_id,
            plan,
            kind,
            started_at: _,
        } = first
        else {
            return Err(corrupt(
                path,
                "first record is not JobStarted -- journal is malformed",
            ));
        };

        let mut intents: std::collections::HashMap<u32, Option<String>> =
            std::collections::HashMap::new();
        let mut completed: std::collections::HashSet<u32> = std::collections::HashSet::new();
        // Last `Completion` wins: a step retried after a recovery, or
        // closed out by `Journal::resolve`, is whatever its final record
        // says it is.
        let mut succeeded: std::collections::HashMap<u32, bool> = std::collections::HashMap::new();
        let mut last_outcome = None;
        let mut landed: Vec<crate::plan::Landing> = Vec::new();
        let mut withdrawn: Vec<u32> = Vec::new();
        let mut drives_failed = Vec::new();

        for record in &records[1..] {
            match record {
                JournalRecord::Intent {
                    step_index,
                    partial_name,
                    ..
                } => {
                    intents.insert(*step_index, partial_name.clone());
                    withdrawn.retain(|step| step != step_index);
                }
                JournalRecord::Withdrawing { step_index } => withdrawn.push(*step_index),
                JournalRecord::Completion {
                    step_index,
                    outcome,
                } => {
                    completed.insert(*step_index);
                    succeeded.insert(*step_index, matches!(outcome, StepOutcome::Succeeded));
                }
                JournalRecord::Landed { step_index, dest } => {
                    landed
                        .retain(|landing: &crate::plan::Landing| landing.step_index != *step_index);
                    landed.push(crate::plan::Landing {
                        step_index: *step_index,
                        dest: dest.clone(),
                    });
                }
                JournalRecord::DriveFailed { mount } => drives_failed.push(mount.clone()),
                JournalRecord::JobFinished { outcome, .. } => {
                    last_outcome = Some(*outcome);
                }
                JournalRecord::JobStarted { .. } => {
                    return Err(corrupt(path, "a second JobStarted record"));
                }
            }
        }

        let mut incomplete_steps: Vec<u32> = intents
            .keys()
            .filter(|ix| !completed.contains(ix))
            .copied()
            .collect();
        incomplete_steps.sort_unstable();

        let mut orphaned_partials: Vec<(u32, String)> = intents
            .iter()
            .filter(|(ix, _)| !completed.contains(ix))
            .filter_map(|(ix, partial)| partial.clone().map(|name| (*ix, name)))
            .collect();
        orphaned_partials.sort_unstable();

        let not_started_steps: Vec<u32> = (0..plan.steps.len() as u32)
            .filter(|ix| !intents.contains_key(ix) && !completed.contains(ix))
            .collect();

        let mut unsuccessful_steps: Vec<u32> = succeeded
            .iter()
            .filter(|(_, ok)| !**ok)
            .map(|(ix, _)| *ix)
            .collect();
        unsuccessful_steps.sort_unstable();

        let mut plan = plan.clone();
        landed.sort_by_key(|landing| landing.step_index);
        plan.landed = landed;
        plan.drives.failed.append(&mut drives_failed);
        // For every job of this process, a new one too.
        crate::drives::remember(&plan.drives.failed);
        // (From before the field: not to be taken for a plan of this process.)
        plan.drives.began_on.get_or_insert_default();
        Ok(Some(RecoveryReport {
            job_id: *job_id,
            kind: *kind,
            plan,
            incomplete_steps,
            orphaned_partials,
            withdrawn,
            unsuccessful_steps,
            not_started_steps,
            last_outcome,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use duet_types::{UnixPathBuf, VPath};
    use tempfile::TempDir;

    use super::*;
    use crate::job::JobOutcome;
    use crate::plan::PlanOptions;

    type Asked = Box<dyn FnMut(&Path)>;

    thread_local! {
        /// See [`looked_at`].
        static ASKED: std::cell::RefCell<Option<Asked>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Called with each journal that the look has asked whether it is held, before
    /// it is read, and with each new one, before it is locked.
    pub(super) fn looked_at(path: &Path) {
        ASKED.with_borrow_mut(|asked| asked.as_mut().map(|asked| asked(path)));
    }

    fn test_vpath(n: u32) -> VPath {
        VPath::local(UnixPathBuf::new(&format!("/tmp/dest-{n}")).unwrap())
    }

    #[test]
    fn open_creates_the_jobs_directory_and_an_empty_journal_file() {
        let dir = TempDir::new().unwrap();
        let journal = Journal::open(JobId(1), dir.path()).unwrap();
        assert_eq!(journal.path(), dir.path().join("jobs").join("1.journal"));
        assert!(journal.path().exists());
        assert_eq!(std::fs::metadata(journal.path()).unwrap().len(), 0);
        assert_eq!(journal.job_id(), JobId(1));
    }

    fn started(job: u64) -> JournalRecord {
        JournalRecord::JobStarted {
            job_id: JobId(job),
            started_at: Timestamp::EPOCH,
            plan: Plan::new(Vec::new(), PlanOptions::default()),
            kind: JobKind::Copy,
        }
    }

    fn finished() -> JournalRecord {
        JournalRecord::JobFinished {
            outcome: JobOutcome::Cancelled,
            finished_at: Timestamp::EPOCH,
        }
    }

    /// The look before each question reads a journal again only if it has grown, and
    /// says the same without.
    #[test]
    fn a_journal_that_is_known_is_not_read_again() {
        let dir = TempDir::new().unwrap();
        let read = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = std::rc::Rc::clone(&read);
        ASKED.set(Some(Box::new(move |_| count.set(count.get() + 1))));
        let look = || {
            read.set(0);
            let mut jobs = JournalReader::look_at_open(dir.path()).unwrap();
            jobs.sort_unstable_by_key(|job| job.0);
            (jobs, read.get())
        };
        let begun = |job: u64, goes_on_with: Option<u64>| {
            let mut journal = Journal::open(JobId(job), dir.path()).unwrap();
            let JournalRecord::JobStarted { mut plan, .. } = started(job) else {
                unreachable!()
            };
            plan.goes_on_with = goes_on_with.map(JobId);
            plan.steps.push(crate::step::Step::Remove {
                target: test_vpath(1),
                mode: crate::step::RemoveMode::File,
                depends_on: None,
            });
            let record = JournalRecord::JobStarted {
                job_id: JobId(job),
                started_at: Timestamp::EPOCH,
                plan,
                kind: JobKind::Copy,
            };
            journal.append(&record).unwrap();
            journal
        };
        // It runs, also while its journal grows.
        let mut first = begun(1, None);
        assert_eq!(look(), (vec![JobId(1)], 1));
        let intent = JournalRecord::DriveFailed {
            mount: crate::drives::Mount {
                dev: Some(1),
                ids: Vec::new(),
                boot: String::new(),
            },
        };
        first.append(&intent).unwrap();
        assert_eq!(look(), (vec![JobId(1)], 0));
        // Interrupted.
        drop(first);
        assert_eq!(look(), (vec![JobId(1)], 1));
        assert_eq!(look(), (vec![JobId(1)], 0));
        assert_eq!(look(), (vec![JobId(1)], 0));
        // Another job goes on with it.
        let second = begun(2, Some(1));
        assert_eq!(look().0, [JobId(2)]);
        drop(second);
        assert_eq!(look().0, [JobId(2)]);
        assert_eq!(look().0, [JobId(2)]);
        // Another Duet closes that.
        let mut second = Journal::open(JobId(2), dir.path()).unwrap();
        second.append(&finished()).unwrap();
        drop(second);
        assert_eq!(look().0, []);
        let (jobs, read) = look();
        assert_eq!((jobs, read), (vec![], 1), "only the first one, not closed");
        ASKED.set(None);
    }

    /// (Nothing is added to it by Duet: another one can have taken its name.)
    #[test]
    fn a_finished_journal_that_is_another_one_now_is_read() {
        let dir = TempDir::new().unwrap();
        let mut journal = Journal::open(JobId(1), dir.path()).unwrap();
        journal.append(&started(1)).unwrap();
        journal.append(&finished()).unwrap();
        let path = journal.path().to_path_buf();
        drop(journal);
        assert_eq!(JournalReader::look_at_open(dir.path()).unwrap(), []);
        let length = std::fs::metadata(&path).unwrap().len();
        std::fs::remove_file(&path).unwrap();
        let mut journal = Journal::open(JobId(1), dir.path()).unwrap();
        journal.append(&started(1)).unwrap();
        drop(journal);
        assert_eq!(JournalReader::look_at_open(dir.path()).unwrap(), [JobId(1)]);
        // Also if it is as long: the end of one that a power cut left.
        std::fs::remove_file(&path).unwrap();
        let mut journal = Journal::open(JobId(1), dir.path()).unwrap();
        journal.append(&started(1)).unwrap();
        journal.append(&finished()).unwrap();
        drop(journal);
        assert_eq!(JournalReader::look_at_open(dir.path()).unwrap(), []);
        let all = std::fs::read(&path).unwrap();
        let first = all.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        let mut other = all[..first].to_vec();
        other.resize(length as usize, b' ');
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, other).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), length);
        assert_eq!(JournalReader::look_at_open(dir.path()).unwrap(), [JobId(1)]);
    }

    /// A `Landed` record is folded into the reported plan's
    /// `Plan::landed` (the last one per step wins); a journal without one
    /// -- every journal written before the record existed -- reports none.
    #[test]
    fn landed_records_are_folded_into_the_reported_plan() {
        let dir = TempDir::new().unwrap();
        let mut journal = Journal::open(JobId(3), dir.path()).unwrap();
        journal.append(&started(3)).unwrap();
        for dest in [test_vpath(2), test_vpath(3)] {
            journal
                .append(&JournalRecord::Landed {
                    step_index: 0,
                    dest,
                })
                .unwrap();
        }
        let mut other = Journal::open(JobId(4), dir.path()).unwrap();
        other.append(&started(4)).unwrap();
        drop((journal, other));
        let reports = JournalReader::scan(dir.path()).unwrap();
        let landed = |job: u64| {
            reports
                .iter()
                .find(|report| report.job_id == JobId(job))
                .unwrap()
                .plan
                .landed
                .clone()
        };
        assert_eq!(
            landed(3),
            vec![crate::plan::Landing {
                step_index: 0,
                dest: test_vpath(3),
            }]
        );
        assert!(landed(4).is_empty());
    }

    /// T-10.2.1: a kill that lands inside the `write(2)` of a batch leaves
    /// the file ending mid-record. Appending after that fragment (which is
    /// what closing an interrupted job out does) used to glue the new
    /// record onto it and turn a recoverable journal into one the reader
    /// rejects as corrupt -- failing the whole startup scan.
    #[test]
    fn appending_after_a_torn_tail_does_not_corrupt_the_journal() {
        let dir = TempDir::new().unwrap();
        let path = {
            let mut journal = Journal::open(JobId(7), dir.path()).unwrap();
            journal.append(&started(7)).unwrap();
            journal.path().to_path_buf()
        };
        // Half a record, no newline: the torn write.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(br#"{"Intent":{"step_index":3,"step":{"Rem"#)
            .unwrap();
        drop(file);
        assert_eq!(JournalReader::scan(dir.path()).unwrap().len(), 1);

        Journal::open(JobId(7), dir.path())
            .unwrap()
            .append(&finished())
            .unwrap();

        let reports =
            JournalReader::scan(dir.path()).expect("the journal must still scan after the append");
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].last_outcome, Some(JobOutcome::Cancelled));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "the fragment is gone: {text:?}");
    }

    /// The tear can also fall exactly between a record and its newline:
    /// the record is whole and the reader counts it, so it must be kept,
    /// not glued to the next one.
    #[test]
    fn appending_after_a_record_that_lost_only_its_newline_keeps_both() {
        let dir = TempDir::new().unwrap();
        let path = {
            let mut journal = Journal::open(JobId(8), dir.path()).unwrap();
            journal.append(&started(8)).unwrap();
            journal.path().to_path_buf()
        };
        let intact = serde_json::to_string(&JournalRecord::Completion {
            step_index: 0,
            outcome: StepOutcome::Succeeded,
        })
        .unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(intact.as_bytes()).unwrap();
        drop(file);

        Journal::open(JobId(8), dir.path())
            .unwrap()
            .append(&finished())
            .unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 3, "{text:?}");
        assert!(
            text.lines()
                .all(|line| serde_json::from_str::<JournalRecord>(line).is_ok())
        );
        assert_eq!(JournalReader::scan(dir.path()).unwrap().len(), 1);
    }

    /// A bad line with valid records already after it is not a crash
    /// artifact; reopening must not quietly "repair" it away.
    #[test]
    fn reopening_leaves_real_corruption_for_the_reader_to_report() {
        let dir = TempDir::new().unwrap();
        let path = {
            let mut journal = Journal::open(JobId(9), dir.path()).unwrap();
            journal.append(&started(9)).unwrap();
            journal.path().to_path_buf()
        };
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"this is not a record\n").unwrap();
        file.write_all(serde_json::to_string(&finished()).unwrap().as_bytes())
            .unwrap();
        file.write_all(b"\n").unwrap();
        drop(file);
        let before = std::fs::read(&path).unwrap();

        drop(Journal::open(JobId(9), dir.path()).unwrap());

        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(JournalReader::scan(dir.path()).is_err());
    }

    #[test]
    fn reopening_an_existing_journal_appends_rather_than_truncating() {
        let dir = TempDir::new().unwrap();
        {
            let mut journal = Journal::open(JobId(2), dir.path()).unwrap();
            journal
                .append(&JournalRecord::JobStarted {
                    job_id: JobId(2),
                    started_at: Timestamp::EPOCH,
                    plan: Plan::new(Vec::new(), PlanOptions::default()),
                    kind: JobKind::Copy,
                })
                .unwrap();
        }
        {
            let mut journal = Journal::open(JobId(2), dir.path()).unwrap();
            journal
                .append(&JournalRecord::JobFinished {
                    outcome: JobOutcome::Completed,
                    finished_at: Timestamp::EPOCH,
                })
                .unwrap();
        }

        let reports = JournalReader::scan(dir.path()).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].last_outcome, Some(JobOutcome::Completed));
    }

    #[test]
    fn scan_returns_empty_when_no_jobs_have_ever_run() {
        let dir = TempDir::new().unwrap();
        assert_eq!(JournalReader::scan(dir.path()).unwrap(), Vec::new());
    }

    #[test]
    fn scan_reports_a_finished_job_with_no_incomplete_steps() {
        let dir = TempDir::new().unwrap();
        let plan = Plan::new(
            vec![Step::CreateDir {
                dest: test_vpath(0),
                mode: None,
            }],
            PlanOptions::default(),
        );
        let mut journal = Journal::open(JobId(3), dir.path()).unwrap();
        journal
            .append(&JournalRecord::JobStarted {
                job_id: JobId(3),
                started_at: Timestamp::EPOCH,
                plan: plan.clone(),
                kind: JobKind::Copy,
            })
            .unwrap();
        journal
            .append(&JournalRecord::Intent {
                step_index: 0,
                step: plan.steps[0].clone(),
                partial_name: None,
            })
            .unwrap();
        journal
            .append(&JournalRecord::Completion {
                step_index: 0,
                outcome: StepOutcome::Succeeded,
            })
            .unwrap();
        journal
            .append(&JournalRecord::JobFinished {
                outcome: JobOutcome::Completed,
                finished_at: Timestamp::EPOCH,
            })
            .unwrap();

        drop(journal);
        let reports = JournalReader::scan(dir.path()).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].job_id, JobId(3));
        // (With what a later job has to know of an old journal's: nothing.)
        assert_eq!(reports[0].plan.steps, plan.steps);
        assert!(!reports[0].plan.drives.is_empty());
        assert!(reports[0].incomplete_steps.is_empty());
        assert!(reports[0].orphaned_partials.is_empty());
        assert_eq!(reports[0].last_outcome, Some(JobOutcome::Completed));
    }

    #[test]
    fn scan_reports_incomplete_steps_and_orphaned_partials_for_a_mid_job_crash() {
        let dir = TempDir::new().unwrap();
        let plan = Plan::new(
            vec![
                Step::CopyFile {
                    source: test_vpath(0),
                    dest: test_vpath(0),
                    size: 5,
                    conflict: None,
                },
                Step::CopyFile {
                    source: test_vpath(1),
                    dest: test_vpath(2),
                    size: 10,
                    conflict: None,
                },
            ],
            PlanOptions::default(),
        );
        let mut journal = Journal::open(JobId(4), dir.path()).unwrap();
        journal
            .append(&JournalRecord::JobStarted {
                job_id: JobId(4),
                started_at: Timestamp::EPOCH,
                plan: plan.clone(),
                kind: JobKind::Copy,
            })
            .unwrap();
        // Step 0: fully completed -- crucially, its own Intent also
        // carried a partial_name (a completed CopyFile still stages
        // through a partial while it's running), which must NOT leak into
        // `orphaned_partials` once the step is known complete.
        journal
            .append(&JournalRecord::Intent {
                step_index: 0,
                step: plan.steps[0].clone(),
                partial_name: Some(".duet-partial-zzz999-dest0".to_string()),
            })
            .unwrap();
        journal
            .append(&JournalRecord::Completion {
                step_index: 0,
                outcome: StepOutcome::Succeeded,
            })
            .unwrap();
        // Step 1: Intent only -- the crash landed mid-copy, with a
        // partial staged.
        journal
            .append(&JournalRecord::Intent {
                step_index: 1,
                step: plan.steps[1].clone(),
                partial_name: Some(".duet-partial-abc123-dest".to_string()),
            })
            .unwrap();
        // No JobFinished -- the job never reached a terminal state.

        drop(journal);
        let reports = JournalReader::scan(dir.path()).unwrap();
        assert_eq!(reports.len(), 1);
        let report = &reports[0];
        assert_eq!(report.incomplete_steps, vec![1]);
        assert_eq!(
            report.orphaned_partials,
            vec![(1, ".duet-partial-abc123-dest".to_string())]
        );
        assert_eq!(report.last_outcome, None);
    }

    /// A job killed after a step was durably recorded as `Skipped` (or
    /// `Failed`) but before `JobFinished` has nothing dangling -- every
    /// `Intent` has its `Completion` -- and must still be offered for
    /// recovery: the report that named the entry died with the process,
    /// and `needs_attention` is what the startup pass filters on. The
    /// data-safety suite reaches this state only with a further step
    /// still owed (see `skip_special_then_symlink` there for why), so the
    /// one-step case is pinned here, without a process to race.
    #[test]
    fn scan_offers_an_unfinished_job_whose_only_step_was_skipped() {
        let dir = TempDir::new().unwrap();
        let plan = Plan::new(
            vec![Step::Skip {
                path: test_vpath(0),
                reason: "special file".to_string(),
            }],
            PlanOptions::default(),
        );
        let mut journal = Journal::open(JobId(9), dir.path()).unwrap();
        journal
            .append(&JournalRecord::JobStarted {
                job_id: JobId(9),
                started_at: Timestamp::EPOCH,
                plan: plan.clone(),
                kind: JobKind::Copy,
            })
            .unwrap();
        journal
            .append(&JournalRecord::Intent {
                step_index: 0,
                step: plan.steps[0].clone(),
                partial_name: None,
            })
            .unwrap();
        journal
            .append(&JournalRecord::Completion {
                step_index: 0,
                outcome: StepOutcome::Skipped {
                    reason: "special file".to_string(),
                },
            })
            .unwrap();
        // No JobFinished.

        drop(journal);
        let reports = JournalReader::scan(dir.path()).unwrap();
        assert_eq!(reports.len(), 1);
        let report = &reports[0];
        assert!(report.incomplete_steps.is_empty());
        assert!(report.orphaned_partials.is_empty());
        assert_eq!(report.unsuccessful_steps, vec![0]);
        assert!(report.was_interrupted());
        assert_eq!(report.remaining_steps(), vec![0]);
        assert!(report.needs_attention());

        // The same journal with `JobFinished`: the job said what it had
        // to say and ended; nothing is owed.
        let mut journal = Journal::open(JobId(9), dir.path()).unwrap();
        journal
            .append(&JournalRecord::JobFinished {
                outcome: JobOutcome::CompletedWithSkips,
                finished_at: Timestamp::EPOCH,
            })
            .unwrap();
        drop(journal);
        let reports = JournalReader::scan(dir.path()).unwrap();
        let report = &reports[0];
        assert!(!report.was_interrupted());
        assert!(report.remaining_steps().is_empty());
        assert!(!report.needs_attention());
    }

    /// T-5.2.5: `JournalRecord::JobStarted`'s new `kind` field must survive
    /// a real serde round-trip, not just compile -- the wire format is
    /// newline-delimited JSON (see the module doc comment's "Wire format"
    /// section), so a field that's present in the Rust struct but silently
    /// dropped or misnamed in the `Serialize`/`Deserialize` derive would
    /// still compile fine and only fail at runtime.
    #[test]
    fn job_started_kind_round_trips_through_serde() {
        let record = JournalRecord::JobStarted {
            job_id: JobId(1),
            started_at: Timestamp::EPOCH,
            plan: Plan::new(Vec::new(), PlanOptions::default()),
            kind: JobKind::Delete { permanent: true },
        };
        let line = serde_json::to_string(&record).unwrap();
        let back: JournalRecord = serde_json::from_str(&line).unwrap();
        match back {
            JournalRecord::JobStarted { kind, .. } => {
                assert_eq!(kind, JobKind::Delete { permanent: true });
            }
            other => panic!("expected JobStarted, got {other:?}"),
        }
    }

    /// A `RecoveryReport` built by a real `JournalReader::scan`/`fold` must
    /// carry the same `kind` its `JobStarted` record was written with --
    /// this is what lets T-5.2.5's startup recovery UI label each
    /// interrupted operation ("2 copies, 1 move") without re-deriving it
    /// from the plan's step shapes.
    #[test]
    fn scan_carries_the_jobs_kind_into_the_recovery_report() {
        let dir = TempDir::new().unwrap();
        let plan = Plan::new(
            vec![Step::CreateDir {
                dest: test_vpath(0),
                mode: None,
            }],
            PlanOptions::default(),
        );
        let mut journal = Journal::open(JobId(5), dir.path()).unwrap();
        journal
            .append(&JournalRecord::JobStarted {
                job_id: JobId(5),
                started_at: Timestamp::EPOCH,
                plan: plan.clone(),
                kind: JobKind::Move,
            })
            .unwrap();
        // A dangling Intent -- otherwise irrelevant to this test, just
        // needed to keep the journal a realistic mid-job shape.
        journal
            .append(&JournalRecord::Intent {
                step_index: 0,
                step: plan.steps[0].clone(),
                partial_name: None,
            })
            .unwrap();

        drop(journal);
        let reports = JournalReader::scan(dir.path()).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].kind, JobKind::Move);
    }

    /// `Journal::resolve` must not just return `Ok(())` -- it must actually
    /// close the loop: after resolving, re-scanning the exact same
    /// `state_dir` must show the job as fully accounted for (no more
    /// incomplete steps) and terminally `Cancelled`, proving the appended
    /// `Completion`/`JobFinished` records are both durable and correctly
    /// paired by a fresh `JournalReader::fold`, not just self-consistent
    /// from `resolve`'s own point of view.
    #[test]
    fn resolve_closes_out_a_dangling_job_so_a_rescan_shows_it_fully_accounted_for() {
        let dir = TempDir::new().unwrap();
        let plan = Plan::new(
            vec![
                Step::CreateDir {
                    dest: test_vpath(0),
                    mode: None,
                },
                Step::CreateDir {
                    dest: test_vpath(1),
                    mode: None,
                },
            ],
            PlanOptions::default(),
        );
        let job_id = JobId(6);
        let mut journal = Journal::open(job_id, dir.path()).unwrap();
        journal
            .append(&JournalRecord::JobStarted {
                job_id,
                started_at: Timestamp::EPOCH,
                plan: plan.clone(),
                kind: JobKind::CreateDir,
            })
            .unwrap();
        // Step 0: genuinely completed.
        journal
            .append(&JournalRecord::Intent {
                step_index: 0,
                step: plan.steps[0].clone(),
                partial_name: None,
            })
            .unwrap();
        journal
            .append(&JournalRecord::Completion {
                step_index: 0,
                outcome: StepOutcome::Succeeded,
            })
            .unwrap();
        // Step 1: Intent only -- the one genuinely dangling step.
        journal
            .append(&JournalRecord::Intent {
                step_index: 1,
                step: plan.steps[1].clone(),
                partial_name: None,
            })
            .unwrap();

        drop(journal);
        let reports_before = JournalReader::scan(dir.path()).unwrap();
        assert_eq!(reports_before.len(), 1);
        assert_eq!(reports_before[0].incomplete_steps, vec![1]);
        assert_eq!(reports_before[0].last_outcome, None);

        let journal = Journal::open(job_id, dir.path()).unwrap();
        journal.resolve(&reports_before[0], "test reason").unwrap();

        let reports_after = JournalReader::scan(dir.path()).unwrap();
        assert_eq!(reports_after.len(), 1);
        assert!(
            reports_after[0].incomplete_steps.is_empty(),
            "resolve must leave no incomplete steps behind on a fresh rescan"
        );
        assert_eq!(reports_after[0].last_outcome, Some(JobOutcome::Cancelled));
    }

    /// Group commit (2026-09-06): a batch is one `write` + one `fsync`, and
    /// every record in it is recovered, in order, exactly as if appended
    /// one at a time.
    #[test]
    fn append_batch_records_are_all_recovered_in_order() {
        let dir = TempDir::new().unwrap();
        let mut journal = Journal::open(JobId(3), dir.path()).unwrap();
        let mut batch = vec![JournalRecord::JobStarted {
            job_id: JobId(3),
            started_at: Timestamp::EPOCH,
            plan: Plan::new(Vec::new(), PlanOptions::default()),
            kind: JobKind::Copy,
        }];
        for i in 0..200u32 {
            batch.push(JournalRecord::Intent {
                step_index: i,
                step: Step::CreateDir {
                    dest: test_vpath(i),
                    mode: None,
                },
                partial_name: None,
            });
        }
        // Complete all but the last three, in a second batch.
        journal.append_batch(&batch).unwrap();
        let completions: Vec<JournalRecord> = (0..197u32)
            .map(|i| JournalRecord::Completion {
                step_index: i,
                outcome: StepOutcome::Succeeded,
            })
            .collect();
        journal.append_batch(&completions).unwrap();

        drop(journal);
        let reports = JournalReader::scan(dir.path()).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].incomplete_steps, vec![197, 198, 199]);
        assert_eq!(reports[0].last_outcome, None);
    }

    /// The batch crash artifact: a power loss mid-writeback can leave a
    /// *prefix* of the last batch ending in one or more unparseable lines.
    /// Everything before the first bad line is recovered; the bad tail is
    /// dropped, not treated as corruption.
    #[test]
    fn scan_drops_a_multi_line_torn_tail() {
        let dir = TempDir::new().unwrap();
        let mut journal = Journal::open(JobId(4), dir.path()).unwrap();
        journal
            .append_batch(&[
                JournalRecord::JobStarted {
                    job_id: JobId(4),
                    started_at: Timestamp::EPOCH,
                    plan: Plan::new(Vec::new(), PlanOptions::default()),
                    kind: JobKind::Copy,
                },
                JournalRecord::Intent {
                    step_index: 0,
                    step: Step::CreateDir {
                        dest: test_vpath(0),
                        mode: None,
                    },
                    partial_name: None,
                },
            ])
            .unwrap();
        let path = journal.path().to_path_buf();
        drop(journal);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{\"Completion\":{\"step_in\n\0\0\0\0\n{\"Intent\":{\"ste")
            .unwrap();
        file.sync_all().unwrap();

        let reports = JournalReader::scan(dir.path()).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(
            reports[0].incomplete_steps,
            vec![0],
            "the intact prefix is recovered; the torn tail counts for nothing"
        );
    }

    /// What is never tolerated: an unparseable line *followed by a valid
    /// record*. An append-only file cannot produce that shape by crashing,
    /// so it is real corruption and a hard error, exactly as before batching.
    #[test]
    fn scan_rejects_garbage_followed_by_a_valid_record() {
        let dir = TempDir::new().unwrap();
        let mut journal = Journal::open(JobId(5), dir.path()).unwrap();
        journal
            .append(&JournalRecord::JobStarted {
                job_id: JobId(5),
                started_at: Timestamp::EPOCH,
                plan: Plan::new(Vec::new(), PlanOptions::default()),
                kind: JobKind::Copy,
            })
            .unwrap();
        let path = journal.path().to_path_buf();
        {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(b"not json at all\n").unwrap();
            file.sync_all().unwrap();
        }
        journal
            .append(&JournalRecord::Completion {
                step_index: 0,
                outcome: StepOutcome::Succeeded,
            })
            .unwrap();
        drop(journal);

        let err = JournalReader::scan(dir.path()).unwrap_err();
        assert!(
            err.to_string().contains("followed by a valid one"),
            "unexpected error: {err}"
        );
    }

    /// What a power cut leaves at the end need not be text.
    #[test]
    fn a_tail_that_is_no_text_is_read_past_and_cut_off() {
        for tail in [
            &b"\xff\xfe\x80"[..],
            b"\0\0\0\0",
            b"{\"Intent\xff\n\xc3\n\0",
        ] {
            let dir = TempDir::new().unwrap();
            let mut journal = Journal::open(JobId(1), dir.path()).unwrap();
            journal.append(&started(1)).unwrap();
            let path = journal.path().to_path_buf();
            let mut text = std::fs::read(&path).unwrap();
            text.extend_from_slice(tail);
            std::fs::write(&path, text).unwrap();
            drop(journal);

            let report = JournalReader::scan(dir.path()).unwrap().remove(0);
            assert!(report.was_interrupted(), "{tail:?}");
            let journal = Journal::open(JobId(1), dir.path()).unwrap();
            journal.resolve(&report, "resumed").unwrap();
            let report = JournalReader::scan(dir.path()).unwrap().remove(0);
            assert_eq!(report.last_outcome, Some(JobOutcome::Cancelled));
        }
    }

    /// A copy of a journal, under whatever name, is not a second job, and does
    /// not bring one back that was closed.
    #[test]
    fn a_copy_of_a_journal_is_no_journal() {
        for name in [
            "1 (copy).journal",
            "0.journal",
            "77.journal",
            "01.journal",
            "+1.journal",
        ] {
            let dir = TempDir::new().unwrap();
            let mut journal = Journal::open(JobId(1), dir.path()).unwrap();
            let mut plan = Plan::new(Vec::new(), PlanOptions::default());
            plan.steps.push(Step::Skip {
                path: test_vpath(1),
                reason: String::new(),
            });
            let record = JournalRecord::JobStarted {
                job_id: JobId(1),
                started_at: Timestamp::EPOCH,
                plan,
                kind: JobKind::Copy,
            };
            journal.append(&record).unwrap();
            std::fs::copy(journal.path(), dir.path().join("jobs").join(name)).unwrap();
            drop(journal);
            let scanned = JournalReader::scan_each(dir.path()).unwrap();
            assert_eq!(scanned.reports.len(), 1, "{name}");
            assert!(scanned.unreadable.is_empty(), "{name}");
            let taken = Interrupted::take(JobId(1), dir.path()).unwrap();
            taken.resolve("discarded").unwrap();
            let again = Interrupted::take(JobId(1), dir.path());
            assert!(matches!(again, Err(NotTaken::Closed)), "{name}: {again:?}");
            let scanned = JournalReader::scan_each(dir.path()).unwrap();
            assert!(!scanned.reports[0].needs_attention(), "{name}");
        }
    }

    /// Opening a pipe would wait until somebody writes to it.
    #[test]
    fn what_is_not_a_regular_file_is_no_journal() {
        let dir = TempDir::new().unwrap();
        let mut journal = Journal::open(JobId(1), dir.path()).unwrap();
        journal.append(&started(1)).unwrap();
        let named = |name: &str| dir.path().join("jobs").join(name);
        std::fs::create_dir(named("folder.journal")).unwrap();
        std::os::unix::fs::symlink(journal.path(), named("link.journal")).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            named("pipe.journal"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let state = dir.path().to_path_buf();
        drop(journal);
        std::thread::spawn(move || drop(tx.send(JournalReader::scan_each(&state))));
        let scanned = rx.recv_timeout(Duration::from_secs(20));
        let scanned = scanned.expect("it does not wait for the pipe").unwrap();
        assert_eq!(scanned.reports.len(), 1);
        assert!(scanned.unreadable.is_empty(), "{:?}", scanned.unreadable);
    }

    /// A failed drive is noted in a journal that is there, and makes none.
    #[test]
    fn a_failed_drive_is_noted_only_in_a_journal_that_is_there() {
        let dir = TempDir::new().unwrap();
        let mount = crate::drives::Mount {
            dev: Some(1),
            ids: vec![2],
            boot: "another".to_string(),
        };
        let note = |job| Journal::drive_failed(JobId(job), dir.path(), mount.clone());
        note(1).unwrap_err();
        assert!(!dir.path().join("jobs").exists());
        let mut journal = Journal::open(JobId(1), dir.path()).unwrap();
        journal.append(&started(1)).unwrap();
        drop(journal);
        note(1).unwrap();
        let report = JournalReader::scan(dir.path()).unwrap().remove(0);
        assert_eq!(report.plan.drives.failed, [mount]);
    }

    /// A job that has ended lets its journal go; what comes late is still
    /// written, unless someone else has the journal by then, and never into
    /// what that one is writing.
    #[test]
    fn a_late_record_waits_for_its_turn() {
        let dir = TempDir::new().unwrap();
        let mut journal = Journal::open(JobId(1), dir.path()).unwrap();
        journal.append(&started(1)).unwrap();
        Journal::open(JobId(1), dir.path()).unwrap_err();
        journal.let_go();
        let mut other = Journal::open(JobId(1), dir.path()).unwrap();
        let refused = journal.note(&[finished()]).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Retryable, "{refused}");
        other.file.write_all(b"{\"half").unwrap();
        drop(other);
        journal.note(&[finished()]).unwrap();
        // Dropped, it gives back nothing that is someone else's.
        let other = Journal::open(JobId(1), dir.path()).unwrap();
        drop(journal);
        Journal::open(JobId(1), dir.path()).unwrap_err();
        drop(other);
        let report = JournalReader::scan(dir.path()).unwrap().remove(0);
        assert_eq!(report.last_outcome, Some(JobOutcome::Cancelled));
    }

    /// The log is kept, and read by others when something is wrong: names of
    /// files, which an archive may keep secret, are not in it.
    #[test]
    fn a_record_that_cannot_be_written_is_logged_without_its_content() {
        #[derive(Clone, Default)]
        struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = TempDir::new().unwrap();
        let mut journal = Journal::open(JobId(1), dir.path()).unwrap();
        journal.append(&started(1)).unwrap();
        journal.let_go();
        let _other = Journal::open(JobId(1), dir.path()).unwrap();
        let log = Log::default();
        let sink = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        let landed = JournalRecord::Landed {
            step_index: 0,
            dest: "file:///home/a-secret-name".parse().unwrap(),
        };
        tracing::subscriber::with_default(subscriber, || {
            journal.note(&[landed, finished()]).unwrap_err();
        });
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("Landed, JobFinished"), "{log}");
        assert!(!log.contains("secret"), "{log}");
    }

    #[test]
    fn what_a_job_goes_on_with_is_read_from_a_journal_of_a_newer_version() {
        let started = |rest: &str| format!("{{\"JobStarted\":{{\"plan\":{{{rest}}},\"new\":1}}}}");
        let later = started("\"goes_on_with\":7,\"steps\":\"another kind\"");
        for (contents, expected) in [
            (String::new(), Of::New),
            (later.clone(), Of::Later(JobId(7))),
            (format!("{later}\n{{\"New\":1}}\n"), Of::Later(JobId(7))),
            (format!("{later}\n{{\"Tor"), Of::Later(JobId(7))),
            (started(""), Of::New),
            (started("\"goes_on_with\":null"), Of::New),
            (started("\"goes_on_with\":[7]"), Of::Unknown),
            (
                "{\"JobStarted\":{\"plan\":\"7\",\"new\":1}}".to_string(),
                Of::Unknown,
            ),
            ("{\"JobStarted\":{\"plan\":7,\"ne".to_string(), Of::New),
            // Cut off while it was written: it did nothing yet.
            (later[..later.len() - 9].to_string(), Of::New),
            (format!("{}\n{later}", &later[..20]), Of::Unknown),
            ("{\"Began\":{\"goes_on_with\":7}}".to_string(), Of::Unknown),
            (
                "{\"JobStarted\":{\"goes_on_with\":7}}".to_string(),
                Of::Unknown,
            ),
        ] {
            assert_eq!(Of::read(contents.as_bytes()), expected, "{contents}");
        }
        // What a power cut leaves in the middle need not be text.
        let mut mixed = later.into_bytes();
        let at = mixed.iter().position(|byte| *byte == b'k').unwrap();
        mixed[at] = 0xff;
        assert_eq!(Of::read(&mixed), Of::New);
        let mut plan = Plan::new(Vec::new(), PlanOptions::default());
        plan.goes_on_with = Some(JobId(3));
        let record = JournalRecord::JobStarted {
            job_id: JobId(4),
            started_at: Timestamp::EPOCH,
            plan,
            kind: JobKind::Move,
        };
        let own = serde_json::to_vec(&record).unwrap();
        assert_eq!(Of::read(&own), Of::Later(JobId(3)));
    }

    /// Whoever looks into a journal that was made just now has it for a moment:
    /// the job waits, and does not write beside it.
    #[test]
    fn a_new_journal_that_somebody_looks_into_is_waited_for() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("jobs/1.journal");
        let done = std::sync::atomic::AtomicBool::new(false);
        let done = &done;
        std::thread::scope(|threads| {
            for _ in 0..2 {
                threads.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::SeqCst) {
                        if let Ok(file) = std::fs::File::options().append(true).open(&path) {
                            let held = lock::take(&file).unwrap();
                            std::thread::yield_now();
                            if held == Lock::Taken {
                                lock::give_back(&file);
                            }
                        }
                    }
                });
            }
            for _ in 0..300 {
                let journal = Journal::create(JobId(1), dir.path()).unwrap();
                let other = std::fs::File::options().append(true).open(&path).unwrap();
                let held = lock::take(&other).unwrap();
                std::fs::remove_file(&path).unwrap();
                if held != Lock::Held {
                    done.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                assert_eq!(held, Lock::Held);
                drop(journal);
            }
            done.store(true, std::sync::atomic::Ordering::SeqCst);
        });
    }

    /// A job that begins between the question whether its journal is held and the
    /// reading runs, and is not offered.
    #[test]
    fn a_job_that_begins_while_the_journals_are_read_is_not_offered() {
        let dir = TempDir::new().unwrap();
        Journal::open(JobId(1), dir.path())
            .unwrap()
            .append(&started(1))
            .unwrap();
        let state = dir.path().to_path_buf();
        let held = Arc::new(Mutex::new(None));
        let holds = Arc::clone(&held);
        ASKED.set(Some(Box::new(move |_| {
            *holds.lock().unwrap() = Some(Journal::open(JobId(1), &state).unwrap());
        })));
        let scanned = JournalReader::scan_each(dir.path());
        ASKED.set(None);
        let scanned = scanned.unwrap();
        assert!(scanned.reports.is_empty(), "{:?}", scanned.reports);
        assert_eq!(scanned.running, [dir.path().join("jobs/1.journal")]);
        assert!(held.lock().unwrap().is_some());
    }

    /// What a resume or discard that was given up on still has to say comes when
    /// the job may be somebody else's: it waits for its turn, and holds nothing.
    #[tokio::test]
    async fn a_note_after_a_resume_was_given_up_does_not_hold_the_job() {
        let dir = TempDir::new().unwrap();
        let mut plan = Plan::new(Vec::new(), PlanOptions::default());
        plan.steps.push(Step::Skip {
            path: test_vpath(1),
            reason: String::new(),
        });
        let record = JournalRecord::JobStarted {
            job_id: JobId(1),
            started_at: Timestamp::EPOCH,
            plan,
            kind: JobKind::Copy,
        };
        let mut journal = Journal::open(JobId(1), dir.path()).unwrap();
        journal.append(&record).unwrap();
        drop(journal);
        let taken = Interrupted::take(JobId(1), dir.path()).unwrap();
        let tell = taken.tell_of_drives();
        let mount = |dev| crate::drives::Mount {
            dev: Some(dev),
            ids: vec![dev],
            boot: "another".to_string(),
        };
        // The journal is written elsewhere than where the job runs.
        let held = taken.journal.lock().unwrap();
        let mut told = tell(mount(1));
        assert!(futures_util::FutureExt::now_or_never(&mut told).is_none());
        drop(held);
        assert!(told.await);
        assert!(matches!(
            Interrupted::take(JobId(1), dir.path()),
            Err(NotTaken::InUse)
        ));
        drop(taken);
        let next = Interrupted::take(JobId(1), dir.path()).unwrap();
        assert!(!tell(mount(2)).await, "it is the next one's");
        drop(next);
        assert!(tell(mount(3)).await);
        // And it is free again.
        let next = Interrupted::take(JobId(1), dir.path()).unwrap();
        let failed = &next.report().plan.drives.failed;
        assert_eq!(*failed, [mount(1), mount(3)]);
    }

    /// A new job never writes into another one's journal.
    #[test]
    fn a_new_journal_takes_the_next_free_number() {
        let dir = TempDir::new().unwrap();
        let text = |id: u64| dir.path().join("jobs").join(format!("{id}.journal"));
        for (asked, got) in [(5, 5), (7, 7), (5, 6), (5, 8), (9, 9)] {
            let journal = Journal::create(JobId(asked), dir.path()).unwrap();
            assert_eq!(journal.job_id(), JobId(got));
            assert_eq!(journal.path(), text(got));
            assert_eq!(std::fs::read(text(got)).unwrap(), b"");
            std::fs::write(text(got), format!("{got}")).unwrap();
        }
        assert_eq!(std::fs::read(text(5)).unwrap(), b"5");
    }

    #[test]
    fn after_the_last_number_there_is_none_for_a_new_journal() {
        let dir = TempDir::new().unwrap();
        let last = Journal::create(JobId(u64::MAX), dir.path()).unwrap();
        assert_eq!(last.job_id(), JobId(u64::MAX));
        Journal::create(JobId(u64::MAX), dir.path()).unwrap_err();
    }

    /// Nor into one that somebody has written into since it was made.
    #[test]
    fn a_new_journal_that_is_not_empty_any_more_is_left() {
        let dir = TempDir::new().unwrap();
        ASKED.set(Some(Box::new(|path| {
            if path.ends_with("5.journal") {
                std::fs::write(path, b"{\"half a rec").unwrap();
            }
        })));
        let journal = Journal::create(JobId(5), dir.path());
        ASKED.set(None);
        let mut journal = journal.unwrap();
        assert_eq!(journal.job_id(), JobId(6));
        journal.append(&started(6)).unwrap();
        drop(journal);
        let reports = JournalReader::scan(dir.path()).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].job_id, JobId(6));
        let other = std::fs::read(dir.path().join("jobs/5.journal")).unwrap();
        assert_eq!(other, b"{\"half a rec");
    }

    /// One journal nobody can read hides none of the others; and it is not
    /// written to, nor cut, nor taken for finished.
    #[test]
    fn an_unreadable_journal_is_reported_and_left_and_the_others_are_read() {
        let dir = TempDir::new().unwrap();
        for job in 1..=4 {
            let mut journal = Journal::open(JobId(job), dir.path()).unwrap();
            journal.append(&started(job)).unwrap();
        }
        let path = |job: u64| dir.path().join(format!("jobs/{job}.journal"));
        let add = |job, bytes: &[u8]| {
            let file = std::fs::OpenOptions::new().append(true).open(path(job));
            file.unwrap().write_all(bytes).unwrap();
        };
        let whole = serde_json::to_string(&finished()).unwrap();
        add(2, format!("garbage\n{whole}\n").as_bytes());
        // The last line of a newer Duet's: no crash leaves a whole one.
        add(3, b"{\"RecordOfTomorrow\":{\"step_index\":0}}\n");
        add(4, format!("\n{whole}\n").as_bytes());
        let mut text = std::fs::read(path(4)).unwrap();
        text.splice(0..0, *b"\xff\xfe\n");
        std::fs::write(path(4), text).unwrap();
        let before = [2, 3, 4].map(|job| std::fs::read(path(job)).unwrap());

        let scanned = JournalReader::scan_each(dir.path()).unwrap();
        assert_eq!(scanned.reports.len(), 1);
        assert_eq!(scanned.reports[0].job_id, JobId(1));
        let mut named: Vec<_> = scanned.unreadable.iter().map(|(path, _)| path).collect();
        named.sort();
        assert_eq!(named, [&path(2), &path(3), &path(4)]);
        JournalReader::scan(dir.path()).unwrap_err();
        let refused = Journal::open(JobId(3), dir.path()).unwrap_err();
        assert!(refused.to_string().contains("newer"), "{refused}");
        assert_eq!(
            before,
            [2, 3, 4].map(|job| std::fs::read(path(job)).unwrap())
        );
    }

    #[test]
    fn scan_treats_a_truncated_trailing_record_as_absent_not_an_error() {
        let dir = TempDir::new().unwrap();
        let job_id = JobId(7);
        {
            let mut journal = Journal::open(job_id, dir.path()).unwrap();
            journal
                .append(&JournalRecord::JobStarted {
                    job_id,
                    started_at: Timestamp::EPOCH,
                    plan: Plan::new(
                        vec![Step::CreateDir {
                            dest: test_vpath(0),
                            mode: None,
                        }],
                        PlanOptions::default(),
                    ),
                    kind: JobKind::Copy,
                })
                .unwrap();
            journal
                .append(&JournalRecord::Intent {
                    step_index: 0,
                    step: Step::CreateDir {
                        dest: test_vpath(0),
                        mode: None,
                    },
                    partial_name: None,
                })
                .unwrap();
        }

        // Simulate a SIGKILL landing mid-`write()` of a third record:
        // append half of a well-formed Completion record's bytes, with no
        // trailing newline -- exactly what an interrupted `write()` leaves
        // behind (see the module doc comment's "Wire format" section for
        // why a torn record can only ever be the last one).
        let completion = JournalRecord::Completion {
            step_index: 0,
            outcome: StepOutcome::Succeeded,
        };
        let full_line = serde_json::to_string(&completion).unwrap();
        let torn = &full_line[..full_line.len() / 2];
        let path = dir
            .path()
            .join("jobs")
            .join(format!("{}.journal", job_id.0));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(torn.as_bytes()).unwrap();
        file.sync_all().unwrap();

        let reports = JournalReader::scan(dir.path()).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(
            reports[0].incomplete_steps,
            vec![0],
            "the torn Completion must not count -- step 0 must still read as incomplete"
        );
    }

    /// Real, not simulated: forks this test binary as a child process that
    /// writes real `Intent` records through [`Journal::append`] (with a
    /// real `fsync` per call) in a tight loop, sends it a genuine
    /// `SIGKILL` after a short delay, then confirms [`JournalReader::scan`]
    /// recovers a well-formed [`RecoveryReport`] from whatever the child
    /// got through before it died.
    ///
    /// The child writes a huge number of `Intent`-only records (no
    /// `Completion`s at all) before it could plausibly finish, rather than
    /// interleaved `Intent`+`Completion` pairs -- that makes the outcome
    /// deterministic: the kill is guaranteed to land during the
    /// intents-only phase, so `incomplete_steps` is guaranteed non-empty
    /// regardless of how many records actually got through before death,
    /// rather than being sensitive to exactly which of a pair survived.
    ///
    /// Re-execs the test binary itself (`std::env::current_exe()`) filtered
    /// to just this one test, rather than pulling in a process-forking
    /// crate — a plain `std::process::Command`/`Child::kill()` (which sends
    /// a real `SIGKILL` on Unix) is all this needs. Fragile in one specific
    /// way: `CHILD_TEST_NAME` below must be kept in sync with this
    /// function's own fully-qualified name if it's ever renamed.
    #[test]
    fn real_sigkill_produces_a_journal_scan_can_recover() {
        const CHILD_DIR_ENV: &str = "DUET_JOURNAL_CRASH_CHILD_DIR";
        const CHILD_TEST_NAME: &str =
            "journal::tests::real_sigkill_produces_a_journal_scan_can_recover";

        if let Ok(dir) = std::env::var(CHILD_DIR_ENV) {
            // Child branch: write as fast as possible until SIGKILLed.
            // The loop bound (10 million) is chosen only to be "clearly
            // unreachable within the parent's kill delay below" -- since
            // the process is killed long before it could finish, the bound
            // itself costs nothing in wall-clock time.
            let mut journal = Journal::open(JobId(99), Path::new(&dir)).unwrap();
            journal
                .append(&JournalRecord::JobStarted {
                    job_id: JobId(99),
                    started_at: Timestamp::EPOCH,
                    plan: Plan::new(Vec::new(), PlanOptions::default()),
                    kind: JobKind::Copy,
                })
                .unwrap();
            for step_index in 0..10_000_000u32 {
                journal
                    .append(&JournalRecord::Intent {
                        step_index,
                        step: Step::CreateDir {
                            dest: test_vpath(step_index),
                            mode: None,
                        },
                        partial_name: None,
                    })
                    .unwrap();
            }
            return;
        }

        // Parent branch.
        let dir = TempDir::new().unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(&exe)
            .args([CHILD_TEST_NAME, "--exact", "--nocapture"])
            .env(CHILD_DIR_ENV, dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("failed to spawn crash-test child");

        // Kill only once the child has demonstrably written *something*:
        // a fixed delay is a race against process start-up plus one
        // fsync per record, which on a CI runner's ext4 root disk can
        // exceed 30ms before the first Intent lands (observed 2026-09-04:
        // an empty journal, `reports.len() == 0`). Waiting for the file
        // to pass a few KiB guarantees the kill hits the intents-only
        // phase -- 10 million records lie ahead of it -- on any machine.
        let journal_path = dir.path().join("jobs").join("99.journal");
        let wait_start = Instant::now();
        while std::fs::metadata(&journal_path).map_or(0, |m| m.len()) < 4096 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(10),
                "the crash-test child wrote fewer than 4 KiB of journal in 10s"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        child
            .kill()
            .expect("failed to SIGKILL the crash-test child");
        let status = child.wait().expect("failed to reap the crash-test child");
        assert!(
            !status.success(),
            "child should have been killed, not exited normally -- \
             the kill delay may need to be shortened for this machine"
        );

        let reports =
            JournalReader::scan(dir.path()).expect("scan must succeed on a SIGKILLed journal");
        assert_eq!(reports.len(), 1);
        let report = &reports[0];
        assert_eq!(report.job_id, JobId(99));
        assert!(
            !report.incomplete_steps.is_empty(),
            "the intents-only phase should have been interrupted mid-flight, \
             leaving at least one Intent with no Completion"
        );
        assert!(report.orphaned_partials.is_empty());
        assert_eq!(report.last_outcome, None);
    }
}
