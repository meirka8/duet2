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
use crate::drives::DriveCheck;
use crate::job::JobKind;
use crate::journal::RecoveryReport;
use crate::plan::{JobRoot, Plan};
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
             interruption.{check} Delete it from the trash again if you don't need it.{below}"
        ),
        // (Kept for the check.)
        NOTE if !check.is_empty() => format!(
            "{NOTE} Duet left the note there.{check} If no other program uses that name, it \
             can be deleted.{below}"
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
/// commands for the end of the text; both empty if it repairs itself. (Also for what
/// a job left alone, `crate::chosen`.)
pub(crate) fn checked(drive: &DriveCheck) -> (String, String) {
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
        "{CANNOT_TELL} ({why}). Duet won't delete it by itself.{check} Look first, and delete it \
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
    let mut damages: HashMap<Option<VPath>, Option<DriveCheck>> = HashMap::new();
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
                let damaged = damaged_at(&mut damages, target).clone();
                let drive = drive_of(&mut drives, target);
                if may_remove_note(drive, damaged.is_some())
                    && is_note_of_nothing(fs, report, only, index, content).await
                    && fs.remove(target, RemoveKind::File).await.is_ok()
                {
                    already_applied.push(index);
                    continue;
                }
                why_there(NOTE, damaged.as_ref().unwrap_or(drive))
            }
            Now::There if mode == RemoveMode::Recursive && is_open => {
                why_there(PARTLY, drive_of(&mut drives, target))
            }
            Now::There if report.kind == JobKind::PurgeTrash => {
                why_there(IN_THE_TRASH, drive_of(&mut drives, target))
            }
            Now::There => why_there(STILL_THERE, drive_of(&mut drives, target)),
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

/// Whether a `.trashinfo` that nobody needs may be removed while the resume is
/// prepared. The interruption can have been a cut, after which a removal on a drive
/// that doesn't repair itself, or one the kernel found errors on (`damaged`), can
/// destroy another file: there it stays, and the check is asked for.
fn may_remove_note(drive: &DriveCheck, damaged: bool) -> bool {
    !drive.is_needed_after_a_cut() && !damaged
}

/// The check of the drive the folder of `target` is on if the kernel found errors in
/// its filesystem, looked up once for each folder in `damaged`. Blocking.
fn damaged_at<'a>(
    damaged: &'a mut HashMap<Option<VPath>, Option<DriveCheck>>,
    target: &VPath,
) -> &'a Option<DriveCheck> {
    damaged.entry(target.parent()).or_insert_with(|| {
        let folder = target.parent()?;
        let folder = duet_vfs::local::local_path(&folder).ok()?;
        DriveCheck::of_a_damaged(&folder)
    })
}

/// The check of the drive `target` is on, looked up once for each folder in `drives`.
fn drive_of<'a>(
    drives: &'a mut HashMap<Option<VPath>, DriveCheck>,
    target: &VPath,
) -> &'a DriveCheck {
    drives
        .entry(target.parent())
        .or_insert_with(|| DriveCheck::of(target))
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
            (IN_THE_TRASH, "Delete it from the trash again"),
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
        // A note kept for the check says so; one that can't be taken for another
        // program's says why.
        let kept = why_there(NOTE, &stick);
        for said in [
            "note there. If its drive",
            "If no other program uses that name",
        ] {
            assert!(kept.contains(said), "{kept}");
        }
        let plain = why_there(NOTE, &itself);
        let other = "Another program may be using that name";
        assert!(plain.contains(other), "{plain}");
    }

    /// A note nobody needs goes only where a removal after a cut harms nothing else:
    /// on a drive that repairs itself and that has no errors.
    #[test]
    fn a_note_goes_only_from_a_drive_that_needs_no_check() {
        let stick = DriveCheck::for_tests("/dev/sdb1");
        let itself = DriveCheck::for_tests_of_one_in_memory();
        assert!(!may_remove_note(&stick, false));
        assert!(may_remove_note(&itself, false));
        assert!(!may_remove_note(&itself, true));
        assert!(!may_remove_note(&stick, true));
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
        let look = "Then mount it again. Look first, and delete it if you don't need it.\n";
        assert!(said.contains(look), "{said}");
        assert_eq!(DriveCheck::commands_in(&said), check.commands());
        let asked = DriveCheck::asked_for_until(&said).unwrap();
        assert!(asked < said.find("Look first").unwrap(), "{said}");
        assert!(is_left_by_a_delete(&said), "{said}");
    }
}
