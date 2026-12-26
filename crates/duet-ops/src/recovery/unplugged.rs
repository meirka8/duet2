// SPDX-License-Identifier: MIT
//! A folder that is missing because its drive is.
//!
//! A desktop makes the folder a stick is mounted on (`/run/media/ann/STICK`) and
//! removes it when that is pulled out. To a job on the stick its folder is then
//! missing, as if the user had deleted it.

use duet_types::{UnixPathBuf, VPath};
use duet_vfs::{DeviceIdentity, FileSystem};

use crate::plan::{JobRoot, birth_of, is_other_mount};

/// Where drives are mounted, for a job of an older Duet, which did not note what
/// its folders were mounted at.
const FOR_DRIVES: [&str; 3] = ["/run/media", "/media", "/mnt"];

/// Whether the drive the job's folder `root` was on is not mounted there now. `false`
/// if the job had it on the disk that is always there, or nothing says.
///
/// Only asked about a folder that is missing or another one: with the drive there, it
/// is the user who took that away.
pub(super) async fn is_unplugged(fs: &dyn FileSystem, root: &JobRoot) -> bool {
    let Some(top) = root.mount.as_ref().and_then(|mount| mount.top.as_ref()) else {
        return is_missing_among_drives(fs, &root.path).await;
    };
    let Some(above) = top.path.parent() else {
        return false;
    };
    let (Some(now), Some(above)) = (on(fs, &top.path).await, on(fs, &above).await) else {
        return true;
    };
    if !is_other_mount(now, above) {
        return true;
    }
    // Another drive in its place.
    let born = match fs.stat(&top.path, true).await {
        Ok(meta) => birth_of(&meta),
        Err(_) => return true,
    };
    top.born.zip(born).is_some_and(|(then, now)| then != now)
}

/// The same by the name alone. A drive that is mounted there counts as the job's.
async fn is_missing_among_drives(fs: &dyn FileSystem, path: &VPath) -> bool {
    let folders = FOR_DRIVES.iter().filter_map(|at| UnixPathBuf::new(at).ok());
    let is_in = |folder: &VPath| path != folder && crate::plan::is_within(path, folder);
    let Some(drives) = folders.map(VPath::local).find(is_in) else {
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
