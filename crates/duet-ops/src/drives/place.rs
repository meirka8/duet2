// SPDX-License-Identifier: MIT
//! Which mount a path leads to when the drive there does not answer: a FUSE
//! driver that died, `ntfs3` after an error. The kernel knows it without asking.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use duet_platform::mounts::mountinfo;
use duet_types::{UnixPathBuf, VPath};
use duet_vfs::local::local_path;
use duet_vfs::{FileSystem, LocalFs};
use futures_util::FutureExt;

use super::Mount;

/// The mount of the nearest thing at or above `at` that can be reached. `None`:
/// that cannot be told either.
///
/// A descriptor of it, not a comparison of paths, says which mount that is: so
/// symlinks count, and of two mounts at one place the upper one. The top folder
/// of a mount can always be reached if what it is mounted on can, so that the
/// search does not leave the drive that does not answer.
pub(super) fn mount_over(at: &VPath) -> Option<Mount> {
    let at = local_path(at).ok()?;
    for at in at.ancestors() {
        match open(at) {
            Ok(there) => return mount_of(&there),
            Err(e) => match e.raw_os_error() {
                // That says nothing about the place.
                Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::EINTR) | None => {
                    return None;
                }
                _ => {}
            },
        }
    }
    None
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
/// Without an id, since the one in the table can be given out again: so the
/// device is in doubt for longer than it need be.
fn in_the_table(there: &File) -> Option<Mount> {
    let info = format!("/proc/self/fdinfo/{}", there.as_raw_fd());
    let info = std::fs::read_to_string(info).ok()?;
    let id = info.lines().find_map(|line| line.strip_prefix("mnt_id:"))?;
    let id: u32 = id.trim().parse().ok()?;
    let table = std::fs::read("/proc/self/mountinfo").ok()?;
    let mut entries = mountinfo::parse_mountinfo(&table).into_iter();
    let entry = entries.find(|entry| entry.mount_id == id)?;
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
}
