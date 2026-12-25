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
//! # What this does not show
//!
//! - On a filesystem without a journal (including `ext4` made without
//!   one): a device that fails one write, tells another thread, and works
//!   again. And, for want of a block to read, that the device is still
//!   there after moving an empty file, a link or a folder.
//! - A device that acknowledges writes and does not keep them.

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

/// `MSDOS_SUPER_MAGIC`: FAT12, FAT16 and FAT32.
const FAT: i64 = 0x4d44;
/// `EXFAT_SUPER_MAGIC`.
const EXFAT: i64 = 0x2011_bab0;

/// What an entry's inode number means on a filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Numbers {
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

pub(super) fn numbers(f_type: i64) -> Numbers {
    match f_type {
        FAT => Numbers::Lent { birth_stays: true },
        EXFAT => Numbers::Lent { birth_stays: false },
        _ => Numbers::Own,
    }
}

/// Flushes the open file or folder `fd`: `fsync`, and for a folder on FAT
/// `syncfs` first.
///
/// There a folder's `fsync` leaves changed entries behind: after a rename
/// it returns 0 with the old name still on the drive and part of the new
/// one missing whenever the two are not in the same sector (seen on Linux
/// 6.18). A copy just given its final name was then on the drive only
/// under its scratch name, which recovery is entitled to delete. `syncfs`
/// writes them all. exFAT's `fsync` does so itself.
pub(super) fn flush(fd: &OwnedFd, p: &VPath) -> Result<()> {
    let st = rustix::fs::fstat(fd).map_err(|e| rustix_err("fstat", p, e))?;
    let is_dir = rustix::fs::FileType::from_raw_mode(st.st_mode).is_dir();
    if is_dir
        && rustix::fs::fstatfs(fd)
            .map_err(|e| rustix_err("fstatfs", p, e))?
            .f_type
            == FAT
    {
        rustix::fs::syncfs(fd).map_err(|e| rustix_err("syncfs", p, e))?;
    }
    rustix::fs::fsync(fd).map_err(|e| rustix_err("fsync", p, e))
}

/// What `p`'s own name is, not followed, in its open folder `dir`.
pub(super) fn entry_in(dir: &OwnedFd, p: &VPath) -> Result<rustix::fs::Stat> {
    let name = p.inner().file_name().ok_or_else(|| {
        Box::new(VfsError::new(ErrorKind::Fatal, "the path names no entry").with_path(p.clone()))
    })?;
    rustix::fs::statat(dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| rustix_err("statat", p, e))
}

/// See the module doc comment. `dir` is an open folder on the filesystem
/// that was flushed; `file` an entry in it whose content was too; `p` what
/// an error names.
pub(super) fn confirm(dir: &OwnedFd, file: Option<&Loc>, p: &VPath) -> Result<()> {
    match accepts_a_change(dir) {
        Ok(true) => Ok(()),
        Ok(false) => {
            if rustix::fs::fstatvfs(dir)
                .is_ok_and(|s| s.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY))
            {
                return Err(not_believed(p, Errno::ROFS));
            }
            match file {
                Some(file) => still_reads_back(file).map_err(|e| not_believed(p, e)),
                None => Ok(()),
            }
        }
        Err(e) => Err(not_believed(p, e)),
    }
}

fn not_believed(p: &VPath, e: Errno) -> Box<VfsError> {
    let cause = rustix_err("the filesystem no longer accepts changes", p, e);
    // The cause of a failed probe must never look like something to wait
    // out and retry: the entry is already in place.
    let kind = match cause.kind() {
        ErrorKind::Space => ErrorKind::Space,
        _ => ErrorKind::Fatal,
    };
    Box::new(
        VfsError::new(
            kind,
            format!("it cannot be confirmed to be on disk: {cause}"),
        )
        .with_path(p.clone()),
    )
}

/// `Ok(true)`: a change was accepted. `Ok(false)`: this filesystem cannot
/// be asked this way. `Err`: it refuses, or will not say.
fn accepts_a_change(dir: &OwnedFd) -> std::result::Result<bool, Errno> {
    let refused = match rustix::fs::openat(
        dir,
        ".",
        OFlags::TMPFILE | OFlags::WRONLY | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    ) {
        Ok(_unnamed) => return Ok(true),
        Err(Errno::OPNOTSUPP | Errno::ISDIR | Errno::NOSYS) => return Ok(false),
        // Says nothing about the journal: no room for one more inode (the
        // copy took the last), or not allowed to make one.
        Err(e @ (Errno::NOSPC | Errno::DQUOT | Errno::ACCESS | Errno::PERM)) => e,
        Err(e) => return Err(e),
    };
    // Removing an attribute that is not there needs no room, changes
    // nothing, and still starts a transaction.
    match rustix::fs::fremovexattr(dir, "user.duet.not-there") {
        Ok(()) | Err(Errno::NODATA) => Ok(true),
        Err(Errno::OPNOTSUPP | Errno::ACCESS | Errno::PERM) => Err(refused),
        Err(e) => Err(e),
    }
}

/// Reads the start of `file` from the device. `Ok` also when there is
/// nothing to read (an empty file, a symlink, a folder) or the filesystem
/// has no way around its cache.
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
        Err(Errno::INVAL | Errno::OPNOTSUPP | Errno::LOOP) => return Ok(()),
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
        assert_ne!(accepts_a_change(&dir), Ok(true));
    }
}
