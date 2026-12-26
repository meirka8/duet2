// SPDX-License-Identifier: MIT
//! A folder that is missing because its drive is.
//!
//! A desktop makes the folder a stick is mounted on (`/run/media/ann/STICK`) and
//! removes it when that is pulled out. To a job on the stick its folder is then
//! missing, as if the user had deleted it.

use duet_types::{UnixPathBuf, VPath};
use duet_vfs::local::mount_exists;
use duet_vfs::{DeviceIdentity, FileSystem};

use crate::drives::boot_id;
use crate::journal::RecoveryReport;
use crate::plan::{JobRoot, NO_MOUNT_IDS, birth_of, is_other_mount};
use crate::step::Step;

/// Where drives are mounted, for a job of an older Duet, which did not note what
/// its folders were mounted at.
const FOR_DRIVES: [&str; 3] = ["/run/media", "/media", "/mnt"];

/// What has become of the drive a folder of the job was on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Drive {
    /// Nothing is mounted there, or another one: worth waiting for.
    Unplugged,
    /// One is there that can be the job's or another, and that will not change: nothing on
    /// it or in the job says which.
    CannotTell,
    /// It is made anew at every start, as `/tmp` is on many systems: what the job left
    /// there is gone, and nobody can plug it in.
    MadeAnew,
    /// It is there, or was on the disk that always is, or nothing says.
    There,
}

/// How the job's folder looks now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Found {
    Missing,
    /// Another one is there.
    Another,
    /// By its numbers, the job's own. The next stick has the same: it gets the device
    /// number of the one before, and the first folders on any drive have the same
    /// inode numbers.
    ItsNumbers,
}

/// With the drive there, a folder that is missing or another one is the user's doing.
pub(super) async fn drive_of(
    fs: &dyn FileSystem,
    report: &RecoveryReport,
    root: &JobRoot,
    found: Found,
) -> Drive {
    let mount = root.mount.as_ref();
    let is_gone = match found {
        // Before Linux 6.8 nobody can say whether a mount still exists: then it is the
        // job's, as its numbers are.
        Found::ItsNumbers => mount.is_some_and(|mount| {
            let is_over = || mount_exists(mount.id) == Some(false);
            mount.in_memory && (mount.boot != boot_id() || is_over())
        }),
        _ => root.is_gone_from_memory(on(fs, &root.path).await),
    };
    if is_gone {
        return Drive::MadeAnew;
    }
    let Some((mount, top)) = mount.and_then(|mount| Some((mount, mount.top.as_ref()?))) else {
        let in_memory = mount.is_some_and(|mount| mount.in_memory);
        return match found {
            Found::ItsNumbers if !in_memory && takes_files_from(report, root) => {
                by_its_folder(fs, root).await
            }
            Found::ItsNumbers => Drive::There,
            _ if is_missing_among_drives(fs, &root.path).await => Drive::Unplugged,
            _ => Drive::There,
        };
    };
    let is_the_systems = top.path.parent().is_none();
    let now = on(fs, &top.path).await;
    if let Some(above) = top.path.parent()
        && found != Found::ItsNumbers
    {
        let both = now.zip(on(fs, &above).await);
        if !both.is_some_and(|(now, above)| is_other_mount(now, above)) {
            return Drive::Unplugged;
        }
    }
    let born = match fs.stat(&top.path, true).await {
        Ok(meta) => birth_of(&meta),
        Err(_) => return Drive::Unplugged,
    };
    match (top.born, born) {
        (Some(then), Some(now)) if then == now => Drive::There,
        (Some(_), Some(now)) => {
            // Formatted at this start: an encrypted `/tmp` with a new key every time,
            // one in compressed memory, or what a live system writes to. Not where
            // sticks are, which somebody may have formatted.
            let was_restarted = mount.boot != boot_id();
            let began = report.plan.began;
            let is_later = began.is_some_and(|began| now.secs > began.secs);
            if was_restarted && is_later && !is_where_sticks_are(&top.path).await {
                Drive::MadeAnew
            } else if is_the_systems {
                Drive::There
            } else {
                Drive::Unplugged
            }
        }
        _ if is_the_systems => Drive::There,
        // Only one of the two keeps such times.
        (Some(_), None) | (None, Some(_)) => Drive::Unplugged,
        // Nothing tells it from another but that it was mounted all the time. A list of
        // what is there can do without; a job that would take files from it can't.
        (None, None) if found == Found::Missing || takes_files_from(report, root) => {
            let id = now.and_then(|now| now.mount_id).unwrap_or(NO_MOUNT_IDS);
            match found {
                _ if mount.boot == boot_id() && mount.id == id => Drive::There,
                // The mount that was recorded never comes back.
                Found::ItsNumbers => Drive::CannotTell,
                _ => Drive::Unplugged,
            }
        }
        (None, None) => Drive::There,
    }
}

/// Whether the job is a move to the trash with something in `root`.
fn takes_files_from(report: &RecoveryReport, root: &JobRoot) -> bool {
    let is_there = |path: &VPath| crate::plan::is_within(path, &root.path);
    let is_taken = |step: &Step| match step {
        Step::Rename { source, .. } => is_there(source),
        _ => false,
    };
    // (A delete for good has no such step.)
    report.plan.steps.iter().any(is_taken)
}

/// The same where the job did not note what its drive was mounted at (it is of an older
/// Duet, or that could not be found out): by `root` itself, which has the numbers of the
/// job's folder. Only made at the same time it is that one.
async fn by_its_folder(fs: &dyn FileSystem, root: &JobRoot) -> Drive {
    let now = fs.stat(&root.path, true).await.ok();
    let now = now.as_ref().and_then(birth_of);
    if root.born.is_some() && root.born == now {
        return Drive::There;
    }
    let system = UnixPathBuf::new("/").ok().map(VPath::local);
    let system = match &system {
        Some(system) => on(fs, system).await,
        None => None,
    };
    if let (Some(its), Some(system)) = (on(fs, &root.path).await, system)
        && !is_other_mount(its, system)
    {
        return Drive::There;
    }
    if root.born.is_some() {
        // At another time, or on a drive that keeps no such times: wherever that is.
        Drive::Unplugged
    } else if is_where_sticks_are(&root.path).await || crate::drives::is_removable(&root.path).await
    {
        Drive::CannotTell
    } else {
        Drive::There
    }
}

/// Whether `top` is one of [`FOR_DRIVES`] or in it, links followed: `/mnt` can be one
/// itself. Also if that cannot be found out.
async fn is_where_sticks_are(top: &VPath) -> bool {
    if among_drives(top).is_some() {
        return true;
    }
    let Ok(top) = duet_vfs::local::local_path(top) else {
        return true;
    };
    let ask = move || {
        let Ok(top) = std::fs::canonicalize(top) else {
            return true;
        };
        let mut places = FOR_DRIVES
            .iter()
            .filter_map(|at| std::fs::canonicalize(at).ok());
        places.any(|place| top.starts_with(&place))
    };
    tokio::task::spawn_blocking(ask).await.unwrap_or(true)
}

/// The one of [`FOR_DRIVES`] that `path` is in.
fn among_drives(path: &VPath) -> Option<VPath> {
    let folders = FOR_DRIVES.iter().filter_map(|at| UnixPathBuf::new(at).ok());
    let is_in = |folder: &VPath| path != folder && crate::plan::is_within(path, folder);
    folders.map(VPath::local).find(is_in)
}

/// The same by the name alone. A drive that is mounted there counts as the job's.
async fn is_missing_among_drives(fs: &dyn FileSystem, path: &VPath) -> bool {
    let Some(drives) = among_drives(path) else {
        return false;
    };
    let its = on(fs, &drives).await;
    let mut at = Some(path.clone());
    while let Some(folder) = at.filter(|at| *at != drives) {
        if let (Some(now), Some(its)) = (on(fs, &folder).await, its) {
            return !is_other_mount(now, its);
        }
        at = folder.parent();
    }
    true
}

async fn on(fs: &dyn FileSystem, path: &VPath) -> Option<DeviceIdentity> {
    fs.device_of(path).await.ok()
}

const GONE: &str = "Gone: what was on this drive is deleted whenever it is unmounted or the \
                    computer restarts.";
const ANOTHER: &str = "Another drive is there now, formatted since. Nothing on it was touched.";
const NO_TRASH: &str = "Not moved: the trash it was to go to is not there any more. Move it to \
                        the trash again if you still want to.";

/// In a move to the trash: nothing is done any more to what was in the folders
/// `made_anew`, nor put into them. What has the names there now is something else. The
/// job that goes on does not know those folders: to the next one, all it says of a time
/// would be later than what is there now.
pub(super) fn leave_alone(report: &mut RecoveryReport, made_anew: &[VPath]) {
    if made_anew.is_empty() || report.kind.deletes_for_good() {
        return;
    }
    let roots = report.plan.roots.clone();
    let why_not = |path: &VPath| {
        let above = roots
            .iter()
            .filter(|root| crate::plan::is_within(path, &root.path));
        let root = above.max_by_key(|root| depth(&root.path))?;
        let in_memory = root.mount.as_ref().is_some_and(|mount| mount.in_memory);
        made_anew
            .contains(&root.path)
            .then_some(if in_memory { GONE } else { ANOTHER })
    };
    let mut notes = Vec::new();
    for step in &mut report.plan.steps {
        if let Step::Rename {
            source,
            dest,
            depends_on,
            ..
        } = step
            && let Some(why) = why_not(source).or(why_not(dest).and(Some(NO_TRASH)))
        {
            notes.extend(*depends_on);
            *step = Step::Skip {
                path: source.clone(),
                reason: why.to_string(),
            };
        }
    }
    // Their `.trashinfo` is nothing to tell the user about.
    let is_one = |index: &u32| notes.contains(index);
    for steps in [
        &mut report.incomplete_steps,
        &mut report.not_started_steps,
        &mut report.unsuccessful_steps,
    ] {
        steps.retain(|index| !is_one(index));
    }
    let roots = &mut report.plan.roots;
    roots.retain(|root| !made_anew.contains(&root.path));
}

fn depth(path: &VPath) -> usize {
    std::iter::successors(path.parent(), VPath::parent).count()
}
