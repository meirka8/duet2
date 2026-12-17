// SPDX-License-Identifier: MIT
//! "Is this file write-protected?", asked the way `rm` asks it before a
//! permanent delete (T-5.1.8: "read-only files prompt rather than silently
//! failing").
//!
//! Deleting a file needs write permission on the directory that holds it,
//! not on the file; a file the user cannot write is removed like any other.
//! `rm` therefore treats a write-protected file as a question for the user
//! rather than an error, and so does Duet: `duet_ops::deleter` calls
//! [`is_write_protected`] for every file it plans to remove, and the delete
//! dialog asks before any of them goes.
//!
//! The answer comes from `faccessat(W_OK, AT_EACCESS)`, as GNU `rm`'s does,
//! not from the mode bits: the kernel then accounts for the effective uid,
//! supplementary groups, POSIX ACLs and root's override, none of which a
//! reading of `st_mode` gets right on its own.

use std::io;
use std::path::Path;

use rustix::fs::{Access, AtFlags, CWD, FileType};
use rustix::io::Errno;

/// `true` when `path` names a file (not a directory, not a symlink) that
/// this process may not write.
///
/// - A **symlink** is never write-protected: its own permission bits mean
///   nothing on Linux, and asking `access` about it would answer for its
///   target (`rm` makes the same exception).
/// - A **directory** is not reported either: removing one needs write
///   permission on the directory itself for its contents, so a
///   write-protected directory makes the removal fail, which the job's
///   report shows; a prompt would offer a choice that cannot succeed.
/// - Only `EACCES` means "write-protected". Any other answer (`EROFS` on a
///   read-only mount, `ENOENT` because it went away, ...) is `false`: the
///   removal itself then fails or finds nothing, and says so.
///
/// Blocking: one `lstat` and one `faccessat`. Call it off the UI thread.
pub fn is_write_protected(path: &Path) -> io::Result<bool> {
    let stat = match rustix::fs::statat(CWD, path, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(false),
        Err(e) => return Err(io::Error::from(e)),
    };
    let file_type = FileType::from_raw_mode(stat.st_mode);
    if matches!(file_type, FileType::Directory | FileType::Symlink) {
        return Ok(false);
    }
    match rustix::fs::accessat(CWD, path, Access::WRITE_OK, AtFlags::EACCESS) {
        Ok(()) => Ok(false),
        Err(Errno::ACCESS) => Ok(true),
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Root (or `CAP_DAC_OVERRIDE`) may write anything, and `faccessat`
    /// says so: then nothing is ever write-protected, as with `rm`.
    fn privileged() -> bool {
        rustix::process::geteuid().is_root()
    }

    #[test]
    fn a_file_without_write_permission_is_write_protected() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ro.txt");
        std::fs::write(&file, b"x").unwrap();
        chmod(&file, 0o444);
        assert_eq!(is_write_protected(&file).unwrap(), !privileged());
    }

    #[test]
    fn a_writable_file_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rw.txt");
        std::fs::write(&file, b"x").unwrap();
        assert!(!is_write_protected(&file).unwrap());
    }

    #[test]
    fn a_symlink_to_a_write_protected_file_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ro.txt");
        std::fs::write(&file, b"x").unwrap();
        chmod(&file, 0o444);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(!is_write_protected(&link).unwrap());
    }

    #[test]
    fn a_read_only_directory_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        chmod(&sub, 0o555);
        let answer = is_write_protected(&sub).unwrap();
        chmod(&sub, 0o755);
        assert!(!answer);
    }

    #[test]
    fn a_missing_path_is_not() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_write_protected(&dir.path().join("gone")).unwrap());
    }
}
