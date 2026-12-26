//! Scratch files: private, budgeted local files a provider may write
//! decompressed data to (the tar family's spill cache, T-6.1.4).
//!
//! They live in the mount table's spill area (see `spill.rs`): the same
//! per-instance `0700` directory under `$XDG_CACHE_HOME/duet/mounts/`,
//! created `O_EXCL | O_NOFOLLOW`, mode `0600`, unlinked before anything is
//! written (nothing is left if Duet crashes), and counted against the same byte budget
//! (`MountTableConfig::spill_budget`) and free-space floor as spill copies.
//! A scratch file reserves its bytes before they are written
//! ([`ScratchFile::grow_blocking`]) and gives them back when the last
//! reference is dropped.
//!
//! What is read back is what was written, or an error: a drive that says only at a
//! close that it could not keep what it took (sshfs, NFS: a cache folder can be on
//! one) is asked before the first read after a write ([`ScratchFile::kept`]), and
//! what comes back is compared with a checksum ([`super::sums`]).
//!
//! Every call here blocks: use them from the blocking pool.

use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use duet_types::Result;
use tokio::runtime::Handle;

use super::spill::SpillArea;
use super::sums::{Checked, Sums};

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
            Handle::try_current().ok(),
            false,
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
        let (file, display) = self.area.create_unnamed("scratch")?;
        Ok(ScratchFile {
            area: self.area.clone(),
            display,
            file,
            reserved: AtomicU64::new(0),
            written: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            asked: Mutex::new(Asked {
                writes: 0,
                lost: false,
            }),
            sums: Sums::default(),
        })
    }
}

/// One scratch file (see the module docs). Reads and writes are
/// positional and may run concurrently; writes past the reserved size are
/// refused.
pub struct ScratchFile {
    area: Arc<SpillArea>,
    display: PathBuf,
    file: File,
    reserved: AtomicU64,
    /// High-water mark of what was written: reserved bytes below it are on
    /// disk, those above it still count as in flight against free space.
    written: AtomicU64,
    /// How many writes ended.
    writes: AtomicU64,
    asked: Mutex<Asked>,
    sums: Sums,
}

/// What the drive has said so far.
struct Asked {
    /// About so many writes.
    writes: u64,
    /// Something of them is lost. For good: it need not say so again.
    lost: bool,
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
        self.sums.wrote(offset, buf);
        self.writes.fetch_add(1, Ordering::SeqCst);
        let before = self.written.fetch_max(end, Ordering::SeqCst);
        if end > before {
            self.area.written_bytes(end - before);
        }
        Ok(())
    }

    /// Whether the drive kept all that was written so far. (Asks it only if
    /// something was written since the last time.)
    ///
    /// # Errors
    /// If it did not, or cannot be asked. The file is of no use then: this and every
    /// read fails from then on.
    pub fn kept(&self) -> io::Result<()> {
        let mut asked = self.asked.lock().unwrap_or_else(|p| p.into_inner());
        let writes = self.writes.load(Ordering::SeqCst);
        if asked.lost {
            return Err(io::Error::other("the drive did not keep a scratch file"));
        }
        if asked.writes != writes {
            crate::local::kept_so_far(&self.file, &self.display)
                .inspect_err(|_| asked.lost = true)?;
            asked.writes = writes;
        }
        Ok(())
    }

    /// The file opened once more, for reading only: for something that
    /// takes a file and not a `ScratchFile`. Its bytes stay reserved only as
    /// long as this one is kept. Nobody compares what is read through it.
    pub fn open_read(&self) -> io::Result<File> {
        self.kept()?;
        File::open(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
    }

    /// Reads exactly `buf.len()` bytes at `offset`.
    ///
    /// # Errors
    /// Also if they are not what was written there; every read fails from then on.
    pub fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.kept()?;
        self.sums
            .read(&self.file, buf, offset, &mut Checked::default())
            .inspect_err(|_| self.asked.lock().unwrap_or_else(|p| p.into_inner()).lost = true)
    }

    /// The first byte from `offset` on from which all that follows can be read, if
    /// what is before it was overwritten in part (`None`: there is none).
    pub fn readable_from(&self, offset: u64) -> Option<u64> {
        self.sums.next_block(offset)
    }
}

impl Drop for ScratchFile {
    fn drop(&mut self) {
        let cap = self.capacity();
        let unwritten = cap.saturating_sub(self.written.load(Ordering::SeqCst));
        self.area.release_bytes(cap, unwritten);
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
        let st = f.file.metadata().unwrap();
        assert_eq!(st.permissions().mode() & 0o777, 0o600);
        assert!(!path.exists(), "unlinked at once");
        // Nothing reserved: writes are refused.
        assert!(f.write_at(b"x", 0).is_err());
        assert!(f.grow_blocking(4096).unwrap());
        assert_eq!(space.bytes_in_use(), 4096);
        f.write_at(b"hello", 4000).unwrap();
        let mut b = [0u8; 5];
        f.read_exact_at(&mut b, 4000).unwrap();
        assert_eq!(&b, b"hello");
        assert!(f.write_at(b"hello", 4092).is_err(), "past the reservation");
        let again = f.open_read().unwrap();
        again.read_exact_at(&mut b, 4000).unwrap();
        assert_eq!(&b, b"hello");
        assert!(again.write_at(b"x", 0).is_err(), "for reading only");
        // Past the budget: refused, nothing changes.
        assert!(!f.grow_blocking(2 << 20).unwrap());
        assert_eq!(f.capacity(), 4096);
        drop(f);
        assert_eq!(space.bytes_in_use(), 0);
    }

    #[test]
    fn data_safety_what_the_drive_did_not_keep_is_not_read_back() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |name| tmp.path().join(crate::failpoint::LATE_ERRORS).join(name);
        for (name, kept) in [("lost-EIO", false), ("fine", true)] {
            let space = ScratchSpace::standalone(at(name).join("mounts"), Some(1 << 20));
            let f = space.create_blocking().unwrap();
            assert!(f.grow_blocking(4096).unwrap());
            f.kept().expect("nothing was written");
            f.write_at(b"hello", 0).unwrap();
            let mut b = [0u8; 5];
            // Nor the second time, when the drive may say that all is well.
            for _ in 0..2 {
                assert_eq!(f.read_exact_at(&mut b, 0).is_ok(), kept, "{name}");
                assert_eq!(f.open_read().is_ok(), kept, "{name}");
                assert_eq!(f.kept().is_ok(), kept, "{name}");
            }
        }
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
