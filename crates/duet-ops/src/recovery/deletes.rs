// SPDX-License-Identifier: MIT
//! An interrupted permanent delete, or emptying of the trash, deletes nothing more.
//!
//! What it was to delete was chosen before the interruption, days ago perhaps, and
//! nothing on disk can say for certain that what has the names by now is the same.
//! So each item that is left is only named, in the report of a job that has nothing
//! else to do; the user looks, and chooses again. (A move's sources are another
//! matter: those are compared with their copies.)

use std::collections::{BTreeSet, HashMap, HashSet};

use duet_types::{ErrorKind, VPath, VfsError};
use duet_vfs::{FileSystem, RemoveKind};

use super::{ResumePlan, why_untouchable};
use crate::job::JobKind;
use crate::journal::RecoveryReport;
use crate::plan::{JobRoot, Plan};
use crate::step::{RemoveMode, Step};

// (What to do about them is said once, above the list.)
const STILL_THERE: &str = "Still there";
const IN_THE_TRASH: &str = "Still in the trash";
const PARTLY: &str = "May be partly deleted: look inside before you delete the rest";
const CANNOT_TELL: &str = "Can't check: ";
const NOTE: &str = "Leftover trash note. Delete it if no other program is using the trash";

/// Whether a step was skipped because an interrupted delete left its item: only the
/// user can choose that again.
pub(crate) fn is_left_by_a_delete(reason: &str) -> bool {
    [STILL_THERE, IN_THE_TRASH, PARTLY, NOTE].contains(&reason) || reason.starts_with(CANNOT_TELL)
}

/// Whether step `index` removes a `.trashinfo`, and the step that removes what it is
/// about, if there is one. (By name: a journal can be from before the one waited for
/// the other.)
fn is_note(plan: &Plan, index: u32) -> Option<Option<u32>> {
    let target = |index: u32| match plan.steps.get(index as usize) {
        Some(Step::Remove { target, .. }) => Some(target),
        _ => None,
    };
    let about = crate::trash_restore::content_of_note(target(index)?)?;
    let content = index.checked_sub(1);
    Some(content.filter(|&content| target(content) == Some(&about)))
}

enum Now {
    Gone,
    There,
    CannotTell(String),
}

/// The roots at which nothing can be said, and why: the drive is away, or another
/// folder is there. What isn't found below one of them is not gone.
async fn untold(fs: &dyn FileSystem, plan: &Plan) -> HashMap<VPath, Box<VfsError>> {
    let mut untold = HashMap::new();
    for root in &plan.roots {
        if let Some(why) = why_untouchable(fs, plan, &root.path).await {
            untold.insert(root.path.clone(), why);
        }
    }
    untold
}

/// The deepest root `path` is below.
fn root_of<'a>(plan: &'a Plan, path: &VPath) -> Option<&'a JobRoot> {
    let roots = plan.roots.iter();
    let above = roots.filter(|root| crate::plan::is_within(path, &root.path));
    above.max_by_key(|root| root.path.inner().components().count())
}

async fn look(fs: &dyn FileSystem, plan: &Plan, path: &VPath) -> Now {
    match fs.stat(path, false).await {
        Ok(_) => Now::There,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // Unless the job knows its folder again (journals of an older Duet had no
            // roots), it can be the empty one a drive that is away was mounted on.
            match root_of(plan, path).and_then(|root| root.identity) {
                Some(_) => Now::Gone,
                None => Now::CannotTell(NO_DRIVE.to_string()),
            }
        }
        Err(e) => Now::CannotTell(plainly(&e)),
    }
}

const NO_DRIVE: &str = "it isn't at its path, and the job didn't note which drive it was on";

fn plainly(why: &VfsError) -> String {
    match why.kind() {
        ErrorKind::NotFound => "its folder is not there, or its drive".to_string(),
        _ => why.to_string(),
    }
}

/// [`super::decide`] for such a job: a plan of nothing but [`Step::Skip`]s. It
/// needs none of its folders, so neither a drive that is away nor another folder in
/// the place of one keeps it from being closed.
///
/// `report`'s plan has the roots as they are numbered now, and `only` is that of
/// [`super::decide`].
pub(super) async fn decide(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
    only: Option<&BTreeSet<u32>>,
) -> ResumePlan {
    let plan = &report.plan;
    let guarded = plan.confined(fs);
    let fs = guarded.as_deref().unwrap_or(fs);
    let left: BTreeSet<u32> = match only {
        Some(only) => report
            .incomplete_steps
            .iter()
            .chain(only)
            .copied()
            .collect(),
        None => report.remaining_steps().into_iter().collect(),
    };

    let mut untold_at = untold(fs, plan).await;
    let mut found: HashMap<u32, Now> = HashMap::new();
    for &index in &left {
        if let Some(Step::Remove { target, .. }) = plan.steps.get(index as usize) {
            found.insert(index, look(fs, plan, target).await);
        }
    }
    // Once more: the drive may have gone while they were looked at.
    untold_at.extend(untold(fs, plan).await);

    let mut skips = Vec::new();
    let mut redo = Vec::new();
    let mut already_applied = Vec::new();
    // Entries of the trash that are named: not their notes as well.
    let mut named: HashSet<u32> = HashSet::new();
    for &index in &left {
        let (target, mode) = match plan.steps.get(index as usize) {
            Some(Step::Remove { target, mode, .. }) => (target, *mode),
            // One the user had chosen to keep, or that an earlier resume named.
            Some(skip @ Step::Skip { .. }) => {
                redo.push(index);
                skips.push(skip.clone());
                continue;
            }
            // (These jobs have no others.)
            _ => continue,
        };
        let why = root_of(plan, target).and_then(|root| untold_at.get(&root.path));
        let now = match why {
            Some(why) => Now::CannotTell(plainly(why)),
            None => match found.remove(&index) {
                Some(now) => now,
                None => continue,
            },
        };
        let note = is_note(plan, index).filter(|_| report.kind == JobKind::PurgeTrash);
        if let Some(Some(content)) = note
            && named.contains(&content)
        {
            continue;
        }
        let is_open = report.incomplete_steps.contains(&index);
        let reason = match now {
            Now::Gone => {
                already_applied.push(index);
                continue;
            }
            Now::There if let Some(content) = note => {
                if is_note_of_nothing(fs, report, only, index, content).await
                    && fs.remove(target, RemoveKind::File).await.is_ok()
                {
                    already_applied.push(index);
                    continue;
                }
                NOTE.to_string()
            }
            Now::There if mode == RemoveMode::Recursive && is_open => PARTLY.to_string(),
            Now::There if report.kind == JobKind::PurgeTrash => IN_THE_TRASH.to_string(),
            Now::There => STILL_THERE.to_string(),
            Now::CannotTell(why) => format!("{CANNOT_TELL}{why}"),
        };
        named.insert(index);
        redo.push(index);
        skips.push(Step::Skip {
            path: target.clone(),
            reason,
        });
    }
    ResumePlan {
        plan: Plan::new(skips, plan.options),
        redo,
        already_applied,
    }
}

/// Whether the `.trashinfo` step `index` is about is of something this job removed,
/// step `content`, and nobody has touched it since. Else another program may be
/// moving something into the trash under that name just now: it writes this first.
async fn is_note_of_nothing(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
    only: Option<&BTreeSet<u32>>,
    index: u32,
    content: Option<u32>,
) -> bool {
    let Some(content) = content else {
        return false;
    };
    let not_done = [&report.unsuccessful_steps, &report.not_started_steps];
    let is_ours = !not_done.into_iter().flatten().any(|&step| step == content)
        && !only.is_some_and(|only| only.contains(&content));
    let plan = &report.plan;
    let (Some(Step::Remove { target: was, .. }), Some(Step::Remove { target: note, .. })) = (
        plan.steps.get(content as usize),
        plan.steps.get(index as usize),
    ) else {
        return false;
    };
    let Some(item) = plan.chosen.get(index).filter(|_| is_ours) else {
        return false;
    };
    super::is_absent(fs, was).await
        && crate::chosen::is_untouched(fs, item, note)
            .await
            .unwrap_or(false)
}
