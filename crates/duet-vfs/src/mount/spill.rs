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
//! $XDG_CACHE_HOME/duet/                  must be ours, a real directory, not group/other-writable
//!     mounts/                            0700, must be ours, not a symlink
//!         <host>-<pid>-<n>.lock          flock(LOCK_EX) held for the instance's lifetime
//!         <host>-<pid>-<n>/              0700, this instance's spill files
//!             spill-<k>.bin              0600, O_EXCL | O_NOFOLLOW
//! ```
//!
//! Each running instance owns one directory and holds an exclusive `flock`
//! on its sibling `.lock` file. The startup sweep ([`sweep_stale`]) removes
//! every instance directory *of this host* whose lock it can take, i.e.
//! whose owner has exited or crashed, and leaves the others alone: a second
//! instance (`--new-instance`) never deletes the first one's files, and a
//! cache directory shared between hosts (an NFS home, where `flock` may
//! not be coherent) is only swept of this host's leftovers.
//!
//! The lock file is created and locked *before* its directory exists, and
//! the owner checks after locking that the lock path still names the inode
//! it locked (a sweeper may have removed an unlocked file in between). A
//! directory with no lock file is therefore always stale.
//!
//! # Budget
//!
//! All spill files of a table together stay within a byte budget
//! (`MountTableConfig::spill_budget`, by default a tenth of the cache
//! volume), and a spill never leaves less than a twentieth of that volume
//! free. Bytes are reserved before copying starts, so concurrent spills
//! cannot overshoot together. When a new spill does not fit, the table
//! first drops the spill files of cached (unmounted) indexes.
//!
//! # Blocking I/O
//!
//! Every filesystem call here runs on the blocking pool of the runtime the
//! table was created on (`spawn_blocking`), chunk by chunk while copying.
//! [`SpillFile`]'s `Drop` removes the file the same way; without a runtime
//! it removes inline, except on the UI thread, where it queues the path for
//! the table's next reap.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use duet_types::{ErrorKind, Result, UnixPathBuf, VPath, VfsError};
use rustix::fs::{FlockOperation, OFlags};
use tokio::io::AsyncReadExt;
use tokio::runtime::Handle;

use super::provider::CancelToken;
use crate::FileSystem;
use crate::local::{assert_not_ui_thread, is_ui_thread};

/// Paths whose removal was deferred because the last reference to them
/// was dropped on the UI thread with no runtime to hand it to.
pub(crate) type PendingRemovals = Arc<Mutex<Vec<PathBuf>>>;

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

/// This host's name, reduced to `[A-Za-z0-9.-]`: the prefix of this
/// host's instance directories in the spill root.
pub fn host_tag() -> String {
    let uname = rustix::system::uname();
    let raw = uname.nodename().to_string_lossy();
    let tag: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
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

fn io_err(e: io::Error, what: &str, path: &Path) -> Box<VfsError> {
    let kind = ErrorKind::from_io_error(&e);
    Box::new(VfsError::new(kind, format!("{what} {}: {e}", path.display())).with_source(e))
}

fn errno_err(e: rustix::io::Errno, what: &str, path: &Path) -> Box<VfsError> {
    io_err(io::Error::from(e), what, path)
}

fn refuse(msg: String) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Permission, msg))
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
                format!("blocking task failed: {e}"),
            ))
        })?,
        None => {
            assert_not_ui_thread();
            f()
        }
    }
}

/// Checks `dir` is a real directory owned by this user.
fn check_owned_dir(dir: &Path, what: &str) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(dir).map_err(|e| io_err(e, "cannot inspect", dir))?;
    if !meta.file_type().is_dir() {
        return Err(refuse(format!(
            "{what} {} is not a plain directory (a symlink?); refusing to use it",
            dir.display()
        )));
    }
    if meta.uid() != rustix::process::getuid().as_raw() {
        return Err(refuse(format!(
            "{what} {} belongs to another user; refusing to use it",
            dir.display()
        )));
    }
    Ok(meta)
}

/// Creates `root` if needed and checks it and its parent: real
/// directories owned by this user, the parent not writable by others, the
/// root tightened to `0700`. Spill files hold the contents of archives the
/// user opened, possibly from remote hosts.
fn ensure_private_root(root: &Path) -> Result<()> {
    let parent = root
        .parent()
        .ok_or_else(|| refuse(format!("spill directory {} has no parent", root.display())))?;
    fs::create_dir_all(parent).map_err(|e| io_err(e, "cannot create", parent))?;
    let pmeta = check_owned_dir(parent, "cache directory")?;
    if pmeta.mode() & 0o022 != 0 {
        return Err(refuse(format!(
            "cache directory {} is writable by other users; refusing to spill there",
            parent.display()
        )));
    }
    match fs::DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io_err(e, "cannot create", root)),
    }
    let meta = check_owned_dir(root, "spill directory")?;
    if meta.mode() & 0o777 != 0o700 {
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))
            .map_err(|e| io_err(e, "cannot restrict", root))?;
    }
    Ok(())
}

/// Opens `path` without following a final symlink, for locking.
fn open_lock(path: &Path, create: bool) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32);
    if create {
        opts.create_new(true);
    }
    opts.open(path)
}

fn try_lock(file: &File) -> io::Result<bool> {
    match rustix::fs::flock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(true),
        Err(e) if e == rustix::io::Errno::WOULDBLOCK => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Removes the spill directories of this host's instances that are no
/// longer running (their `.lock` can be taken), and this host's stray
/// files. Entries of other hosts are left alone. Returns how many
/// directories and files were removed. A missing `root` is not an error.
/// Blocking: run it on the blocking pool at startup.
pub fn sweep_stale(root: &Path) -> Result<usize> {
    sweep_stale_for(root, &host_tag())
}

fn sweep_stale_for(root: &Path, host: &str) -> Result<usize> {
    assert_not_ui_thread();
    let meta = match fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(io_err(e, "cannot inspect", root)),
    };
    if !meta.file_type().is_dir() || meta.uid() != rustix::process::getuid().as_raw() {
        // Not ours to clean: `ensure_private_root` refuses to spill there
        // too, so nothing of ours can be inside.
        return Ok(0);
    }
    let prefix = format!("{host}-");
    let mut removed = 0;
    let entries = fs::read_dir(root).map_err(|e| io_err(e, "cannot list", root))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            let lock_path = root.join(format!("{name}.lock"));
            match open_lock(&lock_path, false) {
                Ok(lock) => {
                    if try_lock(&lock).unwrap_or(false) {
                        // Owner is gone. Remove the directory while holding
                        // the lock, then the lock file itself.
                        if fs::remove_dir_all(&path).is_ok() {
                            removed += 1;
                        }
                        let _ = fs::remove_file(&lock_path);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    // Owners lock before creating the directory: none is
                    // running.
                    if fs::remove_dir_all(&path).is_ok() {
                        removed += 1;
                    }
                }
                Err(_) => {}
            }
        } else if let Some(stem) = name.strip_suffix(".lock") {
            if root.join(stem).exists() {
                continue; // handled with its directory
            }
            if let Ok(lock) = open_lock(&path, false)
                && try_lock(&lock).unwrap_or(false)
                && fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        } else if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// This process's spill directory, created on first use.
struct Instance {
    dir: PathBuf,
    lock_path: PathBuf,
    /// Held, never read: the `flock` lives as long as this descriptor.
    _lock: File,
    next: AtomicU64,
}

/// Bytes of spill files (and in-flight reservations) of one table.
#[derive(Default)]
pub(crate) struct Accounting {
    used: Mutex<u64>,
}

impl Accounting {
    pub(crate) fn used(&self) -> u64 {
        *self.used.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn release(&self, n: u64) {
        let mut u = self.used.lock().unwrap_or_else(|p| p.into_inner());
        *u = u.saturating_sub(n);
    }
}

/// Why a spill of a given size cannot start now.
#[derive(Debug)]
pub(crate) struct Shortfall {
    pub(crate) needed: u64,
    pub(crate) limit: u64,
    pub(crate) used: u64,
}

/// Bytes reserved for a spill in progress; released on drop unless turned
/// into a [`SpillFile`].
pub(crate) struct Reservation {
    acct: Arc<Accounting>,
    bytes: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.acct.release(self.bytes);
    }
}

/// The spill area of one mount table.
pub(crate) struct SpillArea {
    root: Option<PathBuf>,
    budget: Option<u64>,
    instance: Mutex<Option<Arc<Instance>>>,
    pending: PendingRemovals,
    handle: Option<Handle>,
    acct: Arc<Accounting>,
}

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(0);

impl SpillArea {
    pub(crate) fn new(
        root: Option<PathBuf>,
        budget: Option<u64>,
        pending: PendingRemovals,
        handle: Option<Handle>,
    ) -> Self {
        SpillArea {
            root,
            budget,
            instance: Mutex::new(None),
            pending,
            handle,
            acct: Arc::default(),
        }
    }

    pub(crate) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub(crate) fn bytes_in_use(&self) -> u64 {
        self.acct.used()
    }

    fn instance(&self) -> Result<Arc<Instance>> {
        let mut guard = self.instance.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(inst) = guard.as_ref() {
            return Ok(inst.clone());
        }
        let root = self.root.as_deref().ok_or_else(|| {
            Box::new(VfsError::new(
                ErrorKind::Fatal,
                "this container must be copied locally before it can be opened (its location \
                 cannot seek), but no cache directory is known: set $XDG_CACHE_HOME or $HOME",
            ))
        })?;
        ensure_private_root(root)?;
        let base = format!("{}-{}", host_tag(), std::process::id());
        let inst = loop {
            let n = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!("{base}-{n}");
            let lock_path = root.join(format!("{name}.lock"));
            let lock = match open_lock(&lock_path, true) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_err(e, "cannot create", &lock_path)),
            };
            if !try_lock(&lock).map_err(|e| io_err(e, "cannot lock", &lock_path))? {
                continue;
            }
            // A sweeper may have unlinked the file between our create and
            // our lock; then the lock protects nothing. Check it is still
            // the file at that path.
            let held = rustix::fs::fstat(&lock).map_err(|e| errno_err(e, "stat", &lock_path))?;
            match fs::symlink_metadata(&lock_path) {
                Ok(m) if m.ino() == held.st_ino && m.dev() == held.st_dev => {}
                _ => continue,
            }
            let dir = root.join(&name);
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(|e| io_err(e, "cannot create", &dir))?;
            break Instance {
                dir,
                lock_path,
                _lock: lock,
                next: AtomicU64::new(0),
            };
        };
        let inst = Arc::new(inst);
        *guard = Some(inst.clone());
        Ok(inst)
    }

    /// Reserves `size` bytes for a spill, against the budget and the free
    /// space of the cache volume. Blocking (creates the instance directory
    /// on first use, `statvfs`).
    fn reserve_blocking(
        self: &Arc<Self>,
        size: u64,
    ) -> Result<std::result::Result<Reservation, Shortfall>> {
        let inst = self.instance()?;
        let st = rustix::fs::statvfs(&inst.dir).map_err(|e| errno_err(e, "statvfs", &inst.dir))?;
        let total = st.f_blocks.saturating_mul(st.f_frsize);
        let available = st.f_bavail.saturating_mul(st.f_frsize);
        let keep_free = total / 20;
        let limit = self.budget.unwrap_or(total / 10);
        let mut used = self.acct.used.lock().unwrap_or_else(|p| p.into_inner());
        let fits_budget = used.saturating_add(size) <= limit;
        let fits_disk = available.saturating_sub(keep_free) >= size;
        if !(fits_budget && fits_disk) {
            return Ok(Err(Shortfall {
                needed: size,
                limit: if fits_budget {
                    available.saturating_sub(keep_free)
                } else {
                    limit
                },
                used: *used,
            }));
        }
        *used += size;
        Ok(Ok(Reservation {
            acct: self.acct.clone(),
            bytes: size,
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

    /// Copies `size` bytes of `path` in `fs` to a new private spill file
    /// covered by `reservation`. The file is removed again if anything
    /// fails (or the returned future is dropped) before it is complete.
    pub(crate) async fn spill(
        self: &Arc<Self>,
        mut reservation: Reservation,
        fs: &dyn FileSystem,
        path: &VPath,
        size: u64,
        cancel: &CancelToken,
    ) -> Result<Arc<SpillFile>> {
        let me = self.clone();
        let (file, file_path) = blocking(self.handle.as_ref(), move || {
            let inst = me.instance()?;
            let k = inst.next.fetch_add(1, Ordering::Relaxed);
            let file_path = inst.dir.join(format!("spill-{k}.bin"));
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(OFlags::NOFOLLOW.bits() as i32)
                .open(&file_path)
                .map_err(|e| io_err(e, "cannot create", &file_path))?;
            Ok((file, file_path))
        })
        .await?;
        // From here on the guard owns the file: any early return removes it.
        // The reserved bytes move from the reservation to the guard.
        let bytes = std::mem::take(&mut reservation.bytes);
        let guard = Arc::new(SpillFile {
            path: file_path,
            bytes,
            acct: reservation.acct.clone(),
            pending: self.pending.clone(),
            handle: self.handle.clone(),
        });
        drop(reservation);

        let mut reader = fs.open_read(path).await?;
        let mut file = Some(file);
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
            let mut f = file.take().expect("file is put back after every chunk");
            let target = guard.path.clone();
            f = blocking(self.handle.as_ref(), move || {
                f.write_all(&buf[..n])
                    .map_err(|e| io_err(e, "cannot write", &target))?;
                Ok(f)
            })
            .await?;
            file = Some(f);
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
        // Closing a written file is a syscall: do it off the async worker.
        if let Some(f) = file {
            blocking(self.handle.as_ref(), move || {
                drop(f);
                Ok(())
            })
            .await?;
        }
        Ok(guard)
    }

    /// Removes this instance's directory and lock file. Called at shutdown;
    /// anything still open there is gone afterwards. Blocking.
    pub(crate) fn remove_instance(&self) {
        let inst = self
            .instance
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(inst) = inst {
            let _ = fs::remove_dir_all(&inst.dir);
            let _ = fs::remove_file(&inst.lock_path);
        }
    }
}

/// One spill file; removed when the last reference (the live mount and
/// the index-cache entry each hold one) is dropped.
pub(crate) struct SpillFile {
    path: PathBuf,
    bytes: u64,
    acct: Arc<Accounting>,
    pending: PendingRemovals,
    handle: Option<Handle>,
}

impl SpillFile {
    /// The spill file as a local [`VPath`].
    pub(crate) fn vpath(&self) -> Result<VPath> {
        let inner = UnixPathBuf::from_os_lossy(self.path.as_os_str()).map_err(|e| {
            Box::new(VfsError::new(
                ErrorKind::Fatal,
                format!("spill path {} is not usable: {e}", self.path.display()),
            ))
        })?;
        Ok(VPath::local(inner))
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        self.acct.release(self.bytes);
        let path = std::mem::take(&mut self.path);
        match &self.handle {
            Some(h) => {
                h.spawn_blocking(move || {
                    let _ = fs::remove_file(path);
                });
            }
            None if is_ui_thread() => {
                self.pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(path);
            }
            None => {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Removes the files queued by drops on the UI thread. No-op on the UI
/// thread itself.
pub(crate) fn drain_pending(pending: &PendingRemovals) {
    if is_ui_thread() {
        return;
    }
    let paths = std::mem::take(&mut *pending.lock().unwrap_or_else(|p| p.into_inner()));
    for p in paths {
        let _ = fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(root: PathBuf) -> Arc<SpillArea> {
        Arc::new(SpillArea::new(Some(root), None, Arc::default(), None))
    }

    #[test]
    fn sweep_removes_this_hosts_unlocked_instances_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("mounts");
        let host = host_tag();

        // A live instance: its lock is held by `a`.
        let a = area(root.clone());
        let live = a.instance().unwrap();
        fs::write(live.dir.join("spill-0.bin"), b"live").unwrap();

        // A crashed instance of this host: directory and lock, nobody holding it.
        let dead = format!("{host}-999-0");
        fs::create_dir(root.join(&dead)).unwrap();
        fs::write(root.join(&dead).join("spill-0.bin"), b"stale").unwrap();
        fs::write(root.join(format!("{dead}.lock")), b"").unwrap();
        // A directory of this host without a lock file and a stray file.
        fs::create_dir(root.join(format!("{host}-998-0"))).unwrap();
        fs::write(root.join(format!("{host}-junk")), b"x").unwrap();
        // Another host's leftovers are not ours to judge.
        fs::create_dir(root.join("otherhost-1-0")).unwrap();
        fs::write(root.join("otherhost-1-0.lock"), b"").unwrap();

        let removed = sweep_stale(&root).unwrap();
        assert_eq!(removed, 3);
        assert!(!root.join(&dead).exists());
        assert!(!root.join(format!("{dead}.lock")).exists());
        assert!(!root.join(format!("{host}-998-0")).exists());
        assert!(!root.join(format!("{host}-junk")).exists());
        assert!(root.join("otherhost-1-0").exists(), "other host kept");
        assert!(live.dir.join("spill-0.bin").exists(), "live instance kept");
        assert!(live.lock_path.exists());

        drop(live);
        a.remove_instance();
        assert!(
            !root
                .join(format!("{host}-{}-0", std::process::id()))
                .exists()
        );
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
        fs::create_dir(&cache).unwrap();
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o755)).unwrap();
        let root = cache.join("mounts");
        let inst = area(root.clone()).instance().unwrap();
        let mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let mode = fs::metadata(&inst.dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(
            inst.dir
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&host_tag())
        );

        // A symlinked root.
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let link = cache.join("linked");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        let err = area(link).instance().err().expect("symlinked root refused");
        assert_eq!(err.kind(), ErrorKind::Permission);

        // A world-writable parent.
        let open = tmp.path().join("open");
        fs::create_dir(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
        let err = area(open.join("mounts")).instance().err().unwrap();
        assert_eq!(err.kind(), ErrorKind::Permission);
        assert!(err.to_string().contains("writable by other users"), "{err}");
    }

    #[test]
    fn no_cache_directory_is_a_clear_fatal_error() {
        let a = SpillArea::new(None, None, Arc::default(), None);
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
            Arc::default(),
            None,
        ));
        let r1 = a.reserve_blocking(60).unwrap().unwrap();
        let Err(short) = a.reserve_blocking(60).unwrap() else {
            panic!("over budget")
        };
        assert_eq!((short.needed, short.limit, short.used), (60, 100, 60));
        assert_eq!(a.bytes_in_use(), 60);
        drop(r1);
        assert_eq!(a.bytes_in_use(), 0);
        let _r2 = a.reserve_blocking(60).unwrap().unwrap();
    }

    #[test]
    fn drop_on_the_ui_thread_without_a_runtime_defers_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("spill-0.bin");
        fs::write(&path, b"x").unwrap();
        let pending: PendingRemovals = Arc::default();
        let acct = Arc::new(Accounting::default());
        *acct.used.lock().unwrap() = 1;
        std::thread::scope(|s| {
            s.spawn(|| {
                crate::local::mark_ui_thread();
                drop(SpillFile {
                    path: path.clone(),
                    bytes: 1,
                    acct: acct.clone(),
                    pending: pending.clone(),
                    handle: None,
                });
                drain_pending(&pending); // refuses on the UI thread
            });
        });
        assert!(path.exists(), "not removed on the UI thread");
        assert_eq!(acct.used(), 0, "accounting released at once");
        drain_pending(&pending);
        assert!(!path.exists());
    }
}
