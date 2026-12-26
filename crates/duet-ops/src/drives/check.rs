// SPDX-License-Identifier: MIT
//! How the user checks a drive for errors, for the texts of the program.
//!
//! On a drive without a journal that lost its power or was pulled out while
//! something was written, two files can be on the same blocks, and blocks in use
//! can count as free. A new copy or a removal there can then destroy a file that
//! looks fine, also the removal of what a job left unfinished. So no text says
//! to do either before the drive was checked.

use std::path::Path;

use duet_platform::mounts::mountinfo::{self, MountEntry};
use duet_types::VPath;
use duet_vfs::local::local_path;

/// How to check the drive a path is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveCheck {
    kind: Kind,
    /// Its device, if it can be named in a command as it is.
    device: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fat,
    Exfat,
    Ntfs,
    /// On another computer, or whatever a program makes look like a drive.
    Remote,
    /// Any other, or not there now: what the path leads to can then be the
    /// folder the drive was mounted in.
    Unknown,
}

impl DriveCheck {
    /// Of the drive `at` is on now. Reads only the kernel's table of mounts: the
    /// drive is not asked, so one that does not answer holds up nothing.
    pub fn of(at: &VPath) -> DriveCheck {
        let Ok(at) = local_path(at) else {
            return DriveCheck::UNKNOWN;
        };
        let table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
        DriveCheck::in_table(&at, &mountinfo::parse_mountinfo(&table))
    }

    /// Of a drive nothing is known of.
    pub const UNKNOWN: DriveCheck = DriveCheck {
        kind: Kind::Unknown,
        device: None,
    };

    fn in_table(at: &Path, table: &[MountEntry]) -> DriveCheck {
        let above = table.iter().filter(|e| at.starts_with(&e.mount_point));
        // (Of several in one place the last is the upper one.)
        let Some(mount) = above.max_by_key(|e| e.mount_point.components().count()) else {
            return DriveCheck::UNKNOWN;
        };
        let kind = match mount.fs_type.as_str() {
            "vfat" | "msdos" => Kind::Fat,
            "exfat" => Kind::Exfat,
            "ntfs" | "ntfs3" => Kind::Ntfs,
            // `fuseblk`: a real drive, NTFS mostly.
            "fuseblk" => Kind::Unknown,
            other if mountinfo::is_network_fs(other) || mountinfo::is_fuse_fs(other) => {
                Kind::Remote
            }
            _ => Kind::Unknown,
        };
        let is_plain = |c: char| c.is_ascii_alphanumeric() || "/-_.+".contains(c);
        let device = mount.source.to_str().filter(|source| {
            matches!(kind, Kind::Fat | Kind::Exfat)
                && source.starts_with("/dev/")
                && source.chars().all(is_plain)
        });
        DriveCheck {
            kind,
            device: device.map(str::to_owned),
        }
    }

    fn command(&self) -> Option<String> {
        let command = match self.kind {
            Kind::Fat => "fsck.vfat -a -w",
            Kind::Exfat => "fsck.exfat -y",
            _ => return None,
        };
        // (`…`: `lsblk` shows it.)
        let device = self.device.as_deref().unwrap_or("/dev/…");
        Some(format!("“sudo {command} {device}”"))
    }

    /// What to do, in few words, to go on a sentence: "unmount the drive and …".
    pub fn short(&self) -> String {
        match (self.command(), self.kind) {
            (Some(command), _) => format!("unmount the drive and run {command}"),
            (None, Kind::Ntfs) => "check it in Windows (chkdsk)".to_string(),
            (None, Kind::Remote) => "check it on the computer it is connected to".to_string(),
            (None, _) => "unmount the drive and run fsck, or chkdsk in Windows".to_string(),
        }
    }

    /// The same with every command, where the kind of drive is not known.
    pub fn whole(&self) -> String {
        if self.kind != Kind::Unknown {
            return self.short();
        }
        "unmount the drive, then run “sudo fsck.vfat -a -w /dev/…” for FAT, “sudo fsck.exfat -y \
         /dev/…” for exFAT, or chkdsk in Windows for NTFS (“lsblk -f” shows the kind and the \
         device)"
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line of the table for `at`.
    fn line(at: &str, kind: &str, source: &str) -> String {
        format!("30 1 8:1 / {at} rw - {kind} {source} rw\n")
    }

    fn check(at: &str, lines: &[String]) -> DriveCheck {
        let table = line("/", "ext4", "/dev/sda2") + &lines.concat();
        DriveCheck::in_table(Path::new(at), &mountinfo::parse_mountinfo(table.as_bytes()))
    }

    #[test]
    fn the_command_is_that_of_the_drive_the_path_is_on() {
        let there =
            |kind: &str, source: &str| check("/mnt/stick/a/b", &[line("/mnt/stick", kind, source)]);
        for (kind, source, short) in [
            (
                "vfat",
                "/dev/sdb1",
                "unmount the drive and run “sudo fsck.vfat -a -w /dev/sdb1”",
            ),
            (
                "exfat",
                "/dev/mapper/luks-1.2",
                "unmount the drive and run “sudo fsck.exfat -y /dev/mapper/luks-1.2”",
            ),
            // Nothing that a shell reads as more than a name.
            (
                "exfat",
                "/dev/a;b",
                "unmount the drive and run “sudo fsck.exfat -y /dev/…”",
            ),
            ("ntfs3", "/dev/sdb1", "check it in Windows (chkdsk)"),
            (
                "fuse.sshfs",
                "host:/x",
                "check it on the computer it is connected to",
            ),
            (
                "nfs4",
                "host:/x",
                "check it on the computer it is connected to",
            ),
        ] {
            let check = there(kind, source);
            assert_eq!(check.short(), short);
            assert_eq!(check.whole(), short);
        }
    }

    /// The path then leads to the folder it was mounted in: never a command for
    /// that drive, which is the computer's own.
    #[test]
    fn a_drive_that_is_away_is_not_taken_for_the_one_below_it() {
        for check in [
            check("/mnt/stick/a", &[]),
            check("/mnt/stick2/a", &[line("/mnt/stick", "vfat", "/dev/sdb1")]),
            check("/mnt/x/a", &[line("/mnt/x", "fuseblk", "/dev/sdb1")]),
        ] {
            assert_eq!(check, DriveCheck::UNKNOWN);
            assert!(!check.short().contains("/dev/"), "{}", check.short());
            for part in ["fsck.vfat -a -w", "fsck.exfat -y", "chkdsk", "lsblk"] {
                assert!(check.whole().contains(part), "{}", check.whole());
            }
        }
    }

    #[test]
    fn the_upper_of_two_mounts_in_one_place_counts() {
        let two = [
            line("/mnt/stick", "exfat", "/dev/sdb1"),
            line("/mnt/stick", "vfat", "/dev/sdc1"),
        ];
        let short = check("/mnt/stick", &two).short();
        assert!(short.contains("fsck.vfat -a -w /dev/sdc1"), "{short}");
    }
}
