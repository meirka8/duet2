//! Scratch files: private, budgeted local files a provider may write
//! decompressed data to (the tar family's spill cache, T-6.1.4).
//!
//! They live in the mount table's spill area (see `spill.rs`): the same
//! per-instance `0700` directory under `$XDG_CACHE_HOME/duet/mounts/`,
//! created `O_EXCL | O_NOFOLLOW`, mode `0600`, handled fd-relative, swept
//! at startup if Duet crashed, and counted against the same byte budget
//! (`MountTableConfig::spill_budget`) and free-space floor as spill copies.
//! A scratch file reserves its bytes before they are written
//! ([`ScratchFile::grow_blocking`]) and gives them back, and is removed,
//! when the last reference is dropped.
//!
//! Every call here blocks: use them from the blocking pool.

use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use duet_types::{ErrorKind, Result, VfsError};
use rustix::fs::{AtFlags, Mode as RMode, OFlags};
use tokio::runtime::Handle;

use super::spill::{PendingRemovals, SpillArea};
use crate::local::is_ui_thread;

/// Where a provider may create scratch files: a handle on a mount table's
/// spill area (handed to providers in `MountOptions::scratch`), or a
/// standalone area for tests and benchmarks ([`Self::standalone`]).
#[derive(Clone)]
pub struct ScratchSpace {
    area: Arc<SpillArea>,
    /// Set for a standalone area, whose instance directory goes with it.
    _owner: Option<Arc<Standalone>>,
}

struct Standalone(Arc<SpillArea>);

impl Drop for Standalone {
    fn drop(&mut self) {
        self.0.remove_instance();
    }
}

impl fmt::Debug for ScratchSpace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScratchSpace")
            .field("root", &self.area.root())
            .finish()
    }
}

impl ScratchSpace {
    pub(crate) fn of(area: Arc<SpillArea>) -> Option<Self> {
        area.root()?;
        Some(ScratchSpace { area, _owner: None })
    }

    /// An area of its own under `root` (made private like the table's),
    /// within `budget` bytes (`None`: a tenth of the volume). Its instance
    /// directory is removed when the last clone is dropped.
    pub fn standalone(root: PathBuf, budget: Option<u64>) -> Self {
        let area = Arc::new(SpillArea::new(
            Some(root),
            budget,
            PendingRemovals::default(),
            Handle::try_current().ok(),
        ));
        ScratchSpace {
            _owner: Some(Arc::new(Standalone(area.clone()))),
            area,
        }
    }

    /// Bytes reserved by every spill and scratch file of this area.
    pub fn bytes_in_use(&self) -> u64 {
        self.area.bytes_in_use()
    }

    /// A new, empty scratch file with no bytes reserved yet. Blocking.
    pub fn create_blocking(&self) -> Result<ScratchFile> {
        let (dir, name, display, fd) = self.area.create_private_file()?;
        Ok(ScratchFile {
            area: self.area.clone(),
            dir,
            name,
            display,
            file: File::from(fd),
            reserved: AtomicU64::new(0),
            written: AtomicU64::new(0),
        })
    }
}

/// One scratch file (see the module docs). Reads and writes are
/// positional and may run concurrently; writes past the reserved size are
/// refused.
pub struct ScratchFile {
    area: Arc<SpillArea>,
    dir: Arc<OwnedFd>,
    name: String,
    display: PathBuf,
    file: File,
    reserved: AtomicU64,
    /// High-water mark of what was written: reserved bytes below it are on
    /// disk, those above it still count as in flight against free space.
    written: AtomicU64,
}

impl fmt::Debug for ScratchFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScratchFile")
            .field("path", &self.display)
            .field("reserved", &self.capacity())
            .finish()
    }
}

impl ScratchFile {
    /// Bytes reserved (the most that may be written).
    pub fn capacity(&self) -> u64 {
        self.reserved.load(Ordering::SeqCst)
    }

    /// Reserves room up to `capacity` bytes in all. `Ok(false)` if the
    /// budget or the free space does not allow it (nothing changes then).
    /// Blocking.
    pub fn grow_blocking(&self, capacity: u64) -> Result<bool> {
        let have = self.capacity();
        if capacity <= have {
            return Ok(true);
        }
        match self.area.reserve_bytes_blocking(capacity - have)? {
            Ok(()) => {
                self.reserved.fetch_add(capacity - have, Ordering::SeqCst);
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    /// Writes all of `buf` at `offset`, within the reserved size.
    pub fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflows"))?;
        if end > self.capacity() {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "scratch file write past its reserved size",
            ));
        }
        self.file.write_all_at(buf, offset)?;
        let before = self.written.fetch_max(end, Ordering::SeqCst);
        if end > before {
            self.area.written_bytes(end - before);
        }
        Ok(())
    }

    /// Reads exactly `buf.len()` bytes at `offset`.
    pub fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }
}

impl Drop for ScratchFile {
    fn drop(&mut self) {
        let cap = self.capacity();
        let unwritten = cap.saturating_sub(self.written.load(Ordering::SeqCst));
        self.area.release_bytes(cap, unwritten);
        let dir = self.dir.clone();
        let name = std::mem::take(&mut self.name);
        // As a spill file's drop: on the area's runtime, else inline, but
        // never as I/O on the UI thread.
        match self.area.handle() {
            Some(h) => {
                h.spawn_blocking(move || {
                    let _ = rustix::fs::unlinkat(&*dir, name.as_str(), AtFlags::empty());
                });
            }
            None if is_ui_thread() => self.area.defer_removal(dir, name),
            None => {
                let _ = rustix::fs::unlinkat(&*dir, name.as_str(), AtFlags::empty());
            }
        }
    }
}

impl SpillArea {
    /// Creates `scratch-<k>.bin` (`0600`, `O_EXCL | O_NOFOLLOW`) in this
    /// instance's directory. Blocking.
    pub(crate) fn create_private_file(&self) -> Result<(Arc<OwnedFd>, String, PathBuf, OwnedFd)> {
        let (dir, dir_path, k) = self.instance_for_scratch()?;
        let name = format!("scratch-{k}.bin");
        let fd = rustix::fs::openat(
            &*dir,
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            RMode::from_raw_mode(0o600),
        )
        .map_err(|e| {
            Box::new(VfsError::new(
                ErrorKind::from_io_error(&io::Error::from(e)),
                format!("cannot create {}: {e}", dir_path.join(&name).display()),
            ))
        })?;
        let display = dir_path.join(&name);
        Ok((dir, name, display, fd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_files_are_private_budgeted_and_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let space = ScratchSpace::standalone(tmp.path().join("mounts"), Some(1 << 20));
        let f = space.create_blocking().unwrap();
        let path = f.display.clone();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // Nothing reserved: writes are refused.
        assert!(f.write_at(b"x", 0).is_err());
        assert!(f.grow_blocking(4096).unwrap());
        assert_eq!(space.bytes_in_use(), 4096);
        f.write_at(b"hello", 4000).unwrap();
        let mut b = [0u8; 5];
        f.read_exact_at(&mut b, 4000).unwrap();
        assert_eq!(&b, b"hello");
        assert!(f.write_at(b"hello", 4092).is_err(), "past the reservation");
        // Past the budget: refused, nothing changes.
        assert!(!f.grow_blocking(2 << 20).unwrap());
        assert_eq!(f.capacity(), 4096);
        drop(f);
        assert_eq!(space.bytes_in_use(), 0);
        assert!(!path.exists(), "removed on drop");
    }

    /// Reserved but unwritten bytes still count against the free-space
    /// floor, so two reservations cannot both use the same free space.
    #[test]
    fn unwritten_reservations_count_against_free_space() {
        let tmp = tempfile::tempdir().unwrap();
        let space = ScratchSpace::standalone(tmp.path().join("mounts"), Some(1 << 40));
        // 1000 MiB volume, 100 MiB free; the floor keeps 50 MiB free.
        space.area.set_disk(1000 << 20, 100 << 20);
        let a = space.create_blocking().unwrap();
        let b = space.create_blocking().unwrap();
        assert!(a.grow_blocking(30 << 20).unwrap());
        assert!(
            !b.grow_blocking(30 << 20).unwrap(),
            "30 + 30 MiB promised on 50 MiB above the floor"
        );
        assert!(b.grow_blocking(20 << 20).unwrap());
        // Once `a` is written, the (mocked) free space would show it; its
        // bytes are no longer in flight.
        a.write_at(&vec![0u8; 30 << 20], 0).unwrap();
        space.area.set_disk(1000 << 20, 70 << 20);
        assert!(!b.grow_blocking(21 << 20).unwrap());
        drop((a, b));
    }
}
