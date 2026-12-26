// SPDX-License-Identifier: MIT
//! Who writes to a journal.
//!
//! Every [`super::Journal`] holds an exclusive lock on its file, so that no
//! other Duet cuts what looks like a torn tail while it is being written, takes
//! a running job for an interrupted one, or goes on with one that another
//! already goes on with. The kernel ends it with the process, however that dies.
//!
//! An open-file-description lock (`F_OFD_SETLK`), for two reasons: unlike a
//! `flock` it can be asked about without being taken, so that looking for
//! interrupted jobs never keeps anyone from their own journal; and unlike the
//! older `fcntl` lock it is not lost when the process closes another descriptor
//! of the file.
//!
//! It is advice. A Duet from before it neither takes nor asks for it, and on a
//! filesystem that has no locks (some FUSE and network mounts) there is none:
//! the journal is then used as it always was.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lock {
    Taken,
    /// By another open journal, of this process or of another.
    Held,
    /// The filesystem has none.
    NoLocks,
}

fn fcntl(file: &File, command: libc::c_int, kind: libc::c_int) -> io::Result<libc::flock> {
    // SAFETY: plain numbers, for which all zeros is a value. The command asks
    // for `l_pid` to be 0; `l_start` and `l_len` 0 mean the whole file, however
    // long it gets.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = kind as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    loop {
        // SAFETY: the descriptor is open for as long as `file` is borrowed, and
        // the kernel reads and writes one `flock`.
        if unsafe { libc::fcntl(file.as_raw_fd(), command, &raw mut lock) } != -1 {
            return Ok(lock);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn has_no_locks(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOLCK | libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL)
    )
}

/// Takes the lock on `file`, which is open for writing, without waiting.
pub(super) fn take(file: &File) -> io::Result<Lock> {
    match fcntl(file, libc::F_OFD_SETLK, libc::F_WRLCK) {
        Ok(_) => Ok(Lock::Taken),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) => Ok(Lock::Held),
        Err(e) if has_no_locks(&e) => Ok(Lock::NoLocks),
        Err(e) => Err(e),
    }
}

/// Gives it back. Closing the file alone would not, in the moment in which a
/// program Duet is starting still has a copy of the descriptor.
pub(super) fn give_back(file: &File) {
    let _ = fcntl(file, libc::F_OFD_SETLK, libc::F_UNLCK);
}

/// Whether someone else holds the lock on `file`. Takes nothing. (`false` if
/// that cannot be found out: whoever wants the journal then has to take it.)
pub(super) fn is_held(file: &File) -> bool {
    fcntl(file, libc::F_OFD_GETLK, libc::F_WRLCK)
        .is_ok_and(|found| found.l_type != libc::F_UNLCK as libc::c_short)
}
