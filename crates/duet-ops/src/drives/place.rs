// SPDX-License-Identifier: MIT
//! Which mount a path leads to when the drive there does not answer: a FUSE
//! driver that died, `ntfs3` after an error. The kernel knows it without asking.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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

/// What of the place `at` is on takes no changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReadOnly {
    /// The mount: somebody wanted it so.
    pub(super) mount: bool,
    /// The drive, in all its places. The kernel does that to one that failed, too.
    pub(super) drive: bool,
}

/// Below these, and at them, is the system. (Atomic systems have `/mnt` in
/// `/var`.)
const SYSTEM: [&str; 10] = [
    "/home", "/root", "/usr", "/var", "/boot", "/efi", "/opt", "/srv", "/nix", "/etc",
];
/// What is at these is the system's too; what is mounted below them need not be
/// (`/run/media`).
const SYSTEM_ITSELF: [&str; 2] = ["/run", "/tmp"];
const NOT_SYSTEM: [&str; 2] = ["/var/mnt", "/var/media"];
/// Here only the folders of the users are: what is mounted in one of those is
/// somebody's stick or cloud folder.
const HOMES: [&str; 2] = ["/home", "/var/home"];

/// Where the links in the path of the user's folder lead. It can be on a drive of
/// another computer that does not answer: so a thread of its own looks.
static HOME: Leads = Leads::new();

/// How long the user's folder is waited for ([`known_home`]).
const ANSWERS_WITHIN: Duration = Duration::from_secs(2);

struct Leads {
    to: Mutex<Looked>,
    answered: Condvar,
}

/// After so many looks in a row that found nothing at `HOME`, it names no folder
/// ([`known_home`]). It is still looked for: it can be mounted later.
const MISSING_AFTER: u32 = 3;

enum Looked {
    /// Not yet, or in vain: it may not be mounted yet. `missing`: so many looks in a
    /// row found nothing there.
    Not {
        missing: u32,
    },
    Since {
        asked: Instant,
        missing: u32,
    },
    To(PathBuf),
}

impl Leads {
    const fn new() -> Leads {
        Leads {
            to: Mutex::new(Looked::Not { missing: 0 }),
            answered: Condvar::new(),
        }
    }

    fn to(&self) -> MutexGuard<'_, Looked> {
        self.to.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Has a thread `look` where `at` leads, unless that is known or one is at it.
    /// Does not wait.
    fn ask(
        &'static self,
        at: &Path,
        look: impl FnOnce(&Path) -> std::io::Result<PathBuf> + Send + 'static,
    ) {
        let mut to = self.to();
        let Looked::Not { missing } = *to else {
            return;
        };
        let at = at.to_path_buf();
        let looks = move || {
            *self.to() = match look(&at) {
                Ok(real) => Looked::To(real),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Looked::Not {
                    missing: missing.saturating_add(1),
                },
                Err(_) => Looked::Not { missing: 0 },
            };
            self.answered.notify_all();
        };
        // (It has to wait for `to`.)
        if std::thread::Builder::new()
            .name("home".into())
            .spawn(looks)
            .is_ok()
        {
            *to = Looked::Since {
                asked: Instant::now(),
                missing,
            };
        }
    }

    /// `None` if it is not known, after `within` from when it was asked.
    fn answer(&self, within: Duration) -> Option<PathBuf> {
        let mut to = self.to();
        loop {
            let left = match &*to {
                Looked::Not { .. } => return None,
                Looked::To(real) => return Some(real.clone()),
                Looked::Since { asked, .. } => within.checked_sub(asked.elapsed())?,
            };
            let woken = self.answered.wait_timeout(to, left);
            to = woken.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Where it leads, or that it names no folder: [`answer`](Self::answer), and
    /// `Some(None)` once [`MISSING_AFTER`] looks in a row found nothing there.
    fn known(&self, within: Duration) -> Option<Option<PathBuf>> {
        if let Some(real) = self.answer(within) {
            return Some(Some(real));
        }
        let missing = match &*self.to() {
            Looked::Not { missing } | Looked::Since { missing, .. } => *missing,
            Looked::To(real) => return Some(Some(real.clone())),
        };
        (missing >= MISSING_AFTER).then_some(None)
    }
}

/// The folder of the user as `HOME` says it; where that leads is being looked for
/// then. Does not wait.
pub(super) fn look_for_home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    HOME.ask(&home, |home| std::fs::canonicalize(home));
    Some(home)
}

/// The folder of the user, without links once that is known. Does not wait.
pub(super) fn home() -> Option<PathBuf> {
    let home = look_for_home()?;
    Some(HOME.answer(Duration::ZERO).unwrap_or(home))
}

/// The folder of the user, without links, or that there is none; `None` if it cannot
/// be told now. Waits for it, but not for long.
pub(super) fn known_home() -> Option<Option<PathBuf>> {
    match look_for_home() {
        Some(_) => HOME.known(ANSWERS_WITHIN),
        None => Some(None),
    }
}

/// Whether `at` is on a drive of this computer that the system runs from or that has
/// the user's own files, by [`known_home`]. One that can be it is taken for it.
pub(super) fn is_on_own_disk(at: &Path, home: Option<Option<PathBuf>>) -> bool {
    home.is_none_or(|home| is_the_systems(at, home.as_deref())) && !is_remote(at)
}

/// Whether the system runs from the drive `at` is on, or the user's own files are on
/// it (`home`, without links), by any of the places it is mounted at.
pub(super) fn is_the_systems(at: &Path, home: Option<&Path>) -> bool {
    let on = open(at).ok().and_then(|there| entry_of(&there));
    let table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    let table = mountinfo::parse_mountinfo(&table);
    on.is_some_and(|on| holds_the_system(&table, &on, home, &|| is_removable_mount(&on)))
}

/// The same of the mount `on`, by the table and `is_removable`, which says whether its
/// drive can be taken out: one that is mounted only somewhere below a folder of the
/// system (`/srv/stick`, `/opt/games`, `/var/lib/x`) is the system's if it can't. A
/// stick there is unmounted for a check like any other, and restarting never checks
/// it. Asked only for that.
pub(super) fn holds_the_system(
    table: &[MountEntry],
    on: &MountEntry,
    home: Option<&Path>,
    is_removable: &dyn Fn() -> bool,
) -> bool {
    // (The mounts of one btrfs have a device number each.)
    let is_it = |other: &MountEntry| {
        (other.dev_major, other.dev_minor) == (on.dev_major, on.dev_minor)
            || (on.fs_type == "btrfs" && other.fs_type == "btrfs" && other.source == on.source)
    };
    let holds = |place: &Path| {
        let mut above = place.ancestors();
        above
            .find_map(|at| mounted_at(table, at))
            .is_some_and(is_it)
    };
    let is_system = |at: &Path| {
        let below = |parts: &[&str]| parts.iter().any(|part| at.starts_with(part));
        let is_users = home.is_some_and(|home| at.starts_with(home));
        let is_in_a_home = HOMES.iter().any(|homes| {
            let below = at.strip_prefix(homes);
            below.is_ok_and(|below| below.components().count() > 1)
        });
        below(&SYSTEM) && !below(&NOT_SYSTEM) && !is_users && !is_in_a_home
    };
    holds(Path::new("/"))
        || home.is_some_and(holds)
        || SYSTEM
            .iter()
            .chain(&SYSTEM_ITSELF)
            .any(|part| holds(Path::new(part)))
        || ((table.iter()).any(|entry| is_it(entry) && is_system(&entry.mount_point))
            && !is_removable())
}

/// Whether the drive `at` is on can be taken out, as far as the kernel says. (A disk
/// in a USB case does not call itself removable, nor does a card in a built-in reader.
/// Of a disk in a bay for changing them, SATA or NVMe, it says nothing.)
pub(super) fn is_removable(at: &Path) -> bool {
    is_removable_at(at, 0)
}

/// Whether the drive of an image's file can be taken out, `depth` images deep.
type Holds = dyn Fn(&Path, u32) -> bool;

/// The same of the drive of the mount `on`, from what the kernel says alone: no other
/// drive is asked, so it never waits for one ([`super::DriveCheck::of`]). An image is
/// taken for not removable: its file can be on a share that does not answer.
pub(super) fn is_removable_mount(on: &MountEntry) -> bool {
    is_removable_of(on, 0, None)
}

fn is_removable_at(at: &Path, depth: u32) -> bool {
    let on = open(at).ok().and_then(|there| entry_of(&there));
    let images: &Holds = &is_removable_at;
    on.is_some_and(|on| is_removable_of(&on, depth, Some(images)))
}

/// `images`: how to tell it of the file of an image; `None`: an image isn't.
fn is_removable_of(on: &MountEntry, depth: u32, images: Option<&Holds>) -> bool {
    let sys = Path::new("/sys/dev/block");
    let of = |major, minor| is_removable_in(sys.join(format!("{major}:{minor}")), depth, images);
    // A btrfs has no device in that table but the one it was mounted from. (Only a
    // device: `server:/export` would be a path from the current folder, on any drive.)
    let source = Path::new(&on.source);
    let is_plain = |part| matches!(part, Component::RootDir | Component::Normal(_));
    let is_a_device = source.starts_with("/dev") && source.components().all(is_plain);
    let source = is_a_device
        .then(|| std::fs::metadata(source))
        .and_then(Result::ok);
    let source = source.map(|meta| {
        use std::os::unix::fs::MetadataExt;
        meta.rdev()
    });
    of(on.dev_major, on.dev_minor)
        || source.is_some_and(|dev| dev != 0 && of(libc::major(dev), libc::minor(dev)))
}

/// `device`: its folder in `/sys`, or a link to that. A partition is in its disk's; an
/// encrypted one names what it is made of, and an image the file it is; `holds` says
/// whether that one's drive can be taken out (`None`: an image is not looked into, and
/// isn't).
fn is_removable_in(device: PathBuf, depth: u32, holds: Option<&Holds>) -> bool {
    if depth > 8 {
        return false;
    }
    let Ok(device) = device.canonicalize() else {
        return false;
    };
    let says_so = |folder: &Path| {
        let said = std::fs::read_to_string(folder.join("removable"));
        said.is_ok_and(|said| said.trim() == "1")
    };
    let is_on_usb = device.components().any(|part| {
        let part = part.as_os_str().to_string_lossy();
        let number = part.strip_prefix("usb");
        number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    });
    // The part of a disk, and the disk.
    let both = || device.ancestors().take(2);
    // One that is soldered in calls itself "MMC", a card "SD".
    let in_a_reader = device
        .components()
        .any(|part| part.as_os_str() == "mmc_host");
    let is_card = |folder: &Path| {
        let kind = std::fs::read_to_string(folder.join("device/type"));
        kind.is_ok_and(|kind| kind.trim() != "MMC")
    };
    if is_on_usb || both().any(says_so) || in_a_reader && both().any(is_card) {
        return true;
    }
    if let Some(image) = both().find_map(|at| std::fs::read(at.join("loop/backing_file")).ok()) {
        let Some(holds) = holds else {
            return false;
        };
        use std::os::unix::ffi::OsStrExt;
        let image = Path::new(std::ffi::OsStr::from_bytes(image.trim_ascii_end()));
        // (One that can't be found any more says nothing.)
        return !image.exists() || holds(image, depth + 1);
    }
    let parts = std::fs::read_dir(device.join("slaves"));
    let mut parts = parts.into_iter().flatten().flatten();
    parts.any(|part| is_removable_in(part.path(), depth + 1, holds))
}

/// Filesystems of other computers. (Not told by the lack of a block device: ZFS and
/// btrfs have none either.)
const REMOTE: [&str; 17] = [
    "9p",
    "afs",
    "ceph",
    "cifs",
    "coda",
    "davfs",
    "fuse.curlftpfs",
    "fuse.davfs2",
    "fuse.glusterfs",
    "fuse.gvfsd-fuse",
    "fuse.rclone",
    "fuse.s3fs",
    "fuse.sshfs",
    "nfs",
    "nfs4",
    "smb3",
    "smbfs",
];

pub(super) fn is_remote(at: &Path) -> bool {
    let on = open(at).ok().and_then(|there| entry_of(&there));
    on.is_some_and(|on| is_another_computers(&on))
}

fn is_another_computers(on: &MountEntry) -> bool {
    REMOTE.contains(&on.fs_type.as_str())
}

pub(super) fn read_only(at: &VPath) -> Option<ReadOnly> {
    let there = open(&local_path(at).ok()?).ok()?;
    Some(ReadOnly::of(&entry_of(&there)?))
}

impl ReadOnly {
    fn of(entry: &MountEntry) -> ReadOnly {
        let has = |options: &str| options.split(',').any(|option| option == "ro");
        let mut options = entry.super_options.split(',');
        let emergency = options.any(|option| option == "emergency_ro");
        ReadOnly {
            mount: has(&entry.mount_options),
            // (ext4 says the second one since Linux 6.15.)
            drive: has(&entry.super_options) || emergency,
        }
    }
}

/// From what the kernel says about a descriptor, and its table of mounts.
fn in_the_table(there: &File) -> Option<Mount> {
    by_entry(&entry_of(there)?)
}

fn entry_of(there: &File) -> Option<MountEntry> {
    let info = format!("/proc/self/fdinfo/{}", there.as_raw_fd());
    let info = std::fs::read_to_string(info).ok()?;
    let id = info.lines().find_map(|line| line.strip_prefix("mnt_id:"))?;
    let id: u32 = id.trim().parse().ok()?;
    let table = std::fs::read("/proc/self/mountinfo").ok()?;
    let table = mountinfo::parse_mountinfo(&table);
    table.into_iter().find(|entry| entry.mount_id == id)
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
    fn a_stick_is_removable_also_if_it_is_encrypted() {
        let sys = tempfile::tempdir().unwrap();
        let device = |at: &str, removable: &str| {
            let at = sys.path().join("devices").join(at);
            std::fs::create_dir_all(at.join("slaves")).unwrap();
            std::fs::create_dir_all(at.join("part1")).unwrap();
            std::fs::write(at.join("removable"), removable).unwrap();
            at
        };
        let inside = device("pci0/ata1/block/sda", "0\n");
        let card = device("pci0/reader/block/sdb", "1\n");
        let case = device("pci0/usb3/3-1/block/sdc", "0\n");
        let [on_disk, on_card] = ["dm-0", "dm-1"].map(|n| device(&format!("virtual/{n}"), "0\n"));
        for (from, to) in [(&on_disk, &inside), (&on_card, &card)] {
            std::os::unix::fs::symlink(to.join("part1"), from.join("slaves/part1")).unwrap();
        }
        // In a built-in reader, and soldered in.
        let [sd, emmc] = [("mmc0", "SD\n"), ("mmc1", "MMC\n")].map(|(host, kind)| {
            let at = device(&format!("pci0/mmc_host/{host}/{host}:1/block/blk"), "0\n");
            std::fs::create_dir(at.join("device")).unwrap();
            std::fs::write(at.join("device/type"), kind).unwrap();
            at
        });
        let on_sd = device("virtual/dm-2", "0\n");
        std::os::unix::fs::symlink(sd.join("part1"), on_sd.join("slaves/part1")).unwrap();
        // Images: on the card, on the disk, and one whose file is gone.
        let images = ["card.img", "disk.img", "gone.img"].map(|name| {
            let at = device(&format!("virtual/{name}"), "0\n");
            let file = sys.path().join(name);
            if name != "gone.img" {
                std::fs::write(&file, b"").unwrap();
            }
            std::fs::create_dir(at.join("loop")).unwrap();
            std::fs::write(
                at.join("loop/backing_file"),
                format!("{}\n", file.display()),
            )
            .unwrap();
            at
        });
        let holds: &Holds = &|file, _| file.ends_with("card.img");
        for (at, expected) in [
            (&sd, true),
            (&sd.join("part1"), true),
            (&emmc, false),
            (&emmc.join("part1"), false),
            (&on_sd, true),
            (&images[0], true),
            (&images[0].join("part1"), true),
            (&images[1], false),
            (&images[2], true),
            (&inside, false),
            (&inside.join("part1"), false),
            (&card, true),
            (&card.join("part1"), true),
            (&case.join("part1"), true),
            (&on_disk, false),
            (&on_card, true),
            (&sys.path().join("none"), false),
        ] {
            assert_eq!(
                is_removable_in(at.clone(), 0, Some(holds)),
                expected,
                "{at:?}"
            );
            // Where nothing may wait, an image is not looked into.
            let is_image = at.starts_with(sys.path().join("devices/virtual"))
                && at.to_string_lossy().contains(".img");
            let unasked = is_removable_in(at.clone(), 0, None);
            assert_eq!(unasked, expected && !is_image, "{at:?}");
        }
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
    fn a_mount_made_read_only_is_told_from_a_drive_that_was() {
        let table = b"20 1 8:1 / /made rw - ext4 a rw\n\
            21 1 8:2 / /asked ro,noatime - vfat b ro\n\
            22 1 8:1 / /bind nosuid,ro - vfat a rw\n\
            23 1 8:3 / /failed rw,nosuid - vfat c ro,errors=remount-ro\n\
            24 1 8:4 / /shut ro - ext4 d rw,emergency_ro\n";
        let table = mountinfo::parse_mountinfo(table);
        let read_only = |i: usize| {
            let is = ReadOnly::of(&table[i]);
            (is.mount, is.drive)
        };
        assert_eq!(
            [0, 1, 2, 3, 4].map(read_only),
            [
                (false, false),
                (true, true),
                (true, false),
                (false, true),
                (true, true)
            ]
        );
        assert!(super::read_only(&path(Path::new("/proc/self"))).is_some());
    }

    /// By its device, not by the place it was looked at.
    #[test]
    fn a_drive_of_the_system_is_one_wherever_it_is_mounted() {
        let table = b"20 1 0:30 /@ / rw - btrfs /dev/mapper/root rw\n\
            21 20 0:31 /@log /var/log rw - btrfs /dev/mapper/root rw\n\
            22 20 8:2 / /data rw - ext4 /dev/sda2 rw\n\
            23 20 8:2 /share /mnt/share rw - ext4 /dev/sda2 rw\n\
            24 22 8:17 / /data/me/stick rw - vfat /dev/sdb1 rw\n\
            25 20 8:33 / /mnt/two rw - ext4 /dev/sdc1 rw\n\
            26 20 8:33 / /mnt/three rw - ext4 /dev/sdc1 rw\n\
            27 20 8:49 / /opt/games rw - ext4 /dev/sdd1 rw\n\
            28 20 0:40 / /mnt/btrfs rw - btrfs /dev/sde1 rw\n\
            29 20 8:65 / /var/mnt/usb rw - vfat /dev/sdf1 rw\n\
            30 20 0:31 /@log /mnt/log rw - btrfs /dev/mapper/root rw\n\
            31 20 8:81 / /home/other/x rw - ext4 /dev/sdg1 rw\n\
            37 20 8:129 / /home/other rw - ext4 /dev/sdj1 rw\n\
            38 20 0:60 / /var/home/me/vault rw - fuse.gocryptfs v rw\n\
            32 20 0:50 / /run rw - tmpfs run rw\n\
            33 32 8:97 / /run/media/me/usb rw - vfat /dev/sdh1 rw\n\
            34 20 0:51 / /tmp rw - tmpfs tmp rw\n\
            35 34 0:52 / /tmp/x rw - tmpfs x rw\n\
            36 20 8:113 / /root rw - ext4 /dev/sdi1 rw\n";
        let table = mountinfo::parse_mountinfo(table);
        let of = |at: &str, home: Option<&str>| {
            let on = mounted_at(&table, Path::new(at)).expect(at);
            holds_the_system(&table, on, home.map(Path::new), &|| false)
        };
        for (at, expected) in [
            ("/", true),
            ("/var/log", true),
            ("/mnt/log", true),
            ("/data", true),
            // The drive of the home folder, somewhere else.
            ("/mnt/share", true),
            ("/data/me/stick", false),
            ("/mnt/two", false),
            ("/opt/games", true),
            ("/mnt/btrfs", false),
            ("/var/mnt/usb", false),
            ("/home/other/x", false),
            ("/home/other", true),
            ("/var/home/me/vault", false),
            ("/run", true),
            ("/run/media/me/usb", false),
            ("/tmp", true),
            ("/tmp/x", false),
            ("/root", true),
        ] {
            assert_eq!(of(at, Some("/data/me")), expected, "{at}");
        }
        assert!(!of("/mnt/share", None));
        assert!(!of("/home/other/x", Some("/home/other")));
    }

    #[test]
    fn a_home_folder_on_a_server_is_not_on_this_computers_disk() {
        for (home, is_remote) in [
            ("0:50 / /home rw - nfs4 nas:/home rw", true),
            ("0:51 / /home rw - cifs //nas/home rw", true),
            ("0:52 / /home rw - fuse.sshfs u@h: rw", true),
            ("0:53 /@home /home rw - btrfs /dev/sda1 rw", false),
            ("0:54 / /home rw - zfs tank/home rw", false),
            ("8:2 / /home rw - fuseblk /dev/sda2 rw", false),
        ] {
            let table = format!("20 1 8:1 / / rw - ext4 a rw\n21 20 {home}\n");
            let table = mountinfo::parse_mountinfo(table.as_bytes());
            let on = mounted_at(&table, Path::new("/home")).unwrap();
            assert_eq!(is_another_computers(on), is_remote, "{home}");
            // (It cannot be unmounted all the same.)
            assert!(holds_the_system(
                &table,
                on,
                Some(Path::new("/home/me")),
                &|| true
            ));
        }
    }

    /// One mounted below a folder of the system is the system's only if it can't be
    /// taken out: restarting the computer never checks a stick in `/srv/stick`. At such
    /// a folder itself it is all the same.
    #[test]
    fn a_stick_below_a_folder_of_the_system_is_not_the_systems() {
        let table = b"20 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
            21 20 8:17 / /srv/stick rw - vfat /dev/sdb1 rw\n\
            22 20 8:33 / /opt/games rw - ext4 /dev/sdc1 rw\n\
            23 20 8:49 / /var/lib/x rw - ext4 /dev/sdd1 rw\n\
            24 20 8:65 / /srv rw - ext4 /dev/sde1 rw\n\
            25 20 8:65 /sub /mnt/sub rw - ext4 /dev/sde1 rw\n\
            26 20 8:81 / /data rw - ext4 /dev/sdf1 rw\n";
        let table = mountinfo::parse_mountinfo(table);
        let asked = std::cell::Cell::new(0);
        for (at, home, fixed, removable) in [
            ("/srv/stick", None, true, false),
            ("/opt/games", None, true, false),
            ("/var/lib/x", None, true, false),
            ("/srv", None, true, true),
            ("/mnt/sub", None, true, true),
            ("/", None, true, true),
            ("/data", Some("/data/me"), true, true),
            ("/data", None, false, false),
        ] {
            for (is_removable, expected) in [(false, fixed), (true, removable)] {
                let on = mounted_at(&table, Path::new(at)).expect(at);
                let ask = || {
                    asked.set(asked.get() + 1);
                    is_removable
                };
                let holds = holds_the_system(&table, on, home.map(Path::new), &ask);
                assert_eq!(holds, expected, "{at} {is_removable}");
            }
        }
        // Only where it decides.
        assert_eq!(asked.get(), 6);
    }

    #[test]
    fn the_drive_of_the_home_folder_is_the_systems() {
        assert!(is_the_systems(
            Path::new("/proc/sys"),
            Some(Path::new("/proc"))
        ));
        assert!(is_the_systems(Path::new("/"), None));
        assert!(!is_the_systems(Path::new("/proc"), None));
    }

    /// Longer than any test: for a look that answers.
    const LONG: Duration = Duration::from_secs(3600);

    #[test]
    fn the_links_to_the_home_folder_are_followed_once_it_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap().join("real");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let home: &'static Leads = Box::leak(Box::new(Leads::new()));
        assert_eq!(home.answer(LONG), None);
        // Not mounted yet: that is not the last word.
        home.ask(&link, |at| std::fs::canonicalize(at));
        assert_eq!(home.answer(LONG), None);
        std::fs::create_dir(&real).unwrap();
        home.ask(&link, |at| std::fs::canonicalize(at));
        assert_eq!(home.answer(LONG).as_ref(), Some(&real));
        // Known now.
        home.ask(&link, |_| panic!("asked again"));
        assert_eq!(home.answer(Duration::ZERO), Some(real));
    }

    /// `HOME` names a folder that isn't there, and doesn't come: after a few looks that
    /// is the answer, and the drives are not taken for those of the user's folder.
    #[test]
    fn a_home_folder_that_is_never_there_is_none_after_a_few_looks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap().join("real");
        let home: &'static Leads = Box::leak(Box::new(Leads::new()));
        let look = |at: &Path| std::fs::canonicalize(at);
        for _ in 1..MISSING_AFTER {
            home.ask(&real, look);
            assert_eq!(home.known(LONG), None);
        }
        home.ask(&real, look);
        assert_eq!(home.known(LONG), Some(None));
        // Another error is no answer, and starts again.
        home.ask(&real, |_| Err(std::io::Error::from_raw_os_error(libc::EIO)));
        assert_eq!(home.known(LONG), None);
        // It is still looked for.
        std::fs::create_dir(&real).unwrap();
        home.ask(&real, look);
        assert_eq!(home.known(LONG), Some(Some(real)));
    }

    #[test]
    fn a_home_folder_that_does_not_answer_holds_up_nothing() {
        let (answers, answer) = std::sync::mpsc::channel();
        let home: &'static Leads = Box::leak(Box::new(Leads::new()));
        home.ask(Path::new("/home/me"), move |_| {
            Ok(answer.recv().expect("it answers in the end"))
        });
        assert_eq!(home.answer(Duration::ZERO), None);
        home.ask(Path::new("/home/me"), |_| panic!("one is at it"));
        assert_eq!(home.answer(Duration::from_millis(1)), None);
        answers.send(PathBuf::from("/real")).unwrap();
        assert_eq!(home.answer(LONG), Some(PathBuf::from("/real")));
    }

    /// (`/proc` is a mount of its own.)
    #[test]
    fn a_drive_can_be_the_systems_until_the_home_folder_is_known() {
        let at = Path::new("/proc");
        assert!(is_on_own_disk(at, None));
        assert!(!is_on_own_disk(at, Some(None)));
        assert!(!is_on_own_disk(at, Some(Some("/".into()))));
        assert!(is_on_own_disk(at, Some(Some("/proc".into()))));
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
