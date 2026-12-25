// SPDX-License-Identifier: MIT
//! Where a copy or move cannot go, whatever the user answers: into a folder it
//! carries itself, or below a file. The planners refuse the whole job then,
//! before anything is touched, as Total Commander does. A destination that is
//! only not there yet is made, by the first steps of the job.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use duet_platform::mounts::mountinfo::{MountEntry, read_mountinfo};
use duet_types::{ErrorKind, Metadata, UnixPathBuf, VPath, VfsError};
use duet_vfs::FileSystem;
use duet_vfs::local::local_path;

use crate::planner::{PlannerError, same_inode};
use crate::step::Step;

/// `dir`, or the nearest thing above it that is there; and what is not, `dir`
/// last.
///
/// # Errors
/// If that cannot be told, or a link on the way leads nowhere.
async fn nearest(fs: &dyn FileSystem, dir: &VPath) -> Result<Nearest, Box<VfsError>> {
    let mut at = dir.clone();
    let mut missing = Vec::new();
    loop {
        let e = match fs.stat(&at, true).await {
            Ok(meta) => {
                missing.reverse();
                return Ok(Nearest { at, meta, missing });
            }
            Err(e) => e,
        };
        // (`Conflict`: below a file.)
        if !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::Conflict) {
            return Err(e);
        }
        if fs.stat(&at, false).await.is_ok() {
            let message = format!("{at} is a link to a folder that is not there");
            let e = VfsError::new(ErrorKind::Conflict, message);
            return Err(Box::new(e.with_path(at)));
        }
        let Some(parent) = at.parent() else {
            return Err(e);
        };
        missing.push(std::mem::replace(&mut at, parent));
    }
}

struct Nearest {
    at: VPath,
    meta: Metadata,
    missing: Vec<VPath>,
}

/// What makes `dir` impossible as a folder: the file that is there, or that it
/// would be below.
pub(crate) async fn file_in_the_way(fs: &dyn FileSystem, dir: &VPath) -> Option<VPath> {
    let mut at = dir.clone();
    loop {
        // (Of what is below a file a job's backend only says that it refuses.)
        if let Ok(meta) = fs.stat(&at, true).await {
            return (!meta.is_dir()).then_some(at);
        }
        at = at.parent()?;
    }
}

pub(crate) fn not_a_folder(file: &VPath) -> Box<VfsError> {
    let message = format!("{file} is a file, not a folder");
    Box::new(VfsError::new(ErrorKind::Conflict, message).with_path(file.clone()))
}

/// The destination of a job, and every folder it is in.
pub(crate) struct Destination {
    dir: VPath,
    /// Itself, or the nearest folder above it that is there: the job is anchored
    /// and confined to this one, and flushes the folders it makes below it.
    pub(crate) there: VPath,
    pub(crate) dev: Option<u64>,
    /// The folders the job makes first, `dir` last.
    missing: Vec<VPath>,
    /// Itself too, as far as it is there, and under each of its names: a folder
    /// mounted a second time (a bind mount) is in other folders there.
    around: Vec<(VPath, Metadata)>,
}

impl Destination {
    /// # Errors
    /// If `dir` is a file, or below one, or cannot be looked at.
    pub(crate) async fn new(fs: &dyn FileSystem, dir: &VPath) -> Result<Self, PlannerError> {
        let nearest = nearest(fs, dir).await.map_err(PlannerError::Vfs)?;
        let meta = nearest.meta;
        if !meta.is_dir() {
            return Err(PlannerError::Vfs(not_a_folder(&nearest.at)));
        }
        let mut found = Destination {
            dir: dir.clone(),
            there: nearest.at,
            dev: meta.dev,
            missing: nearest.missing,
            around: Vec::new(),
        };
        let Ok(path) = local_path(&found.there) else {
            return Ok(found);
        };
        let names = tokio::task::spawn_blocking(move || {
            // (Not there if `fs` is not this computer's.)
            let real = std::fs::canonicalize(&path).unwrap_or(path);
            let mounts = read_mountinfo(Path::new("/proc/self/mountinfo"));
            names_of(real, &mounts.unwrap_or_default())
        });
        let mut seen = HashSet::new();
        for name in names.await.unwrap_or_default() {
            let Some(name) = to_vpath(&name) else {
                continue;
            };
            // (Another mount can hide it.)
            match fs.stat(&name, true).await {
                Ok(now) if same_inode(&meta, &now) != Some(false) => {}
                _ => continue,
            }
            let mut next = Some(name);
            while let Some(folder) = next.take()
                && seen.insert(folder.clone())
            {
                next = folder.parent();
                if let Ok(meta) = fs.stat(&folder, true).await {
                    found.around.push((folder, meta));
                }
            }
        }
        Ok(found)
    }

    /// What makes it, for the start of a plan ([`crate::Plan::makes_first`]).
    pub(crate) fn steps(&self) -> Vec<Step> {
        let make = |dest: &VPath| Step::CreateDir {
            dest: dest.clone(),
            mode: None,
        };
        self.missing.iter().map(make).collect()
    }

    pub(crate) fn makes_first(&self) -> Option<VPath> {
        self.missing.last().cloned()
    }

    /// Refuses `source` (`meta`: of itself, not of what a link points to) if the
    /// destination is this folder, or in it.
    ///
    /// # Errors
    /// Then.
    pub(crate) async fn refuse_into_itself(
        &self,
        fs: &dyn FileSystem,
        source: &VPath,
        meta: &Metadata,
    ) -> Result<(), PlannerError> {
        if !meta.is_dir() {
            return Ok(());
        }
        for (folder, there) in &self.around {
            let is_one = match same_inode(meta, there) {
                Some(false) => false,
                // A drive can give all its folders one number; then the times
                // decide, and the names.
                Some(true) => {
                    meta.modified == there.modified
                        || fs.exchange_replace_supported(folder).await
                        || one_name(source, folder).await
                }
                None => one_name(source, folder).await,
            };
            if is_one {
                return Err(PlannerError::IntoItself {
                    folder: Box::new(source.clone()),
                    dest: Box::new(self.dir.clone()),
                });
            }
        }
        Ok(())
    }
}

fn to_vpath(path: &Path) -> Option<VPath> {
    Some(VPath::local(UnixPathBuf::new(path.to_str()?).ok()?))
}

/// Whether `a` and `b` have one path once every link is resolved, but for case.
async fn one_name(a: &VPath, b: &VPath) -> bool {
    let (Ok(a), Ok(b)) = (local_path(a), local_path(b)) else {
        return false;
    };
    let real = |path: PathBuf| std::fs::canonicalize(&path).unwrap_or(path);
    let folded = move |path| real(path).to_string_lossy().to_lowercase();
    let same = tokio::task::spawn_blocking(move || folded(a) == folded(b));
    same.await.unwrap_or(false)
}

/// Every path of the folder `real` (without links), itself first: the same place
/// of the same filesystem under each mount that shows it.
fn names_of(real: PathBuf, mounts: &[MountEntry]) -> Vec<PathBuf> {
    // The last of those at one mount point is the one that is seen.
    let on = mounts
        .iter()
        .filter(|mount| real.starts_with(&mount.mount_point))
        .max_by_key(|mount| mount.mount_point.components().count());
    let mut names = vec![real.clone()];
    let Some(on) = on else {
        return names;
    };
    let below = real.strip_prefix(&on.mount_point).unwrap_or(Path::new(""));
    let place = on.root.join(below);
    for mount in mounts {
        if (mount.dev_major, mount.dev_minor) == (on.dev_major, on.dev_minor)
            && let Ok(below) = place.strip_prefix(&mount.root)
        {
            let name: PathBuf = mount.mount_point.join(below).components().collect();
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use duet_platform::mounts::mountinfo::parse_mountinfo;

    use super::*;

    #[test]
    fn a_folder_has_a_name_under_every_mount_that_shows_it() {
        let mounts = parse_mountinfo(
            b"1 0 8:1 / / rw - ext4 /dev/a rw\n\
              2 1 8:2 /@home /home rw - btrfs /dev/b rw\n\
              3 1 8:2 /@home/me/src/a /mnt/a rw - btrfs /dev/b rw\n\
              4 1 8:2 / /mnt/all rw - btrfs /dev/b rw\n\
              5 1 8:2 /@home/me/other /mnt/other rw - btrfs /dev/b rw\n",
        );
        let names = |path: &str| {
            let mut names = names_of(path.into(), &mounts);
            assert_eq!(names[0], Path::new(path));
            names.sort();
            names
        };
        let all = ["/home/me/src/a/b", "/mnt/a/b", "/mnt/all/@home/me/src/a/b"];
        for name in all {
            assert_eq!(names(name), all.map(PathBuf::from));
        }
        assert_eq!(
            names("/mnt/a"),
            ["/home/me/src/a", "/mnt/a", "/mnt/all/@home/me/src/a"].map(PathBuf::from)
        );
        assert_eq!(names("/etc"), [PathBuf::from("/etc")]);
        assert_eq!(names_of("/x".into(), &[]), [PathBuf::from("/x")]);
    }
}
