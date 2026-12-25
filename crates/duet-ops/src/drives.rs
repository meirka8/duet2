// SPDX-License-Identifier: MIT
//! Which drives a moved file is not entrusted to.
//!
//! A move removes a source once the copy was flushed. On a drive without a
//! journal that is not enough in two cases, and in both of them no question to
//! the drive finds out: nothing shows it, and comparing the files only shows
//! what the kernel still has in memory. So the source is kept, and the report
//! says why ([`why_kept`]). Copies are made as always.
//!
//! - **A write to it failed.** The kernel reports that once, and nothing writes
//!   the lost block again: the next flush has nothing to do and says "fine".
//!   It can have been a block of a folder or of the list of used blocks, so
//!   every file there is in question, also those of another job, until the
//!   drive is mounted again and what is on it is read afresh. [`Watched`],
//!   which every call of a job goes through, notes such failures, whoever made
//!   the call and whatever became of the answer: in the process
//!   ([`remember`]), and in the job's journal
//!   ([`JournalRecord::DriveFailed`]), from which the scan at the next start
//!   puts them back.
//! - **A job goes on there after it was mounted again** (a resume after a power
//!   cut, a re-run after the drive was pulled out). The list of used blocks may
//!   not have been written before the cut, and new files are then written over
//!   finished ones, which were already compared.
//!
//! A drive that is certain to have a journal has neither
//! ([`FileSystem::journal_is_certain`]). What is left there is a *file* whose
//! own content could not be written: its flush fails once and succeeds the next
//! time, with the content in memory only. That is remembered by file.
//!
//! A mount is known by its id, which Linux gives out only once since 6.8 (until
//! the next boot). Before, ids are used again. Both doubts are resolved in
//! favour of the source: such an id is enough to say "that is the one that
//! failed", and not to say "that is still the one the job began on".

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use duet_platform::mounts::mountinfo;
use duet_types::{Timestamp, UnixPathBuf, VPath};
use duet_vfs::{DeviceIdentity, FileSystem, LocalFs};
use serde::{Deserialize, Serialize};

use crate::anchor::AnchorRole;
use crate::plan::Plan;

mod watched;

pub(crate) use watched::{Tell, Watched};

/// One time a drive was mounted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mount {
    /// `st_dev`.
    pub dev: Option<u64>,
    /// Its ids ([`DeviceIdentity::mount_id`]): several if the drive could be
    /// reached in several places. None: not known.
    pub ids: Vec<u64>,
    /// The boot they were given out in ([`boot_id`]).
    pub boot: String,
}

/// What a [`Plan`] knows of the drives it writes to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drives {
    /// The mounts the job wrote to when it began. `None` in the plan of a job
    /// that has not begun; none of them known in a journal from before the
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) began_on: Option<Vec<Mount>>,
    /// Mounts a write to which had failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) failed: Vec<Mount>,
}

impl Drives {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Drives::default()
    }

    /// For the plan of a job that goes on where `original`'s stopped.
    pub(crate) fn of_the_rest(original: &Plan) -> Drives {
        let drives = &original.drives;
        Drives {
            // (A plan that has none is this process's: a journal's has.)
            began_on: Some(
                drives
                    .began_on
                    .clone()
                    .unwrap_or_else(|| begins_on(original)),
            ),
            failed: drives.failed.clone(),
        }
    }
}

/// The mounts `plan` was made for, in this boot.
pub(crate) fn begins_on(plan: &Plan) -> Vec<Mount> {
    let anchors = plan.anchors.iter();
    anchors
        .filter(|anchor| anchor.role == AnchorRole::Destination && anchor.dev.is_some())
        .map(|anchor| Mount {
            dev: anchor.dev,
            ids: anchor.mount_id.into_iter().collect(),
            boot: boot_id().to_string(),
        })
        .collect()
}

/// The kernel's name for this boot; empty if it does not tell.
fn boot_id() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id");
        id.unwrap_or_default().trim().to_string()
    })
}

/// From here on a mount id is never given out again (Linux 6.8).
const FIRST_UNIQUE: u64 = 1 << 31;

impl Mount {
    /// The one `at` is on (a symlink is followed), by the id it has there.
    async fn of(fs: &dyn FileSystem, at: &VPath) -> Option<Mount> {
        let DeviceIdentity { dev, mount_id } = fs.device_of(at).await.ok()?;
        Some(Mount {
            dev,
            ids: mount_id.into_iter().collect(),
            boot: boot_id().to_string(),
        })
    }

    /// The same with the ids it has in all other places: the drive stays
    /// mounted until it is gone from the last of them.
    async fn everywhere(mut self) -> Mount {
        let table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
        for other in mountinfo::parse_mountinfo(&table) {
            if Some(libc::makedev(other.dev_major, other.dev_minor)) != self.dev {
                continue;
            }
            let at = other.mount_point.to_str().map(UnixPathBuf::new);
            if let Some(Ok(at)) = at
                && let Ok(there) = LocalFs.device_of(&VPath::local(at)).await
                && there.dev == self.dev
                && let Some(id) = there.mount_id
                && !self.ids.contains(&id)
            {
                self.ids.push(id);
            }
        }
        self
    }

    fn shares_an_id(&self, other: &Mount) -> bool {
        self.ids.iter().any(|id| other.ids.contains(id))
    }

    /// Whether it can be the same: also if that cannot be told.
    fn may_be(&self, other: &Mount) -> bool {
        self.dev == other.dev
            && self.boot == other.boot
            && (self.ids.is_empty() || other.ids.is_empty() || self.shares_an_id(other))
    }

    /// Whether it is certain to be the same.
    fn is_surely(&self, other: &Mount) -> bool {
        let unique = |mount: &Mount| mount.ids.iter().all(|id| *id >= FIRST_UNIQUE);
        self.dev.is_some()
            && self.may_be(other)
            && self.shares_an_id(other)
            && !self.boot.is_empty()
            && unique(self)
            && unique(other)
    }
}

/// What failed, for as long as this process lives.
#[derive(Default)]
struct Failed {
    mounts: Vec<Mount>,
    /// Files whose content could not be written: on a drive with a journal only
    /// they are in question.
    files: HashSet<FileId>,
}

/// Device, number and time of birth: numbers are used again.
type FileId = (u64, u64, Option<Timestamp>);

async fn file_id(fs: &dyn FileSystem, at: &VPath) -> Option<FileId> {
    let meta = fs.stat(at, false).await.ok()?;
    let is_file = meta.kind.is_file();
    is_file.then_some((meta.dev?, meta.ino?, meta.created))
}

static FAILED: Mutex<Option<Failed>> = Mutex::new(None);

fn failed<T>(with: impl FnOnce(&mut Failed) -> T) -> T {
    let mut failed = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    with(failed.get_or_insert_default())
}

/// A write to `mounts` failed.
pub(crate) fn remember(mounts: &[Mount]) {
    failed(|failed| {
        for mount in mounts.iter().filter(|mount| mount.boot == boot_id()) {
            add(&mut failed.mounts, mount);
        }
    });
}

/// Puts `mount` in `known`, and returns whether it is new there. One without
/// an id stays one that can be any: it is never taken for another.
fn add(known: &mut Vec<Mount>, mount: &Mount) -> bool {
    if known.contains(mount) {
        return false;
    }
    let same = |known: &&mut Mount| known.may_be(mount) && known.shares_an_id(mount);
    match known.iter_mut().find(same) {
        Some(known) => {
            known.learn(mount);
            false
        }
        None => {
            known.push(mount.clone());
            true
        }
    }
}

impl Mount {
    fn learn(&mut self, other: &Mount) {
        for id in &other.ids {
            if !self.ids.contains(id) {
                self.ids.push(*id);
            }
        }
    }
}

fn file_failed(file: FileId) {
    failed(|failed| failed.files.insert(file));
}

/// All that is known to have failed, for the journal of a job that begins.
pub(crate) fn known_to_have_failed() -> Vec<Mount> {
    failed(|failed| failed.mounts.clone())
}

/// Whether a write to `now` failed, by whatever way it was reached.
async fn has_failed(now: &Mount) -> bool {
    let same_drive = |known: &Mount| known.dev == now.dev && known.boot == now.boot;
    if !failed(|failed| failed.mounts.iter().any(same_drive)) {
        return false;
    }
    let now = now.clone().everywhere().await;
    failed(|failed| {
        let has = failed.mounts.iter().any(|known| known.may_be(&now));
        if has {
            // Mounted in one more place since: that counts as long as it lasts.
            add(&mut failed.mounts, &now);
        }
        has
    })
}

/// Why the source of a move is not removed although `copy` (or, without one,
/// every folder a file of the job can be in: `folders`) is in order; `None` if
/// it can be (module docs). `began_on`: of a job that goes on after another.
pub(crate) async fn why_kept(
    fs: &dyn FileSystem,
    began_on: Option<&[Mount]>,
    copy: Option<&VPath>,
    folders: &[VPath],
) -> Option<String> {
    // Not the copy: a symlink leads somewhere else.
    let parent = copy.and_then(VPath::parent);
    for at in parent.as_ref().map_or(folders, std::slice::from_ref) {
        if fs.journal_is_certain(at).await {
            if let Some(copy) = copy
                && !failed(|failed| failed.files.is_empty())
                && let Some(id) = file_id(fs, copy).await
                && failed(|failed| failed.files.contains(&id))
            {
                return Some(format!(
                    "{copy} could not be written to the drive when it was flushed before, and that \
                     another flush succeeds does not mean that it is there. Delete that copy and \
                     move again"
                ));
            }
            continue;
        }
        let Some(now) = Mount::of(fs, at).await else {
            return Some(format!("it cannot be told which drive {at} is on"));
        };
        if has_failed(&now).await {
            return Some(format!(
                "a write to the drive {at} is on failed, and Duet can't tell whether more is \
                 missing there. Unmount it and mount it again (unplug a USB drive), then move again"
            ));
        }
        if let Some(began_on) = began_on
            && !began_on.iter().any(|then| then.is_surely(&now))
        {
            return Some(format!(
                "the drive {at} is on was mounted again since the operation began, or that cannot \
                 be told. It keeps no journal, so a copy finished before can be damaged without a \
                 sign of it. Check the drive for errors, then move again"
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(dev: u64, ids: &[u64]) -> Mount {
        Mount {
            dev: Some(dev),
            ids: ids.to_vec(),
            boot: "this one".to_string(),
        }
    }

    /// In doubt it is the one that failed, and not the one the job began on.
    #[test]
    fn a_mount_is_the_same_only_if_that_is_certain() {
        let (one, two) = (FIRST_UNIQUE + 1, FIRST_UNIQUE + 2);
        let of_another_boot = Mount {
            boot: "another".to_string(),
            ..mount(1, &[one])
        };
        let of_no_boot = Mount {
            boot: String::new(),
            ..mount(1, &[one])
        };
        let of_no_drive = Mount {
            dev: None,
            ..mount(1, &[one])
        };
        for (then, now, may_be, surely) in [
            (mount(1, &[one]), mount(1, &[one]), true, true),
            // In one more place, or no longer in all of them.
            (mount(1, &[one]), mount(1, &[two, one]), true, true),
            (mount(1, &[one]), mount(1, &[two]), false, false),
            // The number of a drive that is gone is given to the next.
            (mount(1, &[one]), mount(2, &[one]), false, false),
            // Before Linux 6.8, and where no id is known at all.
            (mount(1, &[40]), mount(1, &[40]), true, false),
            (mount(1, &[one, 40]), mount(1, &[one]), true, false),
            (mount(1, &[]), mount(1, &[one]), true, false),
            (mount(1, &[]), mount(1, &[]), true, false),
            (mount(1, &[one]), of_another_boot, false, false),
            (of_no_boot.clone(), of_no_boot, true, false),
            (of_no_drive.clone(), of_no_drive, true, false),
        ] {
            assert_eq!(then.may_be(&now), may_be, "{then:?}, {now:?}");
            assert_eq!(then.is_surely(&now), surely, "{then:?}, {now:?}");
        }
    }

    /// One without an id is not taken for the next that has one: it can still
    /// be any other.
    #[test]
    fn what_failed_is_not_narrowed_down() {
        let mut known = Vec::new();
        assert!(add(&mut known, &mount(1, &[])));
        assert!(!add(&mut known, &mount(1, &[])));
        assert!(add(&mut known, &mount(1, &[7])));
        assert!(!add(&mut known, &mount(1, &[8, 7])));
        assert!(add(&mut known, &mount(1, &[9])));
        assert_eq!(known, [mount(1, &[]), mount(1, &[7, 8]), mount(1, &[9])]);
    }
}
