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
//! look again: names change when a drive is mounted again. `fsck.vfat` also runs
//! on a drive that is mounted, and destroys healthy files there: a line does
//! nothing while that is so, and the name of the device is in it only once, so that
//! no half of it is filled in. (The other tools refuse by themselves, in words of
//! their own; with the same line there is one thing to explain.)

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use duet_platform::mounts::mountinfo::{self, MountEntry};
use duet_types::VPath;

use super::place;
use duet_vfs::local::{
    device_has_name, device_label, device_uuid, ext_has_a_journal, is_a_link, local_path,
};

/// How to check the drive a path is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveCheck {
    kind: Kind,
    /// Its device, if it can be named in a command as it is.
    device: Option<String>,
    /// How to tell that this name is still that of the drive.
    marks: Option<String>,
    /// The UUID of the drive with [`device`](Self::device), if that can be put in its
    /// line: then the line checks only the drive with it ([`line`]).
    uuid: Option<String>,
    /// The system runs from it, or the user's own files are on it: it cannot be
    /// unmounted, and is checked while the computer starts.
    is_the_systems: bool,
}

/// How long each look at a drive that may not answer can take
/// ([`DriveCheck::of_a_failing`]).
const ANSWERS_WITHIN: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fat,
    Exfat,
    FatOrExfat,
    /// Of this kind, and to be checked with its own tool: without a journal, or a
    /// drive that failed. `true`: the computer can run from it.
    Of(Fs, bool),
    Ntfs,
    /// On another computer.
    Remote,
    /// Kept elsewhere, and made to look like a drive by a program of this
    /// computer (gocryptfs, mergerfs).
    Shown,
    /// With a journal, and not where drives are plugged in; and the path is there
    /// and leads nowhere else.
    Own(Fs),
    /// The same where drives are plugged in. As [`Kind::Unknown`] as long as it is
    /// not known to have failed: a link on it can lead to another drive, and nothing
    /// there is asked.
    PluggedIn(Fs),
    /// The same in memory (`tmpfs`): there nothing outlives a power cut.
    Memory,
    /// Any other, or not there now: what the path leads to can then be the
    /// folder the drive was mounted in.
    Unknown,
    /// It did not answer in time: as [`Kind::Unknown`], and it can be the one the
    /// system runs from.
    Silent,
}

/// What a drive of the computer's own can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fs {
    /// `ext2` to `ext4`.
    Ext,
    Btrfs,
    Xfs,
    F2fs,
}

/// Of the tools that repair and say what: one run is not always enough.
/// `fsck.vfat -a` left a damaged folder in 3 of 500 power cuts.
const UNTIL_CLEAN: &str = " If it reports errors, run it again until it reports no more.";

/// One check: the command, what the kind of drive has to match for it (as `blkid`
/// has it, a pattern of the shell), and how such a drive is called.
#[derive(Clone, Copy)]
struct Tool {
    run: &'static str,
    kind: &'static str,
    called: &'static str,
}

impl Tool {
    /// As it is called, without its "a" or "an".
    fn kinds(self) -> &'static str {
        let kinds = self.called.split_once(' ');
        kinds.map_or(self.called, |(_, kinds)| kinds)
    }
}

const FAT: Tool = Tool {
    run: "fsck.vfat -a -w",
    kind: "vfat",
    called: "a vfat",
};
const EXFAT: Tool = Tool {
    run: "fsck.exfat -y",
    kind: "exfat",
    called: "an exfat",
};

impl Fs {
    const ALL: [Fs; 4] = [Fs::Ext, Fs::Btrfs, Fs::Xfs, Fs::F2fs];

    fn tool(self) -> Tool {
        let (run, kind, called) = match self {
            Fs::Ext => ("e2fsck -f", "ext[234]", "an ext2, ext3 or ext4"),
            Fs::Btrfs => ("btrfs check", "btrfs", "a btrfs"),
            Fs::Xfs => ("xfs_repair", "xfs", "an xfs"),
            Fs::F2fs => ("fsck.f2fs -f", "f2fs", "an f2fs"),
        };
        Tool { run, kind, called }
    }

    /// What to know of the tool.
    fn more(self) -> &'static str {
        match self {
            Fs::Ext | Fs::F2fs => UNTIL_CLEAN,
            Fs::Btrfs => " If it reports errors, copy your files to another drive.",
            // (Without the log its last changes are lost.)
            Fs::Xfs => {
                " If it says to mount the drive first, do that, unmount it and run the line again; \
                 don't use “-L”."
            }
        }
    }
}

/// What is asked about a device beside the table of mounts.
struct Ask<'a> {
    /// Whether the file `source` is now the device of these numbers, and that
    /// one still there.
    has_name: &'a dyn Fn(&Path, u32, u32) -> bool,
    has_journal: &'a dyn Fn(u32, u32) -> bool,
    /// Its label and its UUID.
    marks: &'a dyn Fn(u32, u32) -> [Option<String>; 2],
    /// Whether this is a symlink; `None` if it is not there.
    is_link: &'a dyn Fn(&Path) -> Option<bool>,
    /// The user's folder, without links.
    home: Option<&'a Path>,
    /// Whether the drive of the mount can be taken out.
    is_removable: &'a dyn Fn(&MountEntry) -> bool,
}

/// Where desktops and people mount what is plugged in. Without its drive, such a
/// folder is one of the computer's own.
const PLUGGED_IN: [&str; 3] = ["/media", "/run/media", "/mnt"];

/// In every text that asks for a check ([`DriveCheck::is_asked_for_in`]).
const ASKED_FOR: &str = "for errors";

/// Of the computer's own drives. (Where a drive was mounted that is away, they
/// have a folder of the same name.)
const NOTHING_TO_RUN: &str = "This disk (the one there now) repairs itself after a power cut; \
there is nothing to run. If the job wrote to another drive, check that one.";

/// Of a folder in memory.
const NOTHING_LEFT: &str = "This folder is in memory, so after a power cut nothing in it is left \
and there is nothing to run. If the job wrote to another drive, check that one.";

/// In a command in place of a device that is not known.
const NO_NAME: &str = "/dev/…";

/// Of the characters of a device name: nothing that a shell reads as more.
fn is_plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || "/-_.+".contains(c)
}

/// Whether `uuid` can be in a line as it is, also in a pattern of the shell: that of
/// FAT and exFAT is `12AB-34CD`.
fn is_a_plain_uuid(uuid: &str) -> bool {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || c == '-';
    (1..=36).contains(&uuid.len()) && uuid.chars().all(is_plain)
}

/// The line that runs `tool` on `device`, for bash, zsh and fish alike.
///
/// It looks first what kind of drive that is: with the name of another drive,
/// `xfs_repair` writes over a healthy one that was XFS once. `blkid -p` reads that
/// from the drive; `lsblk` only knows what udev noted. If it fails or finds several,
/// the drive is of no kind. Then where it is
/// mounted, and all that as root: not before the password is typed, while a desktop
/// can mount it. `lsblk` shows as well what is mounted from a partition of it, or
/// from what is opened on it (LUKS, RAID), and swap in use. It answers with an empty
/// line for each that is not, and so it tells whether there is more on the device
/// than its own files. A FAT header from before a disk was partitioned is still
/// that of a drive to `blkid`, and `fsck.vfat` "repairs" the partitions with it: so
/// the device has to be alone. If it fails (no such device, no block device) or is
/// not installed, nothing is checked. What it does not see: `known_issues.md`.
///
/// With the `uuid` of the drive (a plain one) it runs only on the drive that has it,
/// as `blkid -p` reads it from the drive: the name in the line goes to the next stick
/// plugged in once this one is away, and `fsck.vfat -a -w` would "repair" that one.
/// Another drive with that name is refused with words of its own.
fn line(tool: Tool, device: &str, uuid: Option<&str>) -> String {
    let Tool { run, kind, called } = tool;
    match uuid {
        None => format!(
            "sudo sh -c 't=$(blkid -p -o value -s TYPE \"$1\"); set -- \"$1\" $(lsblk -no PATH \
             \"$1\"); m=$(lsblk -no MOUNTPOINT \"$1\") && \
             case $t:$#:$m in *:*:*[![:space:]]*) echo Still mounted: unmount it first;; \
             {kind}:2:*) {run} \"$1\";; {kind}:*) echo This is not it: lsblk shows others below it;; \
             *) echo This is not {called} drive;; esac' sh {device}"
        ),
        Some(uuid) => format!(
            "sudo sh -c 't=$(blkid -p -o value -s TYPE \"$1\"); u=$(blkid -p -o value -s UUID \
             \"$1\"); set -- \"$1\" $(lsblk -no PATH \"$1\"); m=$(lsblk -no MOUNTPOINT \"$1\") && \
             case $t:$u:$#:$m in *:*:*:*[![:space:]]*) echo Still mounted: unmount it first;; \
             {kind}:{uuid}:2:*) {run} \"$1\";; {kind}:{uuid}:*) echo This is not it: lsblk shows \
             others below it;; {kind}:*) echo This is not it: another drive has its name now;; \
             *) echo This is not {called} drive;; esac' sh {device}"
        ),
    }
}

/// The UUID a line of [`line`] for `tool` is bound to, as it is written there; not
/// checked.
fn uuid_in(said: &str, tool: Tool) -> Option<&str> {
    let before = format!(
        "$t:$u:$#:$m in *:*:*:*[![:space:]]*) echo Still mounted: unmount it first;; {}:",
        tool.kind
    );
    let (_, after) = said.split_once(&before)?;
    after.split_once(':').map(|(uuid, _)| uuid)
}

impl DriveCheck {
    /// Of the drive `at` is on now. Reads only what the kernel knows of mounts
    /// and devices, and folders on the computer's own drives: the drive is not
    /// asked, so one that does not answer holds up nothing; nor does the user's
    /// folder, which can be on another computer (`place::home`). Blocking all the
    /// same: not on the UI thread.
    pub fn of(at: &VPath) -> DriveCheck {
        duet_vfs::local::assert_not_ui_thread();
        local_path(at).map_or(DriveCheck::UNKNOWN, |at| DriveCheck::of_path(&at))
    }

    /// Of the drive `folder` is on, where a write failed: as
    /// [`of_a_failed_one`](Self::of_a_failed_one), and wherever links lead. For that
    /// the drive is asked, but not waited for long: [`ANSWERS_WITHIN`] for where the
    /// links lead and as much for what is there.
    pub async fn of_a_failing(folder: &VPath) -> DriveCheck {
        let Ok(at) = local_path(folder) else {
            return DriveCheck::UNKNOWN;
        };
        let real = |at: &Path| std::fs::canonicalize(at).ok();
        let check = DriveCheck::looked_at(at, ANSWERS_WITHIN, real, DriveCheck::of_path);
        check.await.of_a_failed_one()
    }

    /// `of` where `real` says that `at` leads; each has to answer `within` that.
    async fn looked_at(
        at: PathBuf,
        within: Duration,
        real: impl FnOnce(&Path) -> Option<PathBuf> + Send + 'static,
        of: impl FnOnce(&Path) -> DriveCheck + Send + 'static,
    ) -> DriveCheck {
        let look = tokio::task::spawn_blocking({
            let at = at.clone();
            move || real(&at)
        });
        let leads_to = tokio::time::timeout(within, look).await;
        let at = leads_to.ok().and_then(Result::ok).flatten().unwrap_or(at);
        let of = tokio::task::spawn_blocking(move || of(&at));
        let check = tokio::time::timeout(within, of).await;
        check
            .ok()
            .and_then(Result::ok)
            .unwrap_or(DriveCheck::SILENT)
    }

    /// Of the drive `folder` is on, if the kernel has found errors in its filesystem.
    /// Blocking, and asks the drive.
    pub fn of_a_damaged(folder: &Path) -> Option<DriveCheck> {
        duet_vfs::local::is_damaged(folder).then(|| DriveCheck::of_path(folder).of_a_failed_one())
    }

    /// Whether the system runs from the drive, or the user's own files are on it, so
    /// that it cannot be unmounted.
    pub fn is_the_systems(&self) -> bool {
        self.is_the_systems
    }

    fn of_path(at: &Path) -> DriveCheck {
        let home = place::home();
        let table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
        let ask = Ask {
            has_name: &device_has_name,
            has_journal: &ext_has_a_journal,
            marks: &|major, minor| [device_label(major, minor), device_uuid(major, minor)],
            is_link: &is_a_link,
            home: home.as_deref(),
            is_removable: &place::is_removable_mount,
        };
        DriveCheck::in_table(at, &mountinfo::parse_mountinfo(&table), &ask)
    }

    /// Of a drive nothing is known of.
    pub const UNKNOWN: DriveCheck = DriveCheck {
        kind: Kind::Unknown,
        device: None,
        marks: None,
        uuid: None,
        is_the_systems: false,
    };

    /// Of a drive that did not answer.
    const SILENT: DriveCheck = DriveCheck {
        kind: Kind::Silent,
        ..DriveCheck::UNKNOWN
    };

    /// Of a FAT drive with `device`, whatever is there.
    #[doc(hidden)]
    pub fn for_tests(device: &str) -> DriveCheck {
        DriveCheck {
            kind: Kind::Fat,
            device: Some(device.to_string()),
            ..DriveCheck::UNKNOWN
        }
    }

    /// The same, of the drive with `uuid` there (the kind `kind`, "vfat" or "exfat").
    #[doc(hidden)]
    pub fn for_tests_with_uuid(kind: &str, device: &str, uuid: &str) -> DriveCheck {
        let uuid = Some(uuid.to_string()).filter(|uuid| is_a_plain_uuid(uuid));
        DriveCheck {
            kind: if kind == "exfat" {
                Kind::Exfat
            } else {
                Kind::Fat
            },
            marks: uuid.as_ref().map(|uuid| format!("the UUID {uuid}")),
            uuid,
            ..DriveCheck::for_tests(device)
        }
    }

    /// Of the drive `at` is on by `table` alone, one with a journal.
    #[cfg(test)]
    pub(crate) fn in_a_table_for_tests(at: &str, table: &str) -> DriveCheck {
        let ask = Ask {
            has_name: &|_, _, _| true,
            has_journal: &|_, _| true,
            marks: &|_, _| [None, None],
            is_link: &|_| Some(false),
            home: None,
            is_removable: &|_| false,
        };
        DriveCheck::in_table(
            Path::new(at),
            &mountinfo::parse_mountinfo(table.as_bytes()),
            &ask,
        )
    }

    /// Of a folder in memory.
    #[cfg(test)]
    pub(crate) fn for_tests_of_one_in_memory() -> DriveCheck {
        DriveCheck {
            kind: Kind::Memory,
            ..DriveCheck::UNKNOWN
        }
    }

    /// The line of every tool, its device not filled in.
    #[doc(hidden)]
    pub fn all_commands_for_tests() -> Vec<String> {
        let own = Fs::ALL.map(Fs::tool);
        let all = [FAT, EXFAT].into_iter().chain(own);
        all.map(|tool| line(tool, NO_NAME, None)).collect()
    }

    /// Of a drive the system runs from.
    #[doc(hidden)]
    pub fn of_the_system_for_tests() -> DriveCheck {
        DriveCheck {
            kind: Kind::Of(Fs::Ext, true),
            is_the_systems: true,
            ..DriveCheck::UNKNOWN
        }
    }

    /// Of a drive that was FAT or exFAT and may not be there now.
    pub const FAT_OR_EXFAT: DriveCheck = DriveCheck {
        kind: Kind::FatOrExfat,
        ..DriveCheck::UNKNOWN
    };

    /// The same for a drive that can be another one by now, or be away: names no
    /// device, and does not say that there is nothing to check.
    #[must_use]
    pub fn of_one_not_seen(self) -> DriveCheck {
        match self.kind {
            Kind::Own(_) | Kind::PluggedIn(_) | Kind::Memory | Kind::Silent => DriveCheck::UNKNOWN,
            kind => DriveCheck {
                kind,
                ..DriveCheck::UNKNOWN
            },
        }
    }

    /// The same for a drive that failed, or is known to have no journal, whatever
    /// the table of mounts says: that it repairs itself is no answer then. Its kind
    /// stays: the only FAT partition of many computers is the one they start from.
    #[must_use]
    pub fn of_a_failed_one(self) -> DriveCheck {
        match self.kind {
            Kind::Own(fs) => DriveCheck {
                kind: Kind::Of(fs, true),
                ..self
            },
            Kind::PluggedIn(fs) => DriveCheck {
                kind: Kind::Of(fs, false),
                ..self
            },
            Kind::Memory => DriveCheck::UNKNOWN,
            _ => self,
        }
    }

    fn in_table(at: &Path, table: &[MountEntry], ask: &Ask<'_>) -> DriveCheck {
        let check = DriveCheck::by_mount(at, table, ask);
        // A symlink leads to a drive the table does not tell of, and without its
        // drive a mount point is a folder of the computer, in which the rest of
        // the path is missing. Only the computer's own drives are asked, and from
        // the top: nothing behind a link or another mount.
        let is_own = |kind| matches!(kind, Kind::Own(_) | Kind::Memory);
        let on_own = |part: &Path| is_own(DriveCheck::by_mount(part, table, ask).kind);
        let mut parts: Vec<&Path> = at.ancestors().collect();
        parts.reverse();
        let leads_elsewhere =
            || (parts.iter()).any(|part| !on_own(part) || (ask.is_link)(part) != Some(false));
        match check.kind {
            kind if is_own(kind) && leads_elsewhere() => DriveCheck::UNKNOWN,
            _ => check,
        }
    }

    /// By the table alone: where `at` leads if nothing in it is a symlink.
    fn by_mount(at: &Path, table: &[MountEntry], ask: &Ask<'_>) -> DriveCheck {
        let Some(mount) = mount_of(at, table) else {
            return DriveCheck::UNKNOWN;
        };
        let (major, minor) = (mount.dev_major, mount.dev_minor);
        // Where drives are plugged in it is only known to be there if it is mounted
        // below that folder: otherwise this is what has the empty folder.
        let plugged_in = PLUGGED_IN.iter().find(|folder| at.starts_with(folder));
        let is_there = plugged_in.is_some_and(|folder| {
            mount.mount_point.starts_with(folder) && mount.mount_point != Path::new(folder)
        });
        let own = |fs| match (plugged_in, is_there) {
            (None, _) => Kind::Own(fs),
            (_, true) => Kind::PluggedIn(fs),
            _ => Kind::Unknown,
        };
        let kind = match mount.fs_type.as_str() {
            "vfat" | "msdos" => Kind::Fat,
            "exfat" => Kind::Exfat,
            "ntfs" | "ntfs3" => Kind::Ntfs,
            "btrfs" => own(Fs::Btrfs),
            "xfs" => own(Fs::Xfs),
            "f2fs" => own(Fs::F2fs),
            "tmpfs" if plugged_in.is_none() => Kind::Memory,
            // (What the system runs from cannot be unmounted, but is checked
            // when it starts.)
            "ext2" | "ext3" | "ext4"
                if mount.mount_point == Path::new("/") || (ask.has_journal)(major, minor) =>
            {
                own(Fs::Ext)
            }
            "ext2" | "ext3" | "ext4" => Kind::Of(Fs::Ext, false),
            // A real drive, NTFS mostly.
            "fuseblk" => Kind::Unknown,
            other if mountinfo::is_network_fs(other) => Kind::Remote,
            other if mountinfo::is_fuse_fs(other) => Kind::Shown,
            _ => Kind::Unknown,
        };
        // (Only of those that have no links: one in the path leads away from
        // the drive it is on, and the table does not tell.)
        let device = mount.source.to_str().filter(|source| {
            matches!(kind, Kind::Fat | Kind::Exfat)
                && source.starts_with("/dev/")
                && source.chars().all(is_plain)
                && (ask.has_name)(Path::new(source), major, minor)
        });
        let [label, uuid] = device.map_or([None, None], |_| (ask.marks)(major, minor));
        let bound = uuid.clone().filter(|uuid| is_a_plain_uuid(uuid));
        let label = label.map(|label| format!("the label “{label}”"));
        let uuid = uuid.map(|uuid| format!("the UUID {uuid}"));
        let marks = Vec::from_iter([label, uuid].into_iter().flatten());
        let marks = (!marks.is_empty()).then(|| marks.join(" and "));
        let is_removable = || (ask.is_removable)(mount);
        DriveCheck {
            kind,
            device: device.map(str::to_owned),
            marks,
            uuid: bound,
            // (An empty folder for a drive that is away is nothing of the system's.)
            is_the_systems: (plugged_in.is_none() || is_there)
                && place::holds_the_system(table, mount, ask.home, &is_removable),
        }
    }

    /// What to type in a terminal: the check, or one for every kind it can be, one
    /// line each. Empty if the check is not made in this computer's terminal. What
    /// shows the devices is not among them, but in [`how`](Self::how): pasted
    /// together they would run without a look in between.
    pub fn commands(&self) -> Vec<String> {
        let device = self.device.as_deref().unwrap_or(NO_NAME);
        let tools: &[Tool] = match self.kind {
            Kind::Fat => &[FAT],
            Kind::Exfat => &[EXFAT],
            Kind::Unknown if self.is_the_systems => &[],
            Kind::FatOrExfat | Kind::Unknown | Kind::Silent | Kind::PluggedIn(_) | Kind::Shown => {
                &[FAT, EXFAT]
            }
            Kind::Of(fs, _) => &[fs.tool()],
            Kind::Ntfs | Kind::Remote | Kind::Own(_) | Kind::Memory => &[],
        };
        // (Only a named device has one.)
        let uuid = self.device.as_ref().and(self.uuid.as_deref());
        tools.iter().map(|tool| line(*tool, device, uuid)).collect()
    }

    /// The [`commands`](Self::commands) at the end of `text`, of a job's report
    /// ([`below`](Self::below)). A line that is not exactly one of them, for a
    /// device with a plain name, is none: a text can have names of files in it, and
    /// this is what gets copied to a terminal. One bound to a UUID is one if the
    /// device is named, and the UUID plain.
    pub fn commands_in(text: &str) -> Vec<&str> {
        let own = Fs::ALL.map(Fs::tool);
        let is_one = |said: &&str| {
            let device = said.rsplit(' ').next().unwrap_or_default();
            let is_named = device.starts_with("/dev/") && device.chars().all(is_plain);
            let bound = |tool| uuid_in(said, tool).filter(|uuid| is_named && is_a_plain_uuid(uuid));
            let is_its = |tool| {
                line(tool, device, None) == **said
                    || bound(tool).is_some_and(|uuid| line(tool, device, Some(uuid)) == **said)
            };
            (is_named || device == NO_NAME) && ([FAT, EXFAT].into_iter().chain(own)).any(is_its)
        };
        let mut found: Vec<&str> = text.lines().rev().take_while(is_one).collect();
        found.reverse();
        found
    }

    /// What to do, one step each. "Below" are the [`commands`](Self::commands), and
    /// the step that has them run is the one before the last.
    pub fn steps(&self) -> Vec<String> {
        // Everywhere: the check writes to the device, also while it is still
        // mounted in a second place. Not ejected: then it has no name any more.
        const UNMOUNT: &str = "Unmount the drive everywhere (don't eject it).";
        const MOUNT: &str = "Mount it again.";
        const GUARD: &str = "If it says “Still mounted”, unmount the drive and run the line \
                             again. If it says “This is not …”, that's another drive: look again.";
        // The name is on the line with the label: that of the computer's own FAT
        // partition is another, and that of the whole disk (sdb) has no label.
        let pick = |kinds: &str, run: &str| {
            format!(
                "In a terminal, run “lsblk -o PATH,SIZE,FSTYPE,LABEL,MOUNTPOINTS”. Find your \
                 drive's line by its label, or by its size if it has none, but not a line with \
                 others below it. It shows {kinds} and a \
                 path like /dev/sdb1, and its MOUNTPOINTS column must be empty. If you aren't sure \
                 which line it is, don't run the check. Run {run}, with that path in place of \
                 all of “/dev/…”. {GUARD}"
            )
        };
        let one = "the line below";
        if self.is_checked_at_the_start() {
            // (A drive whose sixth field in fstab is 0 is not checked, and btrfs and
            // XFS are not either: they only repeat what was cut off.)
            // (It may not start again.)
            let copy = "First copy what you can't replace to another drive.";
            let restart = match self.kind {
                Kind::Of(Fs::Btrfs | Fs::Xfs, _) => "Restart the computer.",
                _ => "Restart the computer, which usually checks this drive while starting.",
            };
            let restart = format!("{copy} {restart}");
            let there = "If this comes back, start the computer from a live system (on a USB \
                         stick) and don't mount the drive there.";
            let check = match self.kind {
                Kind::Of(fs, _) => pick(fs.tool().kinds(), one) + fs.more(),
                _ => "Check it with its own fsck.".to_string(),
            };
            let back = "Then start the computer from its own disk again.";
            return vec![restart, format!("{there} {check}"), back.into()];
        }
        let pick = match (self.kind, &self.device) {
            (Kind::Fat | Kind::Exfat, Some(device)) => {
                let still = match &self.marks {
                    Some(marks) => format!("{device} still has {marks}"),
                    None => format!("{device} is still this drive"),
                };
                format!(
                    "In a terminal, make sure with “lsblk -f” that {still} and that its \
                     MOUNTPOINTS column is empty. Run the line below. {GUARD}{UNTIL_CLEAN}"
                )
            }
            (Kind::Fat, None) => pick("vfat", one) + UNTIL_CLEAN,
            (Kind::Exfat, None) => pick("exfat", one) + UNTIL_CLEAN,
            (Kind::Of(fs, _), _) => pick(fs.tool().kinds(), one) + fs.more(),
            (
                Kind::FatOrExfat | Kind::Unknown | Kind::Silent | Kind::PluggedIn(_) | Kind::Shown,
                _,
            ) => {
                let which = "the first line below for vfat, the second for exfat";
                pick("vfat or exfat", which) + UNTIL_CLEAN
            }
            (Kind::Ntfs, _) => {
                "Run “chkdsk X: /f” in Windows (X: is its letter there).".to_string()
            }
            (Kind::Remote, _) => {
                return vec!["Do that on the computer the drive is connected to.".to_string()];
            }
            (Kind::Own(_), _) => return vec![NOTHING_TO_RUN.to_string()],
            (Kind::Memory, _) => return vec![NOTHING_LEFT.to_string()],
        };
        let mut unmount = UNMOUNT.to_string();
        if matches!(self.kind, Kind::Of(_, true) | Kind::Silent) {
            unmount.push_str(
                " If the computer runs from it, start the computer from a live system for this.",
            );
        }
        let mut steps = vec![unmount, pick, MOUNT.to_string()];
        if self.kind == Kind::Shown {
            let shown = "A program only shows this folder, and its files are kept on another \
                         drive or computer. Close that program, then check that drive there.";
            steps.insert(0, shown.to_string());
        }
        steps
    }

    /// Whether the computer has to be restarted for a check: not a FAT or NTFS drive,
    /// which can be unmounted or is Windows' own, nor one that is kept elsewhere.
    fn is_checked_at_the_start(&self) -> bool {
        self.is_the_systems && matches!(self.kind, Kind::Of(..) | Kind::Unknown)
    }

    /// What to do instead of the commands if the drive is of no kind they are for;
    /// nothing if it cannot be.
    pub fn otherwise(&self) -> Option<&'static str> {
        let can_be_any = matches!(
            self.kind,
            Kind::Unknown | Kind::Silent | Kind::PluggedIn(_) | Kind::Shown
        );
        (can_be_any && !self.is_checked_at_the_start())
            .then_some("NTFS: run “chkdsk X: /f” in Windows instead. Other kinds: their own fsck.")
    }

    /// The [`steps`](Self::steps) to go on a sentence that asks to check a drive
    /// "for errors", without the last full stop.
    pub fn how(&self) -> String {
        self.how_and("Then mount it again.")
    }

    /// The same for a drive that failed a write: one on USB has to be pulled out as
    /// well before it is mounted again.
    pub fn how_after_a_failure(&self) -> String {
        self.how_and("Then unplug a USB drive, plug it back and mount it.")
    }

    /// With `last` for the step in which the drive is mounted again.
    fn how_and(&self, mounted: &str) -> String {
        let mut steps = self.steps();
        if let Some(otherwise) = self.otherwise() {
            steps.insert(steps.len() - 1, otherwise.to_string());
        }
        if steps.len() > 1
            && !self.is_checked_at_the_start()
            && let Some(last) = steps.last_mut()
        {
            *last = mounted.to_string();
        }
        let how = steps.join(" ");
        let how = how.trim_end_matches('.');
        let first = how.chars().next().map(|c| c.to_ascii_lowercase());
        first.into_iter().chain(how.chars().skip(1)).collect()
    }

    /// The sentence that asks for the check: `request`, which has "for errors" in
    /// it, and [`how`](Self::how). Where there is nothing to check it says that
    /// instead of asking.
    pub fn asked_for(&self, request: &str) -> String {
        match self.kind {
            Kind::Own(_) => NOTHING_TO_RUN.to_string(),
            Kind::Memory => NOTHING_LEFT.to_string(),
            _ => format!("{request}: {}.", self.how()),
        }
    }

    /// Whether there is anything to check after a power cut.
    pub(crate) fn is_needed_after_a_cut(&self) -> bool {
        !matches!(self.kind, Kind::Own(_) | Kind::Memory)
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

    /// Up to where `text` asks for a check, without how to do it; `None` if it does
    /// not ask for one.
    pub fn asked_for_until(text: &str) -> Option<usize> {
        text.find(ASKED_FOR).map(|at| at + ASKED_FOR.len())
    }

    /// Whether `text`, of a job's report, asks for a check before anything else
    /// is done on the drive.
    pub fn is_asked_for_in(text: &str) -> bool {
        DriveCheck::asked_for_until(text).is_some()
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
        marks: &|_, _| [None, None],
        is_link: &|_| Some(false),
        home: None,
        is_removable: &|_| false,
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

    fn guarded(kind: &str, run: &str, called: &str, device: &str) -> String {
        format!(
            "sudo sh -c 't=$(blkid -p -o value -s TYPE \"$1\"); set -- \"$1\" $(lsblk -no PATH \
             \"$1\"); m=$(lsblk -no MOUNTPOINT \"$1\") && case \
             $t:$#:$m in *:*:*[![:space:]]*) echo Still mounted: unmount it first;; {kind}:2:*) {run} \
             \"$1\";; {kind}:*) echo This is not it: lsblk shows others below it;; *) echo This \
             is not {called} drive;; esac' sh {device}"
        )
    }

    fn own(fs: Fs) -> String {
        super::line(fs.tool(), "/dev/…", None)
    }

    /// The line for FAT, for `device`.
    fn fat(device: &str) -> String {
        guarded("vfat", "fsck.vfat -a -w", "a vfat", device)
    }

    fn exfat(device: &str) -> String {
        guarded("exfat", "fsck.exfat -y", "an exfat", device)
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
            ("vfat", "/dev/sdb1", &[&*fat("/dev/sdb1")][..]),
            ("vfat", "/dev/a;b", &[&*fat("/dev/…")]),
            (
                "exfat",
                "/dev/mapper/luks-1.2",
                &[&*exfat("/dev/mapper/luks-1.2")],
            ),
            // Nothing that a shell reads as more than a name.
            ("exfat", "/dev/a;b", &[&*exfat("/dev/…")]),
            ("ntfs3", "/dev/sdb1", &[]),
            ("fuse.sshfs", "host:/x", &[]),
            ("nfs4", "host:/x", &[]),
        ] {
            let check = there(kind, source);
            // What shows the devices is in the text, not in what is copied.
            let looks = check.how().contains("“lsblk -");
            assert_eq!(looks, !commands.is_empty(), "{}", check.how());
            assert_eq!(check.commands(), commands, "{kind}");
        }
        assert_eq!(
            there("vfat", "/dev/sdb1").how(),
            "unmount the drive everywhere (don't eject it). In a terminal, make sure with “lsblk \
             -f” that /dev/sdb1 is still this drive and that its MOUNTPOINTS column is empty. Run \
             the line below. If it says “Still mounted”, unmount the drive and run the line \
             again. If it says “This is not …”, that's another drive: look again. If it reports \
             errors, run it again until it reports no more. Then mount it again"
        );
        assert_eq!(
            there("vfat", "/dev/sdb1").below(),
            format!("\n{}\n", fat("/dev/sdb1"))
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
            Kind::Of(Fs::Ext, false),
            Kind::Of(Fs::Ext, true),
            Kind::Of(Fs::Btrfs, true),
            Kind::Of(Fs::Xfs, false),
            Kind::Of(Fs::F2fs, false),
            Kind::Ntfs,
            Kind::Shown,
            Kind::Unknown,
        ] {
            for device in [None, Some("/dev/sdb1".to_string())] {
                // (Only these are ever named.)
                if device.is_some() && !matches!(kind, Kind::Fat | Kind::Exfat) {
                    continue;
                }
                let check = DriveCheck {
                    kind,
                    uuid: device.as_ref().map(|_| "12AB-34CD".to_string()),
                    device,
                    ..DriveCheck::UNKNOWN
                };
                let how = check.how();
                let unmount = how.find("nmount the drive everywhere (don't eject it)");
                assert!(unmount < how.find("mount it again"), "{how}");
                assert!(unmount.is_some(), "{how}");
                let lines = check.commands().concat();
                let warned = how.contains("If it says “Still mounted”, unmount the drive");
                assert_eq!(
                    warned,
                    how.contains("“This is not …”, that's another drive")
                );
                assert_eq!(!lines.is_empty(), warned, "{how}");
                // One run can leave errors. (`btrfs check` repairs none: it would be
                // run for ever.)
                let again = how.contains("If it reports errors, run it again until");
                let says_no = matches!(kind, Kind::Of(Fs::Btrfs | Fs::Xfs, _));
                assert_eq!(again, warned && !says_no, "{how}");
                // What is to be replaced is said.
                let replaced = how.contains("in place of all of “/dev/…”");
                assert_eq!(lines.contains('…'), replaced, "{how}");
                // And how to find it: not that of another FAT partition.
                let picked = how.contains("Find your drive's line by its label, or by its size");
                assert_eq!(replaced, how.contains("don't run the check"), "{how}");
                assert_eq!(replaced, picked, "{how}");
                // Once in every line: no half of one is filled in.
                for line in check.commands() {
                    assert_eq!(line.matches("/dev/").count(), 1, "{line}");
                }
            }
        }
    }

    /// A folder drives are mounted in: the kind is that of the drive if one is
    /// mounted below it, and otherwise that of the computer, which says nothing.
    #[test]
    fn a_failed_drive_that_is_plugged_in_keeps_its_kind() {
        for (kind, fs) in [("ext4", Fs::Ext), ("btrfs", Fs::Btrfs), ("xfs", Fs::Xfs)] {
            let stick = [line(30, 20, "/run/media/me/stick", kind, "/dev/sdb1")];
            let there = check("/run/media/me/stick/a", &stick);
            // (Not failed it says what holds for any: a link can lead on from it.)
            assert_eq!(there.commands(), DriveCheck::UNKNOWN.commands());
            assert_eq!(there.how(), DriveCheck::UNKNOWN.how());
            assert_eq!(there.clone().of_one_not_seen(), DriveCheck::UNKNOWN);
            let there = there.of_a_failed_one();
            assert_eq!(there.kind, Kind::Of(fs, false), "{kind}");
            assert_eq!(there.commands(), [own(fs)]);
            let away = check("/run/media/me/stick2/a", &stick).of_a_failed_one();
            assert_eq!(away, DriveCheck::UNKNOWN);
            let at_mnt = check("/mnt/a", &[line(30, 20, "/mnt", kind, "/dev/sdb1")]);
            assert_eq!(at_mnt, DriveCheck::UNKNOWN);
        }
    }

    /// One order of things, with the drive mounted at its end once.
    #[test]
    fn after_a_failed_write_the_drive_is_pulled_out_before_it_is_mounted() {
        for check in [DriveCheck::UNKNOWN, DriveCheck::for_tests("/dev/sdb1")] {
            let how = check.how_after_a_failure();
            let last = "Then unplug a USB drive, plug it back and mount it";
            assert!(how.ends_with(last), "{how}");
            assert!(!how.contains("mount it again"), "{how}");
            assert_eq!(how.replace(last, "Then mount it again"), check.how());
        }
    }

    /// Nobody can unmount what the system runs from, nor the user's own files.
    #[test]
    fn a_drive_of_the_system_is_checked_when_the_computer_starts() {
        let home = Path::new("/data/me");
        let ask = Ask {
            home: Some(home),
            ..ANY
        };
        let lines = [
            line(30, 20, "/data", "btrfs", "/dev/sdb1"),
            line(31, 20, "/srv", "zfs", "tank/srv"),
            line(32, 20, "/mnt/share", "btrfs", "/dev/sdb1"),
            line(33, 20, "/run/media/me/disk", "ext4", "/dev/sdc1"),
            line(34, 20, "/boot/efi", "vfat", "/dev/sda1"),
            line(35, 20, "/home", "nfs4", "nas:/home"),
        ];
        let failed = |at: &str| asked(at, &lines, &ask).of_a_failed_one();
        for (at, restarts, commands) in [
            ("/etc/a", true, vec![own(Fs::Ext)]),
            ("/data/a", true, vec![own(Fs::Btrfs)]),
            ("/mnt/share/a", true, vec![own(Fs::Btrfs)]),
            ("/srv/a", true, vec![]),
            ("/run/media/me/disk/a", false, vec![own(Fs::Ext)]),
            // Its drive is away: that is a folder of the system's disk.
            ("/mnt/stick/a", false, DriveCheck::UNKNOWN.commands()),
        ] {
            let check = failed(at);
            let how = check.how_after_a_failure();
            assert_eq!(
                how.starts_with("first copy what you can't replace to another drive. Restart"),
                restarts,
                "{at}: {how}"
            );
            assert_eq!(
                how.contains("nmount the drive everywhere"),
                !restarts,
                "{how}"
            );
            assert_eq!(how.contains("live system"), restarts, "{how}");
            assert_eq!(how.contains("USB drive"), !restarts, "{how}");
            assert_eq!(check.commands(), commands, "{at}");
            assert_eq!(how.contains("the line below"), commands.len() == 1, "{how}");
            assert_eq!(check.steps().len(), 3);
        }
        // Only some are checked then.
        let usually = "which usually checks this drive while starting";
        assert!(failed("/etc/a").how().contains(usually));
        assert!(!failed("/data/a").how().contains(usually));
        // These are not repaired by that.
        for at in ["/boot/efi/a", "/home/a"] {
            assert!(!failed(at).how().contains("estart the computer"), "{at}");
        }
        assert_eq!(
            failed("/etc/a").how_after_a_failure(),
            "first copy what you can't replace to another drive. Restart the computer, which \
             usually checks this drive while starting. If this comes \
             back, start the computer from a live system (on a USB stick) and don't mount the \
             drive there. In a terminal, run “lsblk -o PATH,SIZE,FSTYPE,LABEL,MOUNTPOINTS”. Find \
             your drive's line by its label, or by its size if it has none, but not a line with \
             others below it. It shows ext2, ext3 or \
             ext4 and a path like /dev/sdb1, and its MOUNTPOINTS column must be empty. If you \
             aren't sure which line it is, don't run the check. Run the line below, with that path \
             in place of all of “/dev/…”. If it says “Still mounted”, unmount the drive and run \
             the line again. If it says “This is not …”, that's another drive: look again. If it \
             reports errors, run it again until it reports no more. Then start the computer from \
             its own disk again"
        );
        // One that is not seen now can be any.
        assert_eq!(failed("/srv/a").of_one_not_seen(), DriveCheck::UNKNOWN);
    }

    /// One that did not answer can be the one the system runs from, or any other.
    #[test]
    fn a_drive_that_did_not_answer_is_checked_from_a_live_system_if_it_has_to_be() {
        let live = " If the computer runs from it, start the computer from a live system for this.";
        let (silent, any) = (DriveCheck::SILENT.of_a_failed_one(), DriveCheck::UNKNOWN);
        let how = silent.how_after_a_failure();
        assert!(how.contains(live), "{how}");
        assert_eq!(how.replace(live, ""), any.how_after_a_failure());
        assert_eq!(silent.commands(), any.commands());
        assert_eq!(silent.of_one_not_seen(), any);
    }

    /// Neither look at a drive that doesn't answer is waited for.
    #[tokio::test]
    async fn a_drive_that_does_not_answer_holds_up_nothing() {
        let sound = || DriveCheck::for_tests("/dev/sdb1");
        // Longer than any test, for the look that has to answer.
        for (within, first, second) in [(3600, false, false), (0, true, false), (0, false, true)] {
            let (_answers, never) = std::sync::mpsc::channel::<()>();
            let never = std::sync::Arc::new(std::sync::Mutex::new(never));
            let stuck = std::sync::Arc::clone(&never);
            let real = move |at: &Path| {
                assert_eq!(at, Path::new("/link"));
                if first {
                    let _ = stuck.lock().unwrap().recv();
                }
                Some(PathBuf::from("/real"))
            };
            let of = move |at: &Path| {
                if second {
                    let _ = never.lock().unwrap().recv();
                }
                assert!(within == 0 || at == Path::new("/real"));
                sound()
            };
            let look = DriveCheck::looked_at("/link".into(), Duration::from_secs(within), real, of);
            let check = look.await;
            // (With no time at all the second look may be in time or not.)
            assert!(second || within == 0 || check == sound());
            assert!(!second || check == DriveCheck::SILENT);
        }
    }

    /// A link leads to the drive that failed, or to that of the system.
    #[tokio::test]
    async fn of_a_failing_drive_links_are_followed() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/", &link).unwrap();
        let path =
            |p: &Path| VPath::local(duet_types::UnixPathBuf::new(p.to_str().unwrap()).unwrap());
        let root = DriveCheck::of_a_failing(&path(Path::new("/"))).await;
        assert!(root.is_the_systems());
        assert_eq!(DriveCheck::of_a_failing(&path(&link)).await, root);
        assert!(!DriveCheck::of(&path(&link)).is_the_systems());
        // Without the folder it is as before.
        let gone = path(&link.join("no such folder"));
        let expected = DriveCheck::of(&gone).of_a_failed_one();
        assert_eq!(DriveCheck::of_a_failing(&gone).await, expected);
    }

    /// The kind each line asks for is that of its tool: `xfs_repair` writes over a
    /// drive of another kind that was XFS once.
    #[test]
    fn every_line_only_runs_on_its_own_kind_of_drive() {
        for (tool, kind) in [
            (FAT, "vfat"),
            (EXFAT, "exfat"),
            (Fs::Ext.tool(), "ext[234]"),
            (Fs::Btrfs.tool(), "btrfs"),
            (Fs::Xfs.tool(), "xfs"),
            (Fs::F2fs.tool(), "f2fs"),
        ] {
            let line = super::line(tool, "/dev/sdb1", None);
            let run = format!(
                ";; {kind}:2:*) {} \"$1\";; {kind}:*) echo This is not it: lsblk shows others \
                 below it;; *) echo This is not a",
                tool.run
            );
            assert!(line.contains(&run), "{line}");
            let bound = super::line(tool, "/dev/sdb1", Some("12AB-34CD"));
            let run_bound = format!(
                ";; {kind}:12AB-34CD:2:*) {} \"$1\";; {kind}:12AB-34CD:*) echo This is not it: \
                 lsblk shows others below it;; {kind}:*) echo This is not it: another drive has \
                 its name now;; *) echo This is not a",
                tool.run
            );
            assert!(bound.contains(&run_bound), "{bound}");
            assert_eq!(uuid_in(&bound, tool), Some("12AB-34CD"));
            assert_eq!(uuid_in(&line, tool), None);
            let run = format!(" {} \"$1\"", tool.run);
            for line in [line, bound] {
                assert_eq!(line.matches(&run).count(), 1, "{line}");
            }
        }
    }

    /// What is copied from a report is what [`DriveCheck::commands`] gave, whatever
    /// a name in the text has in it.
    #[test]
    fn only_its_own_commands_are_found_in_a_text() {
        for kind in [
            Kind::Fat,
            Kind::Exfat,
            Kind::Unknown,
            Kind::Of(Fs::Ext, false),
            Kind::Of(Fs::Btrfs, false),
            Kind::Of(Fs::Xfs, false),
            Kind::Of(Fs::F2fs, false),
            Kind::Own(Fs::Ext),
        ] {
            let device = (kind != Kind::Unknown).then(|| "/dev/mapper/luks-1.2".to_string());
            for uuid in [None, Some("12AB-34CD".to_string())] {
                let check = DriveCheck {
                    kind,
                    device: device.clone(),
                    uuid,
                    ..DriveCheck::UNKNOWN
                };
                let text = format!("Check it for errors: {}.{}", check.how(), check.below());
                assert_eq!(DriveCheck::commands_in(&text), check.commands());
            }
        }
        // Bound to a UUID: only with a named device and a plain UUID, exactly so.
        let bound = |device: &str, uuid: &str| super::line(FAT, device, Some(uuid));
        let named = bound("/dev/sdb1", "12AB-34CD");
        assert_eq!(DriveCheck::commands_in(&named), [&*named]);
        for bad in [
            bound("/dev/…", "12AB-34CD"),
            bound("/dev/sdb1", "12AB;reboot"),
            bound("/dev/sdb1", "1*"),
            bound("/dev/sdb1", ""),
            bound("/dev/sdb1", "12AB-34CD").replace("vfat:*) echo", "*) echo"),
            bound("/dev/sdb1", "12AB-34CD").replacen("12AB-34CD", "12AB-34CE", 1),
            bound("/dev/sdb1", "12AB-34CD").replace("fsck.vfat -a -w", "mkfs.vfat"),
        ] {
            assert!(DriveCheck::commands_in(&bad).is_empty(), "{bad}");
        }
        let exfat = &*exfat("/dev/sdb1");
        let more =
            [" /dev/sdb2", "; reboot", "$(reboot)", " "].map(|more| format!("{exfat}{more}"));
        let before = format!(" {exfat}");
        for bad in [
            "sudo rm -rf /dev/sdb1",
            "sudo fsck.exfat -y /dev/sdb1",
            &fat("/dev/sdb1").replace("fsck.vfat", "mkfs.vfat"),
            &fat("sdb1"),
            &more[0],
            &more[1],
            &more[2],
            &more[3],
            &before,
            "",
        ] {
            let found = DriveCheck::commands_in(bad);
            assert!(found.is_empty(), "{found:?}");
            // Nor what is above such a line, nor on the same one.
            let text = format!("{exfat}\n{bad}\nThen look.");
            assert!(DriveCheck::commands_in(&text).is_empty());
            let text = format!("{exfat}\n{bad}\n{exfat}\n");
            assert_eq!(DriveCheck::commands_in(&text), [exfat], "{bad}");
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
            assert_eq!(check.commands(), [fat("/dev/…"), exfat("/dev/…")]);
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
            let (kind, says) = match at {
                "/tmp/a" => (Kind::Memory, NOTHING_LEFT),
                "/home/me/a" => (Kind::Own(Fs::Btrfs), NOTHING_TO_RUN),
                _ => (Kind::Own(Fs::Ext), NOTHING_TO_RUN),
            };
            assert_eq!(check.kind, kind, "{at}");
            assert_eq!(check.below(), "");
            // It does not ask for what it then says is not needed, so nothing
            // waits for a check (`is_asked_for_in`).
            let said = check.asked_for("Check it for errors first");
            assert_eq!(said, says);
            // Its drive can be away, and this one be there in its place.
            assert!(said.contains("another drive, check that one"), "{said}");
            assert!(!DriveCheck::is_asked_for_in(&said));
            // Failed it is checked, as what it is: a FAT partition of this computer
            // is another one.
            let failed = check.clone().of_a_failed_one();
            match kind {
                Kind::Own(fs) => {
                    assert_eq!(failed.kind, Kind::Of(fs, true));
                    assert_eq!(failed.commands(), [own(fs)]);
                    let how = failed.how();
                    let kinds = match fs {
                        Fs::Ext => "ext2, ext3 or ext4",
                        _ => "btrfs",
                    };
                    assert!(how.contains(&format!("It shows {} and", kinds)), "{how}");
                    assert!(how.contains("from a live system"), "{how}");
                    assert!(!format!("{how}{}", failed.below()).contains("fat"), "{how}");
                }
                _ => assert_eq!(failed, DriveCheck::UNKNOWN),
            }
            assert_eq!(check.of_one_not_seen(), DriveCheck::UNKNOWN);
        }
        let said = DriveCheck::UNKNOWN.asked_for("Check it for errors first");
        assert!(said.starts_with("Check it for errors first: unmount"));
        assert!(said.ends_with("mount it again."), "{said}");
        assert!(DriveCheck::is_asked_for_in(&said));
        let fat = DriveCheck::for_tests("/dev/sdb1");
        assert_eq!(fat.clone().of_a_failed_one(), fat);
    }

    /// `/home/me/stick` leads to `/mnt/a`, where a FAT drive is mounted: the
    /// table only knows the drive the link is on. Nothing behind the link is
    /// asked, nor anything on another drive.
    #[test]
    fn a_path_through_a_link_is_never_said_to_be_the_computers_own() {
        let lines = [
            line(30, 20, "/mnt/a", "vfat", "/dev/sdb1"),
            line(31, 20, "/srv", "nfs4", "host:/x"),
            line(32, 31, "/srv/own", "btrfs", "/dev/sda3"),
        ];
        let seen = std::cell::RefCell::new(Vec::new());
        let ask = Ask {
            is_link: &|part| {
                seen.borrow_mut().push(part.to_owned());
                Some(part == Path::new("/home/me/stick"))
            },
            ..ANY
        };
        let check = asked("/home/me/stick/sub/x", &lines, &ask);
        assert_eq!(check, DriveCheck::UNKNOWN);
        let to_the_link = ["/", "/home", "/home/me", "/home/me/stick"];
        assert_eq!(seen.take(), to_the_link.map(std::path::PathBuf::from));
        assert!(matches!(
            asked("/home/me/x", &lines, &ask).kind,
            Kind::Own(_)
        ));
        seen.take();
        assert_eq!(asked("/srv/own/x", &lines, &ask), DriveCheck::UNKNOWN);
        assert_eq!(seen.take(), [Path::new("/")]);
        assert_eq!(asked("/mnt/a/x", &lines, &ask).kind, Kind::Fat);
        assert!(seen.take().is_empty());
    }

    /// The same with real folders, wherever this computer keeps its own.
    #[test]
    fn a_real_link_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(dir.join("real")).unwrap();
        std::fs::write(dir.join("real/x"), "").unwrap();
        std::os::unix::fs::symlink("real", dir.join("link")).unwrap();
        let of = |name: &str| {
            let at = duet_types::UnixPathBuf::new(dir.join(name).to_str().unwrap()).unwrap();
            DriveCheck::of(&VPath::local(at)).kind
        };
        if matches!(of("real/x"), Kind::Own(_) | Kind::Memory) {
            assert_eq!(of("link/x"), Kind::Unknown);
            assert_eq!(of("real/gone"), Kind::Unknown);
        }
    }

    /// A drive for `/data` that is not mounted: there is only the folder, without
    /// what was on the drive.
    #[test]
    fn a_path_that_is_not_there_can_be_on_a_drive_that_is_away() {
        let ask = Ask {
            is_link: &|part| (part.components().count() <= 2).then_some(false),
            ..ANY
        };
        for at in ["/data/x", "/data/sub/x"] {
            assert_eq!(asked(at, &[], &ask), DriveCheck::UNKNOWN);
        }
        let there = [line(30, 20, "/data", "vfat", "/dev/sdb1")];
        assert_eq!(asked("/data/x", &there, &ask).kind, Kind::Fat);
        assert!(matches!(asked("/data", &[], &ask).kind, Kind::Own(_)));
    }

    /// Names go to other drives; what is on a drive stays.
    #[test]
    fn a_named_device_is_told_by_its_label_and_uuid() {
        let told = |label: Option<&str>, uuid: Option<&str>| {
            let ask = Ask {
                marks: &|major, minor| {
                    assert_eq!((major, minor), (8, 30));
                    [label.map(str::to_owned), uuid.map(str::to_owned)]
                },
                ..ANY
            };
            let stick = [line(30, 20, "/mnt/a", "exfat", "/dev/sdb1")];
            let check = asked("/mnt/a/x", &stick, &ask);
            let how = check.how();
            assert!(!check.of_one_not_seen().how().contains("still has"));
            let still = how.split_once("that ").unwrap().1;
            still.split_once(" and that its").unwrap().0.to_string()
        };
        assert_eq!(
            told(Some("MY STICK"), Some("12AB-34CD")),
            "/dev/sdb1 still has the label “MY STICK” and the UUID 12AB-34CD"
        );
        assert_eq!(
            told(None, Some("12AB-34CD")),
            "/dev/sdb1 still has the UUID 12AB-34CD"
        );
        assert_eq!(told(None, None), "/dev/sdb1 is still this drive");
    }

    /// The line of a named FAT or exFAT device is bound to its UUID when that is
    /// known and plain, and is not without it.
    #[test]
    fn the_line_of_a_named_device_is_bound_to_its_uuid() {
        let line_of = |kind: &str, uuid: Option<&str>| {
            let ask = Ask {
                marks: &|_, _| [Some("MY STICK".to_string()), uuid.map(str::to_owned)],
                ..ANY
            };
            let stick = [line(30, 20, "/mnt/a", kind, "/dev/sdb1")];
            let check = asked("/mnt/a/x", &stick, &ask);
            let [line] = &check.commands()[..] else {
                panic!("{check:?}");
            };
            assert!(check.clone().of_one_not_seen().uuid.is_none());
            line.clone()
        };
        for (kind, tool) in [("vfat", FAT), ("exfat", EXFAT)] {
            let bound = line_of(kind, Some("12AB-34CD"));
            assert_eq!(bound, super::line(tool, "/dev/sdb1", Some("12AB-34CD")));
            assert_eq!(line_of(kind, None), super::line(tool, "/dev/sdb1", None));
            // One a shell could read more in is left out.
            assert_eq!(
                line_of(kind, Some("12AB 34CD")),
                super::line(tool, "/dev/sdb1", None)
            );
        }
        // Without a name there is nothing to bind it to.
        let not_named = Ask {
            has_name: &|_, _, _| false,
            marks: &|_, _| [None, Some("12AB-34CD".to_string())],
            ..ANY
        };
        let stick = [line(30, 20, "/mnt/a", "vfat", "/dev/sdb1")];
        let check = asked("/mnt/a/x", &stick, &not_named);
        assert_eq!(check.commands(), [fat("/dev/…")]);
        let named = DriveCheck::for_tests_with_uuid("vfat", "/dev/sdb1", "12AB-34CD");
        assert_eq!(
            named.commands(),
            [super::line(FAT, "/dev/sdb1", Some("12AB-34CD"))]
        );
    }

    /// The line as it is copied, with its name filled in once, in a shell each: only
    /// an answer of `lsblk` with nothing mounted in it starts the check. Stand-ins
    /// here, for every answer; real ones and real drives: `data_safety::privileged`.
    #[test]
    fn the_line_for_fat_starts_the_check_only_if_nothing_is_mounted() {
        use std::os::unix::fs::PermissionsExt as _;
        /// A path for each line of the answer, if that is asked.
        const LSBLK: &str = "[ \"$2\" = PATH ] || { . \"$ANSWER\"; exit; }\n\
                             (. \"$ANSWER\") | while read -r _; do echo /dev/x; done";
        let dir = tempfile::tempdir().unwrap();
        let tool = |name: &str, script: &str| {
            let tool = dir.path().join(name);
            std::fs::write(&tool, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let shell = ["/bin/sh", "/usr/bin/sh"].map(Path::new);
        let shell = shell.into_iter().find(|sh| sh.exists()).unwrap();
        std::os::unix::fs::symlink(shell, dir.path().join("sh")).unwrap();
        // `lsblk` answers what the file says, which can change while the password is
        // typed.
        let answer = dir.path().join("answer");
        tool(
            "sudo",
            "[ -z \"$MEANWHILE\" ] || echo \"echo /mnt/a\" > \"$ANSWER\"\nexec \"$@\"",
        );
        tool("fsck.vfat", "echo \"ran $*\"");
        let lines = [DriveCheck::UNKNOWN, DriveCheck::for_tests("/dev/sdb1")];
        let lines = lines.map(|check| check.commands().swap_remove(0).replace('…', "sdb1"));
        assert_eq!(lines[0], lines[1]);
        let still = "Still mounted: unmount it first\n";
        let other = "This is not a vfat drive\n";
        let more = "This is not it: lsblk shows others below it\n";
        let checked = "ran -a -w /dev/sdb1\n";
        let mut shells = 0;
        for name in ["sh", "bash", "zsh", "fish"] {
            let there = ["/bin", "/usr/bin"].map(|bin| Path::new(bin).join(name));
            let Some(shell) = there.into_iter().find(|shell| shell.exists()) else {
                continue;
            };
            shells += 1;
            for (kind, answers, meanwhile, says) in [
                ("vfat", Some("echo /mnt/a"), "", still),
                ("vfat", Some("echo '[SWAP]'"), "", still),
                // The device itself is not, but something on it.
                ("vfat", Some("echo; echo '/mnt/a b'; echo"), "", still),
                ("vfat", Some("echo"), "", checked),
                ("vfat", Some("echo; echo; echo"), "", more),
                ("vfat", Some("echo"), "yes", still),
                ("vfat", Some("exit 32"), "", ""),
                ("vfat", Some("echo; exit 1"), "", ""),
                // Only the first time, of two.
                ("vfat", Some("[ \"$2\" = PATH ] && exit 1; echo"), "", more),
                ("vfat", None, "", ""),
                // The name of another drive.
                ("xfs", Some("echo"), "", other),
                ("exfat", Some("echo"), "", other),
                ("", Some("echo"), "", other),
                ("vfat vfat", Some("echo"), "", other),
                ("xfs", Some("echo /mnt/a"), "", still),
            ] {
                match answers {
                    Some(answers) => {
                        std::fs::write(&answer, answers).unwrap();
                        tool("lsblk", LSBLK);
                        tool("blkid", &format!("echo '{kind}'"));
                    }
                    None => std::fs::remove_file(dir.path().join("lsblk")).unwrap(),
                }
                let ran = std::process::Command::new(&shell)
                    .args(["-c", &lines[0]])
                    .env("PATH", dir.path())
                    .env("HOME", dir.path())
                    .env("ANSWER", &answer)
                    .env("MEANWHILE", meanwhile)
                    .output()
                    .unwrap();
                let said = String::from_utf8_lossy(&ran.stdout);
                assert_eq!(said, says, "{name} {kind} {answers:?} {meanwhile}");
            }
        }
        assert!(shells > 0);
        std::fs::remove_file(dir.path().join("blkid")).unwrap();
        std::fs::write(&answer, "echo").unwrap();
        tool("lsblk", LSBLK);
        let ran = std::process::Command::new(shell)
            .args(["-c", &lines[0]])
            .env("PATH", dir.path())
            .env("ANSWER", &answer)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&ran.stdout), other, "no blkid");
    }

    /// The line bound to a UUID, with stand-ins as above: it checks the drive with that
    /// UUID, and refuses another one that has its name now, whatever it answers.
    #[test]
    fn the_line_bound_to_a_uuid_checks_only_that_drive() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let tool = |name: &str, script: &str| {
            let tool = dir.path().join(name);
            std::fs::write(&tool, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let shell = ["/bin/sh", "/usr/bin/sh"].map(Path::new);
        let shell = shell.into_iter().find(|sh| sh.exists()).unwrap();
        std::os::unix::fs::symlink(shell, dir.path().join("sh")).unwrap();
        tool("sudo", "exec \"$@\"");
        tool("fsck.vfat", "echo \"ran $*\"");
        tool("fsck.exfat", "echo \"ran $*\"");
        // (`blkid -p -o value -s WHAT device`.)
        tool(
            "blkid",
            "[ \"$5\" = TYPE ] && echo \"$KIND\"; [ \"$5\" = UUID ] && echo \"$UUID\"; :",
        );
        tool(
            "lsblk",
            "[ \"$2\" = PATH ] && { echo /dev/x; [ -z \"$PARTS\" ] || echo /dev/x1; exit; }\n\
             echo \"$MOUNTED\"",
        );
        let (still, checked) = ("Still mounted: unmount it first\n", "ran -a -w /dev/sdb1\n");
        let another = "This is not it: another drive has its name now\n";
        let below = "This is not it: lsblk shows others below it\n";
        let other_kind = "This is not a vfat drive\n";
        let bound = DriveCheck::for_tests_with_uuid("vfat", "/dev/sdb1", "12AB-34CD");
        let [bound] = &bound.commands()[..] else {
            panic!("{bound:?}");
        };
        let unbound = &DriveCheck::for_tests("/dev/sdb1").commands()[0];
        let mut shells = 0;
        for name in ["sh", "bash", "zsh", "fish"] {
            let there = ["/bin", "/usr/bin"].map(|bin| Path::new(bin).join(name));
            let Some(shell) = there.into_iter().find(|shell| shell.exists()) else {
                continue;
            };
            shells += 1;
            for (kind, uuid, parts, mounted, says, says_unbound) in [
                ("vfat", "12AB-34CD", "", "", checked, checked),
                // Another stick that has the name now.
                ("vfat", "9999-0000", "", "", another, checked),
                ("vfat", "12ab-34cd", "", "", another, checked),
                ("vfat", "12AB-34CD0", "", "", another, checked),
                ("vfat", "", "", "", another, checked),
                ("vfat", "9999-0000", "", "/mnt/a", still, still),
                ("vfat", "12AB-34CD", "", "/mnt/a", still, still),
                ("vfat", "12AB-34CD", "yes", "", below, below),
                ("exfat", "12AB-34CD", "", "", other_kind, other_kind),
                ("", "12AB-34CD", "", "", other_kind, other_kind),
            ] {
                for (line, says) in [(bound, says), (unbound, says_unbound)] {
                    let ran = std::process::Command::new(&shell)
                        .args(["-c", line])
                        .env("PATH", dir.path())
                        .env("HOME", dir.path())
                        .env("KIND", kind)
                        .env("UUID", uuid)
                        .env("PARTS", parts)
                        .env("MOUNTED", mounted)
                        .output()
                        .unwrap();
                    let said = String::from_utf8_lossy(&ran.stdout);
                    assert_eq!(said, says, "{name} {kind} {uuid} {parts} {mounted}: {line}");
                }
            }
        }
        assert!(shells > 0);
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
                [guarded(
                    "ext[234]",
                    "e2fsck -f",
                    "an ext2, ext3 or ext4",
                    "/dev/…"
                )],
                "{kind}"
            );
            assert!(matches!(asked("/etc/a", &lines, &bare).kind, Kind::Own(_)));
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
        assert_eq!(check.commands()[0], fat("/dev/…"));
    }

    #[test]
    fn a_drive_that_was_not_seen_is_not_named() {
        let stick = [line(30, 20, "/mnt/a", "vfat", "/dev/sdb1")];
        let check = check("/mnt/a/x", &stick).of_one_not_seen();
        assert_eq!(check.commands()[0], fat("/dev/…"));
    }
}
