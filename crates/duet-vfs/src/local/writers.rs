// SPDX-License-Identifier: MIT
//! Whether a file is open for writing, and keeping it from being opened so
//! for a moment: [`crate::FileSystem::hold_off_writers`] by a read lease
//! (`F_SETLEASE`, `F_RDLCK`).
//!
//! The kernel grants one exactly when nobody has the file open for writing.
//! A mapping counts as the open it was made from, also after that was closed:
//! a shared writable one refuses the lease, and a running program, a library
//! or a font does not. (A *write* lease is refused for any other open, and
//! any reader would have to wait for it.)
//!
//! While the lease is there, an open for writing waits until it is given up,
//! at most `/proc/sys/fs/lease-break-time` seconds (45), and one with
//! `O_NONBLOCK` fails. Readers notice nothing. So a lease is only ever taken
//! for a few system calls, never while a file is read.
//!
//! **The signal**: the kernel announces an open that waits by a signal to the
//! process, which is SIGIO unless another is chosen, and that ends a process
//! that does not expect it. SIGURG is chosen, before the lease is asked for;
//! it is ignored unless somebody installs a handler.
//!
//! **`EAGAIN` has a second meaning** on network filesystems: NFSv4 and SMB
//! answer it whenever the server has not delegated the file to this machine.
//! It is believed only on filesystems that leave leases to the kernel.

use std::os::fd::{AsRawFd as _, OwnedFd};

use duet_types::{Result, VPath};
use rustix::fs::{self, FileType, Mode, OFlags};
use rustix::io::Errno;

use super::beneath::Loc;
use super::pathutil::rustix_err;
use super::probe::{FsKind, magic_to_kind};
use crate::{EntryIdentity, WriterHold, Writers};

/// Not in every libc release; the kernel's number.
const F_SETSIG: libc::c_int = 10;

const FAT: i64 = 0x4d44;
const EXFAT: i64 = 0x2011_bab0;
const NTFS3: i64 = 0x7366_746e;
const FUSE: i64 = 0x6573_5546;

/// Whether leases on this filesystem are the kernel's own.
fn has_plain_leases(f_type: i64) -> bool {
    match magic_to_kind(f_type) {
        FsKind::Ext | FsKind::Btrfs | FsKind::Tmpfs | FsKind::Xfs | FsKind::F2fs => true,
        // (Of a FUSE drive only the programs on this machine are seen.)
        FsKind::Other(other) => matches!(other, FAT | EXFAT | NTFS3 | FUSE),
    }
}

struct Lease {
    fd: OwnedFd,
    entry: EntryIdentity,
}

/// An `fcntl` whose argument is a number.
fn fcntl(fd: &OwnedFd, command: libc::c_int, arg: libc::c_int) -> std::io::Result<libc::c_int> {
    // SAFETY: the descriptor is open for as long as `fd` is borrowed, and the
    // commands used here take an integer and touch no memory of ours.
    let answer = unsafe { libc::fcntl(fd.as_raw_fd(), command, arg) };
    if answer < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(answer)
}

impl WriterHold for Lease {
    fn entry(&self) -> EntryIdentity {
        self.entry
    }

    fn is_undisturbed(&self) -> bool {
        // `F_UNLCK` as soon as an open for writing waits for it.
        fcntl(&self.fd, libc::F_GETLEASE, 0).is_ok_and(|now| now == libc::F_RDLCK)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Closing is not enough: a child process that has not got to its
        // `exec` yet has the descriptor as well.
        let _ = fcntl(&self.fd, libc::F_SETLEASE, libc::F_UNLCK);
    }
}

/// See [`crate::FileSystem::hold_off_writers`].
pub fn hold_off(at: &Loc, p: &VPath) -> Result<Writers> {
    super::guard::assert_not_ui_thread();
    // `O_NONBLOCK`: neither a FIFO nor somebody else's lease is waited for.
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let fd = match fs::openat(at.dirfd(), at.name(), flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(e @ Errno::NOENT) => return Err(rustix_err("open", p, e)),
        // A program holds a write lease on it (Samba's oplocks), perhaps with
        // changes it has yet to write.
        Err(Errno::AGAIN) => return Ok(Writers::Present),
        Err(_) => return Ok(Writers::Unknown),
    };
    let st = fs::fstat(&fd).map_err(|e| rustix_err("fstat", p, e))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Ok(Writers::Unknown);
    }
    let filesystem = fs::fstatfs(&fd).map_err(|e| rustix_err("fstatfs", p, e))?;
    if !has_plain_leases(filesystem.f_type) {
        return Ok(Writers::Unsupported);
    }
    if fcntl(&fd, F_SETSIG, libc::SIGURG).is_err() {
        return Ok(Writers::Unsupported);
    }
    let Err(e) = fcntl(&fd, libc::F_SETLEASE, libc::F_RDLCK) else {
        let entry = EntryIdentity {
            dev: Some(st.st_dev),
            ino: (st.st_ino != 0).then_some(st.st_ino),
            is_dir: Some(false),
            made: None,
        };
        return Ok(Writers::HeldOff(Box::new(Lease { fd, entry })));
    };
    Ok(match e.raw_os_error() {
        Some(libc::EAGAIN) => Writers::Present,
        // The filesystem has none, or `fs.leases-enable` is 0. This answer
        // is kept for the whole drive.
        Some(libc::EINVAL) => Writers::Unsupported,
        // Somebody else's file, or no memory just now.
        _ => Writers::Unknown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::path::Path;

    fn check(path: &Path) -> Writers {
        let p = duet_types::UnixPathBuf::new(path.to_str().unwrap()).unwrap();
        let p = VPath::local(p);
        hold_off(&Loc::by_path(&p).unwrap(), &p).unwrap()
    }

    fn file() -> (tempfile::TempDir, std::path::PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("x");
        std::fs::write(&path, [1; 4096]).unwrap();
        (temp, path)
    }

    /// Maps the file as told and closes it.
    struct Mapped(*mut libc::c_void);

    impl Mapped {
        fn new(path: &Path, write: bool, prot: libc::c_int, flags: libc::c_int) -> Mapped {
            let options = std::fs::File::options().read(true).write(write).clone();
            let file = options.open(path).unwrap();
            // SAFETY: a new mapping of an open file, wherever the kernel
            // likes; nothing is read or written through it.
            let at =
                unsafe { libc::mmap(std::ptr::null_mut(), 4096, prot, flags, file.as_raw_fd(), 0) };
            assert_ne!(at, libc::MAP_FAILED);
            Mapped(at)
        }
    }

    impl Drop for Mapped {
        fn drop(&mut self) {
            // SAFETY: the mapping made in `new`, which nothing else uses.
            unsafe { libc::munmap(self.0, 4096) };
        }
    }

    #[test]
    fn only_those_who_can_write_count() {
        let (_temp, path) = file();
        if matches!(check(&path), Writers::Unsupported) {
            return;
        }
        assert!(matches!(check(&path), Writers::HeldOff(_)));
        let open = |write| std::fs::File::options().read(true).write(write).open(&path);
        let reader = open(false).unwrap();
        assert!(matches!(check(&path), Writers::HeldOff(_)), "a reader");
        let writer = open(true).unwrap();
        assert!(matches!(check(&path), Writers::Present), "a writer");
        drop((reader, writer));
        let read = libc::PROT_READ;
        let write = libc::PROT_READ | libc::PROT_WRITE;
        let library = libc::PROT_READ | libc::PROT_EXEC;
        for (from_writer, prot, flags) in [
            (false, read, libc::MAP_SHARED),
            (false, library, libc::MAP_PRIVATE),
            (false, write, libc::MAP_PRIVATE),
            (true, write, libc::MAP_SHARED),
        ] {
            let mapped = Mapped::new(&path, from_writer, prot, flags);
            let present = matches!(check(&path), Writers::Present);
            assert_eq!(present, from_writer, "{prot} {flags}");
            drop(mapped);
            assert!(matches!(check(&path), Writers::HeldOff(_)));
        }
    }

    /// Its holder can have changes that it has yet to write.
    #[test]
    fn a_write_lease_counts_as_a_writer() {
        let (_temp, path) = file();
        let options = std::fs::File::options().read(true).write(true).clone();
        let holder = OwnedFd::from(options.open(&path).unwrap());
        fcntl(&holder, F_SETSIG, libc::SIGURG).unwrap();
        if fcntl(&holder, libc::F_SETLEASE, libc::F_WRLCK).is_err() {
            return;
        }
        assert!(matches!(check(&path), Writers::Present));
        drop(holder);
        assert!(matches!(check(&path), Writers::HeldOff(_)));
    }

    /// And the process lives: SIGIO would end it.
    #[test]
    fn a_writer_is_noticed_and_waits_only_until_the_hold_is_dropped() {
        let (_temp, path) = file();
        let Writers::HeldOff(hold) = check(&path) else {
            return;
        };
        assert!(hold.is_undisturbed());
        // Reading goes on.
        assert_eq!(std::fs::read(&path).unwrap().len(), 4096);
        assert!(hold.is_undisturbed());
        let nonblocking = std::fs::File::options()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path);
        assert_eq!(nonblocking.unwrap_err().raw_os_error(), Some(libc::EAGAIN));
        assert!(!hold.is_undisturbed());
        drop(hold);
        let Writers::HeldOff(hold) = check(&path) else {
            panic!("it is free again");
        };
        let (opened, is_open) = std::sync::mpsc::channel();
        let writer = std::thread::spawn({
            let path = path.clone();
            move || {
                let file = std::fs::File::options().write(true).open(path);
                opened.send(()).unwrap();
                file.unwrap()
            }
        });
        while hold.is_undisturbed() {
            std::thread::yield_now();
        }
        assert!(is_open.try_recv().is_err(), "it waits");
        drop(hold);
        let file = writer.join().unwrap();
        assert!(matches!(check(&path), Writers::Present));
        drop(file);
    }

    #[test]
    fn what_is_no_regular_file_is_not_waited_for() {
        let (temp, path) = file();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(matches!(check(&link), Writers::Unknown));
        let fifo = temp.path().join("fifo");
        fs::mkfifoat(fs::CWD, &fifo, Mode::from_raw_mode(0o600)).unwrap();
        assert!(matches!(check(&fifo), Writers::Unknown));
    }

    /// NFS and SMB, whose `EAGAIN` says nothing, and any other.
    #[test]
    fn network_filesystems_are_not_asked() {
        for magic in [0x6969, 0xff53_4d42, 0xfe53_4d42, 0x0102_1997, 0x1234] {
            assert!(!has_plain_leases(magic), "{magic:x}");
        }
        assert!(has_plain_leases(0xef53) && has_plain_leases(FUSE));
    }
}
