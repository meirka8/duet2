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
use duet_vfs::FileSystem;

use super::{ResumePlan, why_untouchable};
use crate::drives::DriveCheck;
use crate::job::JobKind;
use crate::journal::RecoveryReport;
use crate::plan::Plan;
use crate::step::{RemoveMode, Step};

/// How the reasons begin, for [`is_left_by_a_delete`].
const STILL_THERE: &str = "Still there.";
const IN_THE_TRASH: &str = "Still in the trash.";
const PARTLY: &str = "Perhaps partly deleted:";
const CANNOT_TELL: &str = "Duet can't tell whether this is still there";
const NOTE: &str = "What the trash noted about an item that isn't in it any more.";

/// Whether a step was skipped because an interrupted delete left its item: only the
/// user can choose that again.
pub(crate) fn is_left_by_a_delete(reason: &str) -> bool {
    let mut all = [STILL_THERE, IN_THE_TRASH, PARTLY, CANNOT_TELL, NOTE].into_iter();
    all.any(|begin| reason.starts_with(begin))
}

/// Why an item is still there, and what the user can do. The interruption can have
/// been a cut, after which a deletion can destroy another file: so `drive` is checked
/// before that, unless it repairs itself.
fn why_there(begin: &str, drive: &DriveCheck) -> String {
    let (check, below) = checked(drive);
    match begin {
        PARTLY => format!(
            "{PARTLY} the job stopped in the middle of it. Duet doesn't go on by itself.{check} \
             Look into it, then delete it again if you don't need it.{below}"
        ),
        IN_THE_TRASH => format!(
            "{IN_THE_TRASH} Duet doesn't go on emptying the trash by itself after an \
             interruption.{check} Empty it again if you don't need it.{below}"
        ),
        NOTE => format!(
            "{NOTE} Another program may be using that name now, so Duet left the note \
             there.{check} If no other program uses it, it can be deleted.{below}"
        ),
        _ => format!(
            "{STILL_THERE} Duet doesn't go on deleting by itself after an interruption.{check} \
             Select it and delete it again if you don't need it.{below}"
        ),
    }
}

/// The sentence that asks for a check of `drive`, with a space before it, and its
/// commands for the end of the text; both empty if it repairs itself.
fn checked(drive: &DriveCheck) -> (String, String) {
    if !drive.is_needed_after_a_cut() {
        return (String::new(), String::new());
    }
    let request = "If its drive was unplugged or lost power, check that for errors first";
    (format!(" {}", drive.asked_for(request)), drive.below())
}

/// Why an item may or may not be there, `why` it can't be told: its drive can be away,
/// or another one in its place, so the check is that of a drive nothing is known of.
fn cannot_tell(why: &str) -> String {
    let (check, below) = checked(&DriveCheck::UNKNOWN);
    format!(
        "{CANNOT_TELL} ({why}). Duet won't delete it by itself.{check} Then look, and delete it \
         if you don't need it.{below}"
    )
}

/// Whether step `index` removes a `.trashinfo`, and the step that removes what it is
/// about, if there is one. (By name: a journal can be from before the one waited for
/// the other.)
fn is_note(plan: &Plan, index: u32) -> Option<Option<u32>> {
    let target = |index: u32| match plan.steps.get(index as usize) {
        Some(Step::Remove { target, .. }) => Some(target),
        _ => None,
    };
    let note = target(index)?;
    let about = note.inner().file_name()?.strip_suffix(".trashinfo")?;
    if note.parent()?.inner().file_name() != Some("info") {
        return None;
    }
    let content = index.checked_sub(1).filter(|&content| {
        target(content).is_some_and(|content| content.inner().file_name() == Some(about))
    });
    Some(content)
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
fn root_of<'a>(plan: &'a Plan, path: &VPath) -> Option<&'a VPath> {
    let roots = plan.roots.iter().map(|root| &root.path);
    let above = roots.filter(|root| crate::plan::is_within(path, root));
    above.max_by_key(|root| root.inner().components().count())
}

async fn look(fs: &dyn FileSystem, plan: &Plan, path: &VPath) -> Now {
    match fs.stat(path, false).await {
        Ok(_) => Now::There,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // A journal without roots: at least the folder has to be there.
            let folder = path.parent().filter(|_| root_of(plan, path).is_none());
            match folder {
                Some(folder) if fs.stat(&folder, true).await.is_err() => {
                    Now::CannotTell(plainly(&VfsError::new(ErrorKind::NotFound, "")))
                }
                _ => Now::Gone,
            }
        }
        Err(e) => Now::CannotTell(plainly(&e)),
    }
}

fn plainly(why: &VfsError) -> String {
    match why.kind() {
        ErrorKind::NotFound => "its folder is not there, or its drive".to_string(),
        _ => why.to_string(),
    }
}

/// [`super::decide`] for such a job: a plan of nothing but [`Step::Skip`]s.
///
/// [`super::roots_are_there`] has let it pass. A folder that is missing can still be
/// one the user deleted, or only one of several: what was in it is named.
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
    // By the folder they are in: there can be thousands of items.
    let mut drives: HashMap<Option<VPath>, DriveCheck> = HashMap::new();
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
        let why = root_of(plan, target).and_then(|root| untold_at.get(root));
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
        let mut still_there = |begin| {
            let drive = drives.entry(target.parent());
            why_there(begin, drive.or_insert_with(|| DriveCheck::of(target)))
        };
        let reason = match now {
            Now::Gone => {
                already_applied.push(index);
                continue;
            }
            Now::There if note.is_some() => still_there(NOTE),
            Now::There if mode == RemoveMode::Recursive && is_open => still_there(PARTLY),
            Now::There if report.kind == JobKind::PurgeTrash => still_there(IN_THE_TRASH),
            Now::There => still_there(STILL_THERE),
            Now::CannotTell(why) => cannot_tell(&why),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// What is still there can be deleted again, but a drive that can be damaged by the
    /// interruption is checked before that.
    #[test]
    fn what_a_delete_left_is_deleted_after_the_check() {
        let itself = DriveCheck::for_tests_of_one_in_memory();
        let stick = DriveCheck::for_tests("/dev/sdb1");
        for (begin, advice) in [
            (STILL_THERE, "Select it and delete it again"),
            (IN_THE_TRASH, "Empty it again"),
            (PARTLY, "Look into it, then delete it again"),
            (NOTE, "it can be deleted"),
        ] {
            let plain = why_there(begin, &itself);
            assert!(!DriveCheck::is_asked_for_in(&plain), "{plain}");
            assert!(plain.contains(advice) && !plain.contains('\n'), "{plain}");
            let checked = why_there(begin, &stick);
            let check = DriveCheck::asked_for_until(&checked);
            assert!(check.is_some() && check < checked.find(advice), "{checked}");
            assert_eq!(DriveCheck::commands_in(&checked), stick.commands());
            for said in [plain, checked] {
                assert!(is_left_by_a_delete(&said), "{said}");
            }
        }
        assert!(!is_left_by_a_delete("already there"));
    }

    /// What can't be seen is on a drive that can be away, or another one: that is
    /// checked as one nothing is known of, before the user looks and deletes.
    #[test]
    fn what_cant_be_seen_is_deleted_after_the_check_of_any_drive() {
        let said = cannot_tell("no access");
        let check = DriveCheck::UNKNOWN;
        assert!(
            said.starts_with(
                "Duet can't tell whether this is still there (no access). Duet won't delete it \
                 by itself. If its drive was unplugged or lost power, check that for errors \
                 first: unmount the drive everywhere"
            ),
            "{said}"
        );
        let look = "Then mount it again. Then look, and delete it if you don't need it.\n";
        assert!(said.contains(look), "{said}");
        assert_eq!(DriveCheck::commands_in(&said), check.commands());
        let asked = DriveCheck::asked_for_until(&said).unwrap();
        assert!(asked < said.find("Then look").unwrap(), "{said}");
        assert!(is_left_by_a_delete(&said), "{said}");
    }
}
