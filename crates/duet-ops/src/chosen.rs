// SPDX-License-Identifier: MIT
//! Which files a delete or a move was planned for, to be compared just before
//! each of them goes. A job can wait in the queue, for a drive or for a "Re-run",
//! and there can be another file at the path by then.
//!
//! Kept beside the steps ([`crate::Plan`]'s `chosen`), which an older Duet does not
//! read. Of a folder only itself is known, not what is in it.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, SystemTime};

use duet_types::{EntryKind, Metadata, Result, Timestamp, VPath};
use duet_vfs::FileSystem;
use serde::{Deserialize, Serialize};

use crate::destination::births_change;
use crate::plan::birth_of;

/// So long a file can be changed before the job gets to it without being asked
/// about again: a log grows all the time, and is to go all the same.
const AT_ONCE: Duration = Duration::from_secs(10);

/// Why an item stays: the ends say what to do, so nobody runs that step again
/// ([`is_for_the_user`]).
const ANOTHER: &str = "Another one is there now than the one you chose, so it was left alone.";
const CHANGED: &str = "It was changed since you chose it, so it was left alone.";
/// Of a folder with one of those in it.
const HOLDS_ONE: &str = "Something in it was left alone, so the folder stays too.";
/// Of a folder with something in it whose step failed: both can be run again.
const HOLDS_A_FAILED_ONE: &str = "Something in it failed, so the folder stays too. Solve that, \
                                  then re-run both.";
const MOVE_AGAIN: &str = "Select it and move it again if you still want to.";
const RESTORE_AGAIN: &str = "Select it in the trash and restore it again if you still want to.";

/// Why a `.trashinfo` stays. Without it nobody could restore what it is about.
pub(crate) const NOTE_OF_ANOTHER: &str =
    "This note is about another item of that name in the trash, so it was left alone.";

/// Whether a step was skipped with a reason that leaves it to the user to choose
/// the item again.
pub(crate) fn is_for_the_user(reason: &str) -> bool {
    [ANOTHER, CHANGED, HOLDS_ONE, NOTE_OF_ANOTHER]
        .iter()
        .any(|why| reason.starts_with(why))
}

/// Whether a step was skipped because of what it was to take away, which is still where
/// it was.
pub(crate) fn is_where_it_was(reason: &str) -> bool {
    is_for_the_user(reason) || reason.starts_with(HOLDS_A_FAILED_ONE)
}

/// How an item looked when the job was planned.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct Item {
    kind: EntryKind,
    /// Without the device's, which is another one after the drive was mounted
    /// again: `crate::plan::JobRoot` stands for the drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    born: Option<Timestamp>,
    #[serde(default)]
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modified: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changed: Option<Timestamp>,
}

impl Item {
    fn of(meta: &Metadata) -> Item {
        Item {
            kind: meta.kind,
            number: meta.ino,
            born: birth_of(meta),
            size: meta.size,
            modified: meta.modified,
            changed: meta.changed,
        }
    }
}

/// The items of a plan, by the step that takes them away.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub(crate) struct Chosen {
    /// When they were looked at. `None` in the rest of an earlier job: what the
    /// user did to a file since (a `chmod`, say, so that it can go) is no reason to
    /// leave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<Timestamp>,
    #[serde(default)]
    items: BTreeMap<u32, Item>,
}

/// How far an item is to be the recorded one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Compare {
    /// Not only the same file: nobody wrote to it. (Of a folder, what is in it goes
    /// along.)
    pub(crate) content: bool,
    /// The job gave a file its change time itself: it removed another name of it.
    pub(crate) by_the_job: bool,
    /// Of a folder the job took something out of: its write time before the first and
    /// after the last of that.
    pub(crate) taken_from: Option<TakenFrom>,
    pub(crate) drive: Numbers,
}

/// What the numbers and change times on a drive are good for.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Numbers {
    /// [`numbers_are_kept`].
    pub(crate) kept: bool,
    /// `FileSystem::numbers_are_lent`: FAT and exFAT, which keep no change time either.
    /// What they show for one is another once the file was out of the cache.
    pub(crate) lent: bool,
}

impl Numbers {
    /// Those on the drive the entry at `path` is on.
    pub(crate) async fn at(fs: &dyn FileSystem, path: &VPath) -> Numbers {
        Numbers {
            kept: numbers_are_kept(fs, path).await,
            lent: fs.numbers_are_lent(path).await,
        }
    }
}

/// See [`Compare::taken_from`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TakenFrom {
    pub(crate) before: Option<Timestamp>,
    pub(crate) after: Option<Timestamp>,
}

/// What the user does to have it after all.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Again {
    Delete,
    Move,
    Restore,
}

/// Why an item is still there after its step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Left {
    /// It is not what the user chose.
    Alone,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Differs {
    Another,
    Changed,
}

impl Differs {
    /// For the job's report, of the item `at`.
    pub(crate) fn reason(self, again: Again, at: &VPath) -> String {
        let why = match self {
            Differs::Another => ANOTHER,
            Differs::Changed => CHANGED,
        };
        again.after(why, at)
    }
}

impl Again {
    /// Why a folder `at` stays in which something was.
    pub(crate) fn holds_one(self, left: Left, at: &VPath) -> String {
        match left {
            Left::Alone => self.after(HOLDS_ONE, at),
            Left::Failed => HOLDS_A_FAILED_ONE.to_string(),
        }
    }

    /// `why` the item `at` stays, and what to do to have it after all. The job can
    /// be one that goes on after a cut, after which a deletion on a drive that does
    /// not repair itself can destroy another file: so that drive is checked first.
    fn after(self, why: &str, at: &VPath) -> String {
        match self {
            Again::Delete => self.after_on(why, &crate::drives::DriveCheck::of(at)),
            _ => self.after_on(why, &crate::drives::DriveCheck::UNKNOWN),
        }
    }

    /// [`Self::after`], on `drive`.
    fn after_on(self, why: &str, drive: &crate::drives::DriveCheck) -> String {
        let then = match self {
            Again::Delete => {
                let (check, below) = crate::recovery::asked_before_a_deletion(drive);
                return format!(
                    "{why}{check} Select it and delete it again if you don't need it.{below}"
                );
            }
            Again::Move => MOVE_AGAIN,
            Again::Restore => RESTORE_AGAIN,
        };
        format!("{why} {then}")
    }
}

impl Chosen {
    /// Just before the first item is looked at.
    pub(crate) fn now() -> Chosen {
        Chosen {
            at: Some(SystemTime::now().into()),
            items: BTreeMap::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// `step` takes away the item that looks like `meta`.
    pub(crate) fn add(&mut self, step: usize, meta: &Metadata) {
        self.items.insert(step as u32, Item::of(meta));
    }

    pub(crate) fn get(&self, step: u32) -> Option<&Item> {
        self.items.get(&step)
    }

    /// For a plan that has the steps `new_index_of` tells of, at their new places.
    pub(crate) fn renumbered(&self, new_index_of: impl Fn(u32) -> Option<u32>) -> Chosen {
        let moved = |(&step, &item): (&u32, &Item)| Some((new_index_of(step)?, item));
        Chosen {
            at: self.at,
            items: self.items.iter().filter_map(moved).collect(),
        }
    }

    /// The same for the rest of a job that is over.
    pub(crate) fn of_the_rest(&self, new_index_of: &HashMap<u32, u32>) -> Chosen {
        Chosen {
            at: None,
            ..self.renumbered(|old| new_index_of.get(&old).copied())
        }
    }

    /// Whether it is so long ago that a file can have been changed by more than
    /// what was going on anyway. Also if the clock was set back. Asked when
    /// the job begins, and when it goes on after a pause: what takes long besides is the
    /// job itself.
    pub(crate) fn has_waited(&self) -> bool {
        let nanos = |t: Timestamp| i128::from(t.secs) * 1_000_000_000 + i128::from(t.nanos);
        self.at.is_some_and(|at| {
            let since = nanos(SystemTime::now().into()) - nanos(at);
            !(0..=AT_ONCE.as_nanos() as i128).contains(&since)
        })
    }
}

/// Whether numbers and change times say anything of the entry at `path`: not on
/// FAT, where a file gets another number whenever it was out of the cache, and
/// nothing is known of FUSE drivers and servers.
pub(crate) async fn numbers_are_kept(fs: &dyn FileSystem, path: &VPath) -> bool {
    match path.parent() {
        Some(folder) => fs.exchange_replace_supported(&folder).await,
        None => false,
    }
}

/// Whether what is at `path` by now, `meta`, is another than `item` (`None`: it is
/// that one).
///
/// The time of birth tells. Where a drive keeps none (ext2, NTFS through ntfs-3g, a FAT
/// file from a camera without a clock), all else has to be as it was, at once and in a
/// re-run too: size, last write, last change, and of a folder the last write.
pub(crate) async fn differs(
    item: &Item,
    path: &VPath,
    meta: &Metadata,
    compare: Compare,
) -> Option<Differs> {
    let now = Item::of(meta);
    let differ = |a: Option<Timestamp>, b: Option<Timestamp>| a.zip(b).is_some_and(|(a, b)| a != b);
    let kept = compare.drive.kept;
    if now.kind != item.kind || kept && item.number.is_some() && now.number != item.number {
        return Some(Differs::Another);
    }
    let is_certain = match (item.born, now.born) {
        (Some(then), Some(now)) if then == now => true,
        (None, None) => false,
        // Also if only one has one.
        _ => {
            let says_little = match path.parent() {
                Some(folder) if !kept => births_change(&folder).await,
                _ => false,
            };
            if !says_little {
                return Some(Differs::Another);
            }
            false
        }
    };
    if now.kind.is_dir() {
        let was_written = match compare.taken_from {
            Some(TakenFrom { before, after }) => {
                differ(item.modified, before) || differ(after, now.modified)
            }
            None => differ(item.modified, now.modified),
        };
        return (!is_certain && was_written).then_some(Differs::Changed);
    }
    let was_written = differ(item.modified, now.modified);
    if is_certain && !compare.content {
        return None;
    }
    let is_told = kept || !is_certain && !compare.drive.lent;
    let was_changed = is_told && !compare.by_the_job && differ(item.changed, now.changed);
    (was_changed || was_written || item.size != now.size).then_some(Differs::Changed)
}

/// Whether nothing at all says that what is at `path` is not `item` any more, nor
/// that anybody touched it.
pub(crate) async fn is_untouched(fs: &dyn FileSystem, item: &Item, path: &VPath) -> Result<bool> {
    let meta = fs.stat(path, false).await?;
    let compare = Compare {
        content: true,
        by_the_job: false,
        taken_from: None,
        drive: Numbers::at(fs, path).await,
    };
    Ok(differs(item, path, &meta, compare).await.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drives::DriveCheck;

    /// What a delete left alone can be deleted again, but a drive that can be damaged
    /// by a cut is checked before that; a move or restore deletes nothing.
    #[test]
    fn what_a_delete_left_alone_is_deleted_after_the_check() {
        let itself = DriveCheck::for_tests_of_one_in_memory();
        let stick = DriveCheck::for_tests("/dev/sdb1");
        let advice = "Select it and delete it again if you don't need it.";
        for why in [ANOTHER, CHANGED, HOLDS_ONE] {
            let plain = Again::Delete.after_on(why, &itself);
            assert_eq!(plain, format!("{why} {advice}"));
            assert!(is_for_the_user(&plain), "{plain}");
            let checked = Again::Delete.after_on(why, &stick);
            assert!(is_for_the_user(&checked), "{checked}");
            assert!(checked.starts_with(why), "{checked}");
            let asked = DriveCheck::asked_for_until(&checked);
            assert!(asked.is_some() && asked < checked.find(advice), "{checked}");
            assert_eq!(DriveCheck::commands_in(&checked), stick.commands());
        }
        for again in [Again::Move, Again::Restore] {
            let said = again.after_on(ANOTHER, &stick);
            assert!(!DriveCheck::is_asked_for_in(&said), "{said}");
            assert!(!said.contains("delete"), "{said}");
        }
    }
}
