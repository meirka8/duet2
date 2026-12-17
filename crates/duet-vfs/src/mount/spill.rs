//! Spill files: local copies of containers whose parent cannot seek.
//!
//! A zip's directory is at its end and its members are found by offset, so
//! a zip on a forward-only parent (an FTP stream, a gzip member, a
//! provider that only streams) is copied to the local disk once and
//! mounted from there.
//!
//! # Layout and ownership
//!
//! ```text
//! $XDG_CACHE_HOME/duet/mounts/          0700, must be ours, not a symlink
//!     <pid>-<n>.lock                     flock(LOCK_EX) held for the instance's lifetime
//!     <pid>-<n>/                         0700, this instance's spill files
//!         spill-<k>.bin                  0600, O_EXCL | O_NOFOLLOW
//! ```
//!
//! Each running instance owns one directory and holds an exclusive `flock`
//! on its sibling `.lock` file. The startup sweep ([`sweep_stale`]) removes
//! every instance directory whose lock it can take, i.e. whose owner has
//! exited or crashed, and leaves the others alone, so a second instance
//! (`--new-instance`) never deletes the first one's spill files under it.
//!
//! The lock file is created and locked *before* its directory exists, and
//! the owner checks after locking that the lock path still names the inode
//! it locked (a sweeper may have removed an unlocked file in between). A
//! directory with no lock file is therefore always stale.
//!
//! # No I/O on the UI thread
//!
//! A spill file goes away when its mount is torn down and its index falls
//! out of the cache, which can happen when a lease is dropped on the UI
//! thread. [`SpillFile`]'s `Drop` removes the file inline on any other
//! thread and otherwise queues the path for the mount table's next reap
//! on the core runtime.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use duet_types::{ErrorKind, Result, UnixPathBuf, VPath, VfsError};
use rustix::fs::{FlockOperation, OFlags};
use tokio::io::AsyncReadExt;

use crate::FileSystem;
use crate::local::{assert_not_ui_thread, is_ui_thread};

/// Paths whose removal was deferred because the last reference to them
/// was dropped on the UI thread.
pub(crate) type PendingRemovals = Arc<Mutex<Vec<PathBuf>>>;

/// `$XDG_CACHE_HOME/duet/mounts`, or `$HOME/.cache/duet/mounts`. `None`
/// when neither variable is set, in which case spilling is unavailable and
/// a container on a non-seekable parent fails to mount with a clear error.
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

fn io_err(e: io::Error, what: &str, path: &Path) -> Box<VfsError> {
    let kind = ErrorKind::from_io_error(&e);
    Box::new(VfsError::new(kind, format!("{what} {}: {e}", path.display())).with_source(e))
}

fn errno_err(e: rustix::io::Errno, what: &str, path: &Path) -> Box<VfsError> {
    io_err(io::Error::from(e), what, path)
}

/// Creates `root` if needed and checks it is a real directory owned by
/// this user, tightening it to `0700`. Refuses a symlink or a directory
/// owned by someone else: spill files hold the contents of archives the
/// user opened, possibly from remote hosts.
fn ensure_private_root(root: &Path) -> Result<()> {
    if let Some(parent) = root.parent() {
        fs::create_dir_all(parent).map_err(|e| io_err(e, "cannot create", parent))?;
    }
    match fs::DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io_err(e, "cannot create", root)),
    }
    let meta = fs::symlink_metadata(root).map_err(|e| io_err(e, "cannot inspect", root))?;
    if !meta.file_type().is_dir() {
        return Err(Box::new(VfsError::new(
            ErrorKind::Permission,
            format!(
                "spill directory {} is not a plain directory (a symlink?); refusing to use it",
                root.display()
            ),
        )));
    }
    if meta.uid() != rustix::process::getuid().as_raw() {
        return Err(Box::new(VfsError::new(
            ErrorKind::Permission,
            format!(
                "spill directory {} belongs to another user; refusing to use it",
                root.display()
            ),
        )));
    }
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

/// Removes the spill directories of instances that are no longer running
/// (their `.lock` can be taken) and any stray file under `root`. Returns how
/// many directories and files were removed. A missing `root` is not an
/// error. Blocking: run it on the core runtime at startup.
pub fn sweep_stale(root: &Path) -> Result<usize> {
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
    let mut removed = 0;
    let entries = fs::read_dir(root).map_err(|e| io_err(e, "cannot list", root))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        let name = entry.file_name();
        let name = name.to_string_lossy();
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
        } else if name.ends_with(".lock") {
            let dir = root.join(name.trim_end_matches(".lock"));
            if dir.exists() {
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

/// The spill area of one mount table.
pub(crate) struct SpillArea {
    root: Option<PathBuf>,
    instance: Mutex<Option<Arc<Instance>>>,
    pending: PendingRemovals,
}

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(0);

impl SpillArea {
    pub(crate) fn new(root: Option<PathBuf>, pending: PendingRemovals) -> Self {
        SpillArea {
            root,
            instance: Mutex::new(None),
            pending,
        }
    }

    pub(crate) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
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
        let pid = std::process::id();
        let inst = loop {
            let n = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!("{pid}-{n}");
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

    /// Copies `size` bytes of `path` in `fs` to a new private spill file
    /// and returns it. The file is removed again if anything fails (or the
    /// returned future is dropped) before it is complete.
    pub(crate) async fn spill(
        &self,
        fs: &dyn FileSystem,
        path: &VPath,
        size: u64,
    ) -> Result<Arc<SpillFile>> {
        assert_not_ui_thread();
        let inst = self.instance()?;
        let stats =
            rustix::fs::statvfs(&inst.dir).map_err(|e| errno_err(e, "statvfs", &inst.dir))?;
        let available = stats.f_bavail.saturating_mul(stats.f_frsize);
        if size > available {
            return Err(Box::new(
                VfsError::new(
                    ErrorKind::Space,
                    format!(
                        "not enough space in {} to copy this container locally ({size} bytes \
                         needed, {available} available)",
                        inst.dir.display()
                    ),
                )
                .with_path(path.clone()),
            ));
        }
        let k = inst.next.fetch_add(1, Ordering::Relaxed);
        let file_path = inst.dir.join(format!("spill-{k}.bin"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(&file_path)
            .map_err(|e| io_err(e, "cannot create", &file_path))?;
        // From here on the guard owns the file: any early return removes it.
        let guard = Arc::new(SpillFile {
            path: file_path,
            pending: self.pending.clone(),
        });

        let mut reader = fs.open_read(path).await?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut total: u64 = 0;
        loop {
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
            file.write_all(&buf[..n])
                .map_err(|e| io_err(e, "cannot write", &guard.path))?;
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
        Ok(guard)
    }

    /// Removes this instance's directory and lock file. Called at shutdown;
    /// anything still open there is gone afterwards.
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
    pending: PendingRemovals,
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
        if is_ui_thread() {
            self.pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(std::mem::take(&mut self.path));
        } else {
            let _ = fs::remove_file(&self.path);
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

    #[test]
    fn sweep_removes_unlocked_instances_and_keeps_locked_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("mounts");
        let pending: PendingRemovals = Arc::default();

        // A live instance: its lock is held by `area`.
        let area = SpillArea::new(Some(root.clone()), pending.clone());
        let live = area.instance().unwrap();
        fs::write(live.dir.join("spill-0.bin"), b"live").unwrap();

        // A crashed instance: directory and lock file, nobody holding it.
        fs::create_dir(root.join("999-0")).unwrap();
        fs::write(root.join("999-0").join("spill-0.bin"), b"stale").unwrap();
        fs::write(root.join("999-0.lock"), b"").unwrap();
        // A directory without a lock file and a stray file.
        fs::create_dir(root.join("998-0")).unwrap();
        fs::write(root.join("junk"), b"x").unwrap();

        let removed = sweep_stale(&root).unwrap();
        assert_eq!(removed, 3);
        assert!(!root.join("999-0").exists());
        assert!(!root.join("999-0.lock").exists());
        assert!(!root.join("998-0").exists());
        assert!(!root.join("junk").exists());
        assert!(live.dir.join("spill-0.bin").exists(), "live instance kept");
        assert!(live.lock_path.exists());

        drop(live);
        area.remove_instance();
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn sweep_of_a_missing_root_is_a_no_op() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(sweep_stale(&tmp.path().join("absent")).unwrap(), 0);
    }

    #[test]
    fn root_is_private_and_a_symlinked_root_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("mounts");
        let area = SpillArea::new(Some(root.clone()), Arc::default());
        let inst = area.instance().unwrap();
        let mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let mode = fs::metadata(&inst.dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let link = tmp.path().join("linked");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        let area = SpillArea::new(Some(link), Arc::default());
        let err = area.instance().err().expect("symlinked root refused");
        assert_eq!(err.kind(), ErrorKind::Permission);
    }

    #[test]
    fn no_cache_directory_is_a_clear_fatal_error() {
        let area = SpillArea::new(None, Arc::default());
        let err = area.instance().err().unwrap();
        assert_eq!(err.kind(), ErrorKind::Fatal);
        assert!(err.to_string().contains("XDG_CACHE_HOME"), "{err}");
    }

    #[test]
    fn drop_on_the_ui_thread_defers_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("spill-0.bin");
        fs::write(&path, b"x").unwrap();
        let pending: PendingRemovals = Arc::default();
        std::thread::scope(|s| {
            s.spawn(|| {
                crate::local::mark_ui_thread();
                drop(SpillFile {
                    path: path.clone(),
                    pending: pending.clone(),
                });
                drain_pending(&pending); // refuses on the UI thread
            });
        });
        assert!(path.exists(), "not removed on the UI thread");
        drain_pending(&pending);
        assert!(!path.exists());
    }
}
