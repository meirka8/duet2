// SPDX-License-Identifier: MIT
//! Closing a file that was written to, and asking how that went.
//!
//! Some drives take what is written, and say only to whoever closes that same
//! open file that they could not keep it: sshfs, NFS and other FUSE drivers. A
//! flush through another descriptor says that all is well there, and `drop` throws
//! the answer away. So a file that was written is closed here, before its name is
//! given to anybody.
//!
//! What the answer means:
//!
//! - **`EIO`, and any other but the next two**: something that was written is lost.
//! - **`ENOSPC`, `EDQUOT`**: too. Unlike from `write`, which took nothing then,
//!   this is about bytes that were taken before.
//! - **`EINTR`**: unknown. The driver was interrupted before it could say, and the
//!   descriptor is gone all the same, so nobody can ask again. It counts as lost:
//!   the copy is thrown away and made anew.
//!
//! In all of them the descriptor is closed (Linux always does that first). Closing
//! it again would close whatever another thread has opened under that number.
//!
//! `Ok` is no promise either: a mount with a write cache of its own (rclone) says
//! it before it has sent anything (`documentation/known_issues.md`).

use std::os::fd::{IntoRawFd, OwnedFd};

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

/// [`close_written`] for the staged copy of `p`.
pub(super) fn close_staged(file: impl Into<OwnedFd>, p: &VPath) -> Result<()> {
    let closed = close_written(file);
    #[cfg(any(test, feature = "failpoints"))]
    let closed = closed.and_then(|()| crate::failpoint::late_error(p));
    closed.map_err(|e| {
        let kind = ErrorKind::from_io_error(&e);
        let e = NotKept(e);
        Box::new(
            VfsError::new(kind, format!("close: {e}"))
                .with_path(p.clone())
                .with_source(e),
        )
    })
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

    /// Of the file, and of nothing else: what is there stays.
    #[test]
    fn what_was_not_kept_is_not_published() {
        use tokio::io::AsyncWriteExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join(crate::failpoint::LATE_ERRORS);
        std::fs::create_dir(&folder).unwrap();
        let source = tmp.path().join("source");
        std::fs::write(&source, [7; 100_000]).unwrap();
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
                .block_on(LocalFs.server_side_copy(&vp(&source), &vp(&dest), &|_| false))
                .unwrap_err();
            assert_eq!((e.kind(), was_not_kept(&e)), (kind, true), "{e}");
            assert_eq!(
                e.path(),
                Some(&vp(&dest)),
                "it is not the source that failed"
            );
            assert!(!dest.exists(), "{errno}");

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
            let left = std::fs::read_dir(&folder).unwrap().count();
            assert_eq!(left, 0, "{errno}: a partial file is left");
        }
    }
}
