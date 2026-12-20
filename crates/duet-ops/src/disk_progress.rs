// SPDX-License-Identifier: MIT
//! How much of a batched copy's staged content the kernel has written to
//! disk -- the "on disk 1.4 GB of 2.1 GB" of the progress line while a
//! [`SyncWindow`](crate::durability::SyncWindow) flushes. **Display only.**
//! Nothing here is consulted by any durability decision: a page written
//! back is not known durable, and the window still vouches for each file
//! with `fdatasync` (`SyncHandle::sync_data`) exactly as before.
//!
//! # How it is measured
//!
//! The window registers each staged file it is handed with the read-only
//! [`SyncHandle`] it already holds for it ([`DiskProgress::track`]), as an
//! `Arc`: the sampler keeps the descriptor alive while it asks, never a
//! raw descriptor number that could be closed and reused under it. A
//! sampler thread of its own ([`DiskProgress::spawn_sampler`], never the
//! UI thread, never a runtime worker) asks every tracked handle how much
//! is still dirty or under writeback ([`SyncHandle::pending_bytes`],
//! `cachestat(2)` on Linux 6.5+) at [`SAMPLE_INTERVAL`], and stops asking
//! about a file once nothing of it is pending: it is then counted whole.
//! When the window answers a file ([`DiskProgress::settle`]) it is
//! confirmed and forgotten.
//!
//! When a handle cannot tell (`ENOSYS`: an older kernel; a backend without
//! the query) or will not (`EPERM`: files the privileged helper made, not
//! ours to inspect), or a file was parked without a handle, the job
//! switches for good to a system-wide estimate: the growth of the
//! machine's Dirty+Writeback (`/proc/meminfo`) since the window started,
//! capped at what is waiting -- an over-estimate of what is pending when
//! other programs write too, so the display errs towards "less on disk".
//! Without that either ([`FileSystem::pending_writeback_bytes`] is
//! `None`), nothing is reported and the UI shows the plain finishing
//! stage.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use duet_vfs::{FileSystem, PendingBytes, SyncHandle};

/// How often the sampler asks. 2 Hz: the display updates at 10 Hz, but a
/// flush moves in the tens of megabytes per second on a rotating disk, and
/// each scan is one syscall per file still pending (about 17 ms for the
/// 2.1 GB, 17-file G3 job, measured).
pub(crate) const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// Which source the on-disk figure comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskMode {
    /// Nothing tracked yet, or no source at all: no figure.
    None = 0,
    /// Every tracked file's own handle (`cachestat`).
    PerFile = 1,
    /// The system-wide Dirty+Writeback estimate.
    SystemWide = 2,
}

struct Tracked {
    bytes: u64,
    /// `None` once nothing of the file is pending (counted whole) or when
    /// it was parked without one.
    handle: Option<Arc<dyn SyncHandle>>,
    /// Last answer, `None` until the first.
    pending: Option<u64>,
}

#[derive(Default)]
struct Track {
    files: HashMap<u64, Tracked>,
    /// Bytes of files the window has answered "durable".
    confirmed: u64,
    /// A file could not be asked (no handle, `ENOSYS`, `EPERM`): the
    /// per-file figure would be wrong, so it is not used any more.
    degraded: bool,
    /// `pending_writeback_bytes` when sampling began.
    system_baseline: Option<u64>,
    /// Whether any file was ever tracked.
    seen: bool,
}

/// One window's on-disk progress. Shared between the window's coordinator
/// (which tracks and settles), its sampler thread (which asks) and the
/// executor's progress sampler (which reads [`Self::on_disk`]).
#[derive(Default)]
pub(crate) struct DiskProgress {
    track: Mutex<Track>,
    on_disk: AtomicU64,
    mode: AtomicU8,
    scans: AtomicU64,
    scan_nanos: AtomicU64,
}

impl std::fmt::Debug for DiskProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskProgress")
            .field("on_disk", &self.on_disk())
            .field("mode", &self.mode())
            .finish_non_exhaustive()
    }
}

impl DiskProgress {
    /// Bytes of the tracked content known written back or confirmed, and
    /// the source; `None` without one.
    pub(crate) fn on_disk(&self) -> Option<u64> {
        match self.mode.load(Ordering::Acquire) {
            1 | 2 => Some(self.on_disk.load(Ordering::Acquire)),
            _ => None,
        }
    }

    pub(crate) fn mode(&self) -> DiskMode {
        match self.mode.load(Ordering::Acquire) {
            1 => DiskMode::PerFile,
            2 => DiskMode::SystemWide,
            _ => DiskMode::None,
        }
    }

    /// Scans so far and their total time, for measuring the cost.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn scan_stats(&self) -> (u64, Duration) {
        (
            self.scans.load(Ordering::Relaxed),
            Duration::from_nanos(self.scan_nanos.load(Ordering::Relaxed)),
        )
    }

    /// The window was handed a staged file of `bytes`, checked through
    /// `handle` (if any).
    pub(crate) fn track(&self, key: u64, bytes: u64, handle: Option<Arc<dyn SyncHandle>>) {
        let mut track = self.track.lock().unwrap_or_else(|e| e.into_inner());
        track.seen = true;
        if handle.is_none() {
            track.degraded = true;
        }
        track.files.insert(
            key,
            Tracked {
                bytes,
                handle,
                pending: None,
            },
        );
        self.publish(&track, None);
    }

    /// The window answered the file `key`: durable (`ok`) or not (it will
    /// be staged again, or the copy failed).
    pub(crate) fn settle(&self, key: u64, ok: bool) {
        let mut track = self.track.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = track.files.remove(&key)
            && ok
        {
            track.confirmed = track.confirmed.saturating_add(file.bytes);
        }
        self.publish(&track, None);
    }

    /// Asks every tracked file still pending, then republishes. The
    /// handles are cloned out under the lock and asked without it, so the
    /// coordinator is never held up by the syscalls.
    pub(crate) fn scan(&self, system_pending: &dyn Fn() -> Option<u64>) {
        let started = Instant::now();
        let to_ask: Vec<(u64, Arc<dyn SyncHandle>)> = {
            let mut track = self.track.lock().unwrap_or_else(|e| e.into_inner());
            if track.system_baseline.is_none() {
                track.system_baseline = system_pending();
            }
            track
                .files
                .iter()
                .filter_map(|(key, file)| file.handle.clone().map(|h| (*key, h)))
                .collect()
        };
        let answers: Vec<(u64, PendingBytes)> = to_ask
            .into_iter()
            .map(|(key, handle)| (key, handle.pending_bytes()))
            .collect();
        let system = {
            let track = self.track.lock().unwrap_or_else(|e| e.into_inner());
            track.degraded
        }
        .then(system_pending)
        .flatten();
        let mut track = self.track.lock().unwrap_or_else(|e| e.into_inner());
        for (key, answer) in answers {
            // Settled meanwhile: nothing to update.
            let Some(file) = track.files.get_mut(&key) else {
                continue;
            };
            match answer {
                PendingBytes::Bytes(pending) => {
                    file.pending = Some(pending.min(file.bytes));
                    if pending == 0 {
                        // Written back whole: counted as such, not asked
                        // again (the handle stays with the window).
                        file.handle = None;
                    }
                }
                PendingBytes::Unsupported | PendingBytes::Refused => {
                    file.handle = None;
                    track.degraded = true;
                }
            }
        }
        let system = system.or_else(|| track.degraded.then(system_pending).flatten());
        self.publish(&track, system);
        self.scans.fetch_add(1, Ordering::Relaxed);
        self.scan_nanos.fetch_add(
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Recomputes the figure and its source from `track` (`system`: the
    /// current system-wide pending bytes, when degraded and known).
    fn publish(&self, track: &Track, system: Option<u64>) {
        let (mode, on_disk) = if !track.seen {
            (DiskMode::None, 0)
        } else if !track.degraded {
            let partial: u64 = track
                .files
                .values()
                .map(|f| f.bytes - f.pending.unwrap_or(f.bytes).min(f.bytes))
                .fold(0, u64::saturating_add);
            (DiskMode::PerFile, track.confirmed.saturating_add(partial))
        } else {
            match (system, track.system_baseline) {
                (Some(now), Some(baseline)) => {
                    let waiting: u64 = track
                        .files
                        .values()
                        .map(|f| f.bytes)
                        .fold(0, u64::saturating_add);
                    let ours = now.saturating_sub(baseline).min(waiting);
                    (
                        DiskMode::SystemWide,
                        track.confirmed.saturating_add(waiting - ours),
                    )
                }
                // Degraded with no system-wide figure (yet): keep what was
                // last published if it was system-wide, else none.
                _ if self.mode() == DiskMode::SystemWide => return,
                _ => (DiskMode::None, 0),
            }
        };
        // Never backwards within one source: a file settled as failed
        // (to be staged again) must not make the figure jump down and up.
        let previous = self.on_disk.load(Ordering::Acquire);
        let on_disk = if mode == self.mode() {
            on_disk.max(previous)
        } else {
            on_disk
        };
        self.on_disk.store(on_disk, Ordering::Release);
        self.mode.store(mode as u8, Ordering::Release);
    }

    /// Starts the sampler thread for `progress`: it scans every
    /// [`SAMPLE_INTERVAL`] and ends once nobody else holds `progress`
    /// (the window and the job are gone). `None` if the thread cannot be
    /// started -- there is then simply no on-disk figure.
    pub(crate) fn spawn_sampler(progress: &Arc<DiskProgress>, fs: Arc<dyn FileSystem>) {
        let weak: Weak<DiskProgress> = Arc::downgrade(progress);
        let _ = std::thread::Builder::new()
            .name("duet-disk-progress".into())
            .spawn(move || {
                let system = move || fs.pending_writeback_bytes();
                loop {
                    {
                        let Some(progress) = weak.upgrade() else {
                            return;
                        };
                        progress.scan(&system);
                    }
                    std::thread::sleep(SAMPLE_INTERVAL);
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    /// A handle whose pending bytes a test sets.
    struct FakeHandle {
        pending: Mutex<PendingBytes>,
        asked: AtomicU64,
        dropped: Arc<AtomicBool>,
    }

    impl FakeHandle {
        fn new(pending: PendingBytes) -> (Arc<FakeHandle>, Arc<AtomicBool>) {
            let dropped = Arc::new(AtomicBool::new(false));
            (
                Arc::new(FakeHandle {
                    pending: Mutex::new(pending),
                    asked: AtomicU64::new(0),
                    dropped: Arc::clone(&dropped),
                }),
                dropped,
            )
        }
        fn set(&self, pending: PendingBytes) {
            *self.pending.lock().unwrap() = pending;
        }
    }

    impl Drop for FakeHandle {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl SyncHandle for FakeHandle {
        fn start_writeback(&self) {}
        fn sync_data(&self) -> duet_types::Result<()> {
            Ok(())
        }
        fn pending_bytes(&self) -> PendingBytes {
            self.asked.fetch_add(1, Ordering::SeqCst);
            *self.pending.lock().unwrap()
        }
    }

    fn no_system() -> Option<u64> {
        None
    }

    /// The figure is the sum of what each file has written back plus what
    /// the window confirmed; a file is no longer asked (and its handle
    /// let go by the sampler) once nothing of it is pending.
    #[test]
    fn on_disk_sums_each_file_and_drops_a_file_once_clean() {
        let progress = DiskProgress::default();
        assert_eq!(progress.on_disk(), None, "nothing tracked yet");
        let (a, a_dropped) = FakeHandle::new(PendingBytes::Bytes(100));
        let (b, _) = FakeHandle::new(PendingBytes::Bytes(300));
        progress.track(1, 100, Some(a.clone() as Arc<dyn SyncHandle>));
        progress.track(2, 300, Some(b.clone() as Arc<dyn SyncHandle>));
        assert_eq!(
            progress.on_disk(),
            Some(0),
            "not asked yet: nothing on disk"
        );
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), Some(0));

        a.set(PendingBytes::Bytes(40));
        b.set(PendingBytes::Bytes(300));
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), Some(60));

        a.set(PendingBytes::Bytes(0));
        b.set(PendingBytes::Bytes(100));
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), Some(300));
        let asked = a.asked.load(Ordering::SeqCst);
        progress.scan(&no_system);
        assert_eq!(
            a.asked.load(Ordering::SeqCst),
            asked,
            "a clean file is not asked again"
        );
        drop(a);
        assert!(
            a_dropped.load(Ordering::SeqCst),
            "the sampler let go of the clean handle"
        );

        progress.settle(1, true);
        progress.settle(2, true);
        assert_eq!(progress.on_disk(), Some(400));
        assert_eq!(progress.mode(), DiskMode::PerFile);
        assert_eq!(progress.scan_stats().0, 4, "every scan is counted");
    }

    /// A file the window answers "not durable" is forgotten without being
    /// confirmed, and the figure does not jump backwards for it.
    #[test]
    fn a_failed_file_is_forgotten_without_going_backwards() {
        let progress = DiskProgress::default();
        let (a, _) = FakeHandle::new(PendingBytes::Bytes(0));
        progress.track(1, 100, Some(a as Arc<dyn SyncHandle>));
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), Some(100));
        progress.settle(1, false);
        assert_eq!(progress.on_disk(), Some(100));
    }

    /// `ENOSYS` (an older kernel): the per-file figure is given up for the
    /// system-wide one -- Dirty+Writeback growth since sampling began,
    /// capped at what waits.
    #[test]
    fn unsupported_falls_back_to_the_system_wide_estimate() {
        for answer in [PendingBytes::Unsupported, PendingBytes::Refused] {
            let progress = DiskProgress::default();
            let system = AtomicU64::new(1_000);
            let read = || Some(system.load(Ordering::SeqCst));
            progress.scan(&read); // baseline 1 000
            let (a, _) = FakeHandle::new(answer);
            progress.track(1, 500, Some(a as Arc<dyn SyncHandle>));
            system.store(1_400, Ordering::SeqCst); // 400 of ours pending
            progress.scan(&read);
            assert_eq!(progress.mode(), DiskMode::SystemWide, "{answer:?}");
            assert_eq!(progress.on_disk(), Some(100), "{answer:?}");
            system.store(1_000, Ordering::SeqCst);
            progress.scan(&read);
            assert_eq!(progress.on_disk(), Some(500), "{answer:?}");
            // Other programs' writes never push it below nothing or past
            // what waits.
            system.store(9_000, Ordering::SeqCst);
            progress.scan(&read);
            assert_eq!(progress.on_disk(), Some(500), "never backwards");
        }
    }

    /// Neither source: no figure (the UI shows the plain finishing stage).
    #[test]
    fn no_source_at_all_reports_nothing() {
        let progress = DiskProgress::default();
        let (a, _) = FakeHandle::new(PendingBytes::Refused);
        progress.track(1, 500, Some(a as Arc<dyn SyncHandle>));
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), None);
        assert_eq!(progress.mode(), DiskMode::None);
        // A file parked without a handle degrades the same way.
        let progress = DiskProgress::default();
        progress.track(1, 500, None);
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), None);
    }

    /// The sampler thread ends once the progress is dropped by everyone
    /// else.
    #[test]
    fn the_sampler_thread_ends_with_its_progress() {
        let progress = Arc::new(DiskProgress::default());
        DiskProgress::spawn_sampler(&progress, Arc::new(duet_vfs::LocalFs));
        let weak = Arc::downgrade(&progress);
        drop(progress);
        let deadline = Instant::now() + Duration::from_secs(5);
        while weak.strong_count() > 0 {
            assert!(
                Instant::now() < deadline,
                "the sampler kept its progress alive"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
