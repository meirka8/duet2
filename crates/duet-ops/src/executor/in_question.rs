// SPDX-License-Identifier: MIT
//! What a job finished on a drive that can have lost it since
//! ([`crate::JobReport::in_question`]).
//!
//! A copy is done once it is flushed under its name, and so it is said. On a
//! drive without a journal that a write then fails to (pulled out, a cable, a
//! failing stick), that is not enough: NTFS keeps a folder's names in an index
//! the kernel's driver rewrites in place, and finished files have been seen to
//! go with what was written after them in the same folder, also with nothing
//! of Duet's in between (`docs/crash-safety.md`, "Drives a source is not left
//! to"). Nothing the drive answers tells which, as long as it is mounted. So
//! when the job is over, every entry it made in a folder of such a drive is
//! named, and the user is asked to check it. Nothing is written for that, and
//! no journal record: what a crash cuts short here is a report, and a resume
//! makes its own.

use std::collections::{HashMap, HashSet};

use duet_types::VPath;

use super::ExecutorContext;
use crate::drives::{self, OnDrive, Source};
use crate::job::{InQuestion, StepFailure};
use crate::journal::StepOutcome;
use crate::plan::{Plan, is_within};
use crate::step::{RemoveMode, Step};

/// One entry the job made in a folder that is in question.
struct Made<'a> {
    step_index: u32,
    path: VPath,
    folder: VPath,
    on: OnDrive,
    /// What it was made from, if the step names that.
    source: Option<&'a VPath>,
}

/// The entries of `plan` that the job made, whose own step is not among `errors`,
/// and whose folder is in question ([`drives::Doubts`]) for a job that began at
/// `since`; and what to do about them, each text once
/// ([`crate::JobReport::in_question_reasons`]).
pub(super) async fn finished_in_question(
    ctx: &ExecutorContext,
    plan: &Plan,
    since: drives::Moment,
    errors: &[StepFailure],
) -> (Vec<InQuestion>, Vec<String>) {
    // (Nothing is asked of a drive in the common case.)
    let Some(mut doubts) = drives::Doubts::since(since) else {
        return Default::default();
    };
    let succeeded = succeeded(ctx);
    let (failed, failed_at) = failed(ctx, plan, errors);
    let mut folders: HashMap<VPath, Option<OnDrive>> = HashMap::new();
    let mut made = Vec::new();
    for &step_index in &succeeded {
        let Some((planned, source)) = plan.steps.get(step_index as usize).and_then(entry_of) else {
            continue;
        };
        if failed.contains(&step_index) {
            continue;
        }
        let path = ctx.own.follow(plan, Some(step_index), planned);
        let Some(folder) = path.parent().filter(|_| !failed_at.contains(&path)) else {
            continue;
        };
        let on = match folders.get(&folder) {
            Some(on) => *on,
            None => {
                let on = doubts.of(&*ctx.fs, &folder).await;
                folders.insert(folder.clone(), on);
                on
            }
        };
        if let Some(on) = on {
            made.push(Made {
                step_index,
                path,
                folder,
                on,
                source,
            });
        }
    }
    if made.is_empty() {
        return Default::default();
    }
    let removed = Removed::of(plan, &succeeded);
    let mut drives_of: HashMap<VPath, Option<u64>> = HashMap::new();
    let mut texts: HashMap<(Option<u64>, Option<VPath>, Source), u32> = HashMap::new();
    let mut reasons = Vec::new();
    let mut found = Vec::with_capacity(made.len());
    for made in made {
        let step = &plan.steps[made.step_index as usize];
        let source = made.source.filter(|source| !removed.has(source)).cloned();
        // (What is not on this computer's own drives is not on that one.)
        let is_local = |source: &VPath| duet_vfs::local::local_path(source).is_ok();
        let went = match (&source, made.on) {
            (Some(source), OnDrive::Known(dev)) => {
                let folder = source.parent().unwrap_or_else(|| source.clone());
                let of_source = match drives_of.get(&folder) {
                    Some(of) => *of,
                    None => {
                        let of = ctx.fs.device_of(&folder).await.ok().and_then(|at| at.dev);
                        drives_of.insert(folder, of);
                        of
                    }
                };
                match of_source {
                    Some(of) if of == dev => Source::OnTheSameDrive,
                    Some(_) => Source::Kept,
                    // Asked when it may be at risk most.
                    None if is_local(source) => Source::MaybeOnTheSameDrive,
                    None => Source::Kept,
                }
            }
            (Some(source), OnDrive::Unknown) if is_local(source) => Source::MaybeOnTheSameDrive,
            (Some(_), OnDrive::Unknown) => Source::Kept,
            (None, _) if is_moved(step) => Source::Gone,
            (None, _) => Source::None,
        };
        // Of a drive that cannot be told each folder is asked: it can be another.
        let key = match made.on {
            OnDrive::Known(dev) => (Some(dev), None, went),
            OnDrive::Unknown => (None, Some(made.folder.clone()), went),
        };
        let reason = match texts.get(&key) {
            Some(at) => *at,
            None => {
                let at = reasons.len() as u32;
                reasons.push(drives::why_in_question(&made.folder, made.on, went).await);
                texts.insert(key, at);
                at
            }
        };
        found.push(InQuestion {
            step_index: made.step_index,
            path: made.path,
            source,
            reason,
        });
    }
    (found, reasons)
}

/// The steps that succeeded, in order. (The lock is held only for this.)
fn succeeded(ctx: &ExecutorContext) -> Vec<u32> {
    let outcomes = ctx.outcomes.lock().unwrap();
    let mut succeeded: Vec<u32> = (outcomes.iter())
        .filter(|(_, outcome)| matches!(outcome, StepOutcome::Succeeded))
        .map(|(step_index, _)| *step_index)
        .collect();
    drop(outcomes);
    succeeded.sort_unstable();
    succeeded
}

/// The entry a step makes, and what it is made from. A folder has its files, and
/// nothing else makes an entry of the user's.
fn entry_of(step: &Step) -> Option<(&VPath, Option<&VPath>)> {
    Some(match step {
        Step::CopyFile { source, dest, .. } | Step::Reflink { source, dest, .. } => {
            (dest, Some(source))
        }
        Step::Link { dest, original, .. } => (dest, original.as_ref()),
        Step::Symlink { link_path, .. } => (link_path, None),
        Step::Rename { dest, .. } => (dest, None),
        _ => return None,
    })
}

/// The steps that made an entry, or compared one, and failed; and those entries.
/// A failure of any other step about the same path (its metadata, set at the end
/// of the job) says nothing about whether the entry is there.
fn failed(
    ctx: &ExecutorContext,
    plan: &Plan,
    errors: &[StepFailure],
) -> (HashSet<u32>, HashSet<VPath>) {
    let mut steps = HashSet::new();
    let mut at = HashSet::new();
    for error in errors {
        let Some(step) = plan.steps.get(error.step_index as usize) else {
            continue;
        };
        let entry = match step {
            Step::Verify { dest, .. } => dest,
            step => match step.written_path() {
                Some(path) => path,
                None => continue,
            },
        };
        steps.insert(error.step_index);
        at.insert(ctx.own.follow(plan, Some(error.step_index), entry));
        at.extend(error.path.clone());
    }
    (steps, at)
}

/// What the removals of the job that succeeded took away.
struct Removed<'a> {
    entries: HashSet<&'a VPath>,
    /// With all that was in them: few.
    trees: Vec<&'a VPath>,
}

impl<'a> Removed<'a> {
    fn of(plan: &'a Plan, succeeded: &[u32]) -> Removed<'a> {
        let mut removed = Removed {
            entries: HashSet::new(),
            trees: Vec::new(),
        };
        for &step_index in succeeded {
            if let Some(Step::Remove { target, mode, .. }) = plan.steps.get(step_index as usize) {
                match mode {
                    RemoveMode::Recursive => removed.trees.push(target),
                    _ => {
                        removed.entries.insert(target);
                    }
                }
            }
        }
        removed
    }

    fn has(&self, source: &VPath) -> bool {
        self.entries.contains(source) || self.trees.iter().any(|tree| is_within(source, tree))
    }
}

/// Whether the step's source would be gone once it succeeded: a rename; or a
/// copy or link whose source a removal of the job took away.
fn is_moved(step: &Step) -> bool {
    !matches!(step, Step::Symlink { .. }) && !matches!(step, Step::Link { original: None, .. })
}
