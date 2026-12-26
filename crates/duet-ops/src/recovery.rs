// SPDX-License-Identifier: MIT
//! T-5.2.5's "finish what an interrupted job was doing, or clean up after
//! it" planner: rebuild a [`Plan`] from a [`RecoveryReport`]'s dangling
//! steps, and locate an orphaned partial file's real on-disk path so a
//! "discard" action can actually delete it.
//!
//! # Why this mirrors [`crate::rerun`] so closely
//!
//! `rerun::plan_from_report` (T-5.2.4, "re-run the failed/skipped items of
//! a *finished* job") and [`plan_from_recovery`] (T-5.2.5, "resume the
//! remaining steps of a job a crash *interrupted*") are the same
//! transformation -- "keep only these step indices out of the original
//! plan, remapping `depends_on` onto the smaller list" -- applied to two
//! different sources of "which indices." A finished job's `JobReport`
//! names them via `errors`/`skipped`; a crash-recovered `RecoveryReport`
//! names them via `incomplete_steps` (every `Intent` that never got a
//! matching `Completion` -- see [`crate::journal`]'s module doc comment).
//! [`rerun::rebuild_subset`] is the one place that actual remap logic
//! lives; this module is a thin wrapper over it, not a second
//! implementation that could drift from the first.
//!
//! # Why `orphaned_partial_path` lives here, not in `executor.rs`
//!
//! The `.duet-partial-<rand>-<name>` sibling path a `CopyFile`/`Reflink`
//! step stages through is derived once, at execution time, by
//! `executor.rs`'s own `copy_file_step`. Recovery needs to derive that
//! *same* path again, after the fact, purely from a `RecoveryReport`'s
//! already-durable `plan` and `orphaned_partials` -- no live `FileSystem`,
//! no re-running any step. That is a planning-time concern (turning
//! recorded intent into a path a caller can act on), not an execution-time
//! one, which is why it sits alongside [`plan_from_recovery`] here rather
//! than as a second copy bolted onto `executor.rs`.

//!
//! # Resuming is more than "redo the dangling intents" (T-10.2.1)
//!
//! [`plan_from_recovery`] is the mechanical subset rebuild. On its own it
//! is not a safe resume, for four reasons the data-safety suite turned
//! from theory into failing tests; [`Interrupted::prepare_resume`] is the entry point
//! that handles all four and is what a caller should use:
//!
//! 1. **A dangling intent does not mean the step did not happen.** The
//!    crash window between a step's side effect and its `Completion`
//!    reaching the disk is real for every kind (`docs/crash-safety.md`,
//!    the "after ..., before `Completion` fsync'd" rows). Redoing a rename
//!    whose source is already at the destination fails with a phantom
//!    "not found"; redoing a `WriteTrashInfo` collides with the sidecar it
//!    already wrote and blocks the move gated on it. [`Interrupted::prepare_resume`]
//!    looks at the filesystem and drops the steps that have demonstrably
//!    taken effect.
//! 2. **A dependency with a `Completion` is not a dependency that
//!    succeeded.** `rebuild_subset` clears a `depends_on` that points
//!    outside the redo set, which is right when that step succeeded and
//!    catastrophically wrong when its durable outcome is `Failed` or
//!    `Skipped`: the cross-device move whose copy failed, then crashed
//!    after journaling the source `Remove`'s intent, would resume into an
//!    ungated delete of the only copy. [`Interrupted::prepare_resume`] pulls such
//!    dependencies back into the redo set so the gate is re-evaluated.
//! 3. **The dangling intents are not the remaining work.** A job killed
//!    at file 300 of 10 000 has a window of dangling intents and nine
//!    thousand steps with no record at all. Resuming only the former
//!    finishes a few dozen files and reports the job done.
//!    [`Interrupted::prepare_resume`] resumes [`RecoveryReport::remaining_steps`].
//! 4. **The orphaned partials are superseded, not continued.** A resumed
//!    copy stages through a fresh `.duet-partial-*` name; the interrupted
//!    one's file would otherwise stay behind forever, since the journal
//!    that names it is closed out by the resume. [`Interrupted::prepare_resume`]
//!    removes them first, through the same [`Interrupted::discard_orphaned_partials`]
//!    the "discard" action uses.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use duet_types::{ErrorKind, Result, VPath, VfsError};
use duet_vfs::local::NeverKnownAgain;
use duet_vfs::{FileSystem, ListOpts, RemoveKind};
use futures_util::StreamExt;
#[cfg(any(test, feature = "failpoints"))]
use futures_util::future::BoxFuture;
use tokio::io::AsyncReadExt;

use crate::anchor::AnchorRole;
use crate::conflict::ConflictPolicy;
use crate::destination::file_in_the_way;
use crate::drives::cut::{self, CutDrive, Unchecked};
use crate::drives::held::Known;
use crate::drives::{Patience, Watched};
use crate::executor::sources::{Asked, Look, Looks};
use crate::job::JobKind;
#[cfg(any(test, feature = "failpoints"))]
use crate::journal::Journal;
use crate::journal::{Interrupted, RecoveryReport};
use crate::plan::Plan;
use crate::planner::{Passwords, left_out};
use crate::step::{Step, StepKind};

mod archives;

pub use archives::pin_archives;

/// Builds the "finish what was interrupted" plan for a `RecoveryReport`:
/// every step named by `report.incomplete_steps`, cloned out of
/// `report.plan` in ascending order, with `depends_on` remapped exactly as
/// [`crate::rerun::rebuild_subset`] documents (this *is* that same
/// transformation, applied to a crash-recovered redo set instead of a
/// re-run-failed one).
///
/// An empty `incomplete_steps` produces a valid, empty-steps `Plan` --
/// callers should not call this for a report with nothing incomplete
/// (`report.incomplete_steps.is_empty() && report.orphaned_partials.
/// is_empty()` means there's nothing to resume, only maybe partials to
/// discard), but it's a safe no-op rather than a panic if they do.
pub fn plan_from_recovery(report: &RecoveryReport) -> Plan {
    let redo: std::collections::BTreeSet<u32> = report.incomplete_steps.iter().copied().collect();
    crate::rerun::rebuild_subset(&report.plan, redo, &[])
}

/// What [`prepare_resume`] decided about an interrupted job.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumePlan {
    /// The steps that still have to run, as a self-contained plan
    /// (`depends_on` remapped onto it). Empty when every dangling step
    /// turned out to have taken effect already -- there is then nothing to
    /// enqueue, only the old journal to close out.
    pub plan: Plan,
    /// Original step indices `plan` was built from, ascending and in
    /// `plan`'s order. `plan` has more: a `Verify` before each removal whose
    /// copy is not made again, and at the end `Skip`s that report a file left
    /// behind ([`discard_orphaned_partials`]).
    pub redo: Vec<u32>,
    /// Dangling steps found to have already taken effect on disk, and so
    /// left out of `plan`. Ascending.
    pub already_applied: Vec<u32>,
}

/// Why [`prepare_resume`] decided nothing.
#[derive(Debug)]
pub enum ResumeError {
    /// A folder the job writes into, or every folder its sources are in, is
    /// missing, unreadable or not the one it was (the drive is not mounted,
    /// say, or another one is): every finished copy would look lost. Nothing
    /// was touched.
    Away {
        role: AnchorRole,
        error: Box<VfsError>,
    },
    /// Such a folder is on a FAT or exFAT drive that was taken out or mounted
    /// again since: nothing there will ever say that it is the one it was, so
    /// the job can only be discarded. Nothing was touched.
    NeverAgain {
        role: AnchorRole,
        error: Box<VfsError>,
    },
    /// An archive that the rest of the job is to be read from is another one by now
    /// (it was changed or replaced), or is `gone`: deleted, moved, or on a drive
    /// that is not connected. Nothing was touched.
    Archive { archive: VPath, gone: bool },
    /// Such an archive cannot be opened or listed. Nothing was touched.
    Unopened {
        archive: VPath,
        error: Box<VfsError>,
    },
    /// An orphaned partial could not be removed
    /// ([`discard_orphaned_partials`]). No step was run.
    Partial(Box<VfsError>),
    /// A folder in which an unfinished rename may have left a file under a
    /// private name could not be listed. No step was run.
    Unseen { folder: VPath, error: Box<VfsError> },
    /// The job writes to these drives, was cut off from them or another one was,
    /// and nobody has checked them since ([`crate::drives_checked`]). Nothing was
    /// touched.
    Unchecked(Vec<CutDrive>),
    /// Whether there are such drives cannot be read. Nothing was touched.
    Unread(Box<VfsError>),
}

impl ResumeError {
    /// `error`: why the folder in this role is not to be used.
    fn of(role: AnchorRole, error: Box<VfsError>) -> ResumeError {
        use std::error::Error;
        match error.source() {
            Some(why) if why.is::<NeverKnownAgain>() => ResumeError::NeverAgain { role, error },
            _ => ResumeError::Away { role, error },
        }
    }
}

impl std::fmt::Display for ResumeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResumeError::Away { error, .. }
            | ResumeError::NeverAgain { error, .. }
            | ResumeError::Partial(error)
            | ResumeError::Unread(error)
            | ResumeError::Unopened { error, .. }
            | ResumeError::Unseen { error, .. } => error.fmt(f),
            ResumeError::Unchecked(drives) => {
                f.write_str("an earlier job was cut off from a drive it writes to:")?;
                let mut drives = drives.iter();
                drives.try_for_each(|drive| write!(f, " {}", drive.at().inner().as_str()))
            }
            ResumeError::Archive {
                archive,
                gone: true,
            } => write!(f, "{archive} is not there"),
            ResumeError::Archive { archive, .. } => {
                write!(f, "{archive} is not the archive the job was copying from")
            }
        }
    }
}

impl std::error::Error for ResumeError {}

/// [`Interrupted::prepare_resume`] for a report a test made up: nobody is kept
/// from the journal, which is under `state_dir` if there is one.
#[cfg(any(test, feature = "failpoints"))]
pub async fn prepare_resume(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
    state_dir: &Path,
) -> std::result::Result<ResumePlan, ResumeError> {
    let fs = watched(fs, report, tell(report, state_dir));
    decide(&fs, report, state_dir, cut::at_its_place()).await
}

impl Interrupted {
    /// Turns a crash-recovered [`RecoveryReport`] into the plan that finishes
    /// the job, doing the three things the module doc comment's "Resuming is
    /// more than..." section lists: removes the orphaned partials, drops the
    /// dangling steps whose effect is already on disk, and re-gates anything
    /// that depended on a step the journal records as failed or skipped.
    ///
    /// This touches the filesystem (it removes the orphaned partials and
    /// `stat`s/reads the paths the dangling steps name), so it runs wherever
    /// the executor would -- never on a UI thread.
    ///
    /// `fs` has the archives the job reads from pinned ([`Self::pin`]), and is what
    /// the resumed job is to run on.
    ///
    /// The caller still owns what comes after it: enqueueing
    /// [`ResumePlan::plan`] as a fresh job, which closes the interrupted one's
    /// journal once it has one of its own
    /// ([`crate::QueueManager::enqueue_resumed`]), or, if it has no steps,
    /// [`Interrupted::resolve`]. A write or flush that fails here is noted in
    /// that journal.
    ///
    /// # Errors
    /// [`ResumeError`]; the caller must then leave the journal as it is.
    /// Inspection failures while deciding whether a step already took effect
    /// are never errors: an unanswerable question means "redo it", and the
    /// executor reports whatever is really wrong when it tries -- except about
    /// a finished copy, which is then left alone, and its source with it.
    pub async fn prepare_resume(
        &self,
        fs: &dyn FileSystem,
    ) -> std::result::Result<ResumePlan, ResumeError> {
        let report = self.report();
        let fs = watched(fs, report, self.tell_of_drives());
        decide(&fs, report, &self.state_dir(), cut::at_its_place()).await
    }

    /// The same once its drives were checked, for which they were unmounted: `known`
    /// says which those are.
    pub(crate) async fn prepare_again(
        &self,
        fs: &dyn FileSystem,
        known: &Known,
    ) -> std::result::Result<ResumePlan, ResumeError> {
        let mut report = self.report().clone();
        report.plan = known.as_mounted_now(fs, report.plan).await;
        let fs = watched(fs, &report, self.tell_of_drives());
        decide(&fs, &report, &self.state_dir(), cut::at_its_place()).await
    }

    /// Removes every scratch file the interrupted job left behind -- the whole
    /// of the "discard" action's filesystem work, and the first thing a resume
    /// does. Two kinds:
    ///
    /// - the `.duet-partial-*` files `report.orphaned_partials` names (the
    ///   executor's own staging name for each dangling `CopyFile`/`Reflink`,
    ///   recorded in the `Intent`);
    /// - the *backend's* staging siblings of a dangling step's output.
    ///   `FileSystem::open_write` stages through a `.duet-partial-<rand>-<name>`
    ///   sibling of its own that no journal record names, so a kill between
    ///   its creation and its publishing rename -- the buffered-copy fallback
    ///   mid-write, or a `WriteTrashInfo` mid-write -- leaves a file only a
    ///   directory listing can find. Only names of exactly that shape, for
    ///   exactly the dangling steps' own outputs, are touched.
    ///
    /// A file in another mount (inside an archive, on a remote) is left alone
    /// when `fs` is the local backend: that backend refuses such a path, so no
    /// job of its ever staged anything there, and refusing here as well would
    /// bring the journal back at every start. The local file its inner path
    /// spells is somebody else's.
    ///
    /// A file that is already gone is success (a previous, interrupted discard
    /// got that far).
    ///
    /// Returns, as [`Discarded::left`], the files it left although Duet named
    /// them: what was at the old
    /// name of a rename cut short, where that takes several steps (`LocalFs` on a
    /// drive without rename flags), and is not certainly a second name of the
    /// moved file. It can be something another program saved in that moment, so
    /// it is neither removed nor renamed; the user has to be told. A folder where
    /// such a file may be but that cannot be looked at (its drive is away, or no
    /// longer recognised) does not stop the discard: the job would come back at
    /// every start. It is named in [`Discarded::unseen`]. Nor does a partial in a
    /// folder that is not the one the job was planned for, or that cannot be told
    /// any more: it is not touched, and named in [`Discarded::partials`].
    ///
    /// # Errors
    /// The first removal that fails for any other reason than those. The
    /// caller must then *not* close the job's journal: a partial still on
    /// disk, unaccounted for, would never be offered for cleanup again.
    pub async fn discard_orphaned_partials(&self, fs: &dyn FileSystem) -> Result<Discarded> {
        let report = self.report();
        let fs = watched(fs, report, self.tell_of_drives());
        discard(&fs, report, &self.state_dir(), cut::at_its_place()).await
    }
}

pub(crate) async fn decide(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
    state_dir: &Path,
    places: Arc<dyn FileSystem>,
) -> std::result::Result<ResumePlan, ResumeError> {
    // For whoever runs it later ([`cut::is_as_prepared`]).
    let drives_before = cut::written_by(fs, report.kind, &report.plan).await;
    // First: a folder in an archive that is gone is not there either.
    let containers = archives::unchanged(fs, &report.plan, &archives::open_steps(report)).await?;
    let mut plan = report.plan.clone().with_roots_as_numbered_now(fs).await;
    plan.containers = containers;
    let report = &RecoveryReport {
        plan,
        ..report.clone()
    };
    roots_are_there(fs, report).await?;
    let unchecked = Unchecked::now(fs, state_dir, Some(report), &drives_before).await;
    let unchecked = unchecked.map_err(ResumeError::Unread)?;
    let drives = unchecked.of_a_job(fs, report.kind, &report.plan).await;
    if !drives.is_empty() {
        return Err(ResumeError::Unchecked(drives));
    }
    // For the flushes of others all told, here and below.
    let patience = Patience::of(cut::LONGEST);
    let cleared = clear_up_and_flush(fs, report, &unchecked, state_dir, places, &patience).await;
    let mut cleared = cleared.map_err(ResumeError::Partial)?;
    if let Some(partial) = cleared.left_alone.pop() {
        return Err(ResumeError::Partial(partial.why));
    }
    // What a rename left there decides whether it is run again.
    if let Some((folder, error)) = cleared.unseen.pop() {
        return Err(ResumeError::Unseen { folder, error });
    }
    // Inspected under the job's own symlink-swap guard too, so a step is
    // never found done by looking through a folder swapped since: a
    // refused inspection means "redo it", and the executor refuses again.
    let guarded = report.plan.confined(fs);
    let fs: &dyn FileSystem = guarded.as_deref().unwrap_or(fs);
    let mut looks = Looks::new();
    let asked = Asked::default();

    // A step left out as done must be on disk, not merely visible: the
    // process may have died between the rename and its flush, with
    // everything still in the page cache. In a job that removes sources it
    // takes the gate off the removal that depends on it; in any other the
    // resumed job would say "done" of a copy no flush has covered.
    let durable = report.plan.options.durability != crate::plan::Durability::None
        || crate::executor::needs_durable_publish(&report.plan);
    let folders = crate::durability::Folders::of(&report.plan).with(patience);
    let is_durable = async |step: &Step| {
        let (published, content) = match step {
            Step::CopyFile { dest, .. } | Step::Reflink { dest, .. } => (dest, true),
            Step::Link { dest, .. } => (dest, true),
            Step::Symlink { link_path, .. } => (link_path, false),
            // Removes nothing's only copy: nothing is gated on it.
            _ => return true,
        };
        (!content || fs.sync(published).await.is_ok())
            && crate::durability::settle(fs, &report.plan, &folders, published)
                .await
                .is_ok()
            // (If that takes too long it is not known, and it is copied again.)
            && folders
                .nobody_was_told(fs, published, folders.began())
                .await
                .is_some_and(|told| told.is_ok())
    };

    let landed = landings(&report.plan);

    // Mounted again since, and checked: neither says that a finished copy there
    // is what it was. (The check shortens the one of two files that share a
    // block.) So each is looked at again, whatever the journal says.
    let mut doubted: BTreeSet<u32> = BTreeSet::new();
    let mut originals_gone: Vec<(VPath, bool)> = Vec::new();
    for index in 0..report.plan.steps.len() as u32 {
        let has_record = !report.incomplete_steps.contains(&index)
            && !report.not_started_steps.contains(&index)
            && !report.unsuccessful_steps.contains(&index);
        if !has_record {
            continue;
        }
        let Some(step) = where_it_landed(&report.plan, &landed, index) else {
            continue;
        };
        let Some(at) = step.written_path().filter(|_| is_copy_or_link(&step)) else {
            continue;
        };
        let Some(folder) = at.parent() else {
            continue;
        };
        if out_of_reach(fs, at) || !unchecked.was_cut_off(fs, &folder).await {
            continue;
        }
        let original = match &step {
            Step::CopyFile { source, .. } | Step::Reflink { source, .. } => Some(source),
            Step::Link { original, .. } => original.as_ref(),
            _ => None,
        };
        let holds = match original {
            Some(original) if !is_absent(fs, original).await => {
                same_file_content(fs, original, at).await
            }
            Some(_) => {
                originals_gone.push((at.clone(), is_absent(fs, at).await));
                true
            }
            None => already_took_effect(fs, &step).await,
        };
        if !holds {
            doubted.insert(index);
        }
    }

    let mut redo: BTreeSet<u32> = doubted.clone();
    let mut already_applied: Vec<u32> = Vec::new();
    for &index in &report.incomplete_steps {
        let Some(step) = where_it_landed(&report.plan, &landed, index) else {
            continue;
        };
        if cleared.finished.contains(&index)
            || already_took_effect(fs, &step).await && (!durable || is_durable(&step).await)
        {
            already_applied.push(index);
        } else {
            redo.insert(index);
        }
    }
    let open: BTreeSet<u32> = archives::open_steps(report).into_iter().collect();
    // Files whose password is not known, or not any more: Duet keeps it only while
    // it runs. As when a job is planned.
    let mut passwords = Passwords::default();
    let mut locked: BTreeMap<u32, &str> = BTreeMap::new();
    for &index in &open {
        if let Some(Step::CopyFile { source, .. }) = report.plan.steps.get(index as usize)
            && fs.content_traits(source).encrypted
            && let Some(why) = passwords.missing(fs, source).await
        {
            locked.insert(index, why);
        }
    }
    // The links and folders the job did finish: a job flushes those at its
    // very end (`executor::settle_what_no_file_settled`), which this one
    // never reached. One that a power cut took, or that cannot be flushed
    // now, is made again. In a job that ended (cancelled while it flushed
    // them, say) nobody vouched for them either, but only the folders whose
    // originals are to be removed matter: that removal would otherwise be
    // run with nothing to wait for.
    if durable {
        let gates: BTreeSet<u32> = redo
            .iter()
            .filter_map(|&index| match report.plan.steps.get(index as usize)? {
                step @ Step::Remove { .. } => step.depends_on(),
                _ => None,
            })
            .collect();
        let mut made: Vec<(u32, VPath)> = Vec::new();
        let mut copied: Vec<VPath> = Vec::new();
        for (index, step) in report.plan.steps.iter().enumerate() {
            let index = index as u32;
            let (Step::CreateDir { dest: at, .. }
            | Step::Link { dest: at, .. }
            | Step::Symlink { link_path: at, .. }
            | Step::CopyFile { dest: at, .. }
            | Step::Reflink { dest: at, .. }) = step
            else {
                continue;
            };
            let wanted = match step {
                Step::CreateDir { .. } => report.was_interrupted() || gates.contains(&index),
                _ => report.was_interrupted(),
            };
            if open.contains(&index) || !wanted {
                continue;
            }
            let at = (*landed.get(&index).unwrap_or(&at)).clone();
            match step {
                Step::CopyFile { .. } | Step::Reflink { .. } => copied.push(at),
                _ => made.push((index, at)),
            }
        }
        // A finished copy was reported done only once the folders above it
        // were on disk too: those only have to be there still.
        let covered = crate::durability::folders_with_copies(fs, &report.plan, copied).await;
        let mut unsettled = Vec::new();
        for (index, at) in made {
            if !covered.contains(&at) {
                unsettled.push((index, at));
            } else if fs.stat(&at, false).await.is_err() {
                redo.insert(index);
            }
        }
        let made = unsettled;
        let entries: Vec<VPath> = made.iter().map(|(_, at)| at.clone()).collect();
        let answers = crate::durability::settle_entries(
            fs,
            guarded.as_ref(),
            &report.plan,
            &folders,
            &entries,
            &|| false,
        )
        .await;
        // (Without answers the wait took too long: all are made again.)
        let mut answers = answers.unwrap_or_default().into_iter();
        for (index, _) in made {
            if !answers.next().is_some_and(|answer| answer.is_ok()) {
                redo.insert(index);
            }
        }
    }
    // The steps the job never reached are remaining work too -- for a
    // killed job, usually most of it. They have no intent, so by the
    // journal's own contract they have had no effect and need no
    // inspection; and a job that reached `JobFinished` has none
    // (`remaining_steps` leaves them out: it stopped on purpose).
    if report.was_interrupted() {
        redo.extend(
            report
                .not_started_steps
                .iter()
                .copied()
                .filter(|&index| (index as usize) < report.plan.steps.len()),
        );
        // So are the steps that finished *unsuccessfully* before the
        // process died. Their failures and skips lived in the job's
        // in-memory report, which died with it: nobody was ever told. A
        // resume that left them out would end "completed" over files
        // that were never copied. Redoing them either succeeds this time
        // or puts the failure in front of the user at last.
        redo.extend(
            report
                .unsuccessful_steps
                .iter()
                .copied()
                .filter(|&index| (index as usize) < report.plan.steps.len()),
        );
    }

    // Re-gate: any step about to be redone whose dependency chain reaches
    // a step that completed *unsuccessfully* drags that step back in, so
    // the executor re-attempts it and re-evaluates the gate, instead of
    // `rebuild_subset` clearing the dependency as if it had been met.
    // (For an interrupted job every unsuccessful step is already in; this
    // is what covers a job that reached `JobFinished` -- cancelled, say --
    // with intents still dangling.)
    let unsuccessful: BTreeSet<u32> = report.unsuccessful_steps.iter().copied().collect();
    let mut frontier: Vec<u32> = redo.iter().copied().collect();
    while let Some(index) = frontier.pop() {
        let dependency = report
            .plan
            .steps
            .get(index as usize)
            .and_then(Step::depends_on);
        if let Some(dependency) = dependency
            && unsuccessful.contains(&dependency)
            && redo.insert(dependency)
        {
            frontier.push(dependency);
        }
    }

    // A removal still to come is let go by a copy or link that is not
    // redone. Whatever made that one, and whatever the journal says of it
    // (a version before 2026-12-24 could journal success for a rename that
    // was then thrown away with the device; either side may have been
    // changed since): the entry to be removed is compared with it.
    let mut kept: BTreeMap<u32, Kept> = BTreeMap::new();
    let mut stands: BTreeSet<u32> = BTreeSet::new();
    let steps = &report.plan.steps;
    // A link about to be made is to another copy of the file that is to be
    // removed (`target`): that one has to be as good, whether the link was
    // never there or is gone again.
    let link_objection = async |step: &Step, target: &VPath, redo: &BTreeSet<u32>| {
        let Step::Link { source, .. } = step else {
            return None;
        };
        let copy = step.depends_on().filter(|copy| redo.contains(copy));
        let original = match copy.and_then(|copy| steps.get(copy as usize)) {
            Some(Step::CopyFile { source, .. } | Step::Reflink { source, .. }) => source,
            _ => source,
        };
        let why = same_entry(fs, target, original).await.objection()?;
        Some(Kept::new(why, original, true))
    };
    // Without a completion that says it was done.
    let undone = |index: u32| open.contains(&index);
    let mut examined: BTreeSet<u32> = BTreeSet::new();
    loop {
        // Also those that come with a step that is redone: a job that was
        // cancelled has removals it never reached.
        let mut reach = redo.clone();
        crate::rerun::include_consequences(&report.plan, &mut reach, &undone);
        let mut removals: Vec<(u32, u32, VPath)> = reach
            .into_iter()
            .filter(|index| redo.contains(index) || open.contains(index))
            .filter_map(|index| match steps.get(index as usize) {
                Some(Step::Remove {
                    target,
                    depends_on: Some(gate),
                    ..
                }) if examined.insert(index) => {
                    Some((index, producer_of(&report.plan, *gate), target.clone()))
                }
                _ => None,
            })
            .collect();
        if removals.is_empty() {
            break;
        }
        // Links last: whether their copy is redone is known by then.
        removals.sort_by_key(|&(index, producer, _)| {
            let link = matches!(steps.get(producer as usize), Some(Step::Link { .. }));
            (link, index)
        });
        for (_, producer, target) in &removals {
            let producer = *producer;
            let Some(step) = where_it_landed(&report.plan, &landed, producer) else {
                continue;
            };
            let Some(at) = step.written_path().filter(|_| is_copy_or_link(&step)) else {
                continue;
            };
            if redo.contains(&producer) {
                if let Some(objection) = link_objection(&step, target, &redo).await {
                    kept.insert(producer, objection);
                }
                continue;
            }
            let before = (
                Look::take_to_read(fs, target, &asked).await,
                Look::take(fs, at).await,
            );
            if let Some(why) = same_entry(fs, target, at).await.objection() {
                kept.insert(producer, Kept::new(why, at, true));
            } else if !is_absent(fs, at).await && is_durable(&step).await {
                if let (Ok((source, _)), Ok((copy, _))) = before {
                    looks.insert(target.clone(), source);
                    looks.insert(at.clone(), copy);
                }
                stands.insert(producer);
                continue;
            } else if let Some(objection) = link_objection(&step, target, &redo).await {
                kept.insert(producer, objection);
            }
            already_applied.retain(|&applied| applied != producer);
            redo.insert(producer);
        }
    }

    // And what redoing those entails: the steps gated on them, and the
    // deferred metadata of every directory they create something in --
    // never, though, a step already found to have taken effect, nor a
    // removal that was carried out: what is there now is something else.
    // (One that was not is wanted, also in a job that was cancelled: the
    // copy it waits for is being made after all.)
    let to_do = redo.clone();
    crate::rerun::include_consequences(&report.plan, &mut redo, &undone);
    redo.retain(|index| {
        to_do.contains(index)
            || open.contains(index) && !stands.contains(index)
            || !stands.contains(index)
                && !matches!(
                    report.plan.steps.get(*index as usize),
                    Some(Step::Remove { .. })
                )
    });
    for index in cleared.finished {
        if !already_applied.contains(&index) {
            already_applied.push(index);
        }
    }
    already_applied.sort_unstable();
    for index in &already_applied {
        redo.remove(index);
    }

    // Nothing is made again over something else, whatever the policy says:
    // it answered for what was there when the job was started, not for what
    // was put there or changed since, and the two cannot be told apart.
    let not_started: BTreeSet<u32> = report.not_started_steps.iter().copied().collect();
    let mut plan = report.plan.clone();
    for &index in &redo {
        let started = !(report.was_interrupted() && not_started.contains(&index));
        let Some(step) = plan.steps.get_mut(index as usize) else {
            continue;
        };
        if let (Some(why), Some(source)) = (locked.get(&index), step.reads()) {
            *step = left_out(source, why);
            continue;
        }
        if started && !kept.contains_key(&index) {
            // Free when it was chosen: what is there now, the rename made
            // (`duet_vfs`' `local::norepl` links it first).
            let made = match (&*step, landed.get(&index)) {
                (Step::Rename { source, .. }, Some(at)) if !is_absent(fs, at).await => {
                    Some((source.clone(), (*at).clone()))
                }
                _ => None,
            };
            if let Some((source, at)) = made {
                let why = if second_name(fs, &source, &at).await {
                    Why::TwoNames(source)
                } else {
                    Why::InTheWay
                };
                kept.insert(index, Kept::new(why, &at, true));
            } else if landed.contains_key(&index)
                && let Some(conflict) = conflict_of(step)
            {
                // It was to go under another name, which is free again.
                *conflict = Some(ConflictPolicy::AutoRename);
            } else {
                match at_its_place(fs, step).await {
                    // Nor over what is there by the time it runs.
                    There::Nothing => {
                        if let Some(conflict) = conflict_of(step) {
                            *conflict = Some(ConflictPolicy::Skip);
                        }
                    }
                    There::ItsOwn => {}
                    There::SomethingElse => {
                        let done = !report.incomplete_steps.contains(&index)
                            && !report.unsuccessful_steps.contains(&index);
                        let why = match done {
                            true if doubted.contains(&index) => Why::ChangedOrDamaged,
                            true => Why::Changed,
                            false => Why::InTheWay,
                        };
                        kept.insert(index, Kept::by(fs, why, step).await);
                    }
                    There::CannotTell(error) => {
                        kept.insert(index, Kept::by(fs, Why::CannotTell(error), step).await);
                    }
                }
            }
        }
        if let Some(kept) = kept.remove(&index) {
            *step = Step::Skip {
                reason: kept.reason(report.kind),
                path: kept.at,
            };
        }
    }

    let redo_list: Vec<u32> = redo.iter().copied().collect();
    let copies = if report.kind == JobKind::Move {
        crate::rerun::copies_of_ungated(&plan, &redo, &[])
    } else {
        Default::default()
    };
    let rebuilt = crate::rerun::rebuild_subset(&plan, redo, &[]);
    let mut plan = crate::rerun::compare_before_removal(rebuilt, &copies);
    plan.looks = looks;
    plan.steps
        .extend(cleared.left.into_iter().map(|path| Step::Skip {
            reason: format!(
                "left there by the interrupted job: it can be what another program saved in the \
                 moment Duet renamed a file, so it was neither removed nor renamed. If its \
                 drive was unplugged or lost power, check that for errors first: {}. Then look at \
                 the file, and rename or delete it.",
                crate::DriveCheck::of(&path).whole()
            ),
            path,
        }));
    plan.steps
        .extend(cleared.not_of_its_source.into_iter().map(|path| {
            Step::Skip {
                reason:
                    "an unfinished copy left by the interrupted job, whose drive was cut off and \
                     checked for errors since. It does not agree with its source, so it was not \
                     removed: it can hold what is missing in another file. Look at the files that \
                     job made before you delete it."
                        .to_string(),
                path,
            }
        }));
    for (path, is_missing) in originals_gone {
        let reason = if is_missing {
            "the interrupted job had finished it, and its original is gone. It is not there any \
             more: its drive was cut off and checked for errors since. The check can have put it \
             under another name (FILE0000.CHK, FSCK0000.REC)."
        } else {
            "the interrupted job had finished it, and its original is gone. Its drive was cut off \
             and checked for errors since, so nothing says whether it is whole. Look at it: it can also be the older \
             version, and this one under another name (FILE0000.CHK, FSCK0000.REC)."
        };
        plan.steps.push(Step::Skip {
            reason: reason.to_string(),
            path,
        });
    }
    let drives = cut::written_by(fs, report.kind, &plan).await;
    // (Or one was mounted again in the middle of this.)
    let stayed = cut::all_among(&drives, &drives_before);
    // (Its own flush says nothing against what it found.)
    plan.drives.checked = unchecked.answers_about(&drives);
    plan.drives.checked.append(&mut cleared.answered);
    plan.drives.written = stayed.then_some(drives);
    Ok(ResumePlan {
        plan,
        redo: redo_list,
        already_applied,
    })
}

/// `fs` with failed writes and flushes remembered (`crate::drives`): for this
/// process, and in the interrupted job's own journal. Duet can be closed before
/// the job that goes on has one.
fn watched<'a>(
    fs: &'a dyn FileSystem,
    report: &RecoveryReport,
    tell: crate::drives::Tell,
) -> Watched<&'a dyn FileSystem> {
    Watched::new(fs, tell, report.plan.drives.failed.clone())
}

/// [`Interrupted::tell_of_drives`], for a journal that is not held.
#[cfg(any(test, feature = "failpoints"))]
fn tell(report: &RecoveryReport, state_dir: &Path) -> crate::drives::Tell {
    let (job_id, state_dir) = (report.job_id, state_dir.to_path_buf());
    Box::new(move |mount| {
        let told = Journal::drive_failed(job_id, &state_dir, mount).is_ok();
        Box::pin(async move { told }) as BoxFuture<'static, bool>
    })
}

/// `Err` unless the job's folders can be looked at and are the ones it was
/// planned for: each one it writes into, and at least one of those its
/// sources are in (the user may have deleted another since).
///
/// Of several that are not, one that may come back is reported before one
/// that is lost for good: the user is told to give the job up only if no
/// drive is worth waiting for.
async fn roots_are_there(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
) -> std::result::Result<(), ResumeError> {
    let plan = &report.plan;
    let wrong = |path: &VPath, kind, why: &str| {
        let message = format!("{}: {why}", path.inner().as_str());
        Box::new(VfsError::new(kind, message).with_path(path.clone()))
    };
    let mut problems = Vec::new();
    if let Some(anchor) = crate::anchor::unmounted_destination(fs, &plan.anchors).await {
        let error = |path| wrong(path, ErrorKind::NotFound, "the drive is not mounted");
        let mut gone = None;
        for root in plan.roots.iter().filter(|root| root.role == anchor.role) {
            if root.is_gone_for_good(None) {
                gone.get_or_insert(root);
            } else {
                gone = None;
                break;
            }
        }
        problems.push(match gone {
            Some(root) => ResumeError::NeverAgain {
                role: root.role,
                error: error(&root.path),
            },
            None => ResumeError::Away {
                role: anchor.role,
                error: error(&anchor.path),
            },
        });
    }
    // The guard refuses every call below a root that is another folder.
    let guard = plan.confined(fs);
    let mut sources = Vec::new();
    for root in &plan.roots {
        // (Archives are looked at before: `archives::unchanged`.)
        if out_of_reach(fs, &root.path) || root.path.mount().parent().is_some() {
            continue;
        }
        let role = root.role;
        let away = match fs.stat(&root.path, true).await {
            Err(error) if error.kind() == ErrorKind::NotFound && root.is_gone_for_good(None) => {
                Some(ResumeError::NeverAgain { role, error })
            }
            Err(error) => Some(ResumeError::Away { role, error }),
            Ok(_) => {
                let refused = match &guard {
                    Some(guard) => guard_refuses(&**guard, &root.path).await,
                    None => None,
                };
                // An older Duet recorded no mount: here that is asked for. (Of
                // the drive that is there now: with another device number it
                // says nothing about the job's.)
                let there = fs.device_of(&root.path).await.ok();
                let unrecorded = refused.is_some()
                    && root.mount.is_none()
                    // (Without a number it is refused for something else, which
                    // can be undone.)
                    && root.identity.is_some_and(|(dev, _)| {
                        there.is_some_and(|there| there.dev == Some(dev))
                    })
                    && fs.numbers_are_lent(&root.path).await;
                match refused.map(|error| ResumeError::of(role, error)) {
                    Some(ResumeError::Away { role, error }) if unrecorded => {
                        Some(ResumeError::NeverAgain { role, error })
                    }
                    // Only covered by another drive, say.
                    Some(ResumeError::NeverAgain { role, error })
                        if !root.is_gone_for_good(there) =>
                    {
                        Some(ResumeError::Away { role, error })
                    }
                    problem => problem,
                }
            }
        };
        match (root.role, away) {
            (AnchorRole::Destination, away) => problems.extend(away),
            (AnchorRole::Source, away) => sources.push(away),
        }
    }
    // Any other job may have removed the folder itself; one that is there and
    // refused is another matter.
    let copies = matches!(report.kind, JobKind::Copy | JobKind::Move);
    if sources.iter().all(Option::is_some) {
        problems.extend(sources.into_iter().flatten().filter(|away| {
            copies
                || match away {
                    ResumeError::Away { error, .. } => error.kind() == ErrorKind::Fatal,
                    _ => true,
                }
        }));
    }
    let may_come_back = |problem: &ResumeError| matches!(problem, ResumeError::Away { .. });
    let first = problems.iter().position(may_come_back).unwrap_or(0);
    match problems.into_iter().nth(first) {
        Some(problem) => Err(problem),
        None => Ok(()),
    }
}

/// Why the job's `guard` refuses to act below its root `root`, if it does:
/// it is asked about an entry there, which need not exist.
async fn guard_refuses(guard: &dyn FileSystem, root: &VPath) -> Option<Box<VfsError>> {
    let entry = root.join(".duet-still-there").ok()?;
    let refused = guard.entry_identity(&entry).await.err()?;
    (refused.kind() == ErrorKind::Fatal).then(|| Box::new(refused.with_path(root.clone())))
}

/// A copy or link a resumed job leaves alone, with whatever it was made
/// from.
struct Kept {
    why: Why,
    /// Where it is.
    at: VPath,
    /// What it was made from is still there.
    source: bool,
}

#[derive(Debug, PartialEq)]
enum Why {
    /// The journal calls it done, and it is not what is at the source.
    Changed,
    /// The same, on a drive that was cut off since.
    ChangedOrDamaged,
    /// It was not finished.
    InTheWay,
    /// One of the two cannot be read.
    CannotTell(String),
    /// A rename to an alternate name was killed on the way: it is there, and
    /// this, its source, too.
    TwoNames(VPath),
}

impl Kept {
    fn new(why: Why, at: &VPath, source: bool) -> Kept {
        Kept {
            why,
            at: at.clone(),
            source,
        }
    }

    /// What is where `step` writes.
    async fn by(fs: &dyn FileSystem, why: Why, step: &Step) -> Kept {
        let source = match step {
            Step::CopyFile { source, .. }
            | Step::Reflink { source, .. }
            | Step::Rename { source, .. } => !is_absent(fs, source).await,
            _ => false,
        };
        let at = step.written_path().expect("only such a step is kept");
        Kept::new(why, at, source)
    }

    /// For the job's report.
    fn reason(&self, kind: JobKind) -> String {
        let moved = match kind {
            JobKind::Move => "moved",
            _ => "copied",
        };
        match (&self.why, self.source) {
            (Why::Changed, true) => format!("changed since it was {moved}; the source was kept"),
            (Why::Changed, false) => format!("changed since it was {moved}; left as it is"),
            (Why::ChangedOrDamaged, true) => {
                "it is not what the interrupted job put there: it was \
                                              changed since, or damaged when its drive was cut \
                                              off or checked for errors. It was not overwritten, \
                                              and the source was kept."
                    .to_string()
            }
            (Why::ChangedOrDamaged, false) => "it is not what the interrupted job put there: it \
                                               was changed since, or damaged when its drive was \
                                               cut off or checked for errors. It was left as it is."
                .to_string(),
            (Why::InTheWay, true) => format!(
                "something else is there now, perhaps a damaged copy left by the interrupted job; \
                 it was not overwritten, and the source was kept. If the drive was unplugged or \
                 lost power, check it for errors first: {}. Then compare the two files, and \
                 delete the one you don't want.",
                crate::DriveCheck::of(&self.at).whole()
            ),
            (Why::InTheWay, false) => {
                "something else is there now; it was not overwritten".to_string()
            }
            (Why::TwoNames(old), _) => format!(
                "the job was stopped halfway through a rename. This is the same file as {old}, \
                 under both its new name and its old one; neither was removed"
            ),
            (Why::CannotTell(e), true) => format!(
                "could not be compared with the original ({e}); nothing was changed and the \
                 source was kept"
            ),
            (Why::CannotTell(e), false) => {
                format!("could not be compared with the original ({e}); nothing was changed")
            }
        }
    }
}

/// The step that made what `gate` -- itself, or a `Verify` of it -- vouches
/// for.
pub(crate) fn producer_of(plan: &Plan, gate: u32) -> u32 {
    let mut producer = gate;
    while let Some(Step::Verify {
        depends_on: Some(verified),
        ..
    }) = plan.steps.get(producer as usize)
        && *verified < producer
    {
        producer = *verified;
    }
    producer
}

fn is_copy_or_link(step: &Step) -> bool {
    matches!(
        step,
        Step::CopyFile { .. } | Step::Reflink { .. } | Step::Link { .. } | Step::Symlink { .. }
    )
}

/// The step's own conflict policy, for the kinds that have one.
fn conflict_of(step: &mut Step) -> Option<&mut Option<ConflictPolicy>> {
    match step {
        Step::CopyFile { conflict, .. }
        | Step::Reflink { conflict, .. }
        | Step::Rename { conflict, .. } => Some(conflict),
        _ => None,
    }
}

/// What is where a step writes.
enum There {
    Nothing,
    /// Exactly what the step makes: nothing is lost if it is made again.
    ItsOwn,
    /// Anything else. A damaged copy of the interrupted run (a memory stick
    /// pulled out can leave one, empty or not) cannot be told from
    /// somebody's work.
    SomethingElse,
    CannotTell(String),
}

async fn at_its_place(fs: &dyn FileSystem, step: &Step) -> There {
    let Some(at) = step.written_path() else {
        return There::ItsOwn;
    };
    let source = match step {
        Step::CopyFile { source, .. }
        | Step::Reflink { source, .. }
        | Step::Rename { source, .. }
        | Step::Link { source, .. } => Some(source),
        _ => None,
    };
    // The backend refuses the step, and says so.
    if [Some(at), source]
        .into_iter()
        .flatten()
        .any(|p| out_of_reach(fs, p))
    {
        return There::Nothing;
    }
    let there = match fs.stat(at, false).await {
        Ok(there) => there,
        Err(e) if e.kind() == ErrorKind::NotFound => return There::Nothing,
        Err(e) => return There::CannotTell(e.to_string()),
    };
    let own = match (step.kind(), source) {
        (StepKind::CreateDir, _) => there.is_dir(),
        (StepKind::CopyFile | StepKind::Reflink, Some(source)) => {
            match compare_content(fs, source, at).await {
                Ok(same) => same,
                // Gone: the copy fails and says so, and what is there stays.
                Err(e) if e.kind() == ErrorKind::NotFound => false,
                Err(e) => return There::CannotTell(e.to_string()),
            }
        }
        _ => already_took_effect(fs, step).await,
    };
    if own {
        There::ItsOwn
    } else {
        There::SomethingElse
    }
}

/// See [`same_entry`].
#[derive(Debug, PartialEq)]
enum Same {
    Yes,
    No,
    /// One of the two is not there.
    Absent,
    /// One of the two cannot be read: why.
    CannotTell(String),
}

impl Same {
    /// Why something made from the one must not stand for the other.
    fn objection(self) -> Option<Why> {
        match self {
            Same::Yes | Same::Absent => None,
            Same::No => Some(Why::Changed),
            Same::CannotTell(e) => Some(Why::CannotTell(e)),
        }
    }
}

/// Whether `a` and `b` are the same file, two with the same content, or two
/// links with the same text.
async fn same_entry(fs: &dyn FileSystem, a: &VPath, b: &VPath) -> Same {
    let failed = |e: Box<VfsError>| match e.kind() {
        ErrorKind::NotFound => Same::Absent,
        _ => Same::CannotTell(e.to_string()),
    };
    let (meta_a, meta_b) = match (fs.stat(a, false).await, fs.stat(b, false).await) {
        (Ok(meta_a), Ok(meta_b)) => (meta_a, meta_b),
        (Err(e), _) | (_, Err(e)) => return failed(e),
    };
    let same = if meta_a.kind.is_symlink() && meta_b.kind.is_symlink() {
        meta_a.symlink_target.is_some() && meta_a.symlink_target == meta_b.symlink_target
    } else {
        match compare_content(fs, a, b).await {
            Ok(same) => same,
            Err(e) => return failed(e),
        }
    };
    if same { Same::Yes } else { Same::No }
}

/// [`Interrupted::discard_orphaned_partials`], as [`prepare_resume`] is of its.
#[cfg(any(test, feature = "failpoints"))]
pub async fn discard_orphaned_partials(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
    state_dir: &Path,
) -> Result<Discarded> {
    let fs = watched(fs, report, tell(report, state_dir));
    discard(&fs, report, state_dir, cut::at_its_place()).await
}

pub(crate) async fn discard(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
    state_dir: &Path,
    places: Arc<dyn FileSystem>,
) -> Result<Discarded> {
    let written = cut::written_by(fs, report.kind, &report.plan).await;
    let unchecked = Unchecked::now(fs, state_dir, Some(report), &written).await?;
    let patience = Patience::of(cut::LONGEST);
    let cleared = clear_up_and_flush(fs, report, &unchecked, state_dir, places, &patience).await?;
    let mut unseen: Vec<VPath> = cleared.unseen.into_iter().map(|(dir, _)| dir).collect();
    for dir in cleared.gone {
        if !unseen.contains(&dir) {
            unseen.push(dir);
        }
    }
    let (withdrawn, partials): (Vec<_>, Vec<_>) = cleared
        .left_alone
        .into_iter()
        .partition(|file| file.withdrawn);
    let mut left = cleared.left;
    left.extend(withdrawn.into_iter().map(|file| file.file));
    let mut partials: Vec<VPath> = partials.into_iter().map(|file| file.file).collect();
    partials.extend(cleared.not_of_its_source);
    Ok(Discarded {
        left,
        unseen,
        partials,
    })
}

/// What a discard left behind, for the user to look at.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Discarded {
    /// Private files that stay.
    pub left: Vec<VPath>,
    /// Folders that could not be searched for private files.
    pub unseen: Vec<VPath>,
    /// Partial files that may be left: the job's folder is not there (its
    /// drive is away, most likely), or what is in its place is another one or
    /// cannot be told to be the same.
    pub partials: Vec<VPath>,
}

/// A file with a partial name that nothing is known about, and why.
pub(crate) struct LeftAlone {
    file: VPath,
    why: Box<VfsError>,
    /// It was withdrawn ([`RecoveryReport::withdrawn`]): it can be another
    /// program's.
    withdrawn: bool,
}

/// What [`clear_up`] found.
pub(crate) struct Cleared {
    /// Private files that stay ([`settle_set_aside`]), each once.
    left: Vec<VPath>,
    /// Folders that could not be searched for them, and why.
    unseen: Vec<(VPath, Box<VfsError>)>,
    /// Partial files that may be left because of [`why_untouchable`].
    pub(crate) left_alone: Vec<LeftAlone>,
    /// Folders of renames where no private file was found, and which are not
    /// there or not the job's: one may be in the folder that was. For the
    /// user to know when the job is discarded; a resume goes on without them,
    /// as a folder can have been deleted since.
    gone: Vec<VPath>,
    /// Renames found finished by the private file they had left.
    finished: BTreeSet<u32>,
    /// Partial files that stay: their drive was cut off since, and they are not
    /// the beginning of their source.
    not_of_its_source: Vec<VPath>,
    /// The cuts that were noted for it alone and answered for by its own flush.
    answered: Vec<CutDrive>,
}

/// Why nothing is to be done at `path`: the job's folder above it is not there
/// (its drive is away, most likely), or its guard (`fs` is that of `plan`)
/// refuses it. Not for something on the way, which the user can put right, nor
/// if the drive answers with an error (one whose FUSE driver died, say): what is
/// done there then fails, and the job stays.
async fn why_untouchable(fs: &dyn FileSystem, plan: &Plan, path: &VPath) -> Option<Box<VfsError>> {
    let roots = plan.roots.iter().map(|root| &root.path);
    let root = roots
        .filter(|root| crate::plan::is_within(path, root))
        .max_by_key(|root| root.inner().components().count())?;
    match fs.stat(root, true).await {
        Err(e) if e.kind() == ErrorKind::NotFound => return Some(e),
        _ => {}
    }
    let error = guard_refuses(fs, root).await?;
    crate::drives::is_refusal(&error).then_some(error)
}

/// What `act` answers, which works at `path`; `Err` if that is untouchable
/// ([`why_untouchable`]) before, and then nothing is done, or after: the drive
/// may have gone in the middle of it, and that nothing is there any more does
/// not say that nothing is left.
async fn unless_untouchable<T>(
    fs: &dyn FileSystem,
    plan: &Plan,
    may: May<'_>,
    path: &VPath,
    act: impl Future<Output = T>,
) -> std::result::Result<T, Box<VfsError>> {
    if let Some(why) = why_untouchable(fs, plan, path).await {
        return Err(why);
    }
    if let Some(folder) = path.parent()
        && let Some(why) = may.forbids(fs, &folder).await
    {
        return Err(why);
    }
    let answer = act.await;
    match why_untouchable(fs, plan, path).await {
        Some(why) => Err(why),
        None => Ok(answer),
    }
}

/// [`clear_up`], and what was removed is on its drive when it returns, whether all
/// could be or not; a drive that went before is noted as cut off
/// ([`cut::before_clearing`]). `places`: what the drives are flushed
/// with.
async fn clear_up_and_flush(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
    unchecked: &Unchecked,
    state_dir: &Path,
    places: Arc<dyn FileSystem>,
    patience: &Patience,
) -> Result<Cleared> {
    let clearing = cut::before_clearing(places, state_dir, report).await?;
    let may = May {
        unchecked,
        clearing: &clearing,
    };
    let cleared = clear_up(fs, report, may).await;
    let began = std::time::Instant::now();
    let longest = patience.left().unwrap_or(cut::LONGEST);
    let flushed = clearing.done(longest).await;
    patience.spend(began.elapsed());
    let mut cleared = cleared?;
    cleared.answered = flushed?;
    Ok(cleared)
}

/// Where something may be removed.
#[derive(Clone, Copy)]
pub(crate) struct May<'a> {
    pub(crate) unchecked: &'a Unchecked,
    pub(crate) clearing: &'a cut::Clearing,
}

impl May<'_> {
    /// Why nothing is to be removed in the folder `at`.
    async fn forbids(&self, fs: &dyn FileSystem, at: &VPath) -> Option<Box<VfsError>> {
        match self.unchecked.forbids(fs, at).await {
            None => self.clearing.forbids(at).await,
            why => why,
        }
    }
}

pub(crate) async fn clear_up(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
    may: May<'_>,
) -> Result<Cleared> {
    let unchecked = may.unchecked;
    // Removed under the job's own symlink-swap guard (`Plan::roots`): a
    // folder swapped for a symlink since then fails the removal (and so
    // keeps the journal) rather than removing a file outside the tree.
    let plan = report.plan.clone().with_roots_as_numbered_now(fs).await;
    let confined = plan.confined(fs);
    let fs: &dyn FileSystem = confined.as_deref().unwrap_or(fs);
    let mut left_alone = Vec::new();
    let mut unseen = Vec::new();
    let mut left = Vec::new();
    let mut not_of_its_source = Vec::new();
    for (step_index, partial_name) in &report.orphaned_partials {
        // A stale or foreign step index names nothing to delete --
        // `orphaned_partial_path` degrades to `None` for it.
        let Some(path) = orphaned_partial_path(report, *step_index, partial_name) else {
            continue;
        };
        if out_of_reach(fs, &path) {
            continue;
        }
        if let Some(folder) = path.parent()
            && why_untouchable(fs, &plan, &path).await.is_none()
            && let Some(why) = may.forbids(fs, &folder).await
        {
            // Those that are there: they can be seen.
            let is_one = |n: &str| n == partial_name || is_staging_of(n, partial_name);
            let mut there = siblings(fs, &folder, is_one).await?;
            // (`ntfs3` does not list every file of a damaged folder.)
            if !there.contains(&path) && fs.stat(&path, false).await.is_ok() {
                there.push(path.clone());
            }
            for file in there {
                left_alone.push(LeftAlone {
                    file,
                    why: Box::new(VfsError::new(why.kind(), why.to_string())),
                    withdrawn: report.withdrawn.contains(step_index),
                });
            }
            // Or could be, until the drive went in the middle of it.
            if let Some(why) = why_untouchable(fs, &plan, &path).await {
                left_alone.push(LeftAlone {
                    file: path,
                    why,
                    withdrawn: report.withdrawn.contains(step_index),
                });
            }
            continue;
        }
        if let Some(folder) = path.parent()
            && why_untouchable(fs, &plan, &path).await.is_none()
            && unchecked.was_cut_off(fs, &folder).await
        {
            let source = copied_from(report, *step_index);
            let whole = report.withdrawn.contains(step_index);
            let clear = keep_what_is_not_in(fs, source, &folder, partial_name, whole);
            match unless_untouchable(fs, &plan, may, &path, clear).await {
                Ok(kept) => not_of_its_source.extend(kept?),
                Err(why) => left_alone.push(LeftAlone {
                    file: path,
                    why,
                    withdrawn: whole,
                }),
            }
            continue;
        }
        let remove = remove_partial(fs, report, *step_index, &path, partial_name);
        match unless_untouchable(fs, &plan, may, &path, remove).await {
            Ok(removed) => {
                if !removed? {
                    left.push(path);
                }
            }
            Err(why) => left_alone.push(LeftAlone {
                file: path,
                why,
                withdrawn: report.withdrawn.contains(step_index),
            }),
        }
    }
    // Killed before its first step, it may have left its mark.
    if report.was_interrupted() && report.not_started_steps.len() == report.plan.steps.len() {
        use crate::executor::one_folder::{is_mark_of, remove_mark};
        for anchor in &report.plan.anchors {
            if may.forbids(fs, &anchor.path).await.is_some() {
                continue;
            }
            let marks = siblings(fs, &anchor.path, |n| is_mark_of(n, report.job_id)).await;
            for mark in marks.unwrap_or_default() {
                remove_mark(fs, &mark).await;
            }
        }
    }
    for &step_index in &report.incomplete_steps {
        if let Some(Step::WriteTrashInfo { info_path, .. }) =
            report.plan.steps.get(step_index as usize)
            && let (Some(parent), Some(name)) = (info_path.parent(), info_path.inner().file_name())
            && !out_of_reach(fs, info_path)
        {
            // What such a file holds is not known any more.
            if unchecked.was_cut_off(fs, &parent).await {
                let there = siblings(fs, &parent, |n| is_staging_of(n, name));
                match unless_untouchable(fs, &plan, may, info_path, there).await {
                    Ok(there) => not_of_its_source.extend(there?),
                    Err(why) => unseen.push((parent.clone(), why)),
                }
                continue;
            }
            // (Listing the folder itself is not refused, only what is in it.)
            let remove = remove_staging_siblings(fs, &parent, name);
            match unless_untouchable(fs, &plan, may, info_path, remove).await {
                Ok(removed) => removed?,
                Err(why) => unseen.push((parent.clone(), why)),
            }
        }
    }
    let mut cleared = settle_set_aside(fs, &plan, may, report).await?;
    unseen.retain(|(dir, _)| !cleared.unseen.iter().any(|(seen, _)| seen == dir));
    cleared.unseen.append(&mut unseen);
    cleared.left_alone = left_alone;
    cleared.not_of_its_source = not_of_its_source;
    left.append(&mut cleared.left);
    cleared.left = left;
    Ok(cleared)
}

/// Removes one orphaned partial and the backend's staging files of that name.
/// `false`: it was withdrawn and may be another program's, so it stays.
async fn remove_partial(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
    step_index: u32,
    path: &VPath,
    name: &str,
) -> Result<bool> {
    if report.withdrawn.contains(&step_index)
        && !is_a_whole_copy(fs, report, step_index, path).await
    {
        return Ok(is_absent(fs, path).await);
    }
    remove_if_present(fs, path).await?;
    if let Some(parent) = path.parent() {
        remove_staging_siblings(fs, &parent, name).await?;
    }
    Ok(true)
}

/// Whether what is at `partial` is what `step_index` copied, whole: then
/// nothing is lost with it. The source is still there, as it is until the
/// step has succeeded. `false` if that cannot be found out.
async fn is_a_whole_copy(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
    step_index: u32,
    partial: &VPath,
) -> bool {
    let Some(source) = copied_from(report, step_index) else {
        return false;
    };
    compare_content(fs, source, partial).await.unwrap_or(false)
}

/// What `step_index` copies.
fn copied_from(report: &RecoveryReport, step_index: u32) -> Option<&VPath> {
    match report.plan.steps.get(step_index as usize)? {
        Step::CopyFile { source, .. } | Step::Reflink { source, .. } => Some(source),
        Step::Link { original, .. } => original.as_ref(),
        _ => None,
    }
}

/// Removes the partial file `name` in `folder` and the backend's staging files
/// of it, as far as `source` has all that is in them, or, if they can be another
/// program's, is the same as a `whole`. Returns the others.
async fn keep_what_is_not_in(
    fs: &dyn FileSystem,
    source: Option<&VPath>,
    folder: &VPath,
    name: &str,
    whole: bool,
) -> Result<Vec<VPath>> {
    let mut kept = Vec::new();
    for file in siblings(fs, folder, |n| n == name || is_staging_of(n, name)).await? {
        let is_in_it = match source {
            Some(source) => compare(fs, &file, source, whole).await.unwrap_or(false),
            None => false,
        };
        if is_in_it {
            remove_if_present(fs, &file).await?;
        } else {
            kept.push(file);
        }
    }
    Ok(kept)
}

/// Whether `name` is one of the backend's staging files of `final_name`.
fn is_staging_of(name: &str, final_name: &str) -> bool {
    let rest = name.strip_prefix(".duet-partial-");
    let rest = rest.and_then(|rest| rest.strip_suffix(final_name)?.strip_suffix('-'));
    rest.is_some_and(|random| !random.is_empty())
}

/// Clears up after renames cut short while their old name was set aside, as
/// `LocalFs` does it where the filesystem takes no rename flags
/// ([`duet_vfs::local::set_aside_for`]).
///
/// A private file is removed if it is certainly a second name: of the moved
/// file, or of what is at the old name again. In the first case the rename
/// had finished, whatever was saved at the old name since, unless the old
/// name leads to that file as well; the second says nothing about it (a link
/// to the source can have been there before). In every other case the file is
/// left where it is: the name alone does not say that it is Duet's, nor that
/// nobody wants it.
///
/// The names of the failed steps are looked for as well: what a rename that
/// ended half done said about them was lost with the process.
async fn settle_set_aside(
    fs: &dyn FileSystem,
    plan: &Plan,
    may: May<'_>,
    report: &RecoveryReport,
) -> Result<Cleared> {
    use duet_vfs::local::set_aside_for;
    let mut cleared = Cleared {
        left: Vec::new(),
        unseen: Vec::new(),
        left_alone: Vec::new(),
        gone: Vec::new(),
        finished: BTreeSet::new(),
        not_of_its_source: Vec::new(),
        answered: Vec::new(),
    };
    let mut listed: HashMap<VPath, Vec<VPath>> = HashMap::new();
    let landed = landings(&report.plan);
    let failed = report.unsuccessful_steps.iter();
    for &index in report.incomplete_steps.iter().chain(failed) {
        // Only a rename step leaves any: a copy goes from and to its own
        // staging name, which is never set aside.
        let Some(Step::Rename { source, dest, .. }) = where_it_landed(&report.plan, &landed, index)
        else {
            continue;
        };
        let (Some(dir), Some(name)) = (source.parent(), source.inner().file_name()) else {
            continue;
        };
        if out_of_reach(fs, &source) {
            continue;
        }
        if !listed.contains_key(&dir)
            && let Some(why) = may.forbids(fs, &dir).await
        {
            cleared.unseen.push((dir.clone(), why));
            listed.insert(dir.clone(), Vec::new());
        }
        if !listed.contains_key(&dir) {
            let private = match private_files(fs, &dir).await {
                Ok(private) => private,
                // Nothing can be renamed there without its name either.
                Err(e) if e.kind() == ErrorKind::Permission => Vec::new(),
                Err(e) => {
                    cleared.unseen.push((dir.clone(), e));
                    Vec::new()
                }
            };
            if private.is_empty() && why_untouchable(fs, plan, &source).await.is_some() {
                cleared.gone.push(dir.clone());
            }
            listed.insert(dir.clone(), private);
        }
        let mut vanished = false;
        for aside in &listed[&dir] {
            let of_this_one = |n| set_aside_for(n, name);
            if !aside.inner().file_name().is_some_and(of_this_one) {
                continue;
            }
            let of_moved = second_name(fs, aside, &dest).await;
            let of_source = second_name(fs, aside, &source).await;
            if (of_moved || of_source) && remove_if_present(fs, aside).await.is_ok() {
                if of_moved && !of_source {
                    cleared.finished.insert(index);
                }
            } else if is_absent(fs, aside).await {
                vanished = true;
            } else if !cleared.left.contains(aside) {
                cleared.left.push(aside.clone());
            }
        }
        // It was listed a moment ago: the drive may have gone since, and the
        // file with it.
        if vanished
            && !cleared.unseen.iter().any(|(seen, _)| *seen == dir)
            && let Some(why) = why_untouchable(fs, plan, &source).await
        {
            cleared.unseen.push((dir, why));
        }
    }
    Ok(cleared)
}

/// The files set aside in `dir`; the scratch files beside them are removed.
/// One that cannot be is empty and stays: what was set aside matters more.
async fn private_files(fs: &dyn FileSystem, dir: &VPath) -> Result<Vec<VPath>> {
    let scratch = format!("-{}", duet_vfs::local::LINK_NUMBERS_SCRATCH);
    let ours = |n: &str| {
        n.starts_with(".duet-partial-") && (n.ends_with(".renamed") || n.ends_with(&scratch))
    };
    let mut private = Vec::new();
    for path in siblings(fs, dir, ours).await? {
        if path
            .inner()
            .file_name()
            .is_some_and(|n| n.ends_with(&scratch))
        {
            let _ = remove_if_present(fs, &path).await;
        } else {
            private.push(path);
        }
    }
    Ok(private)
}

/// Whether `a` and `b` are certainly two names of one file. Equal inode
/// numbers alone are not enough: a driver may make them up.
async fn second_name(fs: &dyn FileSystem, a: &VPath, b: &VPath) -> bool {
    let (Ok(a), Ok(b)) = (fs.stat(a, false).await, fs.stat(b, false).await) else {
        return false;
    };
    !a.is_dir()
        && a.dev.is_some()
        && a.ino.is_some()
        && (a.dev, a.ino) == (b.dev, b.ino)
        && (a.kind, a.size, a.modified) == (b.kind, b.size, b.modified)
        // (Behind FUSE either count may be from before the link, and a time
        // from before the last write: then the file is left, and reported.)
        && (a.nlink > Some(1) || b.nlink > Some(1))
}

/// Whether `path` is in a mount `fs` can neither have written to nor
/// clean up: `fs` is the local backend and `path` is not local. Any other
/// backend (the mount router) is asked, and its error keeps the journal.
fn out_of_reach(fs: &dyn FileSystem, path: &VPath) -> bool {
    fs.scheme() == "file" && !path.mount().is_local()
}

async fn remove_if_present(fs: &dyn FileSystem, path: &VPath) -> Result<()> {
    match fs.remove(path, RemoveKind::File).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => match path.parent() {
            Some(dir) if file_in_the_way(fs, &dir).await.is_some() => Ok(()),
            _ => Err(e),
        },
    }
}

/// Removes every entry of `dir` named like a backend staging sibling of
/// `final_name` (`.duet-partial-<rand>-<final_name>`, the shape
/// `duet_vfs::local`'s `open_write` uses). A directory that cannot be
/// listed because it is not there, or a file is in its place, has nothing to
/// sweep.
pub(crate) async fn remove_staging_siblings(
    fs: &dyn FileSystem,
    dir: &VPath,
    final_name: &str,
) -> Result<()> {
    let suffix = format!("-{final_name}");
    let stale = siblings(fs, dir, |name| {
        name.starts_with(".duet-partial-")
            && name.ends_with(&suffix)
            && name.len() > ".duet-partial-".len() + suffix.len()
    })
    .await;
    let stale = match stale {
        // (The job met it, and skipped what was to go below it.)
        Err(_) if file_in_the_way(fs, dir).await.is_some() => return Ok(()),
        stale => stale?,
    };
    for path in stale {
        remove_if_present(fs, &path).await?;
    }
    Ok(())
}

/// The entries of `dir` whose name is `wanted`; none if it is not there.
pub(crate) async fn siblings(
    fs: &dyn FileSystem,
    dir: &VPath,
    wanted: impl Fn(&str) -> bool,
) -> Result<Vec<VPath>> {
    let mut found: Vec<VPath> = Vec::new();
    let mut chunks = fs.read_dir(dir, ListOpts::names_only());
    while let Some(chunk) = chunks.next().await {
        let entries = match chunk {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        for entry in entries {
            if wanted(&entry.name)
                && let Ok(path) = dir.join(&entry.name)
            {
                found.push(path);
            }
        }
    }
    Ok(found)
}

/// Where each output published under an alternate name is, by step.
fn landings(plan: &Plan) -> HashMap<u32, &VPath> {
    plan.landed
        .iter()
        .map(|landing| (landing.step_index, &landing.dest))
        .collect()
}

/// Step `index`, with its paths where the journal says they are: an output
/// published under an alternate name (`landed`: [`landings`]) is looked for
/// there, its own and the one it follows.
fn where_it_landed(plan: &Plan, landed: &HashMap<u32, &VPath>, index: u32) -> Option<Step> {
    let landed = |index: u32| landed.get(&index).map(|at| (*at).clone());
    let mut step = plan.steps.get(index as usize)?.clone();
    if let Some(producer) = step.depends_on()
        && let Some(alternate) = landed(producer)
        && let planned = plan
            .steps
            .get(producer as usize)
            .and_then(Step::written_path)
        && let Some(path) = step.followed_path_mut()
        && planned == Some(path)
    {
        *path = alternate;
    }
    if let Some(alternate) = landed(index) {
        step.set_written_path(alternate);
    }
    Some(step)
}

/// Whether `step`'s effect is already fully on disk -- the "recovery
/// infers success" half of `docs/crash-safety.md`'s "after the side
/// effect, before `Completion` is durable" rows. Conservative by
/// construction: `true` only on positive evidence, `false` for anything
/// uncertain or unreadable, because a wrong `false` costs a redo while a
/// wrong `true` would leave work undone.
///
/// Kinds a redo cannot harm (`CreateDir`, `SetMeta`, `Verify`) are never
/// inferred: re-running them *is* the cheap, exact answer. Nor is `Skip`,
/// which has no effect to find: redoing it is what puts the entry back in
/// front of the user, in the resumed job's report.
async fn already_took_effect(fs: &dyn FileSystem, step: &Step) -> bool {
    match step {
        Step::CreateDir { .. } | Step::SetMeta { .. } | Step::Verify { .. } | Step::Skip { .. } => {
            false
        }
        // Published (the rename is the last thing a copy does) with the
        // source's exact bytes. Content, not size or timestamps: a
        // destination that merely looks right is not evidence, and a
        // pre-existing different file at `dest` must still go through the
        // job's conflict policy.
        Step::CopyFile { source, dest, .. } | Step::Reflink { source, dest, .. } => {
            same_file_content(fs, source, dest).await
        }
        // The entry is at `dest` and no longer at `source`.
        Step::Rename { source, dest, .. } => {
            is_absent(fs, source).await && fs.stat(dest, false).await.is_ok()
        }
        // `dest` is another name for `source`'s inode, or a copy of what the
        // link stands for.
        Step::Link {
            source,
            dest,
            original,
            ..
        } => {
            let linked = match (fs.stat(source, false).await, fs.stat(dest, false).await) {
                (Ok(a), Ok(b)) => {
                    a.dev.is_some() && a.dev == b.dev && a.ino.is_some() && a.ino == b.ino
                }
                _ => false,
            };
            linked
                || match original {
                    Some(original) => same_file_content(fs, original, dest).await,
                    None => false,
                }
        }
        // A symlink at `link_path` storing exactly `target` -- the text
        // as written, so a relative or dangling target compares as readily
        // as an absolute one.
        Step::Symlink {
            target, link_path, ..
        } => fs.stat(link_path, false).await.is_ok_and(|meta| {
            meta.kind.is_symlink() && meta.symlink_target.as_deref() == Some(target.as_str())
        }),
        Step::Remove { target, .. } => is_absent(fs, target).await,
        // The sidecar exists with exactly the planned content.
        Step::WriteTrashInfo { info_path, content } => is_written(fs, info_path, content).await,
    }
}

/// Whether `path` is a file of exactly this content.
pub(crate) async fn is_written(fs: &dyn FileSystem, path: &VPath, content: &str) -> bool {
    read_small_file(fs, path, content.len() as u64)
        .await
        .is_some_and(|bytes| bytes == content.as_bytes())
}

/// `true` only when `stat` positively reports `NotFound` -- a permission
/// error or an I/O error is not evidence of absence.
pub(crate) async fn is_absent(fs: &dyn FileSystem, path: &VPath) -> bool {
    matches!(fs.stat(path, false).await, Err(e) if e.kind() == ErrorKind::NotFound)
}

/// Reads `path` whole if it is a regular file of exactly `expected_len`
/// bytes; `None` otherwise.
async fn read_small_file(fs: &dyn FileSystem, path: &VPath, expected_len: u64) -> Option<Vec<u8>> {
    let meta = fs.stat(path, false).await.ok()?;
    if !meta.kind.is_file() || meta.size != expected_len {
        return None;
    }
    let mut reader = fs.open_read(path).await.ok()?;
    let mut bytes = Vec::with_capacity(expected_len as usize);
    reader.read_to_end(&mut bytes).await.ok()?;
    Some(bytes)
}

/// `true` when `a` and `b` are both regular files with identical bytes.
/// Sizes are compared first, so the full read only ever happens for the
/// handful of files that were mid-publish when the process died.
/// `false` also when one cannot be read.
async fn same_file_content(fs: &dyn FileSystem, a: &VPath, b: &VPath) -> bool {
    compare_content(fs, a, b).await.unwrap_or(false)
}

/// See [`same_file_content`].
async fn compare_content(fs: &dyn FileSystem, a: &VPath, b: &VPath) -> Result<bool> {
    compare(fs, a, b, true).await
}

/// Whether `a` and `b` are files with the same content, or, unless the `whole` of
/// `b` is asked for, `b` begins with all that is in `a`.
async fn compare(fs: &dyn FileSystem, a: &VPath, b: &VPath, whole: bool) -> Result<bool> {
    let (meta_a, meta_b) = (fs.stat(a, false).await?, fs.stat(b, false).await?);
    let sizes_fit = match whole {
        true => meta_a.size == meta_b.size,
        false => meta_a.size <= meta_b.size,
    };
    if !meta_a.kind.is_file() || !meta_b.kind.is_file() || !sizes_fit {
        return Ok(false);
    }
    let (mut reader_a, mut reader_b) = (fs.open_read(a).await?, fs.open_read(b).await?);
    let failed = |at: &VPath, e| Box::new(VfsError::from_io(e).with_path(at.clone()));
    const CHUNK: usize = 1024 * 1024;
    let mut buf_a = vec![0u8; CHUNK];
    let mut buf_b = vec![0u8; CHUNK];
    loop {
        let n = read_full(&mut *reader_a, &mut buf_a)
            .await
            .map_err(|e| failed(a, e))?;
        let m = read_full(&mut *reader_b, &mut buf_b)
            .await
            .map_err(|e| failed(b, e))?;
        if n > m || whole && n < m || buf_a[..n] != buf_b[..n] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

/// Fills `buf` as far as the stream allows, so two streams that chunk
/// their reads differently still compare block for block. Returns the
/// number of bytes read; less than `buf.len()` only at end of stream.
async fn read_full(
    reader: &mut dyn duet_vfs::AsyncReadSeek,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// The full on-disk path of one orphaned `.duet-partial-*` file named in
/// `report.orphaned_partials`, for the "discard" action to actually
/// delete. Mirrors `executor.rs`'s own `copy_file_step` derivation
/// exactly (`dest.parent()` then `.join(partial_name)`) -- that's the only
/// place a partial's path is ever constructed, so this must match it
/// byte for byte or discard will silently no-op against the wrong path.
///
/// `None` if `step_index` doesn't point at a step that stages
/// ([`Step::staged_beside`]) in `report.plan` (shouldn't happen, but a stale/foreign
/// `step_index` degrades safely rather than panicking), or if `dest` has
/// no parent (a destination at a mount root -- `VPath::parent` returning
/// `None`) or `partial_name` fails to parse as a single path component
/// (`VPath::join`'s own validation).
pub fn orphaned_partial_path(
    report: &RecoveryReport,
    step_index: u32,
    partial_name: &str,
) -> Option<VPath> {
    let step = report.plan.steps.get(step_index as usize)?;
    step.staged_beside()?.parent()?.join(partial_name).ok()
}

#[cfg(test)]
mod tests {
    use duet_types::{MountId, Timestamp, UnixPathBuf};

    use super::*;
    use crate::conflict::ConflictPolicy;
    use crate::job::{JobId, JobKind};
    use crate::plan::PlanOptions;
    use crate::step::{RemoveMode, Step};

    fn vpath(p: &str) -> VPath {
        VPath::new(MountId::local(), UnixPathBuf::new(p).unwrap())
    }

    fn create_dir(path: &str) -> Step {
        Step::CreateDir {
            dest: vpath(path),
            mode: Some(0o755),
        }
    }

    fn copy_file(name: &str, size: u64) -> Step {
        Step::CopyFile {
            source: vpath(&format!("/src/{name}")),
            dest: vpath(&format!("/dst/{name}")),
            size,
            conflict: None,
        }
    }

    fn reflink(name: &str, size: u64) -> Step {
        Step::Reflink {
            source: vpath(&format!("/src/{name}")),
            dest: vpath(&format!("/dst/{name}")),
            size,
            conflict: None,
        }
    }

    fn remove(target: &str, depends_on: Option<u32>) -> Step {
        Step::Remove {
            target: vpath(target),
            mode: RemoveMode::File,
            depends_on,
        }
    }

    /// A four-step copy plan: create the destination directory, then copy
    /// three files into it -- the same shape `rerun.rs`'s own
    /// `four_step_plan` uses, so the two modules' tests stay easy to
    /// compare side by side.
    fn four_step_plan() -> Plan {
        Plan::new(
            vec![
                create_dir("/dst"),
                copy_file("a.txt", 100),
                copy_file("b.txt", 200),
                copy_file("c.txt", 300),
            ],
            PlanOptions {
                default_conflict: ConflictPolicy::OverwriteIfOlder,
                verify: true,
                ..PlanOptions::default()
            },
        )
    }

    fn no_journals() -> &'static Path {
        Path::new("/there are no journals here")
    }

    fn report_with(plan: Plan, incomplete_steps: Vec<u32>) -> RecoveryReport {
        RecoveryReport {
            job_id: JobId(1),
            kind: JobKind::Copy,
            plan,
            incomplete_steps,
            orphaned_partials: Vec::new(),
            withdrawn: Vec::new(),
            unsuccessful_steps: Vec::new(),
            not_started_steps: Vec::new(),
            last_outcome: None,
        }
    }

    /// One copy into `dst` in `dir`, in flight when the process died, with
    /// its partial.
    async fn interrupted_copy(dir: &std::path::Path) -> RecoveryReport {
        let at = |name: &str| vpath(dir.join(name).to_str().unwrap());
        std::fs::create_dir(dir.join("dst")).unwrap();
        std::fs::create_dir(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a"), b"content").unwrap();
        let steps = vec![Step::CopyFile {
            source: at("src/a"),
            dest: at("dst/a"),
            size: 7,
            conflict: None,
        }];
        let mut plan = Plan::new(steps, PlanOptions::default());
        plan.roots = [
            ("dst", AnchorRole::Destination),
            ("src", AnchorRole::Source),
        ]
        .map(|(name, role)| crate::JobRoot {
            path: at(name),
            identity: None,
            born: None,
            mount: None,
            role,
        })
        .to_vec();
        plan.record_root_identities(&duet_vfs::LocalFs).await;
        std::fs::write(dir.join("dst/.duet-partial-1-a"), b"cont").unwrap();
        let mut report = report_with(plan, vec![0]);
        report.orphaned_partials = vec![(0, ".duet-partial-1-a".to_string())];
        report
    }

    /// Which side was refused, and how.
    async fn refused(report: &RecoveryReport) -> (AnchorRole, ErrorKind) {
        match prepare_resume(&duet_vfs::LocalFs, report, no_journals()).await {
            Err(ResumeError::Away { role, error }) => (role, error.kind()),
            other => panic!("not refused: {other:?}"),
        }
    }

    /// A folder of the job is away, or another one is there: a resume says
    /// so and touches nothing, and works once it is back.
    #[tokio::test]
    async fn a_resume_decides_nothing_while_a_folder_of_the_job_is_away() {
        for (name, role) in [
            ("dst", AnchorRole::Destination),
            ("src", AnchorRole::Source),
        ] {
            let dir = tempfile::TempDir::new().unwrap();
            let report = interrupted_copy(dir.path()).await;
            let (folder, away) = (dir.path().join(name), dir.path().join("away"));
            let partial = |of: &std::path::Path| of.join(".duet-partial-1-a").exists();

            std::fs::rename(&folder, &away).unwrap();
            assert_eq!(refused(&report).await, (role, ErrorKind::NotFound));
            std::fs::create_dir(&folder).unwrap();
            assert_eq!(refused(&report).await, (role, ErrorKind::Fatal));
            assert!(partial(&away) || partial(&dir.path().join("dst")));

            std::fs::remove_dir(&folder).unwrap();
            std::fs::rename(&away, &folder).unwrap();
            let resume = prepare_resume(&duet_vfs::LocalFs, &report, no_journals())
                .await
                .unwrap();
            assert_eq!(resume.redo, [0]);
            assert!(!partial(&dir.path().join("dst")));
        }
    }

    /// After a reboot the same folders can have another device number: they
    /// are known by inode number and time of birth, and by nothing less.
    #[tokio::test]
    async fn a_resume_knows_its_folders_under_another_device_number() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut report = interrupted_copy(dir.path()).await;
        let now = report.plan.roots.clone();
        if now[0].born.is_none() {
            eprintln!("skipped: no birth times on this filesystem");
            return;
        }
        for root in &mut report.plan.roots {
            root.identity = root.identity.map(|(dev, ino)| (dev + 1, ino));
        }

        let mut other = report.clone();
        other.plan.roots[0].born = now[0].born.map(|t| Timestamp::new(t.secs - 1, t.nanos));
        assert_eq!(
            refused(&other).await,
            (AnchorRole::Destination, ErrorKind::Fatal)
        );
        other.plan.roots[0].born = None;
        assert_eq!(
            refused(&other).await,
            (AnchorRole::Destination, ErrorKind::Fatal)
        );
        assert!(dir.path().join("dst/.duet-partial-1-a").exists());

        let resume = prepare_resume(&duet_vfs::LocalFs, &report, no_journals())
            .await
            .unwrap();
        assert_eq!(resume.plan.roots, now, "the resumed job's own guard");
        assert!(!dir.path().join("dst/.duet-partial-1-a").exists());
    }

    /// The job's folder is another one now, or cannot be told any more: a
    /// discard touches nothing there, says which partial may be left, and is
    /// done. (It would be offered at every start for ever.) One that cannot
    /// be removed for another reason still keeps the job.
    #[tokio::test]
    async fn a_discard_ends_although_the_jobs_folder_is_another_one() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut report = interrupted_copy(dir.path()).await;
        let partial = dir.path().join("dst/.duet-partial-1-a");
        report.plan.steps.push(Step::WriteTrashInfo {
            info_path: vpath(dir.path().join("dst/a.trashinfo").to_str().unwrap()),
            content: "x".into(),
        });
        report.incomplete_steps.push(1);
        std::fs::rename(dir.path().join("dst"), dir.path().join("away")).unwrap();
        let folder = vpath(dir.path().join("dst").to_str().unwrap());
        // The stick is not plugged in: nothing is there at all.
        let discarded = discard_orphaned_partials(&duet_vfs::LocalFs, &report, no_journals())
            .await
            .unwrap();
        assert_eq!(discarded.partials, [vpath(partial.to_str().unwrap())]);
        assert_eq!(discarded.unseen, std::slice::from_ref(&folder));
        std::fs::create_dir(dir.path().join("dst")).unwrap();
        // Somebody else's, of that very name.
        std::fs::write(&partial, b"theirs").unwrap();
        let discarded = discard_orphaned_partials(&duet_vfs::LocalFs, &report, no_journals())
            .await
            .unwrap();
        assert_eq!(
            discarded.partials,
            [vpath(partial.to_str().unwrap())],
            "{discarded:?}"
        );
        assert_eq!(discarded.unseen, [folder]);
        assert_eq!(std::fs::read(&partial).unwrap(), b"theirs");
        assert_eq!(
            refused(&report).await,
            (AnchorRole::Destination, ErrorKind::Fatal)
        );

        let dir = tempfile::TempDir::new().unwrap();
        let report = interrupted_copy(dir.path()).await;
        let partial = dir.path().join("dst/.duet-partial-1-a");
        std::fs::remove_file(&partial).unwrap();
        std::fs::create_dir(&partial).unwrap();
        discard_orphaned_partials(&duet_vfs::LocalFs, &report, no_journals())
            .await
            .unwrap_err();
    }

    /// Only where nothing will ever tell the folder again is the user told
    /// that the job cannot be resumed.
    #[test]
    fn a_folder_that_is_never_known_again_is_told_from_one_that_is_away() {
        let error = || VfsError::new(ErrorKind::Fatal, "refused");
        let of = |error| ResumeError::of(AnchorRole::Source, Box::new(error));
        assert!(matches!(of(error()), ResumeError::Away { .. }));
        assert!(matches!(
            of(error().with_source(NeverKnownAgain)),
            ResumeError::NeverAgain { .. }
        ));
    }

    /// A folder that is not there is given up only if it was on a FAT or
    /// exFAT drive that is certainly not mounted any more: that drive plugged
    /// in again would be refused as well.
    #[tokio::test]
    async fn a_missing_folder_is_given_up_only_if_its_drive_cannot_be_known_again() {
        let dir = tempfile::TempDir::new().unwrap();
        let report = interrupted_copy(dir.path()).await;
        let Some(is) = report.plan.roots[0].mount.clone() else {
            eprintln!("skipped: no mount ids");
            return;
        };
        assert!(!is.lent, "not on FAT");
        for name in ["dst", "src"] {
            std::fs::rename(dir.path().join(name), dir.path().join(name.to_uppercase())).unwrap();
        }
        // No drive has this number, nor any mount an id so far on.
        const NONE: u64 = 0xfff_0000_0000;
        const NO_MOUNT: u64 = 1 << 40;
        let dev = report.plan.roots[0].identity.unwrap().0;
        let refused = async |kind, role: AnchorRole, dev, boot: &str, lent| {
            let mut report = report.clone();
            report.kind = kind;
            report.plan.roots.retain(|root| root.role == role);
            report.plan.roots[0].identity = Some((dev, 7));
            report.plan.roots[0].mount = Some(crate::plan::RootMount {
                id: is.id + if dev == NONE { NO_MOUNT } else { 0 },
                boot: boot.to_string(),
                lent,
            });
            match prepare_resume(&duet_vfs::LocalFs, &report, no_journals()).await {
                Err(ResumeError::NeverAgain { role: of, error }) => {
                    assert_eq!((of, error.kind()), (role, ErrorKind::NotFound));
                    Some(true)
                }
                Err(ResumeError::Away { .. }) => Some(false),
                Ok(_) => None,
                Err(other) => panic!("{other:?}"),
            }
        };
        let (dst, src) = (AnchorRole::Destination, AnchorRole::Source);
        let delete = JobKind::Delete { permanent: true };
        for (lent, dev, boot, given_up) in [
            (true, NONE, &*is.boot, true),
            (true, dev, "another boot", true),
            // Renamed or deleted: the drive is there.
            (true, dev, &*is.boot, false),
            (false, NONE, "another boot", false),
        ] {
            let case = format!("lent {lent}, device {dev:x}, {boot}");
            for (kind, role) in [(JobKind::Copy, dst), (JobKind::Move, src)] {
                let found = refused(kind, role, dev, boot, lent).await;
                assert_eq!(found, Some(given_up), "{case}");
            }
            // A delete can have removed its folder itself, not its drive.
            let found = refused(delete, src, dev, boot, lent).await;
            assert_eq!(found, given_up.then_some(true), "{case}");
        }
    }

    /// Two folders are missing, one of them lost for good: whichever comes
    /// first, the job waits for the other, and is given up only if neither
    /// can come back.
    #[tokio::test]
    async fn a_job_is_given_up_only_if_no_folder_is_worth_waiting_for() {
        let dir = tempfile::TempDir::new().unwrap();
        let whole = interrupted_copy(dir.path()).await;
        let Some(is) = whole.plan.roots[0].mount.clone() else {
            eprintln!("skipped: no mount ids");
            return;
        };
        let is_lost = async |report: &RecoveryReport| match prepare_resume(
            &duet_vfs::LocalFs,
            report,
            no_journals(),
        )
        .await
        {
            Err(ResumeError::NeverAgain { .. }) => true,
            Err(ResumeError::Away { .. }) => false,
            other => panic!("{other:?}"),
        };
        for role in [AnchorRole::Source, AnchorRole::Destination] {
            let mut report = whole.clone();
            let roots = &mut report.plan.roots;
            roots.retain(|root| root.role != role);
            for name in ["one", "two"] {
                let mut root = whole.plan.roots[0].clone();
                root.path = vpath(dir.path().join(name).to_str().unwrap());
                root.role = role;
                roots.push(root);
            }
            for (one, two) in [(true, false), (false, true), (true, true), (false, false)] {
                let last = report.plan.roots.len() - 2;
                for (root, lost) in report.plan.roots[last..].iter_mut().zip([one, two]) {
                    root.mount = Some(crate::plan::RootMount {
                        boot: "another boot".into(),
                        lent: lost,
                        ..is.clone()
                    });
                }
                assert_eq!(is_lost(&report).await, one && two, "{role:?} {one} {two}");
            }
        }
    }

    /// A partial that may be another program's file is not called one the user
    /// can delete, neither while its folder is away nor once it is back.
    #[tokio::test]
    async fn a_withdrawn_partial_is_named_to_be_looked_at_wherever_the_drive_is() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut report = interrupted_copy(dir.path()).await;
        report.withdrawn = vec![0];
        let partial = dir.path().join("dst/.duet-partial-1-a");
        let (dst, away) = (dir.path().join("dst"), dir.path().join("away"));
        for back in [false, true] {
            let (from, to) = if back { (&away, &dst) } else { (&dst, &away) };
            std::fs::rename(from, to).unwrap();
            let discarded = discard_orphaned_partials(&duet_vfs::LocalFs, &report, no_journals())
                .await
                .unwrap();
            assert_eq!(discarded.left, [vpath(partial.to_str().unwrap())]);
            assert!(discarded.partials.is_empty(), "back: {back}: {discarded:?}");
        }
        assert_eq!(std::fs::read(&partial).unwrap(), b"cont");
    }

    /// A rename was cut short and its folder is away, or another one is there:
    /// what it may have set aside cannot be named, so its folder is. With one
    /// of two folders deleted a resume still does the rest.
    #[tokio::test]
    async fn the_folder_of_a_file_set_aside_is_named_while_it_is_away() {
        let dir = tempfile::TempDir::new().unwrap();
        let at = |name: &str| vpath(dir.path().join(name).to_str().unwrap());
        let mut report = interrupted_copy(dir.path()).await;
        report.kind = JobKind::Move;
        report.orphaned_partials.clear();
        std::fs::remove_file(dir.path().join("dst/.duet-partial-1-a")).unwrap();
        std::fs::create_dir(dir.path().join("other")).unwrap();
        let mut other = report.plan.roots[1].clone();
        (other.path, other.identity) = (at("other"), None);
        report.plan.roots.push(other);
        report.plan.record_root_identities(&duet_vfs::LocalFs).await;
        report.plan.steps = vec![Step::Rename {
            source: at("src/a"),
            dest: at("dst/a"),
            conflict: None,
            depends_on: None,
        }];
        let unseen = async |report: &RecoveryReport| {
            let discarded = discard_orphaned_partials(&duet_vfs::LocalFs, report, no_journals());
            discarded.await.unwrap().unseen
        };
        assert!(unseen(&report).await.is_empty());
        std::fs::rename(dir.path().join("src"), dir.path().join("away")).unwrap();
        assert_eq!(unseen(&report).await, [at("src")]);
        prepare_resume(&duet_vfs::LocalFs, &report, no_journals())
            .await
            .unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        assert_eq!(unseen(&report).await, [at("src")]);
    }

    /// A delete or a rename may have taken its folder away itself, so one
    /// that is gone is no reason to refuse; another one in its place is.
    #[tokio::test]
    async fn a_resumed_delete_needs_its_folder_only_if_another_one_is_there() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut report = interrupted_copy(dir.path()).await;
        report.kind = JobKind::Delete { permanent: true };
        report.orphaned_partials.clear();
        report.plan.roots.remove(0);
        report.plan.steps = vec![Step::Remove {
            target: vpath(dir.path().join("src/a").to_str().unwrap()),
            mode: RemoveMode::File,
            depends_on: None,
        }];
        std::fs::rename(dir.path().join("src"), dir.path().join("away")).unwrap();
        let resume = prepare_resume(&duet_vfs::LocalFs, &report, no_journals())
            .await
            .unwrap();
        assert!(resume.plan.steps.is_empty());
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a"), b"theirs").unwrap();
        assert_eq!(
            refused(&report).await,
            (AnchorRole::Source, ErrorKind::Fatal)
        );
    }

    /// The report never speaks of a source that is gone, or that there was
    /// none of.
    #[test]
    fn a_reason_mentions_only_a_source_that_is_there() {
        for why in [Why::Changed, Why::InTheWay, Why::CannotTell("x".into())] {
            let kept = Kept::new(why, &vpath("/dst/f"), false);
            assert!(!kept.reason(JobKind::Move).contains("source"));
            let kept = Kept {
                source: true,
                ..kept
            };
            assert!(kept.reason(JobKind::Move).contains("source was kept"));
        }
    }

    /// Links and folders are flushed at the very end of a job. An
    /// interrupted one never got there, so a power cut may have taken one
    /// its journal calls done: it is made again, and what is there is not.
    #[tokio::test]
    async fn a_link_or_folder_lost_after_its_completion_is_made_again() {
        let dir = tempfile::TempDir::new().unwrap();
        let at = |name: &str| vpath(dir.path().join(name).to_str().unwrap());
        let link = |name: &str| Step::Symlink {
            target: "nowhere".into(),
            link_path: at(name),
            depends_on: None,
        };
        std::os::unix::fs::symlink("nowhere", dir.path().join("kept")).unwrap();
        let steps = vec![
            link("kept"),
            link("lost"),
            create_dir(at("lost-folder").inner().as_str()),
            link("never-reached"),
        ];
        let mut report = report_with(Plan::new(steps, PlanOptions::default()), Vec::new());
        report.not_started_steps = vec![3];
        let resumed = prepare_resume(&duet_vfs::LocalFs, &report, no_journals())
            .await
            .unwrap();
        assert_eq!(resumed.redo, vec![1, 2, 3]);
        // One that ended is not looked at: it settled them, or said that it
        // could not -- or it was cancelled, and vouched for nothing.
        report.last_outcome = Some(crate::job::JobOutcome::Cancelled);
        let resumed = prepare_resume(&duet_vfs::LocalFs, &report, no_journals())
            .await
            .unwrap();
        assert!(resumed.redo.is_empty());
    }

    /// The user may act between this and the resumed job, too: what is
    /// made again goes to a free name or nowhere, however the plan answers
    /// conflicts, and a removal that was carried out is not repeated.
    #[tokio::test]
    async fn what_a_resume_makes_again_can_replace_nothing() {
        let (src, dst) = (
            tempfile::TempDir::new().unwrap(),
            tempfile::TempDir::new().unwrap(),
        );
        let from = |name: &str| vpath(src.path().join(name).to_str().unwrap());
        let to = |name: &str| vpath(dst.path().join(name).to_str().unwrap());
        for name in ["f", "h", "i"] {
            std::fs::write(src.path().join(name), b"content").unwrap();
        }
        let copy = |name: &str| Step::CopyFile {
            source: from(name),
            dest: to(name),
            size: 7,
            conflict: Some(ConflictPolicy::Overwrite),
        };
        let removal = |name: &str, gate| Step::Remove {
            target: from(name),
            mode: RemoveMode::File,
            depends_on: Some(gate),
        };
        let mut plan = Plan::new(
            vec![
                copy("f"), // 0: done, says the journal, and is not there
                Step::Link {
                    source: to("f"),
                    dest: to("g"),
                    original: None,
                    depends_on: Some(0),
                },
                copy("h"),       // 2: was to go under another name
                copy("i"),       // 3: never reached
                removal("f", 0), // 4: still to come
                removal("g", 1), // 5: carried out
            ],
            PlanOptions::default(),
        );
        std::fs::write(dst.path().join("h"), b"theirs").unwrap();
        plan.landed.push(crate::plan::Landing {
            step_index: 2,
            dest: to("h (2)"),
        });
        let mut report = report_with(plan, vec![2]);
        report.not_started_steps = vec![3, 4];
        let resume = prepare_resume(&duet_vfs::LocalFs, &report, no_journals())
            .await
            .unwrap();
        assert_eq!(resume.redo, vec![0, 1, 2, 3, 4]);
        let policies: Vec<_> = resume
            .plan
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::CopyFile { conflict, .. } => *conflict,
                _ => None,
            })
            .collect();
        assert_eq!(
            policies,
            [
                ConflictPolicy::Skip,
                ConflictPolicy::AutoRename,
                ConflictPolicy::Overwrite
            ]
        );
    }

    #[test]
    fn plan_from_recovery_rebuilds_exactly_the_incomplete_steps_in_order() {
        let plan = four_step_plan();
        let report = report_with(plan, vec![1, 3]);

        let redo = plan_from_recovery(&report);

        assert_eq!(
            redo.steps,
            vec![copy_file("a.txt", 100), copy_file("c.txt", 300)]
        );
    }

    #[test]
    fn an_empty_incomplete_steps_list_produces_a_valid_empty_plan() {
        let plan = four_step_plan();
        let report = report_with(plan, Vec::new());

        let redo = plan_from_recovery(&report);

        assert!(redo.steps.is_empty());
        assert_eq!(redo.totals, crate::plan::PlanTotals::default());
    }

    /// A dependency on a step that *isn't* being resumed (it already
    /// completed before the crash) has nothing left to gate on -- cleared,
    /// not left dangling at a stale index. Ported from `rerun.rs`'s own
    /// `a_dependency_on_a_step_outside_the_redo_set_is_cleared`.
    #[test]
    fn a_dependency_outside_the_incomplete_set_is_cleared() {
        let plan = Plan::new(
            vec![
                copy_file("a.txt", 10),        // 0: completed before crash
                remove("/src/a.txt", Some(0)), // 1: interrupted, dep completed
            ],
            PlanOptions::default(),
        );
        let report = report_with(plan, vec![1]);

        let redo = plan_from_recovery(&report);

        assert_eq!(redo.steps.len(), 1);
        assert_eq!(
            redo.steps[0].depends_on(),
            None,
            "step 0 completed before the crash, so there is nothing left to wait for"
        );
    }

    /// Both the barrier step and its dependent are being resumed together,
    /// so the gate still means something -- remapped to the barrier's new
    /// index, not its original one. Ported from `rerun.rs`'s own
    /// `a_dependency_inside_the_redo_set_is_remapped_to_its_new_index`.
    #[test]
    fn a_dependency_inside_the_incomplete_set_is_remapped_to_its_new_index() {
        let plan = Plan::new(
            vec![
                create_dir("/dst"),            // 0: completed before crash
                copy_file("a.txt", 10),        // 1: interrupted, resumed
                remove("/src/a.txt", Some(1)), // 2: never reached, resumed
            ],
            PlanOptions::default(),
        );
        let report = report_with(plan, vec![1, 2]);

        let redo = plan_from_recovery(&report);

        assert_eq!(redo.steps.len(), 2);
        assert_eq!(
            redo.steps[1].depends_on(),
            Some(0),
            "the Remove must be gated on its copy at the copy's new index 0, not the stale 1"
        );
    }

    #[test]
    fn orphaned_partial_path_derives_the_correct_path_for_a_copy_file_step() {
        let plan = Plan::new(vec![copy_file("a.txt", 10)], PlanOptions::default());
        let report = report_with(plan, vec![0]);

        let path = orphaned_partial_path(&report, 0, ".duet-partial-123-a.txt").unwrap();

        assert_eq!(path, vpath("/dst/.duet-partial-123-a.txt"));
    }

    #[test]
    fn orphaned_partial_path_derives_the_correct_path_for_a_reflink_step() {
        let plan = Plan::new(vec![reflink("b.txt", 20)], PlanOptions::default());
        let report = report_with(plan, vec![0]);

        let path = orphaned_partial_path(&report, 0, ".duet-partial-456-b.txt").unwrap();

        assert_eq!(path, vpath("/dst/.duet-partial-456-b.txt"));
    }

    #[test]
    fn a_link_that_was_copying_leaves_a_partial_that_is_found() {
        let link = Step::Link {
            source: vpath("/dst/a"),
            dest: vpath("/dst/b"),
            original: Some(vpath("/src/b")),
            depends_on: None,
        };
        // A journal from before `original` says no more than this.
        let mut old = serde_json::to_value(&link).unwrap();
        old["Link"].as_object_mut().unwrap().remove("original");
        let read: Step = serde_json::from_value(old).unwrap();
        assert!(matches!(read, Step::Link { original: None, .. }));

        let report = report_with(Plan::new(vec![link], PlanOptions::default()), vec![0]);
        let path = orphaned_partial_path(&report, 0, ".duet-partial-789-b").unwrap();
        assert_eq!(path, vpath("/dst/.duet-partial-789-b"));
    }

    #[test]
    fn orphaned_partial_path_is_none_for_a_non_copy_class_step() {
        let plan = Plan::new(vec![create_dir("/dst")], PlanOptions::default());
        let report = report_with(plan, vec![0]);

        assert_eq!(orphaned_partial_path(&report, 0, ".duet-partial-x"), None);
    }

    #[test]
    fn orphaned_partial_path_is_none_for_an_out_of_range_step_index() {
        let plan = Plan::new(vec![copy_file("a.txt", 10)], PlanOptions::default());
        let report = report_with(plan, vec![0]);

        assert_eq!(orphaned_partial_path(&report, 99, ".duet-partial-x"), None);
    }
    /// The "recovery infers success" row for `Symlink`
    /// (`docs/crash-safety.md`): a link at `link_path` storing exactly the
    /// planned text has already been created. The text is compared as
    /// written, so this holds for the relative and dangling targets a
    /// copied tree is full of -- which is what lets a move resumed after a
    /// crash go on to remove the source link instead of colliding with
    /// its own earlier work and leaving the link in both places.
    #[tokio::test]
    async fn a_symlink_step_is_recognised_as_done_by_the_links_exact_text() {
        let dir = tempfile::TempDir::new().unwrap();
        let at = |name: &str| vpath(dir.path().join(name).to_str().unwrap());
        let step = |name: &str, target: &str| Step::Symlink {
            target: target.to_string(),
            link_path: at(name),
            depends_on: None,
        };
        let fs = duet_vfs::LocalFs;
        for (name, target) in [
            ("relative", "../sibling/file"),
            ("dangling", "no/such/thing"),
            ("absolute", "/etc/hostname"),
            ("untidy", "a//b/../c"),
        ] {
            assert!(!already_took_effect(&fs, &step(name, target)).await);
            std::os::unix::fs::symlink(target, dir.path().join(name)).unwrap();
            assert!(
                already_took_effect(&fs, &step(name, target)).await,
                "{name} -> {target} is on disk exactly as planned"
            );
            assert!(
                !already_took_effect(&fs, &step(name, "something/else")).await,
                "a link with different text is somebody else's"
            );
        }
        // A regular file whose *content* is the target text is not a link.
        std::fs::write(dir.path().join("file"), b"../sibling/file").unwrap();
        assert!(!already_took_effect(&fs, &step("file", "../sibling/file")).await);
    }

    /// A `Skip` has no effect to find. It is always redone, which is what
    /// reports the entry again in the resumed job.
    #[tokio::test]
    async fn a_skip_step_is_never_inferred_done_and_is_resumed_with_the_rest() {
        let skip = Step::Skip {
            path: vpath("/src/pipe"),
            reason: "named pipe (fifo): special files are not copied".to_string(),
        };
        assert!(!already_took_effect(&duet_vfs::LocalFs, &skip).await);

        // Killed after the skip's `Completion` was durable: the report it
        // went into died with the process, so the resume says it again.
        let mut report = report_with(
            Plan::new(vec![skip.clone()], PlanOptions::default()),
            vec![],
        );
        report.unsuccessful_steps = vec![0];
        assert!(report.was_interrupted());
        let resume = prepare_resume(&duet_vfs::LocalFs, &report, no_journals())
            .await
            .unwrap();
        assert_eq!(resume.plan.steps, vec![skip]);
    }
}
