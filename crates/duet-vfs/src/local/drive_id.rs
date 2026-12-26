// SPDX-License-Identifier: MIT
//! What names a drive also after it was mounted again, or elsewhere, or with
//! another device number: the volume ID its filesystem was made with, and its
//! size ([`DriveId`]).
//!
//! Only what the system already knows is read (`/sys`, udev's records, the links
//! in `/dev/disk/by-uuid`), so that a drive that does not answer holds up
//! nothing, and nothing is mounted or opened.

use std::path::Path;

use crate::DriveId;

/// The name of the block device `dev`, and [`crate::OnDrive::attached`].
pub(super) fn of(dev: u64) -> (Option<DriveId>, Option<u64>) {
    of_in(Path::new("/"), dev)
}

/// `root`: where `sys`, `run` and `dev` are.
fn of_in(root: &Path, dev: u64) -> (Option<DriveId>, Option<u64>) {
    let (major, minor) = (rustix::fs::major(dev), rustix::fs::minor(dev));
    let device = root.join(format!("sys/dev/block/{major}:{minor}"));
    let number = |file: &str| {
        let text = std::fs::read_to_string(device.join(file)).ok()?;
        text.trim().parse::<u64>().ok()
    };
    // (A partition has that of its disk, the folder above.)
    let attached = number("diskseq").or_else(|| number("../diskseq"));
    // (Gone from there at once when it is pulled out, though still mounted.)
    let sectors = number("size").filter(|sectors| *sectors > 0);
    let id = sectors.and_then(|sectors| {
        Some(DriveId {
            uuid: from_udev(root, major, minor).or_else(|| from_links(root, &device))?,
            size: sectors.checked_mul(512)?,
        })
    });
    (id, attached)
}

fn from_udev(root: &Path, major: u32, minor: u32) -> Option<String> {
    let record = root.join(format!("run/udev/data/b{major}:{minor}"));
    let record = std::fs::read_to_string(record).ok()?;
    let id = record
        .lines()
        .find_map(|line| line.strip_prefix("E:ID_FS_UUID="))?;
    says_something(id)
}

/// (Of two drives with one ID only one has the link.)
fn from_links(root: &Path, device: &Path) -> Option<String> {
    let device = std::fs::read_link(device).ok()?;
    let links = std::fs::read_dir(root.join("dev/disk/by-uuid")).ok()?;
    links.flatten().find_map(|link| {
        let to = std::fs::read_link(link.path()).ok()?;
        if to.file_name()? != device.file_name()? {
            return None;
        }
        says_something(link.file_name().to_str()?)
    })
}

/// Zeros are what a tool writes that makes no ID.
fn says_something(id: &str) -> Option<String> {
    let id = id.trim();
    let is_nothing = id.chars().all(|c| matches!(c, '0' | '-'));
    (!is_nothing).then(|| id.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    struct Computer(tempfile::TempDir);

    impl Computer {
        fn new() -> Computer {
            let dir = tempfile::TempDir::new().unwrap();
            for folder in ["sys/dev/block", "run/udev/data", "dev/disk/by-uuid"] {
                fs::create_dir_all(dir.path().join(folder)).unwrap();
            }
            Computer(dir)
        }

        fn plug_in(&self, minor: u32, name: &str, sectors: &str) {
            let root = self.0.path();
            let device = root.join("sys/devices").join(name);
            fs::create_dir_all(&device).unwrap();
            fs::write(device.join("size"), format!("{sectors}\n")).unwrap();
            let link = root.join(format!("sys/dev/block/8:{minor}"));
            symlink(format!("../../devices/{name}"), link).unwrap();
        }

        fn udev(&self, minor: u32, id: &str) {
            let record = format!("S:disk/x\nE:ID_FS_TYPE=vfat\nE:ID_FS_UUID={id}\nE:X=1\n");
            let at = self.0.path().join(format!("run/udev/data/b8:{minor}"));
            fs::write(at, record).unwrap();
        }

        fn link(&self, id: &str, name: &str) {
            let at = self.0.path().join("dev/disk/by-uuid").join(id);
            symlink(format!("../../{name}"), at).unwrap();
        }

        fn drive(&self, minor: u32) -> Option<DriveId> {
            of_in(self.0.path(), rustix::fs::makedev(8, minor)).0
        }
    }

    fn id(uuid: &str, size: u64) -> Option<DriveId> {
        let uuid = uuid.to_string();
        Some(DriveId { uuid, size })
    }

    #[test]
    fn a_drive_is_named_by_its_volume_id_and_size() {
        let computer = Computer::new();
        computer.plug_in(17, "sdb1", "2048");
        assert_eq!(computer.drive(17), None, "udev knows nothing");
        computer.link("ABCD-1234", "sdb1");
        computer.link("5678-9ABC", "sdc1");
        assert_eq!(computer.drive(17), id("ABCD-1234", 1 << 20));
        // Two with one ID: the link is the other's, udev's record its own.
        computer.plug_in(33, "sdd1", "4096");
        computer.udev(33, "abcd-1234");
        assert_eq!(computer.drive(33), id("ABCD-1234", 2 << 20));
    }

    #[test]
    fn an_id_of_zeros_and_a_drive_that_was_pulled_out_have_no_name() {
        let computer = Computer::new();
        computer.plug_in(17, "sdb1", "2048");
        computer.udev(17, "0000-0000");
        assert_eq!(computer.drive(17), None);
        computer.plug_in(18, "sdb2", "0");
        computer.udev(18, "ABCD-1234");
        assert_eq!(computer.drive(18), None, "an empty card reader");
        computer.udev(19, "ABCD-1234");
        assert_eq!(computer.drive(19), None, "pulled out");
    }

    #[test]
    fn a_drive_plugged_in_again_under_the_same_number_is_told_apart() {
        let computer = Computer::new();
        computer.plug_in(17, "sdb/sdb1", "2048");
        let disk = computer.0.path().join("sys/devices/sdb");
        let attached = || of_in(computer.0.path(), rustix::fs::makedev(8, 17)).1;
        assert_eq!(attached(), None, "before Linux 5.15");
        fs::write(disk.join("diskseq"), "21\n").unwrap();
        assert_eq!(attached(), Some(21));
        fs::write(disk.join("diskseq"), "22\n").unwrap();
        assert_eq!(attached(), Some(22));
    }
}
