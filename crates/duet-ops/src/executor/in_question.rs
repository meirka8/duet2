// SPDX-License-Identifier: MIT
//! What a job finished on a drive that can have lost it since
//! ([`crate::JobReport::in_question`]).
//!
//! A copy is done once it is flushed under its name, and so it is said. On a
//! drive without a journal that a write then fails to (pulled out, a cable, a
//! failing stick), that is not enough: NTFS keeps a folder's names in an index
//! the kernel's driver rewrites in place, and finished files have been seen to
//! go with what was written after them in the same folder, also with nothing
//! of Duet's in between (`docs/crash-safety.md`, "Drives that fail"). Nothing
//! the drive answers tells which, as long as it is mounted. So when the job is
//! over, every file it finished in a folder of such a drive is named, and the
//! user is asked to compare it. Nothing is written for that, and no journal
//! record: what a crash cuts short here is a report, and a resume makes its own.

use std::collections::{HashMap, HashSet};

use duet_types::VPath;

use super::ExecutorContext;
use crate::drives::{self, Source};
use crate::job::{InQuestion, StepFailure};
use crate::journal::StepOutcome;
use crate::plan::{Plan, is_within};
use crate::step::{RemoveMode, Step};

/// The files of `plan` that the job finished, that are not among `errors`, and
/// whose folder [`drives::is_in_question`] for a job that began at `since`.
pub(super) async fn finished_in_question(
    ctx: &ExecutorContext,
    plan: &Plan,
    since: drives::Moment,
    errors: &[StepFailure],
) -> Vec<InQuestion> {
    // (Nothing is asked of a drive in the common case.)
    if !drives::may_be_in_question(since) {
        return Vec::new();
    }
    let finished = finished(ctx, plan, errors);
    // Whether it is in question, and the drive it is on.
    let mut folders: HashMap<VPath, Option<Option<u64>>> = HashMap::new();
    // One look at a drive for each way the sources went (`DriveCheck`).
    let mut reasons: HashMap<(Option<u64>, Source), String> = HashMap::new();
    let mut found = Vec::new();
    for (step_index, path, source) in finished {
        let Some(folder) = path.parent() else {
            continue;
        };
        let on = match folders.get(&folder) {
            Some(on) => *on,
            None => {
                let on = match drives::is_in_question(&*ctx.fs, &folder, since).await {
                    true => Some(ctx.fs.device_of(&folder).await.ok().and_then(|at| at.dev)),
                    false => None,
                };
                folders.insert(folder.clone(), on);
                on
            }
        };
        let Some(dev) = on else {
            continue;
        };
        let went = match &source {
            Some(_) => Source::Kept,
            None if is_moved(&plan.steps[step_index as usize]) => Source::Gone,
            None => Source::None,
        };
        let reason = match reasons.get(&(dev, went)) {
            Some(reason) => reason.clone(),
            None => {
                let reason = drives::why_in_question(&folder, went).await;
                reasons.insert((dev, went), reason.clone());
                reason
            }
        };
        found.push(InQuestion {
            step_index,
            path,
            source,
            reason,
        });
    }
    found
}

/// Whether the step's source would be gone once it succeeded: a rename; or a
/// copy, link or symlink whose source a removal of the job took away.
fn is_moved(step: &Step) -> bool {
    !matches!(step, Step::Symlink { .. }) && !matches!(step, Step::Link { original: None, .. })
}

/// The steps that succeeded and wrote an entry of their own, by the name it got,
/// with the source that is left to compare it with.
fn finished(
    ctx: &ExecutorContext,
    plan: &Plan,
    errors: &[StepFailure],
) -> Vec<(u32, VPath, Option<VPath>)> {
    let outcomes = ctx.outcomes.lock().unwrap();
    let succeeded = |i: usize| matches!(outcomes.get(&(i as u32)), Some(StepOutcome::Succeeded));
    let failed: HashSet<u32> = errors.iter().map(|e| e.step_index).collect();
    let failed_at: HashSet<&VPath> = errors.iter().filter_map(|e| e.path.as_ref()).collect();
    // What a move removed after it was copied.
    let mut removed: Vec<(&VPath, RemoveMode)> = Vec::new();
    for (i, step) in plan.steps.iter().enumerate() {
        if let Step::Remove { target, mode, .. } = step
            && succeeded(i)
        {
            removed.push((target, *mode));
        }
    }
    let is_removed = |source: &VPath| {
        removed.iter().any(|(target, mode)| match mode {
            RemoveMode::Recursive => is_within(source, target),
            _ => source == *target,
        })
    };
    let mut finished = Vec::new();
    for (i, step) in plan.steps.iter().enumerate() {
        let step_index = i as u32;
        if !succeeded(i) || failed.contains(&step_index) {
            continue;
        }
        let (planned, source) = match step {
            Step::CopyFile { source, dest, .. } | Step::Reflink { source, dest, .. } => {
                (dest, Some(source))
            }
            Step::Link { dest, original, .. } => (dest, original.as_ref()),
            Step::Symlink { link_path, .. } => (link_path, None),
            Step::Rename { dest, .. } => (dest, None),
            // A folder has its files, and nothing else writes a file of the user's.
            _ => continue,
        };
        let at = ctx.own.follow(plan, Some(step_index), planned);
        if failed_at.contains(&at) {
            continue;
        }
        let source = source.filter(|source| !is_removed(source)).cloned();
        finished.push((step_index, at, source));
    }
    finished
}
