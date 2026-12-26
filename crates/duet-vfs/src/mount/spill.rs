//! Spill files: local copies of containers whose parent cannot seek
//! cheaply.
//!
//! A zip's directory is at its end and its members are found by offset, so
//! a zip on a forward-only or expensive-to-seek parent (an FTP stream, a
//! gzip member) is copied to the local disk once and mounted from there.
//!
//! # Layout and ownership
//!
//! ```text
//! $XDG_CACHE_HOME/duet/                  ours, not group/other-writable; every ancestor
//!                                        owned by root or us and not writable by others
//!                                        (sticky directories such as /tmp excepted)
//!     mounts/                            0700, ours, opened O_DIRECTORY|O_NOFOLLOW
//!         <host>-<pid>-<n>.lock          flock(LOCK_EX) held for the instance's lifetime
//!         <host>-<pid>-<n>/              0700, this instance's spill files
//!             spill-<k>.bin              0600, O_EXCL | O_NOFOLLOW; unlinked at once
//! ```
//!
//! A spill or scratch file has a name only between its creation and the
//! unlink right after, while it is still empty: its bytes are reached
//! through the open descriptor alone, and the kernel frees them when that
//! closes, also if Duet crashes. What the sweep finds are empty instance
//! directories (and files of older versions).
//!
//! `<host>` is the host name with every character outside `[A-Za-z0-9.]`
//! replaced by `_`, so it never contains `-` and a name parses from the
//! right unambiguously: `web` and `web-2` are `web` and `web_2`.
//!
//! Everything below the root is handled relative to open directory
//! descriptors (`openat`, `mkdirat`, `unlinkat`), never by re-walking a
//! path, and a provider is handed the open spill file itself rather than a
//! path to reopen.
//!
//! Each running instance owns one directory and holds an exclusive `flock`
//! on its sibling `.lock` file. The startup sweep ([`sweep_stale`]) removes
//! every instance directory *of this host* whose lock it can take (its
//! owner has exited or crashed) and leaves everything else alone. The lock
//! file is created and locked *before* its directory exists, and the owner
//! checks after locking that the name still refers to the inode it locked,
//! so a directory with no lock file is always stale.
//!
//! # Budget
//!
//! All spill files of a table together stay within a byte budget
//! (`MountTableConfig::spill_budget`, by default a tenth of the cache
//! volume), and spilling never leaves less than a twentieth of the volume
//! free, counting the bytes of spills still being written. Bytes are
//! reserved before copying starts, so concurrent spills cannot overshoot
//! together. When a new spill does not fit, the table first deletes the
//! spill files of cached (unmounted) indexes, synchronously, then retries.
//! (`fstatvfs` counts an unlinked file's blocks as used until it closes.)
//!
//! # Blocking I/O
//!
//! Every filesystem call here runs on the blocking pool of the runtime the
//! table was created on (`spawn_blocking`), chunk by chunk while copying.
//! Dropping a [`SpillFile`] closes it; the table drops them off the UI
//! thread.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_trait::async_trait;
use duet_types::{
    Caps, EntryKind, ErrorKind, MetaPatch, Metadata, Result, UnixPathBuf, VPath, VfsError,
};
use futures_core::stream::BoxStream;
use rustix::fs::{AtFlags, CWD, FileType, FlockOperation, Mode as RMode, OFlags};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, ReadBuf};
use tokio::runtime::Handle;

use super::provider::{CancelToken, OpenPhase, OpenProgress};
use super::sums::{Checked, Sums};
use crate::local::assert_not_ui_thread;
use crate::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    Mode, RemoveKind, RenameFlags, VolumeStats, WriteOpts,
};

const CHUNK: usize = 1024 * 1024;

/// `$XDG_CACHE_HOME/duet/mounts`, or `$HOME/.cache/duet/mounts`. `None`
/// when neither variable is set, in which case spilling is unavailable and
/// a container on a parent that cannot seek fails to mount with a clear
/// error.
pub fn default_spill_root() -> Option<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".cache"))
        })?;
    Some(cache.join("duet").join("mounts"))
}

/// This host's name as it appears in instance directory names: characters
/// outside `[A-Za-z0-9.]` (including `-`) become `_`.
pub fn host_tag() -> String {
    let uname = rustix::system::uname();
    tag_of(&uname.nodename().to_string_lossy())
}

fn tag_of(host: &str) -> String {
    let tag: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if tag.is_empty() {
        "host".to_string()
    } else {
        tag
    }
}

/// Splits `<host>-<pid>-<n>` from the right; `None` unless pid and n are
/// numbers.
fn parse_instance(name: &str) -> Option<(&str, u32, u64)> {
    let mut parts = name.rsplitn(3, '-');
    let n = parts.next()?.parse().ok()?;
    let pid = parts.next()?.parse().ok()?;
    let host = parts.next()?;
    Some((host, pid, n))
}

fn io_err(e: io::Error, what: &str, path: &Path) -> Box<VfsError> {
    let kind = ErrorKind::from_io_error(&e);
    Box::new(VfsError::new(kind, format!("{what} {}: {e}", path.display())).with_source(e))
}

fn errno_err(e: rustix::io::Errno, what: &str, path: &Path) -> Box<VfsError> {
    io_err(io::Error::from(e), what, path)
}

/// The folder for temporary copies is not used: the source of the
/// `Permission` error an opening ends with, so that a caller can tell it
/// from an archive the user may not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheDirRefused {
    /// The folder with the problem: the one for the copies, or one above it.
    pub dir: PathBuf,
    pub problem: CacheDirProblem,
}

/// What is wrong with [`CacheDirRefused::dir`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheDirProblem {
    OthersCanChangeIt,
    BelongsToAnotherUser,
    /// A symlink, or a file.
    NotAFolder,
    /// It cannot be made, opened or looked at.
    NoAccess,
}

impl std::fmt::Display for CacheDirRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let dir = self.dir.display();
        match self.problem {
            CacheDirProblem::OthersCanChangeIt => write!(f, "{dir} can be changed by other users"),
            CacheDirProblem::BelongsToAnotherUser => write!(f, "{dir} belongs to another user"),
            CacheDirProblem::NotAFolder => write!(f, "{dir} is not a plain directory"),
            CacheDirProblem::NoAccess => write!(f, "{dir} is not accessible"),
        }
    }
}

impl std::error::Error for CacheDirRefused {}

fn refuse(dir: &Path, problem: CacheDirProblem) -> Box<VfsError> {
    let refused = CacheDirRefused {
        dir: dir.to_path_buf(),
        problem,
    };
    let message = format!("refusing to keep temporary copies: {refused}");
    Box::new(VfsError::new(ErrorKind::Permission, message).with_source(refused))
}

fn me() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Runs `f` on the blocking pool of `handle`, or inline without one.
pub(crate) async fn blocking<T, F>(handle: Option<&Handle>, f: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    match handle {
        Some(h) => h.spawn_blocking(f).await.map_err(|e| {
            Box::new(VfsError::new(
                ErrorKind::Fatal,
                super::errand::why_not_read(&e),
            ))
        })?,
        None => {
            assert_not_ui_thread();
            f()
        }
    }
}

const DIR_FLAGS: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::RDONLY);

/// Opens the directory `name` in `dir` without following a symlink.
fn open_dir_at(dir: impl AsFd, name: impl rustix::path::Arg) -> rustix::io::Result<OwnedFd> {
    rustix::fs::openat(dir, name, DIR_FLAGS, RMode::empty())
}

/// StrictModes-style check of every ancestor of the canonical `dir`
/// (excluding `dir` itself): owned by root or by us, and not writable by
/// group or others unless sticky (`/tmp`).
fn check_ancestors(dir: &Path) -> Result<()> {
    let mut cur = dir.parent();
    while let Some(a) = cur {
        let st = rustix::fs::stat(a).map_err(|e| errno_err(e, "cannot inspect", a))?;
        let sticky = st.st_mode & 0o1000 != 0;
        if (st.st_uid != 0 && st.st_uid != me()) || (st.st_mode & 0o022 != 0 && !sticky) {
            return Err(refuse(a, CacheDirProblem::OthersCanChangeIt));
        }
        cur = a.parent();
    }
    Ok(())
}

/// Opens (creating if needed) the spill root and checks it and its parent:
/// real directories owned by this user, the parent not writable by others,
/// every ancestor safe, the root tightened to `0700`.
fn open_private_root(root: &Path) -> Result<OwnedFd> {
    open_checked_root(root).map_err(|err| {
        let told = std::error::Error::source(&*err).is_some_and(|e| e.is::<CacheDirRefused>());
        if err.kind() != ErrorKind::Permission || told {
            return err;
        }
        let refused = CacheDirRefused {
            dir: root.to_path_buf(),
            problem: CacheDirProblem::NoAccess,
        };
        Box::new(VfsError::new(ErrorKind::Permission, err.message()).with_source(refused))
    })
}

fn open_checked_root(root: &Path) -> Result<OwnedFd> {
    let (Some(parent), Some(name)) = (root.parent(), root.file_name()) else {
        return Err(refuse(root, CacheDirProblem::NotAFolder));
    };
    std::fs::create_dir_all(parent).map_err(|e| io_err(e, "cannot create", parent))?;
    let parent = std::fs::canonicalize(parent).map_err(|e| io_err(e, "cannot resolve", parent))?;
    check_ancestors(&parent)?;
    let pfd = open_dir_at(CWD, &parent).map_err(|e| errno_err(e, "cannot open", &parent))?;
    let pst = rustix::fs::fstat(&pfd).map_err(|e| errno_err(e, "cannot inspect", &parent))?;
    if pst.st_uid != me() {
        return Err(refuse(&parent, CacheDirProblem::BelongsToAnotherUser));
    }
    if pst.st_mode & 0o022 != 0 {
        return Err(refuse(&parent, CacheDirProblem::OthersCanChangeIt));
    }
    match rustix::fs::mkdirat(&pfd, name, RMode::from_raw_mode(0o700)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(e) => return Err(errno_err(e, "cannot create", root)),
    }
    let rfd = open_dir_at(&pfd, name).map_err(|e| match e {
        rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR => {
            refuse(root, CacheDirProblem::NotAFolder)
        }
        e => errno_err(e, "cannot open", root),
    })?;
    let st = rustix::fs::fstat(&rfd).map_err(|e| errno_err(e, "cannot inspect", root))?;
    if st.st_uid != me() {
        return Err(refuse(root, CacheDirProblem::BelongsToAnotherUser));
    }
    if st.st_mode & 0o777 != 0o700 {
        rustix::fs::fchmod(&rfd, RMode::from_raw_mode(0o700))
            .map_err(|e| errno_err(e, "cannot restrict", root))?;
    }
    Ok(rfd)
}

fn open_lock_at(root: &OwnedFd, name: &str, create: bool) -> rustix::io::Result<OwnedFd> {
    let mut flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    if create {
        flags |= OFlags::CREATE | OFlags::EXCL;
    }
    rustix::fs::openat(root, name, flags, RMode::from_raw_mode(0o600))
}

fn try_lock(fd: &OwnedFd) -> rustix::io::Result<bool> {
    match rustix::fs::flock(fd, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Removes the files in instance directory `name` (fd-relative) and the
/// directory itself.
fn remove_instance_dir(root: &OwnedFd, name: &str) -> bool {
    if let Ok(dir) = open_dir_at(root, name)
        && let Ok(entries) = rustix::fs::Dir::read_from(&dir)
    {
        for e in entries.flatten() {
            let n = e.file_name().to_bytes();
            if n != b"." && n != b".." {
                let _ = rustix::fs::unlinkat(&dir, e.file_name(), AtFlags::empty());
            }
        }
    }
    rustix::fs::unlinkat(root, name, AtFlags::REMOVEDIR).is_ok()
}

/// Removes the spill directories of this host's instances that are no
/// longer running (their `.lock` can be taken). Entries of other hosts
/// and anything not named like an instance are left alone. Returns how
/// many were removed. A missing or foreign `root` is not an error.
/// Blocking: run it on the blocking pool at startup.
pub fn sweep_stale(root: &Path) -> Result<usize> {
    sweep_stale_for(root, &host_tag())
}

fn sweep_stale_for(root: &Path, host: &str) -> Result<usize> {
    assert_not_ui_thread();
    let rfd = match open_dir_at(CWD, root) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
            return Ok(0);
        }
        Err(e) => return Err(errno_err(e, "cannot open", root)),
    };
    let st = rustix::fs::fstat(&rfd).map_err(|e| errno_err(e, "cannot inspect", root))?;
    if st.st_uid != me() {
        return Ok(0); // not ours: nothing of ours can be inside
    }
    let mut dirs = Vec::new();
    let mut locks = Vec::new();
    let entries =
        rustix::fs::Dir::read_from(&rfd).map_err(|e| errno_err(e, "cannot list", root))?;
    for e in entries.flatten() {
        let Ok(name) = e.file_name().to_str() else {
            continue;
        };
        let (base, is_lock) = match name.strip_suffix(".lock") {
            Some(b) => (b, true),
            None => (name, false),
        };
        if !parse_instance(base).is_some_and(|(h, _, _)| h == host) {
            continue;
        }
        match (is_lock, e.file_type()) {
            (false, FileType::Directory) => dirs.push(base.to_string()),
            (true, FileType::RegularFile) => locks.push(base.to_string()),
            _ => {}
        }
    }
    let mut removed = 0;
    for name in &dirs {
        let lock_name = format!("{name}.lock");
        match open_lock_at(&rfd, &lock_name, false) {
            Ok(lock) => {
                if try_lock(&lock).unwrap_or(false) {
                    // Owner is gone: remove while holding its lock.
                    if remove_instance_dir(&rfd, name) {
                        removed += 1;
                    }
                    let _ = rustix::fs::unlinkat(&rfd, lock_name.as_str(), AtFlags::empty());
                }
            }
            // Owners lock before creating the directory: none is running.
            Err(rustix::io::Errno::NOENT) => {
                if remove_instance_dir(&rfd, name) {
                    removed += 1;
                }
            }
            Err(_) => {}
        }
    }
    for name in locks.iter().filter(|n| !dirs.contains(n)) {
        let lock_name = format!("{name}.lock");
        if let Ok(lock) = open_lock_at(&rfd, &lock_name, false)
            && try_lock(&lock).unwrap_or(false)
            && rustix::fs::unlinkat(&rfd, lock_name.as_str(), AtFlags::empty()).is_ok()
        {
            removed += 1;
        }
    }
    Ok(removed)
}

/// This process's spill directory, created on first use.
struct Instance {
    root: OwnedFd,
    name: String,
    dir: OwnedFd,
    dir_path: PathBuf,
    /// Held, never read: the `flock` lives as long as this descriptor.
    _lock: OwnedFd,
    next: AtomicU64,
}

#[derive(Default)]
struct Counts {
    /// Bytes of spill files and reservations.
    used: u64,
    /// Bytes reserved but not yet on disk (not yet reflected in the free
    /// space `statvfs` reports).
    in_flight: u64,
}

/// Spill bytes of one table.
#[derive(Default)]
pub(crate) struct Accounting {
    counts: Mutex<Counts>,
}

impl Accounting {
    fn lock(&self) -> std::sync::MutexGuard<'_, Counts> {
        self.counts.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn used(&self) -> u64 {
        self.lock().used
    }

    fn release(&self, used: u64, in_flight: u64) {
        let mut c = self.lock();
        c.used = c.used.saturating_sub(used);
        c.in_flight = c.in_flight.saturating_sub(in_flight);
    }
}

/// Why a spill of a given size cannot start now.
#[derive(Debug)]
pub(crate) struct Shortfall {
    pub(crate) needed: u64,
    pub(crate) limit: u64,
    pub(crate) used: u64,
    /// It is the disk that has no room, and `limit` what may be used of it.
    pub(crate) disk: bool,
}

/// Bytes reserved for a spill in progress. Its budget share moves to the
/// [`SpillFile`]; its in-flight share is released when the copy ends.
pub(crate) struct Reservation {
    acct: Arc<Accounting>,
    used: u64,
    in_flight: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.acct.release(self.used, self.in_flight);
    }
}

/// The spill area of one mount table.
pub(crate) struct SpillArea {
    root: Option<PathBuf>,
    budget: Option<u64>,
    instance: Mutex<Option<Arc<Instance>>>,
    handle: Option<Handle>,
    /// See [`super::MountTableConfig::background`].
    background: bool,
    acct: Arc<Accounting>,
    /// Test hook: `(total, available)` bytes instead of `fstatvfs`.
    #[cfg(test)]
    disk: Mutex<Option<(u64, u64)>>,
}

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(0);

impl SpillArea {
    pub(crate) fn new(
        root: Option<PathBuf>,
        budget: Option<u64>,
        handle: Option<Handle>,
        background: bool,
    ) -> Self {
        SpillArea {
            root,
            budget,
            instance: Mutex::new(None),
            handle,
            background,
            acct: Arc::default(),
            #[cfg(test)]
            disk: Mutex::new(None),
        }
    }

    pub(crate) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub(crate) fn handle(&self) -> Option<&Handle> {
        self.handle.as_ref()
    }

    pub(crate) fn bytes_in_use(&self) -> u64 {
        self.acct.used()
    }

    fn instance(&self) -> Result<Arc<Instance>> {
        let mut guard = self.instance.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(inst) = guard.as_ref() {
            return Ok(inst.clone());
        }
        let root_path = self.root.as_deref().ok_or_else(|| {
            Box::new(VfsError::new(
                ErrorKind::Fatal,
                "this container must be copied locally before it can be opened (its location \
                 cannot seek), but no cache directory is known: set $XDG_CACHE_HOME or $HOME",
            ))
        })?;
        let root = open_private_root(root_path)?;
        let base = format!("{}-{}", host_tag(), std::process::id());
        let inst = loop {
            let n = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!("{base}-{n}");
            let lock_name = format!("{name}.lock");
            let lock = match open_lock_at(&root, &lock_name, true) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::EXIST) => continue,
                Err(e) => return Err(errno_err(e, "cannot create", &root_path.join(&lock_name))),
            };
            if !try_lock(&lock).map_err(|e| errno_err(e, "cannot lock", root_path))? {
                continue;
            }
            // A sweeper may have unlinked the file between our create and
            // our lock; then the lock protects nothing. Check the name
            // still refers to it.
            let held = rustix::fs::fstat(&lock).map_err(|e| errno_err(e, "stat", root_path))?;
            match rustix::fs::statat(&root, lock_name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) if st.st_ino == held.st_ino && st.st_dev == held.st_dev => {}
                _ => continue,
            }
            rustix::fs::mkdirat(&root, name.as_str(), RMode::from_raw_mode(0o700))
                .map_err(|e| errno_err(e, "cannot create", &root_path.join(&name)))?;
            let dir = open_dir_at(&root, name.as_str())
                .map_err(|e| errno_err(e, "cannot open", &root_path.join(&name)))?;
            break Instance {
                dir_path: root_path.join(&name),
                root,
                name,
                dir,
                _lock: lock,
                next: AtomicU64::new(0),
            };
        };
        let inst = Arc::new(inst);
        *guard = Some(inst.clone());
        Ok(inst)
    }

    fn disk(&self, inst: &Instance) -> Result<(u64, u64)> {
        #[cfg(test)]
        if let Some(d) = *self.disk.lock().unwrap() {
            return Ok(d);
        }
        let st =
            rustix::fs::fstatvfs(&inst.dir).map_err(|e| errno_err(e, "statvfs", &inst.dir_path))?;
        Ok((
            st.f_blocks.saturating_mul(st.f_frsize),
            st.f_bavail.saturating_mul(st.f_frsize),
        ))
    }

    /// Reserves `size` bytes for a spill, against the budget and the free
    /// space of the cache volume minus spills still being written.
    /// Blocking (creates the instance directory on first use, `fstatvfs`).
    fn reserve_blocking(
        self: &Arc<Self>,
        size: u64,
    ) -> Result<std::result::Result<Reservation, Shortfall>> {
        let inst = self.instance()?;
        let (total, available) = self.disk(&inst)?;
        // What a background table leaves free, the others may still use.
        let (keep_free, share) = match self.background {
            true => (total / 10, total / 20),
            false => (total / 20, total / 10),
        };
        let limit = self.budget.unwrap_or(share);
        let mut c = self.acct.lock();
        let fits_budget = c.used.saturating_add(size) <= limit;
        let room = available
            .saturating_sub(keep_free)
            .saturating_sub(c.in_flight);
        if !(fits_budget && room >= size) {
            return Ok(Err(Shortfall {
                needed: size,
                limit: if fits_budget { room } else { limit },
                used: c.used,
                disk: fits_budget,
            }));
        }
        c.used += size;
        c.in_flight += size;
        Ok(Ok(Reservation {
            acct: self.acct.clone(),
            used: size,
            in_flight: size,
        }))
    }

    /// See [`Self::reserve_blocking`].
    pub(crate) async fn reserve(
        self: &Arc<Self>,
        size: u64,
    ) -> Result<std::result::Result<Reservation, Shortfall>> {
        let me = self.clone();
        blocking(self.handle.as_ref(), move || me.reserve_blocking(size)).await
    }

    /// Copies the `size` bytes of `reader` (of `path`) to a new private spill file
    /// covered by `reservation`. The file is closed (and so gone) if anything
    /// fails, or if the returned future is dropped, at any point before it
    /// is complete.
    pub(crate) async fn spill(
        self: &Arc<Self>,
        mut reservation: Reservation,
        mut reader: Box<dyn AsyncReadSeek>,
        path: &VPath,
        size: u64,
        cancel: &CancelToken,
        progress: Option<&OpenProgress>,
    ) -> Result<Arc<SpillFile>> {
        if let Some(p) = progress {
            p.begin(OpenPhase::Copying, size);
        }
        let me = self.clone();
        let used = std::mem::take(&mut reservation.used);
        let acct = reservation.acct.clone();
        // The guard is made inside the blocking task: if this future is
        // dropped while the task runs, the task's result (the guard) is
        // dropped with it and the file closed.
        let guard = blocking(self.handle.as_ref(), move || {
            let (file, display) = me.create_unnamed("spill")?;
            Ok(Arc::new(SpillFile {
                display,
                file: Arc::new(file),
                sums: Arc::default(),
                bytes: used,
                acct,
            }))
        })
        .await?;

        let mut total: u64 = 0;
        loop {
            cancel.check()?;
            let mut buf = vec![0u8; CHUNK];
            let n = reader
                .read(&mut buf)
                .await
                .map_err(|e| Box::new(VfsError::from_io(e).with_path(path.clone())))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > size {
                return Err(Box::new(
                    VfsError::new(
                        ErrorKind::Retryable,
                        "the container grew while it was being copied locally",
                    )
                    .with_path(path.clone()),
                ));
            }
            let g = guard.clone();
            let at = total - n as u64;
            blocking(self.handle.as_ref(), move || {
                g.sums.wrote(at, &buf[..n]);
                (&*g.file)
                    .write_all(&buf[..n])
                    .map_err(|e| io_err(e, "cannot write", &g.display))
            })
            .await?;
            if let Some(p) = progress {
                p.reached(total);
            }
        }
        if total != size {
            return Err(Box::new(
                VfsError::new(
                    ErrorKind::Retryable,
                    "the container shrank while it was being copied locally",
                )
                .with_path(path.clone()),
            ));
        }
        // Nobody may notice wrong bytes later: a tar has no checksums.
        let g = guard.clone();
        blocking(self.handle.as_ref(), move || {
            crate::local::kept_so_far(&g.file, &g.display)
                .map_err(|e| io_err(e, "cannot write", &g.display))
        })
        .await?;
        drop(reservation); // the copy is on disk: no longer in flight
        Ok(guard)
    }

    /// A new private file in this instance's directory, unlinked before
    /// anything is written to it, and the path it had for a moment (for
    /// messages). Refused if the name cannot be removed. Blocking.
    pub(crate) fn create_unnamed(&self, what: &str) -> Result<(File, PathBuf)> {
        let inst = self.instance()?;
        let k = inst.next.fetch_add(1, Ordering::Relaxed);
        let name = format!("{what}-{k}.bin");
        let display = inst.dir_path.join(&name);
        let fd = rustix::fs::openat(
            &inst.dir,
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            RMode::from_raw_mode(0o600),
        )
        .map_err(|e| errno_err(e, "cannot create", &display))?;
        rustix::fs::unlinkat(&inst.dir, name.as_str(), AtFlags::empty())
            .map_err(|e| errno_err(e, "cannot unlink", &display))?;
        Ok((File::from(fd), display))
    }

    /// Reserves `size` more bytes for a scratch file, for good (until
    /// [`Self::release_bytes`]). Blocking.
    pub(crate) fn reserve_bytes_blocking(
        self: &Arc<Self>,
        size: u64,
    ) -> Result<std::result::Result<(), Shortfall>> {
        Ok(self.reserve_blocking(size)?.map(|mut r| {
            // Both shares stay taken: the budget share until
            // `release_bytes`, the in-flight share (bytes promised but not
            // on disk yet, which free space does not show) until
            // `written_bytes` says they were written.
            r.used = 0;
            r.in_flight = 0;
        }))
    }

    /// Gives back `size` bytes of budget and `unwritten` in-flight bytes
    /// taken by [`Self::reserve_bytes_blocking`].
    pub(crate) fn release_bytes(&self, size: u64, unwritten: u64) {
        self.acct.release(size, unwritten);
    }

    /// `size` reserved scratch bytes are now on disk (free space shows
    /// them): no longer in flight.
    pub(crate) fn written_bytes(&self, size: u64) {
        self.acct.release(0, size);
    }

    /// Test hook: `(total, available)` bytes of the cache volume.
    #[cfg(test)]
    pub(crate) fn set_disk(&self, total: u64, available: u64) {
        *self.disk.lock().unwrap() = Some((total, available));
    }

    /// Removes this instance's directory and lock file. Called at shutdown.
    /// Blocking.
    pub(crate) fn remove_instance(&self) {
        let inst = self
            .instance
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(inst) = inst {
            remove_instance_dir(&inst.root, &inst.name);
            let _ = rustix::fs::unlinkat(
                &inst.root,
                format!("{}.lock", inst.name).as_str(),
                AtFlags::empty(),
            );
        }
    }
}

/// One spill file: an open descriptor, without a name. Its space is freed
/// when the last reference to the descriptor -- the live mount and the
/// index-cache entry each hold one -- is dropped.
pub(crate) struct SpillFile {
    display: PathBuf,
    file: Arc<File>,
    sums: Arc<Sums>,
    bytes: u64,
    acct: Arc<Accounting>,
}

impl SpillFile {
    /// A read-only filesystem serving this spill file from its open
    /// descriptor, and the path to ask it for.
    pub(crate) fn source(&self) -> (Arc<dyn FileSystem>, VPath) {
        let path = UnixPathBuf::from_os_lossy(self.display.as_os_str())
            .unwrap_or_else(|_| UnixPathBuf::root());
        (
            Arc::new(SpillFs {
                file: self.file.clone(),
                sums: self.sums.clone(),
                len: self.bytes,
            }),
            VPath::local(path),
        )
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        self.acct.release(self.bytes, 0);
    }
}

/// Serves one spill file, read-only, from its open descriptor: whatever
/// path it is asked for. Reads are `pread`s at a per-reader position.
struct SpillFs {
    file: Arc<File>,
    sums: Arc<Sums>,
    /// What was written. The file itself may have been cut short since, which a
    /// read is to find out and not take for the end.
    len: u64,
}

impl SpillFs {
    fn read_only(p: &VPath) -> Box<VfsError> {
        Box::new(
            VfsError::new(ErrorKind::Fatal, "a local archive copy is read-only")
                .with_path(p.clone()),
        )
    }
}

#[async_trait]
impl FileSystem for SpillFs {
    fn scheme(&self) -> &'static str {
        "spill"
    }

    fn caps(&self) -> Caps {
        Caps::RANDOM_READ | Caps::CHEAP_SEEK | Caps::CHEAP_STAT
    }

    fn read_dir(&self, p: &VPath, _opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        let err = Box::new(
            VfsError::new(ErrorKind::Conflict, "a local archive copy is a file")
                .with_path(p.clone()),
        );
        Box::pin(futures_util::stream::iter([Err(err)]))
    }

    async fn stat(&self, _p: &VPath, _follow: bool) -> Result<Metadata> {
        let mut m = Metadata::minimal(EntryKind::File);
        m.size = self.len;
        Ok(m)
    }

    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        Err(Self::read_only(p))
    }

    async fn open_read(&self, _p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        Ok(Box::new(PreadReader {
            len: self.len,
            file: self.file.clone(),
            sums: self.sums.clone(),
            last: Checked::default(),
            pos: 0,
            pending: None,
        }))
    }

    async fn open_write(&self, p: &VPath, _o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        Err(Self::read_only(p))
    }

    async fn create_dir(&self, p: &VPath, _mode: Option<Mode>) -> Result<()> {
        Err(Self::read_only(p))
    }

    async fn remove(&self, p: &VPath, _kind: RemoveKind) -> Result<()> {
        Err(Self::read_only(p))
    }

    async fn rename(&self, from: &VPath, _to: &VPath, _flags: RenameFlags) -> Result<()> {
        Err(Self::read_only(from))
    }

    async fn link(&self, source: &VPath, _dest: &VPath) -> Result<()> {
        Err(Self::read_only(source))
    }

    async fn symlink(&self, _target: &str, link_path: &VPath) -> Result<()> {
        Err(Self::read_only(link_path))
    }

    async fn set_meta(&self, p: &VPath, _m: &MetaPatch) -> Result<()> {
        Err(Self::read_only(p))
    }

    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        Err(Self::read_only(p))
    }

    async fn server_side_copy(
        &self,
        _from: &VPath,
        _to: &VPath,
        _on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        Ok(CopyOutcome::Unsupported)
    }
}

/// A seekable reader over a shared descriptor using positional reads, so
/// readers never disturb each other's offset. Reads block inline, as
/// `LocalFs`'s do (guarded against the UI thread).
struct PreadReader {
    file: Arc<File>,
    len: u64,
    sums: Arc<Sums>,
    last: Checked,
    pos: u64,
    pending: Option<io::Result<u64>>,
}

impl AsyncRead for PreadReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        assert_not_ui_thread();
        let me = &mut *self;
        let left = me.len.saturating_sub(me.pos);
        let n = left.min(buf.remaining() as u64) as usize;
        let into = buf.initialize_unfilled_to(n);
        me.sums.read(&me.file, into, me.pos, &mut me.last)?;
        buf.advance(n);
        me.pos += n as u64;
        Poll::Ready(Ok(()))
    }
}

impl AsyncSeek for PreadReader {
    fn start_seek(mut self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        let len = i128::from(self.len);
        let target = match position {
            io::SeekFrom::Start(n) => n as i128,
            io::SeekFrom::End(d) => len + d as i128,
            io::SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if target < 0 || target > u64::MAX as i128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek out of range",
            ));
        }
        self.pos = target as u64;
        self.pending = Some(Ok(self.pos));
        Ok(())
    }

    fn poll_complete(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(self.pending.take().unwrap_or(Ok(self.pos)))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn area(root: PathBuf) -> Arc<SpillArea> {
        Arc::new(SpillArea::new(Some(root), None, None, false))
    }

    #[test]
    fn instance_names_parse_from_the_right() {
        assert_eq!(tag_of("web-2"), "web_2");
        assert_eq!(parse_instance("web-12-3"), Some(("web", 12, 3)));
        assert_eq!(parse_instance("web_2-12-3"), Some(("web_2", 12, 3)));
        assert_eq!(parse_instance("web-2-12-3"), Some(("web-2", 12, 3)));
        assert_eq!(parse_instance("web-x-3"), None);
        assert_eq!(parse_instance("junk"), None);
    }

    #[test]
    fn sweep_removes_only_this_hosts_unlocked_instances() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("mounts");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mk = |name: &str, lock: bool| {
            std::fs::create_dir(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("spill-0.bin"), b"x").unwrap();
            if lock {
                std::fs::write(root.join(format!("{name}.lock")), b"").unwrap();
            }
        };
        mk("web-10-0", true); // ours, crashed
        mk("web-11-0", false); // ours, no lock file
        mk("web_2-10-0", true); // host web-2
        mk("web-2-10-0", false); // hostile/legacy name: host "web-2"
        std::fs::write(root.join("web-12-0.lock"), b"").unwrap(); // lock only
        std::fs::write(root.join("web-junk"), b"x").unwrap(); // not an instance
        std::fs::write(root.join("web-13-0"), b"x").unwrap(); // a file, not a dir

        let removed = sweep_stale_for(&root, "web").unwrap();
        assert_eq!(removed, 3);
        assert!(!root.join("web-10-0").exists());
        assert!(!root.join("web-10-0.lock").exists());
        assert!(!root.join("web-11-0").exists());
        assert!(!root.join("web-12-0.lock").exists());
        assert!(root.join("web_2-10-0").exists());
        assert!(root.join("web-2-10-0").exists());
        assert!(root.join("web-junk").exists());
        assert!(root.join("web-13-0").exists());
    }

    #[test]
    fn sweep_keeps_a_live_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("mounts");
        let a = area(root.clone());
        let live = a.instance().unwrap();
        assert_eq!(sweep_stale(&root).unwrap(), 0);
        assert!(live.dir_path.exists());
        drop(live);
        a.remove_instance();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn sweep_of_a_missing_root_is_a_no_op() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(sweep_stale(&tmp.path().join("absent")).unwrap(), 0);
    }

    #[test]
    fn root_is_private_and_unsafe_roots_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        std::fs::create_dir(&cache).unwrap();
        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755)).unwrap();
        let root = cache.join("mounts");
        let inst = area(root.clone()).instance().unwrap();
        let mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let mode = std::fs::metadata(&inst.dir_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        assert!(inst.name.starts_with(&format!("{}-", host_tag())));

        // A symlinked root.
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let link = cache.join("linked");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        let why = |err: Box<VfsError>| {
            assert_eq!(err.kind(), ErrorKind::Permission);
            let source = std::error::Error::source(&*err);
            source.and_then(|e| e.downcast_ref()).cloned()
        };
        let refused = |dir: &Path, problem| {
            let dir = std::fs::canonicalize(dir.parent().unwrap())
                .unwrap()
                .join(dir.file_name().unwrap());
            Some(CacheDirRefused { dir, problem })
        };
        let err = area(link.clone())
            .instance()
            .err()
            .expect("symlinked root refused");
        assert_eq!(why(err), refused(&link, CacheDirProblem::NotAFolder));

        // A world-writable parent.
        let open = tmp.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = area(open.join("mounts")).instance().err().unwrap();
        assert_eq!(why(err), refused(&open, CacheDirProblem::OthersCanChangeIt));

        // A group-writable (non-sticky) ancestor.
        let shared = tmp.path().join("shared");
        std::fs::create_dir_all(shared.join("cache")).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o775)).unwrap();
        let err = area(shared.join("cache").join("mounts"))
            .instance()
            .err()
            .unwrap();
        assert!(err.to_string().contains("other users"), "{err}");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn no_cache_directory_is_a_clear_fatal_error() {
        let a = SpillArea::new(None, None, None, false);
        let err = a.instance().err().unwrap();
        assert_eq!(err.kind(), ErrorKind::Fatal);
        assert!(err.to_string().contains("XDG_CACHE_HOME"), "{err}");
    }

    #[test]
    fn reservations_count_against_the_budget_until_released() {
        let tmp = tempfile::tempdir().unwrap();
        let a = Arc::new(SpillArea::new(
            Some(tmp.path().join("mounts")),
            Some(100),
            None,
            false,
        ));
        let r1 = a.reserve_blocking(60).unwrap().unwrap();
        let Err(short) = a.reserve_blocking(60).unwrap() else {
            panic!("over budget")
        };
        assert_eq!((short.needed, short.limit, short.used), (60, 100, 60));
        drop(r1);
        assert_eq!(a.bytes_in_use(), 0);
        assert!(a.reserve_blocking(60).unwrap().is_ok());
    }

    #[test]
    fn parallel_spills_near_the_free_space_reserve_count_each_other() {
        let tmp = tempfile::tempdir().unwrap();
        let a = Arc::new(SpillArea::new(
            Some(tmp.path().join("mounts")),
            Some(u64::MAX),
            None,
            false,
        ));
        // 1000 bytes total, 600 free, 50 kept free: room for 550.
        *a.disk.lock().unwrap() = Some((1000, 600));
        let held: Vec<_> = (0..2)
            .map(|_| a.reserve_blocking(200).unwrap().unwrap())
            .collect();
        // statvfs still says 600 free: the two in-flight copies must count.
        assert!(a.reserve_blocking(200).unwrap().is_err());
        assert!(a.reserve_blocking(150).unwrap().is_ok());
        drop(held);
    }

    /// Whatever a background table takes, an ordinary one still finds room.
    #[test]
    fn a_background_table_leaves_more_of_the_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Some(tmp.path().join("mounts"));
        let a = Arc::new(SpillArea::new(root.clone(), None, None, true));
        let taken = |a: &Arc<SpillArea>, free: u64| {
            *a.disk.lock().unwrap() = Some((1000, free));
            let fits = |n: &u64| a.reserve_blocking(*n).unwrap().is_ok();
            (0..=1000).rev().find(fits).unwrap()
        };
        assert_eq!(taken(&a, 1000), 50, "a twentieth of the volume");
        assert_eq!(taken(&a, 130), 30, "a tenth stays free");
        assert_eq!(taken(&a, 100), 0);
        let short = a.reserve_blocking(1).unwrap().err().unwrap();
        assert!(short.disk);
        *a.disk.lock().unwrap() = Some((1000, 1000));
        let short = a.reserve_blocking(51).unwrap().err().unwrap();
        assert_eq!((short.disk, short.limit), (false, 50));
        let panels = Arc::new(SpillArea::new(root, None, None, false));
        assert_eq!(taken(&panels, 100), 50);
    }

    /// The cache folder can be on a drive that says only at a close that it could
    /// not keep what it took.
    #[tokio::test]
    async fn data_safety_a_copy_the_drive_did_not_keep_is_not_served() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, kept) in [("lost-EIO", false), ("fine", true)] {
            let cache = tmp.path().join(crate::failpoint::LATE_ERRORS).join(name);
            std::fs::create_dir_all(&cache).unwrap();
            std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o700)).unwrap();
            let a = area(cache.join("mounts"));
            let mem = crate::memfs::MemFs::new();
            mem.put("/c", b"0123456789");
            let p = VPath::local(UnixPathBuf::new("/c").unwrap());
            let r = a.reserve(10).await.unwrap().unwrap();
            let from = mem.open_read(&p).await.unwrap();
            let copied = a.spill(r, from, &p, 10, &CancelToken::new(), None).await;
            assert_eq!(copied.is_ok(), kept, "{name}");
            drop(copied);
            assert_eq!(a.bytes_in_use(), 0);
        }
    }

    #[tokio::test]
    async fn spill_file_is_served_from_its_descriptor_and_has_no_name() {
        let tmp = tempfile::tempdir().unwrap();
        let a = area(tmp.path().join("mounts"));
        let mem = crate::memfs::MemFs::new();
        mem.put("/c", b"0123456789");
        let p = VPath::local(UnixPathBuf::new("/c").unwrap());
        let r = a.reserve(10).await.unwrap().unwrap();
        let f = a
            .spill(
                r,
                mem.open_read(&p).await.unwrap(),
                &p,
                10,
                &CancelToken::new(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(a.bytes_in_use(), 10);
        let (fs, path) = f.source();
        use std::os::unix::fs::MetadataExt;
        let st = f.file.metadata().unwrap();
        assert_eq!((st.nlink(), st.mode() & 0o777), (0, 0o600));
        assert_eq!(
            std::fs::read_dir(f.display.parent().unwrap())
                .unwrap()
                .count(),
            0
        );
        let mut rd = fs.open_read(&path).await.unwrap();
        tokio::io::AsyncSeekExt::seek(&mut rd, io::SeekFrom::Start(4))
            .await
            .unwrap();
        let mut s = String::new();
        rd.read_to_string(&mut s).await.unwrap();
        assert_eq!(s, "456789");
        // A file that lost its end is not a shorter archive.
        f.file.set_len(4).unwrap();
        assert_eq!(fs.stat(&path, true).await.unwrap().size, 10);
        let mut rd = fs.open_read(&path).await.unwrap();
        assert!(rd.read_to_string(&mut s).await.is_err());
        drop((rd, fs));
        drop(f);
        assert_eq!(a.bytes_in_use(), 0);
    }
}
