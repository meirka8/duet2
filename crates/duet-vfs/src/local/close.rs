// SPDX-License-Identifier: MIT
//! Closing a file that was written to, and asking how that went.
//!
//! Some drives take what is written, and say only to whoever closes that same
//! open file that they could not keep it: sshfs, NFS and other FUSE drivers. A
//! flush through another descriptor says that all is well there, and `drop` throws
//! the answer away. So a file that was written is closed here, before its name is
//! given to anybody.
//!
//! Others say it only to an `fsync` of that open file, and to nobody who closes it.
//! So on FUSE and network drives it is flushed first. Not on a disk: there an error
//! is told to whoever flushes next, and a job flushes many files together because one
//! flush for each takes long.
//!
//! What the answer means, from either:
//!
//! - **`EIO`, and any other but the next two**: something that was written is lost.
//! - **`ENOSPC`, `EDQUOT`**: too. Unlike from `write`, which took nothing then,
//!   this is about bytes that were taken before.
//! - **`EINTR`**: unknown. The driver was interrupted before it could say, and the
//!   descriptor is gone all the same, so nobody can ask again. It counts as lost:
//!   the copy is thrown away and made anew.
//!
//! `fsync` is therefore called once: `File::sync_all` calls it again after `EINTR`,
//! and a driver that tells once then says that all is well.
//!
//! In all of them the descriptor is closed (Linux always does that first). Closing
//! it again would close whatever another thread has opened under that number.
//!
//! `Ok` is no promise either: a mount with a write cache of its own (rclone) says
//! it before it has sent anything (`documentation/known_issues.md`).

use std::os::fd::{AsFd, IntoRawFd, OwnedFd};

use duet_types::{ErrorKind, Result, VPath, VfsError};

/// The error of a file whose content was taken by the drive, and is not kept.
/// Between a [`VfsError`] and what the kernel said.
#[derive(Debug)]
struct NotKept(std::io::Error);

impl std::fmt::Display for NotKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the drive did not keep what was written: {}", self.0)
    }
}

impl std::error::Error for NotKept {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Closes a file that was written to (module docs).
///
/// # Errors
/// If what was written may be lost. The file is closed then as well; its content
/// is not to be used, and closing is not to be tried again.
pub fn close_written(file: impl Into<OwnedFd>) -> std::io::Result<()> {
    let fd = file.into().into_raw_fd();
    // SAFETY: `fd` was just given up by its only owner, and is not used again,
    // whatever the answer.
    match unsafe { libc::close(fd) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Asks the drive whether it kept what was written to `file` so far, without
/// closing it: for one that has no name and is read back. A second descriptor of the
/// same open file is closed, and drives are asked at every close. `shown`: where it
/// is, or was.
///
/// # Errors
/// As [`close_written`], and if there is no descriptor to spare. Some drives say it
/// only once: whoever is told must not use what was written.
pub(crate) fn kept_so_far(file: &std::fs::File, shown: &std::path::Path) -> std::io::Result<()> {
    close_written(file.try_clone()?)?;
    #[cfg(any(test, feature = "failpoints"))]
    if let Ok(p) = duet_types::UnixPathBuf::from_os_lossy(shown.as_os_str()) {
        crate::failpoint::late_error(&VPath::local(p))?;
    }
    let _ = shown;
    Ok(())
}

/// Flushes a file that was written to, asking once (module docs).
///
/// # Errors
/// If what was written may be lost, also with `EINTR`.
pub fn flush_written(file: impl AsFd) -> std::io::Result<()> {
    rustix::fs::fsync(file).map_err(std::io::Error::from)
}

/// Whether `file` is flushed before it is closed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Flush {
    Always,
    /// Where nobody else may be told of an error (module docs). A driver that has
    /// no flush is not asked further.
    IfOnlyToldHere,
}

/// [`close_written`] for the staged copy of `p`, after a flush.
pub(super) fn close_staged(file: impl Into<OwnedFd>, p: &VPath, flush: Flush) -> Result<()> {
    let file = file.into();
    let flushed = match flush {
        Flush::Always => flush_staged(&file, p),
        Flush::IfOnlyToldHere if only_told_here(&file, p) => match flush_staged(&file, p) {
            Err(e) if has_no_flush(&e) => Ok(()),
            flushed => flushed,
        },
        Flush::IfOnlyToldHere => Ok(()),
    };
    let closed = close_written(file);
    #[cfg(any(test, feature = "failpoints"))]
    let closed = closed.and_then(|()| crate::failpoint::late_error(p));
    // (A flush can say that all is well, and the close that it is not.)
    let kept = flushed
        .map_err(|e| ("fsync", e))
        .and(closed.map_err(|e| ("close", e)));
    kept.map_err(|(call, e)| {
        let kind = ErrorKind::from_io_error(&e);
        let e = NotKept(e);
        Box::new(
            VfsError::new(kind, format!("{call}: {e}"))
                .with_path(p.clone())
                .with_source(e),
        )
    })
}

fn flush_staged(file: &OwnedFd, _p: &VPath) -> std::io::Result<()> {
    let flushed = flush_written(file);
    #[cfg(any(test, feature = "failpoints"))]
    let flushed = flushed.and_then(|()| crate::failpoint::late_error_at_fsync(_p));
    flushed
}

/// A drive that cannot be asked is taken for one that has to be.
fn only_told_here(file: &OwnedFd, _p: &VPath) -> bool {
    #[cfg(any(test, feature = "failpoints"))]
    if crate::failpoint::is_told_at_fsync(_p) {
        return true;
    }
    match (rustix::fs::fstatfs(file), rustix::fs::fstat(file)) {
        (Ok(on), Ok(st)) => answers_by_file(on.f_type, st.st_dev),
        _ => true,
    }
}

/// Not a FUSE driver of a disk (`fuseblk`: ntfs-3g), whose device number is that of
/// the disk: its flush is one for the whole drive, whichever file is asked, so the
/// job's own is enough. One for each small file made a copy to such a stick take
/// seven times as long.
fn answers_by_file(f_type: i64, dev: u64) -> bool {
    super::probe::is_fuse_or_network(f_type) && rustix::fs::major(dev) == 0
}

/// (`fsync(2)`: `EINVAL` where there is none. A driver that reports a lost write with
/// one of these is not heard: it cannot be told from one without a flush.)
fn has_no_flush(e: &std::io::Error) -> bool {
    matches!(
        rustix::io::Errno::from_io_error(e),
        Some(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP)
    )
}

/// Whether `e` says that the drive had taken what it then did not keep (module
/// docs): one like from a failed flush, whatever call it came from.
pub fn was_not_kept(e: &VfsError) -> bool {
    std::error::Error::source(e).is_some_and(|e| e.is::<NotKept>())
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsRawFd, FromRawFd};

    use duet_types::UnixPathBuf;

    use super::*;
    use crate::{FileSystem as _, LocalFs, WriteOpts};

    #[test]
    fn the_answer_of_the_kernel_is_passed_on() {
        let file = tempfile::tempfile().unwrap();
        close_written(file).unwrap();
        // One that is not open: `close` has something to complain about.
        let number = {
            let file = tempfile::tempfile().unwrap();
            rustix::io::fcntl_dupfd_cloexec(&file, 900).unwrap()
        };
        let raw = number.as_raw_fd();
        // SAFETY: closed by hand; the owner only passes the number on. No other
        // test opens so many files.
        let gone = unsafe {
            libc::close(raw);
            std::mem::forget(number);
            OwnedFd::from_raw_fd(raw)
        };
        let e = close_written(gone).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EBADF));
    }

    /// On the drive mounted at `DUET_TEST_DRIVE` (`scripts/data-safety-fuse.sh`):
    /// a file that lost its name is asked about too, and stays open.
    #[test]
    #[ignore = "needs a FUSE driver: scripts/data-safety-fuse.sh"]
    fn a_drive_is_asked_about_a_file_that_stays_open() {
        use std::os::unix::fs::FileExt as _;
        let Some(drive) = std::env::var_os("DUET_TEST_DRIVE") else {
            eprintln!("skipped: DUET_TEST_DRIVE is not set");
            return;
        };
        for (name, kept) in [("scratch-lost-EIO", false), ("scratch", true)] {
            // (The folder's name tells the driver: libfuse gives a file that is open
            // and removed another one.)
            let folder = std::path::Path::new(&drive).join(name);
            std::fs::create_dir(&folder).unwrap();
            let at = folder.join("file");
            let mut options = std::fs::File::options();
            let file = options.read(true).write(true).create_new(true).open(&at);
            let file = file.unwrap();
            std::fs::remove_file(&at).unwrap();
            file.write_all_at(b"content", 0).unwrap();
            assert_eq!(kept_so_far(&file, &at).is_ok(), kept, "{name}");
            file.write_all_at(b"more", 7).unwrap();
            assert_eq!(kept_so_far(&file, &at).is_ok(), kept, "{name}");
        }
        eprintln!("open files were asked about on the given drive");
    }

    /// Which drives are asked, and what is no answer.
    #[test]
    fn fuse_and_network_drives_are_asked_if_they_have_a_flush() {
        for (errno, is_none) in [
            (libc::EINVAL, true),
            (libc::ENOSYS, true),
            (libc::EOPNOTSUPP, true),
            (libc::EIO, false),
            (libc::EINTR, false),
            (libc::ENOSPC, false),
            (libc::ESTALE, false),
        ] {
            let e = std::io::Error::from_raw_os_error(errno);
            assert_eq!(has_no_flush(&e), is_none, "{e}");
        }
        let mounted = rustix::fs::makedev(0, 77);
        for asked in [0x6573_5546, 0x6969, 0xFF53_4D42, 0xFE53_4D42, 0x0102_1997] {
            assert!(answers_by_file(asked, mounted), "{asked:#x}");
        }
        for not in [
            0xEF53,
            0x9123_683E,
            0x5846_5342,
            0x4d44,
            0x2011_BAB0,
            0x0102_1994,
        ] {
            assert!(!answers_by_file(not, mounted), "{not:#x}");
        }
    }

    #[test]
    fn a_disk_behind_fuse_is_flushed_as_a_whole() {
        assert!(!answers_by_file(0x6573_5546, rustix::fs::makedev(8, 17)));
    }

    /// Of the file, and of nothing else: what is there stays.
    #[test]
    fn what_was_not_kept_is_not_published() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        std::fs::write(&source, [7; 100_000]).unwrap();
        for (told, call) in [
            (crate::failpoint::LATE_ERRORS, "close: "),
            (crate::failpoint::LATE_AT_FSYNC, "fsync: "),
        ] {
            let folder = tmp.path().join(told);
            std::fs::create_dir(&folder).unwrap();
            nothing_is_published_in(&folder, &source, call);
        }
    }

    fn nothing_is_published_in(folder: &std::path::Path, source: &std::path::Path, call: &str) {
        use tokio::io::AsyncWriteExt as _;
        let vp = |p: &std::path::Path| VPath::local(UnixPathBuf::new(p.to_str().unwrap()).unwrap());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for (errno, kind) in [
            ("EIO", ErrorKind::Fatal),
            ("ENOSPC", ErrorKind::Space),
            ("EDQUOT", ErrorKind::Space),
            ("EINTR", ErrorKind::Retryable),
        ] {
            let dest = folder.join(format!("lost-{errno}"));
            let e = runtime
                .block_on(LocalFs.server_side_copy(&vp(source), &vp(&dest), &|_| false))
                .unwrap_err();
            assert_eq!((e.kind(), was_not_kept(&e)), (kind, true), "{e}");
            assert_eq!(
                e.path(),
                Some(&vp(&dest)),
                "it is not the source that failed"
            );
            assert!(!dest.exists(), "{errno}");
            assert!(e.to_string().contains(call), "{e}");

            std::fs::write(&dest, b"old").unwrap();
            let e = runtime.block_on(async {
                let mut to = LocalFs
                    .open_write(&vp(&dest), WriteOpts::overwrite())
                    .await?;
                to.write_all(b"new").await.unwrap();
                to.commit().await
            });
            let e = e.unwrap_err();
            assert_eq!((e.kind(), was_not_kept(&e)), (kind, true), "{e}");
            assert_eq!(std::fs::read(&dest).unwrap(), b"old", "{errno}");
            std::fs::remove_file(&dest).unwrap();
            let left = std::fs::read_dir(folder).unwrap().count();
            assert_eq!(left, 0, "{errno}: a partial file is left");
        }
    }
}
