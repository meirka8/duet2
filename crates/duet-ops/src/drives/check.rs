// SPDX-License-Identifier: MIT
//! How the user checks a drive for errors, for the texts of the program.
//!
//! On a drive without a journal that lost its power or was pulled out while
//! something was written, two files can be on the same blocks, and blocks in use
//! can count as free. A new copy or a removal there can then destroy a file that
//! looks fine, also the removal of what a job left unfinished. So no text says
//! to do either before the drive was checked.
//!
//! The check writes to the drive it is given. So a device is named only if there
//! is no doubt that it is the one the path is on, and never without the advice to
//! look again: names change when a drive is mounted again.

use std::path::{Component, Path};

use duet_platform::mounts::mountinfo::{self, MountEntry};
use duet_types::VPath;
use duet_vfs::local::{device_has_name, ext_has_a_journal, local_path};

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
    FatOrExfat,
    /// `ext2`, and `ext4` made without a journal.
    Ext,
    Ntfs,
    /// On another computer.
    Remote,
    /// Kept elsewhere, and made to look like a drive by a program of this
    /// computer (gocryptfs, mergerfs).
    Shown,
    /// With a journal, and not where drives are plugged in.
    Own,
    /// Any other, or not there now: what the path leads to can then be the
    /// folder the drive was mounted in.
    Unknown,
}

/// What is asked about a device beside the table of mounts.
struct Ask<'a> {
    /// Whether the file `source` is now the device of these numbers, and that
    /// one still there.
    has_name: &'a dyn Fn(&Path, u32, u32) -> bool,
    has_journal: &'a dyn Fn(u32, u32) -> bool,
}

/// Where desktops and people mount what is plugged in. Without its drive, such a
/// folder is one of the computer's own.
const PLUGGED_IN: [&str; 3] = ["/media", "/run/media", "/mnt"];

/// In every text that asks for a check ([`DriveCheck::is_asked_for_in`]).
const ASKED_FOR: &str = "for errors";

impl DriveCheck {
    /// Of the drive `at` is on now. Reads only what the kernel knows of mounts
    /// and devices: the drive is not asked, so one that does not answer holds up
    /// nothing. Blocking all the same: not on the UI thread.
    pub fn of(at: &VPath) -> DriveCheck {
        duet_vfs::local::assert_not_ui_thread();
        let Ok(at) = local_path(at) else {
            return DriveCheck::UNKNOWN;
        };
        let table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
        let ask = Ask {
            has_name: &device_has_name,
            has_journal: &ext_has_a_journal,
        };
        DriveCheck::in_table(&at, &mountinfo::parse_mountinfo(&table), &ask)
    }

    /// Of a drive nothing is known of.
    pub const UNKNOWN: DriveCheck = DriveCheck {
        kind: Kind::Unknown,
        device: None,
    };

    /// Of a FAT drive with `device`, whatever is there.
    #[doc(hidden)]
    pub fn for_tests(device: &str) -> DriveCheck {
        DriveCheck {
            kind: Kind::Fat,
            device: Some(device.to_string()),
        }
    }

    /// Of a drive that was FAT or exFAT and may not be there now.
    pub const FAT_OR_EXFAT: DriveCheck = DriveCheck {
        kind: Kind::FatOrExfat,
        device: None,
    };

    /// The same for a drive that can be another one by now, or be away: names no
    /// device, and does not say that there is nothing to check.
    #[must_use]
    pub fn of_one_not_seen(self) -> DriveCheck {
        match self.kind {
            Kind::Own => DriveCheck::UNKNOWN,
            kind => DriveCheck { kind, device: None },
        }
    }

    fn in_table(at: &Path, table: &[MountEntry], ask: &Ask<'_>) -> DriveCheck {
        let Some(mount) = mount_of(at, table) else {
            return DriveCheck::UNKNOWN;
        };
        let (major, minor) = (mount.dev_major, mount.dev_minor);
        let own = match PLUGGED_IN.iter().any(|folder| at.starts_with(folder)) {
            true => Kind::Unknown,
            false => Kind::Own,
        };
        let kind = match mount.fs_type.as_str() {
            "vfat" | "msdos" => Kind::Fat,
            "exfat" => Kind::Exfat,
            "ntfs" | "ntfs3" => Kind::Ntfs,
            "btrfs" | "xfs" | "f2fs" | "tmpfs" => own,
            // (What the system runs from cannot be unmounted, but is checked
            // when it starts.)
            "ext2" | "ext3" | "ext4"
                if mount.mount_point == Path::new("/") || (ask.has_journal)(major, minor) =>
            {
                own
            }
            "ext2" | "ext3" | "ext4" => Kind::Ext,
            // A real drive, NTFS mostly.
            "fuseblk" => Kind::Unknown,
            other if mountinfo::is_network_fs(other) => Kind::Remote,
            other if mountinfo::is_fuse_fs(other) => Kind::Shown,
            _ => Kind::Unknown,
        };
        let is_plain = |c: char| c.is_ascii_alphanumeric() || "/-_.+".contains(c);
        // (Only of those that have no links: one in the path leads away from
        // the drive it is on, and the table does not tell.)
        let device = mount.source.to_str().filter(|source| {
            matches!(kind, Kind::Fat | Kind::Exfat)
                && source.starts_with("/dev/")
                && source.chars().all(is_plain)
                && (ask.has_name)(Path::new(source), major, minor)
        });
        DriveCheck {
            kind,
            device: device.map(str::to_owned),
        }
    }

    /// What to type in a terminal, one line each: first what shows the devices
    /// and their kinds, then the check, or one for every kind it can be. Empty if
    /// the check is not made in this computer's terminal.
    pub fn commands(&self) -> Vec<String> {
        const FAT: &str = "fsck.vfat -a -w";
        const EXFAT: &str = "fsck.exfat -y";
        let checks: &[&str] = match self.kind {
            Kind::Fat => &[FAT],
            Kind::Exfat => &[EXFAT],
            Kind::FatOrExfat | Kind::Unknown | Kind::Shown => &[FAT, EXFAT],
            Kind::Ext => &["e2fsck -f"],
            Kind::Ntfs | Kind::Remote | Kind::Own => return Vec::new(),
        };
        let device = self.device.as_deref().unwrap_or("/dev/…");
        let checks = checks.iter().map(|check| format!("sudo {check} {device}"));
        std::iter::once("lsblk -f".to_string())
            .chain(checks)
            .collect()
    }

    /// What to do, to go on a sentence that asks to check a drive "for errors".
    /// "Below" are the [`commands`](Self::commands).
    pub fn how(&self) -> String {
        // Everywhere: the check writes to the device, also while it is still
        // mounted in a second place. Not ejected: then it has no name any more.
        const UNMOUNT: &str = "unmount the drive everywhere (don't eject it)";
        const OTHERS: &str = "(for NTFS “chkdsk X: /f” in Windows, for others their own fsck)";
        match self.kind {
            Kind::Fat | Kind::Exfat if self.device.is_some() => format!(
                "{UNMOUNT}, make sure with “lsblk -f” that it still has the name below, run the \
                 check below, and mount it again"
            ),
            Kind::Fat | Kind::Exfat | Kind::Ext => format!(
                "{UNMOUNT}, find its name with “lsblk -f”, run the check below with that name, \
                 and mount it again"
            ),
            Kind::FatOrExfat => format!(
                "{UNMOUNT}, find its name and its kind with “lsblk -f”, run the check below for \
                 that kind, and mount it again"
            ),
            Kind::Ntfs => format!(
                "{UNMOUNT}, run “chkdsk X: /f” in Windows (X: is its letter there), and mount it \
                 again here"
            ),
            Kind::Remote => "that is done on the computer the drive is connected to".to_string(),
            Kind::Shown => format!(
                "a program only shows this folder, and its files are kept on another drive or \
                 computer. Close that program, then check that drive there: {UNMOUNT}, find its \
                 name and its kind with “lsblk -f”, run the check below for that kind {OTHERS}, \
                 and mount it again"
            ),
            Kind::Own => {
                "the computer does that by itself for the drive that is there now; if it was \
                 another one, connect and check that one"
                    .to_string()
            }
            Kind::Unknown => format!(
                "{UNMOUNT}, find its name and its kind with “lsblk -f”, run the check below for \
                 that kind {OTHERS}, and mount it again"
            ),
        }
    }

    /// The [`commands`](Self::commands), each on a line of its own, for the end
    /// of a text that says [`how`](Self::how); nothing without any. Whatever is
    /// put after the text does not get into a command.
    pub fn below(&self) -> String {
        let commands = self.commands().into_iter();
        let lines: String = commands.map(|command| format!("{command}\n")).collect();
        match lines.is_empty() {
            true => lines,
            false => format!("\n{lines}"),
        }
    }

    /// Whether `text`, of a job's report, asks for a check before anything else
    /// is done on the drive.
    pub fn is_asked_for_in(text: &str) -> bool {
        text.contains(ASKED_FOR)
    }
}

/// The mount that `at` leads to, found as the kernel does it: from the root on,
/// at every folder into what is mounted there, and there into what is mounted on
/// top of that. Neither the longest mount point nor the last line is it: a later
/// mount hides those below its folder, and `mount --move` puts an earlier one on
/// top. `None` if the table does not tell for certain.
fn mount_of<'a>(at: &Path, table: &'a [MountEntry]) -> Option<&'a MountEntry> {
    let is_plain = |part| matches!(part, Component::RootDir | Component::Normal(_));
    if !at.is_absolute() || !at.components().all(is_plain) {
        return None;
    }
    let only = |mut found: Vec<&'a MountEntry>| match found.len() {
        1 => found.pop(),
        _ => None,
    };
    let is_in = |id: u32| table.iter().any(|mount| mount.mount_id == id);
    let mut mount = only(
        (table.iter())
            .filter(|mount| mount.mount_point == Path::new("/"))
            .filter(|mount| mount.parent_id == mount.mount_id || !is_in(mount.parent_id))
            .collect(),
    )?;
    // (As many steps as there are mounts, in case the table goes round.)
    for _ in 0..table.len() {
        let depth = |mount: &MountEntry| mount.mount_point.components().count();
        let above: Vec<&MountEntry> = (table.iter())
            .filter(|child| child.parent_id == mount.mount_id && child.mount_id != mount.mount_id)
            .filter(|child| at.starts_with(&child.mount_point))
            .collect();
        // On the way down the first folder with something mounted counts.
        let Some(first) = above.iter().map(|child| depth(child)).min() else {
            return Some(mount);
        };
        // Something over the root itself: not where a path begins, but then the
        // program may see another root than the table shows.
        if first <= 1 {
            return None;
        }
        mount = only(
            (above.into_iter())
                .filter(|child| depth(child) == first)
                .collect(),
        )?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANY: Ask<'static> = Ask {
        has_name: &|_, _, _| true,
        has_journal: &|_, _| true,
    };

    /// A line of the table: mount `id` on `parent`, at `at`.
    fn line(id: u32, parent: u32, at: &str, kind: &str, source: &str) -> String {
        format!("{id} {parent} 8:{id} / {at} rw - {kind} {source} rw\n")
    }

    fn asked(at: &str, lines: &[String], ask: &Ask<'_>) -> DriveCheck {
        // (The parent of the root is not in the table.)
        let table = line(20, 1, "/", "ext4", "/dev/sda2") + &lines.concat();
        let table = mountinfo::parse_mountinfo(table.as_bytes());
        assert_eq!(table.len(), lines.len() + 1);
        DriveCheck::in_table(Path::new(at), &table, ask)
    }

    fn check(at: &str, lines: &[String]) -> DriveCheck {
        asked(at, lines, &ANY)
    }

    fn device(at: &str, lines: &[String]) -> Option<String> {
        check(at, lines).device
    }

    #[test]
    fn the_command_is_that_of_the_drive_the_path_is_on() {
        let there = |kind: &str, source: &str| {
            check(
                "/mnt/stick/a/b",
                &[line(30, 20, "/mnt/stick", kind, source)],
            )
        };
        for (kind, source, commands) in [
            ("vfat", "/dev/sdb1", &["sudo fsck.vfat -a -w /dev/sdb1"][..]),
            (
                "exfat",
                "/dev/mapper/luks-1.2",
                &["sudo fsck.exfat -y /dev/mapper/luks-1.2"],
            ),
            // Nothing that a shell reads as more than a name.
            ("exfat", "/dev/a;b", &["sudo fsck.exfat -y /dev/…"]),
            ("ntfs3", "/dev/sdb1", &[]),
            ("fuse.sshfs", "host:/x", &[]),
            ("nfs4", "host:/x", &[]),
        ] {
            let check = there(kind, source);
            let mut told = check.commands();
            if !told.is_empty() {
                assert_eq!(told.remove(0), "lsblk -f");
                assert!(check.how().contains("“lsblk -f”"), "{}", check.how());
            }
            assert_eq!(told, commands, "{kind}");
        }
        assert_eq!(
            there("vfat", "/dev/sdb1").how(),
            "unmount the drive everywhere (don't eject it), make sure with “lsblk -f” that it \
             still has the name below, run the check below, and mount it again"
        );
        assert_eq!(
            there("vfat", "/dev/sdb1").below(),
            "\nlsblk -f\nsudo fsck.vfat -a -w /dev/sdb1\n"
        );
        assert!(there("ntfs3", "/dev/sdb1").how().contains("chkdsk X: /f"));
        assert_eq!(there("ntfs3", "/dev/sdb1").below(), "");
        assert!(there("nfs4", "h:/x").how().contains("on the computer"));
    }

    /// Whatever is unmounted by hand is to be mounted again, and not ejected.
    #[test]
    fn every_way_to_check_ends_with_the_drive_mounted() {
        for kind in [
            Kind::Fat,
            Kind::Exfat,
            Kind::FatOrExfat,
            Kind::Ext,
            Kind::Ntfs,
            Kind::Shown,
            Kind::Unknown,
        ] {
            for device in [None, Some("/dev/sdb1".to_string())] {
                let how = DriveCheck { kind, device }.how();
                let unmount = how.find("unmount the drive everywhere (don't eject it)");
                assert!(unmount < how.find("mount it again"), "{how}");
                assert!(unmount.is_some(), "{how}");
            }
        }
    }

    /// The path then leads to the folder it was mounted in: never a command for
    /// that drive, which is the computer's own.
    #[test]
    fn a_drive_that_is_away_is_not_taken_for_the_one_below_it() {
        let stick = || line(30, 20, "/mnt/stick", "vfat", "/dev/sdb1");
        let run = || line(31, 20, "/run", "tmpfs", "tmpfs");
        for check in [
            check("/mnt/stick/a", &[]),
            check("/mnt/stick2/a", &[stick()]),
            check("/run/media/me/stick/a", &[run()]),
            check(
                "/mnt/x/a",
                &[line(30, 20, "/mnt/x", "fuseblk", "/dev/sdb1")],
            ),
        ] {
            assert_eq!(check, DriveCheck::UNKNOWN);
            assert_eq!(
                check.commands(),
                [
                    "lsblk -f",
                    "sudo fsck.vfat -a -w /dev/…",
                    "sudo fsck.exfat -y /dev/…"
                ]
            );
            assert!(check.how().contains("chkdsk X: /f"), "{}", check.how());
        }
    }

    /// Nobody can unmount the drive the system runs from, and FAT is not what is
    /// on it.
    #[test]
    fn the_computers_own_drives_get_no_command() {
        let lines = [
            line(30, 20, "/home", "btrfs", "/dev/sda3"),
            line(31, 20, "/tmp", "tmpfs", "tmpfs"),
        ];
        for at in ["/home/me/a", "/tmp/a", "/var/a"] {
            let check = check(at, &lines);
            assert_eq!(check.kind, Kind::Own, "{at}");
            assert_eq!(check.below(), "");
            // The drive can have been mounted there, and be away.
            assert!(check.how().contains("another one"), "{}", check.how());
            assert_eq!(check.of_one_not_seen(), DriveCheck::UNKNOWN);
        }
    }

    #[test]
    fn a_drive_without_a_journal_gets_its_own_command() {
        let bare = Ask {
            has_journal: &|_, _| false,
            ..ANY
        };
        for kind in ["ext2", "ext4"] {
            let lines = [line(30, 20, "/data", kind, "/dev/sdb1")];
            let check = asked("/data/a", &lines, &bare);
            assert_eq!(
                check.commands(),
                ["lsblk -f", "sudo e2fsck -f /dev/…"],
                "{kind}"
            );
            assert_eq!(asked("/etc/a", &lines, &bare).kind, Kind::Own);
        }
    }

    /// The files of these are on a drive of this computer, mostly.
    #[test]
    fn what_a_program_shows_is_not_called_another_computer() {
        for (kind, shown) in [
            ("fuse.gocryptfs", true),
            ("fuse.mergerfs", true),
            ("fuse", true),
            ("fuse.sshfs", false),
            ("cifs", false),
        ] {
            let check = check("/home/me/x/a", &[line(30, 20, "/home/me/x", kind, "/y")]);
            let expected = if shown { Kind::Shown } else { Kind::Remote };
            assert_eq!(check.kind, expected, "{kind}");
            assert_eq!(check.commands().is_empty(), !shown, "{kind}");
            assert_eq!(check.how().contains("a program only shows"), shown);
        }
    }

    #[test]
    fn the_upper_of_two_mounts_in_one_place_counts() {
        let two = [
            line(30, 20, "/mnt/stick", "exfat", "/dev/sdb1"),
            line(31, 30, "/mnt/stick", "vfat", "/dev/sdc1"),
        ];
        assert_eq!(device("/mnt/stick/a", &two).unwrap(), "/dev/sdc1");
        let [lower, upper] = two;
        assert_eq!(
            device("/mnt/stick/a", &[upper, lower]).unwrap(),
            "/dev/sdc1"
        );
    }

    /// The kernel's own answer for folders every Linux has (all in memory, or on
    /// the drive the system runs from).
    #[test]
    fn the_mount_found_is_the_one_the_kernel_goes_to() {
        use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
        let table = std::fs::read("/proc/self/mountinfo").unwrap();
        let table = mountinfo::parse_mountinfo(&table);
        let mut found = 0;
        for at in ["/", "/etc", "/proc", "/sys", "/dev", "/dev/shm", "/tmp"] {
            let asked = statx(CWD, at, AtFlags::empty(), StatxFlags::MNT_ID);
            let (Ok(kernel), Some(mount)) = (asked, mount_of(Path::new(at), &table)) else {
                continue;
            };
            if std::fs::canonicalize(at).is_ok_and(|real| real == Path::new(at)) {
                assert_eq!(u64::from(mount.mount_id), kernel.stx_mnt_id, "{at}");
                found += 1;
            }
        }
        // (A root the table does not show: some sandboxes.)
        assert!(found > 1 || mount_of(Path::new("/"), &table).is_none());
    }

    /// One mounted later over a folder above it: the longer mount point is not
    /// reached any more.
    #[test]
    fn a_mount_hidden_by_one_above_it_is_not_named() {
        let hidden = [
            line(30, 20, "/mnt/a/sub", "vfat", "/dev/sdb1"),
            line(31, 20, "/mnt/a", "vfat", "/dev/sdc1"),
        ];
        assert_eq!(device("/mnt/a/sub/x", &hidden).unwrap(), "/dev/sdc1");
        // The other way round it is one in the other.
        let nested = [
            line(31, 20, "/mnt/a", "vfat", "/dev/sdc1"),
            line(32, 31, "/mnt/a/sub", "vfat", "/dev/sdb1"),
        ];
        assert_eq!(device("/mnt/a/sub/x", &nested).unwrap(), "/dev/sdb1");
        assert_eq!(device("/mnt/a/subs/x", &nested).unwrap(), "/dev/sdc1");
    }

    /// `mount --move /mnt/b /mnt/a`: the older one, first in the table, is now
    /// on top of the newer.
    #[test]
    fn a_mount_moved_over_a_newer_one_is_the_one_named() {
        let moved = [
            line(30, 31, "/mnt/a", "vfat", "/dev/sdb1"),
            line(31, 20, "/mnt/a", "vfat", "/dev/sdc1"),
        ];
        assert_eq!(device("/mnt/a/x", &moved).unwrap(), "/dev/sdb1");
    }

    #[test]
    fn no_device_is_named_when_the_table_does_not_tell() {
        let two_beside = [
            line(30, 20, "/mnt/a", "vfat", "/dev/sdb1"),
            line(31, 20, "/mnt/a", "vfat", "/dev/sdc1"),
        ];
        let over_the_root = [
            line(30, 20, "/", "vfat", "/dev/sdb1"),
            line(31, 30, "/mnt/a", "vfat", "/dev/sdc1"),
        ];
        let round = [
            line(30, 20, "/mnt/a", "vfat", "/dev/sdb1"),
            line(31, 30, "/mnt/a", "vfat", "/dev/sdb1"),
            line(30, 31, "/mnt/a", "vfat", "/dev/sdb1"),
        ];
        for lines in [&two_beside[..], &over_the_root, &round] {
            assert_eq!(check("/mnt/a/x", lines), DriveCheck::UNKNOWN);
        }
        let stick = [line(30, 20, "/mnt/a", "vfat", "/dev/sdb1")];
        assert_eq!(check("/mnt/a/../b", &stick), DriveCheck::UNKNOWN);
        let ask = DriveCheck::in_table(Path::new("/mnt/a"), &[], &ANY);
        assert_eq!(ask, DriveCheck::UNKNOWN);
    }

    /// Its drive was pulled out: the name can be that of another one now.
    #[test]
    fn a_device_that_is_gone_is_not_named() {
        let stick = [line(30, 20, "/mnt/a", "vfat", "/dev/sdb1")];
        let gone = Ask {
            has_name: &|source, major, minor| {
                assert_eq!((source, major, minor), (Path::new("/dev/sdb1"), 8, 30));
                false
            },
            ..ANY
        };
        let check = asked("/mnt/a/x", &stick, &gone);
        assert_eq!(check.kind, Kind::Fat);
        assert_eq!(check.commands()[1], "sudo fsck.vfat -a -w /dev/…");
    }

    #[test]
    fn a_drive_that_was_not_seen_is_not_named() {
        let stick = [line(30, 20, "/mnt/a", "vfat", "/dev/sdb1")];
        let check = check("/mnt/a/x", &stick).of_one_not_seen();
        assert_eq!(check.commands()[1], "sudo fsck.vfat -a -w /dev/…");
    }
}
