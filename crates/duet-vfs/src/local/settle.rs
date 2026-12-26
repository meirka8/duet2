// SPDX-License-Identifier: MIT
//! Whether an `fsync` that reported success can be believed.
//!
//! # Why it is a question
//!
//! `fsync(2)` reports a failure once. Two threads that rename files into
//! folders of one filesystem share its journal's transaction; when the
//! device goes away while that transaction is being committed, the thread
//! waiting for the commit gets `EIO`, and the filesystem gives up its
//! journal. The other thread's `fsync` of *its* folder, issued a moment
//! later, finds its transaction neither running nor committing, takes it
//! for committed, and returns 0 (`jbd2_complete_transaction`; seen on Linux
//! 6.6, 6.12 and 6.18, and in CI as one lost file per run: the move
//! removed the source on the strength of that 0). XFS answers 0 for a
//! clean folder after it has shut down, and `syncfs` on `btrfs` answers 0
//! once it went read-only.
//!
//! What cannot be missed is the state that is left: a filesystem that
//! failed to commit accepts no change from then on, until it is mounted
//! again. So after the flushes reported success, [`confirm`] asks for a
//! change. If one is still accepted, no commit had failed before it, and
//! so none that the flushes were answered from.
//!
//! The change is an unnamed file (`O_TMPFILE`), created and dropped at
//! once: it needs what creating the copy needed, starts a journal
//! transaction, reports the journal's state, leaves nothing behind even if
//! the process dies, and is not flushed -- microseconds, not a disk wait.
//!
//! # Filesystems without a journal
//!
//! FAT, exFAT and others have no such state (and no `O_TMPFILE`): after a
//! failed `fsync` the next one simply succeeds. There [`confirm`] reads the
//! start of the file back from the device, past the page cache
//! (`O_DIRECT`). A drive that was unplugged stays unplugged, so one that
//! still answers after the flushes was there during them.
//!
//! `ext2`, and `ext4` made without a journal, take the unnamed file whether
//! or not their device is still there, and have the magic number of the
//! ones with a journal: on all of them the file is read back as well, and
//! where only names were flushed a block is written to the unnamed file and
//! through to the device.
//!
//! A full filesystem has no room for the unnamed file. There the file is
//! read back too; one that has shut down refuses that with an I/O error.
//! So it is where the folder may not be written to.
//!
//! # What this does not show
//!
//! - On a filesystem without a journal: a device that fails one write,
//!   tells another thread, and works again. And, for want of a block to
//!   read, that the device is still there after moving an empty file or a
//!   link; on those without `O_TMPFILE`, or that are full, or a folder.
//! - On a filesystem that answers from a cache of its own even for
//!   `O_DIRECT` (FUSE, so `ntfs-3g`; the network ones): anything beyond
//!   what `fsync` reported.
//! - A device that acknowledges writes and does not keep them.

use std::path::Path;

use duet_types::{ErrorKind, Result, VPath, VfsError};
use rustix::fd::OwnedFd;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use super::beneath::Loc;
use super::pathutil::rustix_err;

/// Whether, on this filesystem, a directory entry is a name and an inode
/// number and nothing else, so that a file flushed before its rename needs
/// only the folder flushed after. The filesystems `local::probe` knows.
pub(super) fn entry_is_only_a_name(f_type: i64) -> bool {
    !matches!(
        super::probe::magic_to_kind(f_type),
        super::probe::FsKind::Other(_)
    )
}

/// What an entry's inode number means to the job guard
/// ([`duet_types::numbers_on`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Numbering {
    /// It is the entry's own.
    Own,
    /// The kernel gives it one when it loads it, and another one when it
    /// loads it again after dropping it from its cache.
    Lent {
        /// A folder keeps its time of birth. exFAT sets it anew whenever an
        /// entry is renamed in the folder (Linux 6.6 to 6.18).
        birth_stays: bool,
    },
}

pub(super) fn numbers(f_type: i64) -> Numbering {
    match duet_types::numbers_on(f_type) {
        duet_types::Numbers::Lent => Numbering::Lent {
            birth_stays: f_type != EXFAT,
        },
        // A FUSE drive's are compared as if they were kept: that can refuse
        // a folder that is the right one, and accepts no wrong one.
        duet_types::Numbers::Kept | duet_types::Numbers::Unsure => Numbering::Own,
    }
}

/// `EXT4_SUPER_MAGIC`, and that of ext2 and ext3.
const EXT: i64 = 0xef53;

/// `EXFAT_SUPER_MAGIC`.
const EXFAT: i64 = 0x2011_BAB0;

/// Whether this is one of the filesystems on which a folder's `fsync` is
/// known to put on the drive everything that was changed in it: the names,
/// and the folders and symlinks made there. Their code says so, and
/// `data_safety::privileged` pulls the drive right after it.
///
/// Only those are listed. Anywhere else, also on a filesystem nobody has
/// thought of here, a folder is flushed with `syncfs` first. What an `fsync`
/// alone was seen to leave out, returning 0:
///
/// - FAT: changed entries. After a rename the old name is still on the drive
///   and part of the new one missing whenever the two are not in the same
///   sector. A copy just given its final name was then on the drive only
///   under its scratch name, which recovery is entitled to delete.
/// - NTFS with the kernel's `ntfs3`: every symlink, and now and then a new
///   folder.
fn a_folders_fsync_is_enough(f_type: i64) -> bool {
    // exFAT's writes the whole drive. It has no symlinks.
    entry_is_only_a_name(f_type) || f_type == EXFAT
}

/// Whether a symlink on this filesystem (`st_dev`) needs `syncfs` after the
/// flush of the folder it is in ([`flush`]), which has been made: without a
/// journal (`ext2`, and `ext4` made so) that writes the link's name and not
/// the link, which cannot be opened to be flushed itself. With a journal both
/// are one commit -- unless it was a "fast" one, which leaves out what it does
/// not know of. None counted since the drive was mounted: then that was none.
pub(super) fn a_link_needs_syncfs(f_type: i64, dev: u64) -> bool {
    let proc = Path::new("/proc/fs");
    f_type == EXT
        && !block_device(dev).is_some_and(|name| {
            has_a_journal(proc, &name)
                && std::fs::read_to_string(proc.join("ext4").join(&name).join("fc_info"))
                    .is_ok_and(|info| info.lines().any(|line| line.trim() == "0 commits"))
        })
}

/// See [`crate::FileSystem::journal_is_certain`]. Only the filesystems that
/// were looked at, with the drive cut off while they were written to.
pub(super) fn journal_is_certain(f_type: i64, dev: u64) -> bool {
    use super::probe::FsKind;
    match super::probe::magic_to_kind(f_type) {
        FsKind::Xfs | FsKind::Btrfs | FsKind::F2fs => true,
        // Nothing of it is anywhere that could be out of date.
        FsKind::Tmpfs => true,
        FsKind::Ext => {
            block_device(dev).is_some_and(|name| has_a_journal(Path::new("/proc/fs"), &name))
        }
        FsKind::Other(_) => false,
    }
}

/// Whether the mounted `ext2`, `ext3` or `ext4` on the block device of these
/// numbers has a journal. Looks only at what the kernel lists.
pub fn ext_has_a_journal(major: u32, minor: u32) -> bool {
    super::guard::assert_not_ui_thread();
    block_device(rustix::fs::makedev(major, minor))
        .is_some_and(|name| has_a_journal(Path::new("/proc/fs"), &name))
}

/// Whether the device file `name` is now that of the block device of these
/// numbers, and the kernel still has that device. A filesystem can stay mounted
/// after its drive was pulled out, and the drive's name go to another one.
pub fn device_has_name(name: &Path, major: u32, minor: u32) -> bool {
    super::guard::assert_not_ui_thread();
    let is_there = Path::new(&format!("/sys/dev/block/{major}:{minor}")).exists();
    // (`/dev` is in memory: no drive is asked.)
    is_there
        && rustix::fs::stat(name).is_ok_and(|st| {
            rustix::fs::FileType::from_raw_mode(st.st_mode).is_block_device()
                && st.st_rdev == rustix::fs::makedev(major, minor)
        })
}

/// The label of what is on the block device of these numbers, as `udev` read it
/// when the drive was plugged in: the drive is not asked. `None` also if it has
/// anything in it that is not to be shown inside a sentence (it comes from the
/// drive).
pub fn device_label(major: u32, minor: u32) -> Option<String> {
    super::guard::assert_not_ui_thread();
    link_to(Path::new("/dev/disk/by-label"), major, minor)
}

/// The same for its UUID.
pub fn device_uuid(major: u32, minor: u32) -> Option<String> {
    super::guard::assert_not_ui_thread();
    link_to(Path::new("/dev/disk/by-uuid"), major, minor)
}

/// The name in `links` that leads to the block device of these numbers.
fn link_to(links: &Path, major: u32, minor: u32) -> Option<String> {
    let entry = std::fs::read_dir(links)
        .ok()?
        .flatten()
        .find(|entry| device_has_name(&entry.path(), major, minor))?;
    let name = without_udevs_escapes(entry.file_name().to_str()?)?;
    let is_plain = |c: char| c.is_alphanumeric() || " -_.".contains(c);
    let is_short = (1..=40).contains(&name.chars().count());
    (is_short && name.chars().all(is_plain)).then_some(name)
}

/// `udev` writes what it does not want in the name of a link as `\x20`.
fn without_udevs_escapes(name: &str) -> Option<String> {
    let mut parts = name.split("\\x");
    let mut bytes = parts.next()?.as_bytes().to_vec();
    for part in parts {
        bytes.push(u8::from_str_radix(part.get(..2)?, 16).ok()?);
        bytes.extend(&part.as_bytes()[2..]);
    }
    String::from_utf8(bytes).ok()
}

/// Whether `path` itself is a symlink; `None` if it is not there or does not
/// say. Asks the drive it is on, not the one it leads to.
pub fn is_a_link(path: &Path) -> Option<bool> {
    super::guard::assert_not_ui_thread();
    let found = std::fs::symlink_metadata(path).ok()?;
    Some(found.file_type().is_symlink())
}

/// The kernel's name for the block device `dev`, as `/proc/fs` has it.
fn block_device(dev: u64) -> Option<String> {
    let (major, minor) = (rustix::fs::major(dev), rustix::fs::minor(dev));
    let link = std::fs::read_link(format!("/sys/dev/block/{major}:{minor}")).ok()?;
    Some(link.file_name()?.to_str()?.to_string())
}

/// Whether `ext3` or `ext4` on the block device `name` has a journal: the
/// kernel lists it as `<name>-<inode>` while it is mounted. (A journal on a
/// drive of its own is listed under that one's name, and not recognised.)
fn has_a_journal(proc: &Path, name: &str) -> bool {
    std::fs::read_dir(proc.join("jbd2")).is_ok_and(|listed| {
        listed.flatten().any(|entry| {
            let entry = entry.file_name();
            let inode = entry
                .to_str()
                .and_then(|entry| entry.strip_prefix(name)?.strip_prefix('-'));
            inode.is_some_and(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
        })
    })
}

/// Flushes the open file or folder `fd`: `fsync`, and for a folder `syncfs`
/// before it unless [`a_folders_fsync_is_enough`].
pub(super) fn flush(fd: &OwnedFd, p: &VPath) -> Result<()> {
    let st = rustix::fs::fstat(fd).map_err(|e| rustix_err("fstat", p, e))?;
    let is_dir = rustix::fs::FileType::from_raw_mode(st.st_mode).is_dir();
    if is_dir
        && !a_folders_fsync_is_enough(
            rustix::fs::fstatfs(fd)
                .map_err(|e| rustix_err("fstatfs", p, e))?
                .f_type,
        )
    {
        rustix::fs::syncfs(fd).map_err(|e| rustix_err("syncfs", p, e))?;
    }
    rustix::fs::fsync(fd).map_err(|e| rustix_err("fsync", p, e))
}

/// What `p`'s own name is, not followed, in its open folder `dir`.
pub(super) fn entry_in(dir: &OwnedFd, p: &VPath) -> Result<rustix::fs::Stat> {
    let name = p.inner().file_name().ok_or_else(|| {
        Box::new(
            VfsError::new(ErrorKind::Fatal, "the path names no entry")
                .with_path(p.clone())
                .with_source(std::io::Error::from(Errno::NOENT)),
        )
    })?;
    rustix::fs::statat(dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| rustix_err("statat", p, e))
}

/// See the module doc comment. `dir` is an open folder on the filesystem
/// that was flushed; `file` an entry in it whose content was too; `p` what
/// an error names.
pub(super) fn confirm(dir: &OwnedFd, file: Option<&Loc>, p: &VPath) -> Result<()> {
    let read_back = || match file {
        Some(file) => still_reads_back(file).map_err(|e| not_believed(p, e)),
        None => Ok(()),
    };
    match accepts_a_change(dir) {
        Ok(Asked::Accepted(unnamed)) => match rustix::fs::fstatfs(dir) {
            Ok(s) if s.f_type != EXT => Ok(()),
            // Only names were flushed: there is nothing to read back, but
            // something can be written.
            _ if file.is_none() => reaches_the_device(&unnamed).map_err(|e| not_believed(p, e)),
            _ => read_back(),
        },
        Ok(Asked::Unsure) => read_back(),
        Ok(Asked::CannotSay) => {
            if rustix::fs::fstatvfs(dir)
                .is_ok_and(|s| s.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY))
            {
                return Err(not_believed(p, Errno::ROFS));
            }
            read_back()
        }
        Err(e) => Err(not_believed(p, e)),
    }
}

/// Always `Fatal`: a failed check must never look like something to wait
/// out and retry, since the entry is already in place. What was the matter is its
/// source: no descriptor to spare, or an entry another program has removed, says
/// nothing about the drive.
fn not_believed(p: &VPath, e: Errno) -> Box<VfsError> {
    Box::new(
        VfsError::new(
            ErrorKind::Fatal,
            format!("the drive no longer takes changes ({e})"),
        )
        .with_path(p.clone())
        .with_source(std::io::Error::from(e)),
    )
}

#[derive(Debug)]
enum Asked {
    /// With the unnamed file it took.
    Accepted(OwnedFd),
    /// No room, or no permission, for the question: no sign of a failed
    /// commit, and no proof that there was none.
    Unsure,
    /// This filesystem cannot be asked this way.
    CannotSay,
}

/// Asks the filesystem of `dir` for a change. `Err`: it refuses, or will
/// not say.
fn accepts_a_change(dir: &OwnedFd) -> std::result::Result<Asked, Errno> {
    match rustix::fs::openat(
        dir,
        ".",
        OFlags::TMPFILE | OFlags::WRONLY | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    ) {
        Ok(unnamed) => return Ok(Asked::Accepted(unnamed)),
        Err(Errno::OPNOTSUPP | Errno::ISDIR | Errno::NOSYS) => return Ok(Asked::CannotSay),
        // Says nothing about the journal: no room for one more inode (the
        // copy took the last), or not allowed to make one.
        Err(Errno::NOSPC | Errno::DQUOT | Errno::ACCESS | Errno::PERM) => {}
        Err(e) => return Err(e),
    }
    // Removing an attribute that is not there changes nothing, and on ext4
    // still asks for a transaction, which one that gave up its journal
    // refuses. (XFS looks for the attribute first, and says it is not there
    // even after it has shut down.)
    match rustix::fs::fremovexattr(dir, "user.duet.not-there") {
        Ok(()) | Err(Errno::NODATA | Errno::NOSPC | Errno::DQUOT) => Ok(Asked::Unsure),
        // Not a folder the user may change: the same.
        Err(Errno::OPNOTSUPP | Errno::ACCESS | Errno::PERM) => Ok(Asked::Unsure),
        Err(e) => Err(e),
    }
}

/// Writes a block to the unnamed file, and through to the device.
fn reaches_the_device(unnamed: &OwnedFd) -> std::result::Result<(), Errno> {
    match rustix::io::write(unnamed, &[0; 4096]) {
        // Full: nothing can be said.
        Err(Errno::NOSPC | Errno::DQUOT) => return Ok(()),
        written => written?,
    };
    match rustix::fs::fdatasync(unnamed) {
        Err(Errno::NOSPC | Errno::DQUOT) => Ok(()),
        answer => answer,
    }
}

/// Reads the start of `file` from the device. `Ok` also when there is
/// nothing to read (an empty file, a symlink, a folder), its owner may not
/// read it, or the filesystem has no way around its cache.
fn still_reads_back(file: &Loc) -> std::result::Result<(), Errno> {
    #[repr(align(4096))]
    struct Block([u8; 4096]);

    let fd = match rustix::fs::openat(
        file.dirfd(),
        file.name(),
        OFlags::RDONLY | OFlags::DIRECT | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::INVAL | Errno::OPNOTSUPP | Errno::LOOP | Errno::ACCESS) => return Ok(()),
        Err(e) => return Err(e),
    };
    let st = rustix::fs::fstat(&fd)?;
    if !rustix::fs::FileType::from_raw_mode(st.st_mode).is_file() || st.st_size == 0 {
        return Ok(());
    }
    let mut block = Block([0; 4096]);
    match rustix::io::read(&fd, &mut block.0) {
        Ok(0) => Err(Errno::IO),
        Ok(_) | Err(Errno::INVAL) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use duet_types::UnixPathBuf;

    use super::*;
    use crate::{FileSystem, LocalFs};

    fn vp(p: &std::path::Path) -> VPath {
        VPath::local(UnixPathBuf::new(p.to_str().unwrap()).unwrap())
    }

    /// With a block device of this computer, if there is one. Nothing is opened.
    #[test]
    fn only_the_device_with_these_numbers_has_the_name() {
        let listed = std::fs::read_dir("/sys/dev/block");
        let mut names = listed.into_iter().flatten().flatten().filter_map(|entry| {
            let numbers = entry.file_name().into_string().ok()?;
            let (major, minor) = numbers.split_once(':')?;
            let (major, minor) = (major.parse().ok()?, minor.parse().ok()?);
            let name = block_device(rustix::fs::makedev(major, minor))?;
            let name = Path::new("/dev").join(name);
            name.exists().then_some((name, major, minor))
        });
        if let Some((name, major, minor)) = names.next() {
            assert!(device_has_name(&name, major, minor), "{name:?}");
            // Gone, and another in its place.
            assert!(!device_has_name(&name, 4000, minor), "{name:?}");
            // By a link, as `udev` makes them for labels.
            let links = tempfile::tempdir().unwrap();
            let link = |to: &Path, label: &str| {
                std::os::unix::fs::symlink(to, links.path().join(label)).unwrap();
            };
            link(Path::new("/dev/null"), "OTHER");
            link(Path::new("/dev/not-there"), "GONE");
            assert_eq!(link_to(links.path(), major, minor), None);
            link(&name, "MY\\x20STICK");
            let label = link_to(links.path(), major, minor);
            assert_eq!(label.as_deref(), Some("MY STICK"));
            assert_eq!(link_to(links.path(), 4000, minor), None);
            std::fs::remove_file(links.path().join("MY\\x20STICK")).unwrap();
            link(&name, "x\\x0arm");
            assert_eq!(link_to(links.path(), major, minor), None);
            if let Some((_, major, minor)) = names.next() {
                assert!(!device_has_name(&name, major, minor), "{name:?}");
            }
        }
        assert!(!device_has_name(Path::new("/dev/null"), 1, 3));
        assert!(!ext_has_a_journal(4000, 1));
    }

    #[test]
    fn a_label_is_read_as_it_was_written() {
        for (link, label) in [
            ("STICK", Some("STICK")),
            ("a\\x20b\\xc3\\xa9", Some("a bé")),
            ("a\\x2", None),
            ("a\\xzz", None),
            ("a\\xff", None),
        ] {
            assert_eq!(without_udevs_escapes(link).as_deref(), label, "{link}");
        }
    }

    #[test]
    fn a_link_is_told_from_what_it_leads_to() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        assert_eq!(is_a_link(&link), Some(true));
        assert_eq!(is_a_link(dir.path()), Some(false));
        assert_eq!(is_a_link(&dir.path().join("gone")), None);
    }

    /// Every kind of entry is confirmed on a healthy filesystem, and
    /// nothing is left behind.
    #[tokio::test]
    async fn a_healthy_filesystem_confirms_every_kind_of_entry() {
        for base in [std::env::temp_dir(), env!("CARGO_MANIFEST_DIR").into()] {
            let dir = tempfile::tempdir_in(base).unwrap();
            let at = |name: &str| dir.path().join(name);
            std::fs::write(at("full"), b"content").unwrap();
            std::fs::write(at("empty"), b"").unwrap();
            std::fs::create_dir(at("folder")).unwrap();
            std::os::unix::fs::symlink("nowhere", at("dangling")).unwrap();
            std::os::unix::fs::symlink("folder", at("to-folder")).unwrap();
            for name in ["full", "empty", "folder", "dangling", "to-folder"] {
                let p = vp(&at(name));
                LocalFs.sync_published(&p).await.unwrap();
                LocalFs.confirm_flushed(&p).await.unwrap();
            }
            LocalFs.confirm_flushed(&vp(dir.path())).await.unwrap();
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 5);
        }
    }

    /// A copy its owner may not read, and one in a folder that has become
    /// read-only, are still on disk.
    #[tokio::test]
    async fn what_may_not_be_looked_at_is_not_called_lost() {
        use std::os::unix::fs::PermissionsExt;
        for base in [std::env::temp_dir(), env!("CARGO_MANIFEST_DIR").into()] {
            let dir = tempfile::tempdir_in(base).unwrap();
            let file = dir.path().join("write-only");
            let set = |p: &std::path::Path, mode| {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            std::fs::write(&file, b"content").unwrap();
            set(&file, 0o200);
            let at_first = LocalFs.sync_published(&vp(&file)).await;
            set(dir.path(), 0o500);
            let in_a_closed_folder = LocalFs.sync_published(&vp(&file)).await;
            set(dir.path(), 0o700);
            at_first.unwrap();
            in_a_closed_folder.unwrap();
        }
    }

    /// The folder was renamed away and an empty one put in its place: its
    /// flush says nothing about the file.
    #[tokio::test]
    async fn an_entry_that_is_not_in_the_folder_is_not_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/f"), b"content").unwrap();
        std::fs::rename(dir.path().join("sub"), dir.path().join("away")).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let confined = LocalFs.confined(&[vp(dir.path()).into()]).unwrap();
        let p = vp(&dir.path().join("sub/f"));
        for fs in [&LocalFs as &dyn FileSystem, confined.as_ref()] {
            for answer in [fs.sync_published(&p).await, fs.confirm_flushed(&p).await] {
                assert_eq!(answer.unwrap_err().kind(), ErrorKind::NotFound);
            }
        }
    }

    /// The read-back path used where there is no journal to ask.
    #[test]
    fn reading_back_accepts_what_is_there_and_refuses_what_is_not() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        for (name, content) in [("a", &b"x"[..]), ("b", b""), ("c", &[7u8; 10_000])] {
            let path = dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            still_reads_back(&Loc::by_path(&vp(&path)).unwrap()).unwrap();
        }
        assert_eq!(
            still_reads_back(&Loc::by_path(&vp(&dir.path().join("gone"))).unwrap()),
            Err(Errno::NOENT)
        );
    }

    /// A filesystem is on the list because it was looked at, never because it
    /// was forgotten.
    #[test]
    fn a_folder_is_flushed_with_the_drive_unless_known_better() {
        for known in [
            EXT,
            0x9123_683e,
            0x5846_5342,
            0xF2F5_2010,
            0x0102_1994,
            EXFAT,
        ] {
            assert!(a_folders_fsync_is_enough(known), "{known:x}");
        }
        // FAT, ntfs3, FUSE, NFS, CIFS, overlayfs, one that does not exist.
        for other in [
            0x4d44,
            0x7366_746e,
            0x6573_5546,
            0x6969,
            0xFF53_4D42,
            0x794c_7630,
            1,
        ] {
            assert!(!a_folders_fsync_is_enough(other), "{other:x}");
        }
    }

    /// When in doubt there is none: another device's journal, one on a drive
    /// of its own, a kernel or a sandbox that does not say.
    #[test]
    fn a_journal_is_certain_only_where_the_kernel_lists_it() {
        let proc = tempfile::tempdir().unwrap();
        assert!(!has_a_journal(proc.path(), "sdb1"));
        for listed in ["sdb1-8", "sdb10-8", "dm-1-8", "sdc", "md!x-131", "sdd1-"] {
            std::fs::create_dir_all(proc.path().join("jbd2").join(listed)).unwrap();
        }
        for (name, has) in [
            ("sdb1", true),
            ("sdb10", true),
            ("dm-1", true),
            ("md!x", true),
            ("sdb", false),
            ("dm", false),
            ("dm-10", false),
            ("sdc", false),
            ("sdd1", false),
        ] {
            assert_eq!(has_a_journal(proc.path(), name), has, "{name}");
        }
        // FAT, exFAT, ntfs3, FUSE, and ext on a device there is none of.
        for unknown in [0x4d44, EXFAT, 0x7366_746e, 0x6573_5546, EXT] {
            assert!(!journal_is_certain(unknown, 0), "{unknown:x}");
        }
        assert!(a_link_needs_syncfs(EXT, 0));
        assert!(!a_link_needs_syncfs(0x9123_683e, 0));
    }

    /// `sysfs` takes no files: that is never "a change was accepted".
    #[test]
    fn a_filesystem_that_takes_no_files_is_not_taken_for_one_that_does() {
        let dir = rustix::fs::openat(
            rustix::fs::CWD,
            "/sys/kernel",
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .unwrap();
        assert!(!matches!(accepts_a_change(&dir), Ok(Asked::Accepted(_))));
    }
}
