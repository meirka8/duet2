// SPDX-License-Identifier: MIT
//! Which mount a path leads to when the drive there does not answer: a FUSE
//! driver that died, `ntfs3` after an error. The kernel knows it without asking.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use duet_platform::mounts::mountinfo::{self, MountEntry};
use duet_types::{UnixPathBuf, VPath};
use duet_vfs::local::local_path;
use duet_vfs::{FileSystem, LocalFs};
use futures_util::FutureExt;

use super::Mount;

/// The mount of the nearest thing at or above `at` that can be reached. `None`:
/// that cannot be told either.
///
/// A descriptor of it, not a comparison of paths, says which mount that is: so
/// symlinks count, and of two mounts at one place the upper one.
pub(super) fn mount_over(at: &VPath) -> Option<Mount> {
    nearest(local_path(at).ok()?, open)
}

fn nearest(mut at: PathBuf, open: impl Fn(&Path) -> std::io::Result<File>) -> Option<Mount> {
    // (As many as the kernel follows.)
    for _ in 0..40 {
        let mut above = at.ancestors();
        let there = loop {
            match open(above.next()?) {
                Ok(there) => break there,
                Err(e) => match e.raw_os_error() {
                    // That says nothing about the place.
                    Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::EINTR) | None => {
                        return None;
                    }
                    _ => {}
                },
            }
        };
        // The top folder of a mount need not be reachable where what it is
        // mounted on is: NFS and 9p ask the server for it. Then it is that mount
        // that does not answer, not the one above.
        let reached = above.count() + 1;
        let mut rest = at.components().skip(reached);
        let Some(next) = rest.next() else {
            return mount_of(&there);
        };
        let place = std::fs::read_link(format!("/proc/self/fd/{}", there.as_raw_fd())).ok()?;
        let place = place.join(next);
        if let Ok(target) = std::fs::read_link(&place) {
            at = place.parent()?.join(target).join(rest.collect::<PathBuf>());
            continue;
        }
        let table = std::fs::read("/proc/self/mountinfo").ok()?;
        return match mounted_at(&mountinfo::parse_mountinfo(&table), &place) {
            Some(entry) => by_entry(entry),
            None => mount_of(&there),
        };
    }
    None
}

/// The uppermost of the mounts at `place` itself.
fn mounted_at<'a>(table: &'a [MountEntry], place: &Path) -> Option<&'a MountEntry> {
    let here = |entry: &&MountEntry| entry.mount_point == place;
    let covered = |entry: &MountEntry| {
        let mut others = table.iter().filter(here);
        others.any(|other| other.parent_id == entry.mount_id && other.mount_id != entry.mount_id)
    };
    table.iter().filter(here).find(|entry| !covered(entry))
}

/// It is only found, not opened: neither the drive nor a driver is asked for
/// that, and a pipe does not wait.
fn open(at: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).custom_flags(libc::O_PATH).open(at)
}

fn mount_of(there: &File) -> Option<Mount> {
    let link = format!("/proc/self/fd/{}", there.as_raw_fd());
    let link = VPath::local(UnixPathBuf::new(&link).ok()?);
    // (`LocalFs` answers at once: one system call.)
    if let Some(Ok(found)) = LocalFs.device_of(&link).now_or_never() {
        return Some(Mount::from(found));
    }
    in_the_table(there)
}

/// From what the kernel says about a descriptor, and its table of mounts.
fn in_the_table(there: &File) -> Option<Mount> {
    let info = format!("/proc/self/fdinfo/{}", there.as_raw_fd());
    let info = std::fs::read_to_string(info).ok()?;
    let id = info.lines().find_map(|line| line.strip_prefix("mnt_id:"))?;
    let id: u32 = id.trim().parse().ok()?;
    let table = std::fs::read("/proc/self/mountinfo").ok()?;
    let table = mountinfo::parse_mountinfo(&table);
    by_entry(table.iter().find(|entry| entry.mount_id == id)?)
}

/// Without an id, since the one in the table can be given out again: so the
/// device is in doubt for longer than it need be.
fn by_entry(entry: &MountEntry) -> Option<Mount> {
    // The files of a btrfs have other device numbers than the table says.
    (entry.fs_type != "btrfs").then(|| Mount {
        dev: Some(libc::makedev(entry.dev_major, entry.dev_minor)),
        ids: Vec::new(),
        boot: super::boot_id().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(p: &Path) -> VPath {
        VPath::local(UnixPathBuf::new(p.to_str().unwrap()).unwrap())
    }

    #[test]
    fn the_mount_is_found_from_above_and_through_links() {
        let of = |p: &str| {
            let found = LocalFs.device_of(&path(Path::new(p))).now_or_never();
            Mount::from(found.unwrap().unwrap())
        };
        let (proc, root) = (of("/proc"), of("/"));
        assert_ne!(proc, root);
        let dir = tempfile::TempDir::new().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/proc", &link).unwrap();
        for p in ["/proc", "/proc/version/x/y", "/proc/no such/x"] {
            assert_eq!(mount_over(&path(Path::new(p))), Some(proc.clone()), "{p}");
        }
        assert_eq!(mount_over(&path(&link.join("none/x"))), Some(proc.clone()));
        assert_eq!(mount_over(&path(Path::new("/no such"))), Some(root));
        let by_table = in_the_table(&open(&link).unwrap()).unwrap();
        assert_eq!((by_table.dev, by_table.ids.len()), (proc.dev, 0));
        assert!(by_table.may_be(&proc));
    }

    /// As NFS does with a server that has forgotten the folder.
    #[test]
    fn a_mount_whose_top_folder_cannot_be_reached_is_not_taken_for_the_one_above() {
        let proc = LocalFs.device_of(&path(Path::new("/proc"))).now_or_never();
        let proc = proc.unwrap().unwrap().dev;
        let dir = tempfile::TempDir::new().unwrap();
        let (link, relative) = (dir.path().join("link"), dir.path().join("relative"));
        std::os::unix::fs::symlink("/proc", &link).unwrap();
        std::os::unix::fs::symlink("./link/sys", &relative).unwrap();
        let around = dir.path().join("around");
        std::os::unix::fs::symlink("around", &around).unwrap();
        let stale = |at: &Path| match at.canonicalize() {
            Ok(there) if there.starts_with("/proc") => Err(std::io::Error::from_raw_os_error(116)),
            _ => open(at),
        };
        for p in [
            PathBuf::from("/proc"),
            "/proc/sys/kernel".into(),
            link.clone(),
            link.join("sys/kernel"),
            relative.join("kernel"),
        ] {
            let found = nearest(p.clone(), stale).unwrap_or_else(|| panic!("{p:?}"));
            assert_eq!((found.dev, found.ids.len()), (proc, 0), "{p:?}");
        }
        assert_eq!(nearest(around, stale), None);
        let busy = |_: &Path| Err(std::io::Error::from_raw_os_error(libc::EMFILE));
        assert_eq!(nearest("/proc/sys".into(), busy), None);
    }

    #[test]
    fn of_two_mounts_at_one_place_the_upper_one_counts() {
        let table = b"20 1 8:1 / / rw - ext4 a rw\n\
            32 31 0:42 / /mnt/x rw - nfs c rw\n\
            31 20 0:41 / /mnt/x rw - nfs b rw\n";
        let table = mountinfo::parse_mountinfo(table);
        let id = |at: &str| mounted_at(&table, Path::new(at)).map(|entry| entry.mount_id);
        assert_eq!(id("/mnt/x"), Some(32));
        assert_eq!(id("/"), Some(20));
        assert_eq!(id("/mnt"), None);
    }
}
