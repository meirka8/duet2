// SPDX-License-Identifier: MIT
//! Where a copy or move cannot go, whatever the user answers: into a folder it
//! carries itself, or below a file. The planners refuse the whole job then,
//! before anything is touched, as Total Commander does. A destination that is
//! only not there yet is made, by the first steps of the job; or it is the new
//! name of the one file that goes there ([`Target`]).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use duet_platform::mounts::mountinfo::{MountEntry, read_mountinfo};
use duet_types::{ErrorKind, Metadata, Timestamp, UnixPathBuf, VPath, VfsError};
use duet_vfs::local::local_path;
use duet_vfs::{DeviceIdentity, FileSystem};

use crate::anchor::AnchorRole;
use crate::drives::Mend;
use crate::plan::{JobRoot, NO_MOUNT_IDS, Plan, birth_of, is_within};
use crate::planner::{CancelToken, PlannerError, is_another, numbers, same_inode};
use crate::step::Step;

/// Where a copy or move goes: a folder that is there (`From<&VPath>`), or what a
/// user typed. Only for that something is made or taken for a new name: a folder
/// that was chosen by looking at it can be gone since, or its drive, and what is
/// made at its path then is somewhere else.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    pub(crate) path: &'a VPath,
    can_be_a_name: bool,
    /// Has to be there, and to be this one, as far as that is known.
    shown: Option<(&'a VPath, Option<ShownFolder>)>,
    /// Or this one.
    or: Option<ShownFolder>,
}

/// Both are known, and not the same.
fn differ<T: PartialEq>(a: Option<T>, b: Option<T>) -> bool {
    a.is_some() && b.is_some() && a != b
}

/// See [`duet_vfs::local::births_change`].
async fn births_change(folder: &VPath) -> bool {
    let Ok(folder) = local_path(folder) else {
        return false;
    };
    let ask = move || duet_vfs::local::births_change(&folder);
    tokio::task::spawn_blocking(ask).await.unwrap_or(false)
}

async fn on(fs: &dyn FileSystem, folder: &VPath) -> DeviceIdentity {
    fs.device_of(folder).await.unwrap_or_default()
}

/// Of what was looked at as `now` just before: its drive can be away since.
fn mount_of(now: &Metadata, on: DeviceIdentity) -> Option<u64> {
    on.mount_id.filter(|_| on.dev == now.dev)
}

/// See [`crate::drives::is_remote`].
async fn is_remote(folder: &VPath) -> bool {
    let Ok(folder) = local_path(folder) else {
        return false;
    };
    let ask = move || crate::drives::is_remote(&folder);
    tokio::task::spawn_blocking(ask).await.unwrap_or(false)
}

/// Which folder a listing was of, from the `stat` taken for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShownFolder {
    pub dev: u64,
    pub ino: u64,
    pub created: Option<Timestamp>,
    /// The mount it was seen on ([`DeviceIdentity::mount_id`]), if that is known.
    /// The same drive has another one once it is mounted again.
    pub mount: Option<u64>,
}

impl ShownFolder {
    fn of(now: &Metadata, mount: Option<u64>) -> Option<ShownFolder> {
        Some(ShownFolder {
            dev: now.dev?,
            ino: now.ino?,
            created: now.created,
            mount,
        })
    }

    fn on(self) -> DeviceIdentity {
        DeviceIdentity {
            dev: Some(self.dev),
            mount_id: self.mount,
        }
    }

    /// Whether the folder `path`, which looks like `now`, can be this one.
    async fn is(self, fs: &dyn FileSystem, path: &VPath, now: &Metadata) -> bool {
        let other_dev = differ(Some(self.dev), now.dev);
        let other_ino = differ(Some(self.ino), now.ino);
        let other_born = differ(duet_vfs::known_birth(self.created), birth_of(now));
        if other_dev || !(other_ino || other_born) {
            return !other_dev;
        }
        if births_change(path).await {
            return !(other_ino && other_born);
        }
        // (FAT gives a folder another number each time it is loaded.)
        !other_born && !fs.exchange_replace_supported(path).await
    }
}

/// The drive the folder a job was to go to is on by now, if it has another number:
/// a stick was taken out, and that is the empty folder it was mounted on. Or it is
/// the same drive, mounted again: a network folder, or a stick plugged in again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtherDrive {
    /// One the system runs from, or the user's own files are on; of this
    /// computer.
    System,
    Another,
}

impl OtherDrive {
    /// Of `folder`, which is on `now`, and not on one of `meant`.
    async fn of(
        folder: &VPath,
        now: DeviceIdentity,
        meant: &[DeviceIdentity],
    ) -> Option<OtherDrive> {
        // (Each subvolume of a btrfs has a number: another one in its place, a
        // snapshot, say, is still on the same mount.)
        let is_on = |meant: &DeviceIdentity| {
            !differ(meant.dev, now.dev)
                || (now.mount_id.is_some() && meant.mount_id == now.mount_id)
        };
        if meant.iter().any(is_on) {
            return None;
        }
        let is_own = Mend::of(folder).await.is_system && !is_remote(folder).await;
        Some(match is_own {
            true => OtherDrive::System,
            false => OtherDrive::Another,
        })
    }
}

impl<'a> From<&'a VPath> for Target<'a> {
    fn from(folder: &'a VPath) -> Self {
        Target {
            path: folder,
            can_be_a_name: false,
            shown: Some((folder, None)),
            or: None,
        }
    }
}

impl<'a> Target<'a> {
    /// `path` as it was typed: with a `/` at the end of `text` it is a folder.
    /// Without, and if there is no folder, it is the new name of the source,
    /// provided that is one and not a folder.
    #[must_use]
    pub fn typed(path: &'a VPath, text: &str) -> Self {
        let last = text.rsplit('/').next();
        Target {
            path,
            can_be_a_name: !matches!(last, None | Some("" | "." | "..")),
            shown: None,
            or: None,
        }
    }

    /// `folder` is what the user saw, not what they typed: if the path is this
    /// one, or begins with it, it has to be there still, and to be `which`. Only
    /// what comes after it is made.
    #[must_use]
    pub fn starting_from(self, folder: &'a VPath, which: Option<ShownFolder>) -> Self {
        let begins_with_it = is_within(self.path, folder);
        Target {
            shown: begins_with_it.then_some((folder, which)),
            can_be_a_name: self.can_be_a_name && self.path != folder,
            ..self
        }
    }

    /// The folder that has to be there can also be this one: the user was told
    /// of it.
    #[must_use]
    pub fn or_else(self, told: Option<ShownFolder>) -> Self {
        Target { or: told, ..self }
    }

    /// The folder and, if the source gets a new one, the name.
    async fn resolve(self, fs: &dyn FileSystem, sources: &[VPath]) -> (VPath, Option<String>) {
        let whole = (self.path.clone(), None);
        let ([source], true) = (sources, self.can_be_a_name) else {
            return whole;
        };
        let (Some(dir), Some(name)) = (self.path.parent(), self.path.inner().file_name()) else {
            return whole;
        };
        if !matches!(fs.stat(source, false).await, Ok(meta) if !meta.is_dir()) {
            return whole;
        }
        let is_a_name = match fs.stat(self.path, true).await {
            Ok(meta) => !meta.is_dir(),
            // A link that leads nowhere can be to a folder on a drive that is
            // away: refused, as for a folder.
            Err(e) => {
                matches!(e.kind(), ErrorKind::NotFound | ErrorKind::Conflict)
                    && fs.stat(self.path, false).await.is_err()
            }
        };
        if is_a_name {
            (dir, Some(name.to_string()))
        } else {
            whole
        }
    }
}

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

/// For a link where a folder was to be made: it is not followed.
pub(crate) fn a_link_in_the_way(link: &VPath) -> Box<VfsError> {
    let message = format!("{link} is a link by now, not a folder that is still to be made");
    Box::new(VfsError::new(ErrorKind::Conflict, message).with_path(link.clone()))
}

/// A folder, as far as that can be compared.
struct Seen {
    dev: Option<u64>,
    /// If it is certain to keep it, or `born_changes`.
    ino: Option<u64>,
    born: Option<Timestamp>,
    /// See [`duet_vfs::local::births_change`]: only with another number as well is
    /// another time of birth another folder.
    born_changes: bool,
    mount: Option<u64>,
}

impl Seen {
    /// Whether `root` was recorded of another folder.
    fn is_not(&self, root: &JobRoot) -> bool {
        let (dev, ino) = root.identity.unzip();
        let mount = root.mount.as_ref().map(|mount| mount.id);
        let other_ino = differ(self.ino, ino);
        let other_born = differ(self.born, root.born);
        differ(self.dev, dev)
            || differ(self.mount, mount.filter(|id| *id != NO_MOUNT_IDS))
            || if self.born_changes {
                other_ino && other_born
            } else {
                other_ino || other_born
            }
    }
}

/// The destination of a job, and every folder it is in.
pub(crate) struct Destination {
    pub(crate) dir: VPath,
    /// What the only source is called there, if not as it is.
    pub(crate) name: Option<String>,
    /// Itself, or the nearest folder above it that is there: the job is anchored
    /// and confined to this one, and flushes the folders it makes below it.
    pub(crate) there: VPath,
    pub(crate) dev: Option<u64>,
    /// The folders the job makes first, `dir` last.
    missing: Vec<VPath>,
    /// Itself too, as far as it is there, and under each of its names: a folder
    /// mounted a second time (a bind mount) is in other folders there.
    around: Vec<(VPath, Metadata)>,
    /// What `there` was when it was looked at, for [`Self::confirm`].
    seen: Seen,
    /// The same, for whoever is told that it is not that any more.
    was: Option<ShownFolder>,
    has_numbers: bool,
    /// Two numbers are two folders there ([`FileSystem::exchange_replace_supported`]).
    /// FAT gives a folder another one each time it is loaded.
    numbers_tell: bool,
}

impl Destination {
    /// # Errors
    /// If the folder is a file, or below one, or cannot be looked at; or on a
    /// cancel. (That does not end a look at a drive that hangs.)
    pub(crate) async fn new(
        fs: &dyn FileSystem,
        sources: &[VPath],
        target: Target<'_>,
        cancel: &CancelToken,
    ) -> Result<Self, PlannerError> {
        let (dir, name) = target.resolve(fs, sources).await;
        let nearest = nearest(fs, &dir).await.map_err(PlannerError::Vfs)?;
        let meta = nearest.meta;
        let is_up = |made: &&VPath| made.inner().file_name() == Some("..");
        if let Some(up) = nearest.missing.iter().find(is_up) {
            let from = up.parent().unwrap_or_else(|| up.clone());
            let message = format!("{from} is not there, so the \"..\" after it leads nowhere");
            let e = VfsError::new(ErrorKind::NotFound, message).with_path(from);
            return Err(PlannerError::Vfs(Box::new(e)));
        }
        if let Some((folder, which)) = target.shown {
            if nearest.missing.iter().any(|made| is_within(folder, made)) {
                return Err(PlannerError::DestinationGone {
                    folder: Box::new(folder.clone()),
                    replaced: false,
                    was: which.map(Box::new),
                    now: None,
                    other_drive: None,
                });
            }
            if let Some(which) = which {
                let now = if *folder == nearest.at {
                    meta.clone()
                } else {
                    fs.stat(folder, true).await.map_err(PlannerError::Vfs)?
                };
                let mount = mount_of(&now, on(fs, folder).await);
                let is_told = match target.or {
                    Some(told) => told.is(fs, folder, &now).await,
                    None => false,
                };
                if !is_told && !which.is(fs, folder, &now).await {
                    let mut meant = vec![which.on()];
                    meant.extend(target.or.map(ShownFolder::on));
                    let now_on = DeviceIdentity {
                        dev: now.dev,
                        mount_id: mount,
                    };
                    return Err(PlannerError::DestinationGone {
                        folder: Box::new(folder.clone()),
                        replaced: true,
                        was: Some(Box::new(which)),
                        now: ShownFolder::of(&now, mount).map(Box::new),
                        other_drive: OtherDrive::of(folder, now_on, &meant).await,
                    });
                }
            }
        }
        if !meta.is_dir() {
            return Err(PlannerError::Vfs(not_a_folder(&nearest.at)));
        }
        let numbers_tell = fs.exchange_replace_supported(&nearest.at).await;
        let born_changes = births_change(&nearest.at).await;
        let on = on(fs, &nearest.at).await;
        let seen = Seen {
            dev: meta.dev,
            ino: meta.ino.filter(|_| numbers_tell || born_changes),
            born: birth_of(&meta),
            born_changes,
            mount: on.mount_id,
        };
        let mut found = Destination {
            was: ShownFolder::of(&meta, mount_of(&meta, on)),
            seen,
            has_numbers: meta.dev.is_some() && meta.ino.is_some(),
            dir,
            name,
            dev: meta.dev,
            missing: nearest.missing,
            around: Vec::new(),
            numbers_tell,
            there: nearest.at,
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
            if cancel.is_cancelled() {
                return Err(PlannerError::Cancelled);
            }
            // (Another mount can hide it. Of a name that is not valid UTF-8 that
            // cannot be asked.)
            if let Some(name) = to_vpath(&name)
                && is_another(fs, (&found.there, &meta), &name, true).await
            {
                continue;
            }
            for folder in name.ancestors() {
                if cancel.is_cancelled() {
                    return Err(PlannerError::Cancelled);
                }
                if !seen.insert(folder.to_path_buf()) {
                    break;
                }
                // (One without such a name is no source: that has a `VPath`.)
                if let Some(folder) = to_vpath(folder)
                    && let Ok(meta) = fs.stat(&folder, true).await
                {
                    found.around.push((folder, meta));
                }
            }
        }
        Ok(found)
    }

    /// `plan`, whose roots were recorded just now, if the folder it is confined to
    /// is the one that was looked at at the start: what is recorded is what the
    /// job then holds on to, and planning can take minutes.
    ///
    /// # Errors
    /// If it is not.
    pub(crate) async fn confirm(&self, plan: Plan) -> Result<Plan, PlannerError> {
        let mut roots = plan.roots.iter();
        let root = roots.find(|r| r.role == AnchorRole::Destination && r.path == self.there);
        let Some(root) = root else {
            return Ok(plan);
        };
        // (Or the backend has no numbers.)
        let is_away = root.identity.is_none() && self.has_numbers;
        if !is_away && !self.seen.is_not(root) {
            return Ok(plan);
        }
        let now = root.identity.map(|(dev, ino)| ShownFolder {
            dev,
            ino,
            created: root.born,
            // (Not looked at together with the numbers.)
            mount: None,
        });
        let on = now.map(ShownFolder::on).unwrap_or_default();
        let meant = DeviceIdentity {
            dev: self.seen.dev,
            mount_id: self.was.and_then(|was| was.mount),
        };
        Err(PlannerError::DestinationGone {
            folder: Box::new(self.there.clone()),
            replaced: !is_away,
            was: self.was.map(Box::new),
            now: now.map(Box::new),
            other_drive: OtherDrive::of(&self.there, on, &[meant]).await,
        })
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
            let is_one = match same_inode(numbers(meta), numbers(there)) {
                // (Each is looked at again.)
                Some(false) if !self.numbers_tell && meta.dev == there.dev => {
                    !is_another(fs, (source, meta), folder, true).await
                }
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
    use crate::plan::RootMount;

    /// Each thing on its own: the others are the same, or not known.
    #[test]
    fn another_folder_is_told_by_each_thing_that_is_known() {
        let at = |secs| Timestamp { secs, nanos: 0 };
        let (old, new) = (Some(at(1_700_000_000)), Some(at(1_700_000_001)));
        let recorded = |(dev, ino), born, mount: Option<u64>| JobRoot {
            path: VPath::local(UnixPathBuf::new("/d").unwrap()),
            identity: Some((dev, ino)),
            born,
            mount: mount.map(|id| RootMount {
                id,
                boot: String::new(),
                lent: false,
                in_memory: false,
                top: None,
            }),
            role: AnchorRole::Destination,
        };
        let seen = |ino, born, mount, born_changes| Seen {
            dev: Some(1),
            ino,
            born,
            born_changes,
            mount,
        };
        let is_other = |seen: Seen, root| seen.is_not(&root);
        // The number.
        assert!(!is_other(
            seen(Some(2), None, None, false),
            recorded((1, 2), None, None)
        ));
        assert!(is_other(
            seen(Some(2), None, None, false),
            recorded((1, 3), None, None)
        ));
        assert!(is_other(
            seen(Some(2), old, None, false),
            recorded((1, 3), old, None)
        ));
        assert!(!is_other(
            seen(None, old, None, false),
            recorded((1, 3), old, None)
        ));
        // The mount.
        assert!(!is_other(
            seen(None, None, Some(7), false),
            recorded((1, 2), None, Some(7))
        ));
        assert!(is_other(
            seen(None, None, Some(7), false),
            recorded((1, 2), None, Some(8))
        ));
        assert!(!is_other(
            seen(None, None, Some(7), false),
            recorded((1, 2), None, None)
        ));
        let none = Some(NO_MOUNT_IDS);
        assert!(!is_other(
            seen(None, None, Some(7), false),
            recorded((1, 2), None, none)
        ));
        // The time of birth, and the device.
        assert!(is_other(
            seen(None, old, None, false),
            recorded((1, 2), new, None)
        ));
        assert!(is_other(
            seen(None, None, None, false),
            recorded((9, 2), None, None)
        ));
        // Where that time changes: only with the number.
        assert!(!is_other(
            seen(Some(2), old, None, true),
            recorded((1, 2), new, None)
        ));
        assert!(!is_other(
            seen(Some(2), old, None, true),
            recorded((1, 3), old, None)
        ));
        assert!(is_other(
            seen(Some(2), old, None, true),
            recorded((1, 3), new, None)
        ));
    }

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
