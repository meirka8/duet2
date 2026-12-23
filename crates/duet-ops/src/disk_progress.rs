// SPDX-License-Identifier: MIT
//! How much of a batched copy's staged content the kernel has written to
//! disk -- the "1.4 GB of 2.1 GB written" of the progress line while a
//! [`SyncWindow`](crate::durability::SyncWindow) flushes. **Display only.**
//! Nothing here is consulted by any durability decision: a page written
//! back is not known durable, and the window still vouches for each file
//! with `fdatasync` (`SyncHandle::sync_data`) exactly as before.
//!
//! # Never high
//!
//! The figure is a lower bound: it may lag what is really on disk, never
//! run ahead of it, because "confirming…" and a bar full of on-disk colour
//! must not be shown while data still sits in memory.
//!
//! # How it is measured
//!
//! The window registers each staged file it is handed with the read-only
//! [`SyncHandle`] it already holds for it ([`DiskProgress::track`]), as an
//! `Arc`: the sampler keeps the descriptor alive while it asks, never a
//! raw descriptor number that could be closed and reused under it. A
//! sampler thread of its own ([`DiskProgress::spawn_sampler`], never the
//! UI thread, never a runtime worker) asks each tracked handle in turn how
//! much is still dirty or under writeback ([`SyncHandle::pending_bytes`],
//! `cachestat(2)` on Linux 6.5+) every [`SAMPLE_INTERVAL`], holding one
//! clone at a time and only for that one call, and only for a file still
//! tracked. A file nothing of which is pending is not asked again. When
//! the window answers a file ([`DiskProgress::settle`]) it is confirmed
//! (durable) or its share is removed (it will be staged afresh, from its
//! true pending). The sampler sleeps on a condition variable while there
//! is nothing to ask and ends as soon as the window closes it.
//!
//! When a handle cannot tell (`ENOSYS`: an older kernel; a backend without
//! the query) or will not (`EPERM`: files the privileged helper made, not
//! ours to inspect), or a file was parked without a handle, the job
//! switches for good to a system-wide bound: *all* of the machine's
//! Dirty+Writeback+WritebackTmp (`/proc/meminfo`; the last holds FUSE
//! writeback-cache pages, which are in neither of the other two) is taken
//! to be ours, up to what is waiting. That can only overstate what is
//! pending -- our pending pages are part of the machine's -- so the figure
//! stays a lower bound; with other programs' dirty data about it reads
//! low, often nothing, until the machine's backlog falls below what
//! waits. (A baseline taken at the start, even ratcheted down, could read
//! high once other programs' data drained: their share would be credited
//! to us.) The figure comes from
//! [`FileSystem::pending_writeback_upper_bound`], kept apart from the
//! window's own `pending_writeback_bytes` so the display cannot move its
//! flush decision. Without it (`None`), nothing is reported and the UI
//! shows the plain finishing stage.
//!
//! A confirmed file whose copy attempt is then not kept (its rename
//! failed and it is staged again, a conflict answer skipped it, its entry
//! flush failed, the job was cancelled) is retracted by the executor
//! ([`DiskProgress::retract`]), so it is never counted twice or counted
//! while absent.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use duet_vfs::{FileSystem, PendingBytes, SyncHandle};

/// How often the sampler asks while something is pending. 2 Hz: the
/// display updates at 10 Hz, but a flush moves in the tens of megabytes
/// per second on a rotating disk, and each scan is one syscall per file
/// still pending (about 2.5 ms for 2 GiB in eight files, measured).
pub(crate) const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// Which source the on-disk figure comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskMode {
    /// Nothing tracked yet, or no source at all: no figure.
    None = 0,
    /// Every tracked file's own handle (`cachestat`).
    PerFile = 1,
    /// The system-wide Dirty+Writeback bound.
    SystemWide = 2,
}

struct Tracked {
    bytes: u64,
    /// `None` once nothing of the file is pending (counted whole) or when
    /// it was parked without one.
    handle: Option<Arc<dyn SyncHandle>>,
    /// The most of it known written back (bytes minus the least pending
    /// seen: pages of a staged file, once clean, do not become dirty
    /// again). Part of [`Track::written`].
    written: u64,
}

#[derive(Default)]
struct Track {
    files: HashMap<u64, Tracked>,
    /// Bytes of files the window has answered "durable".
    confirmed: u64,
    /// Running sums over `files` (kept up to date on every change, so
    /// publishing is O(1)): their sizes, and their `written`.
    waiting: u64,
    written: u64,
    /// A file could not be asked (no handle, `ENOSYS`, `EPERM`): the
    /// per-file figure would be wrong, so it is not used any more.
    degraded: bool,
    /// The last system-wide bound published, a floor for the next one
    /// (lowered when a file's share is removed).
    system_floor: u64,
    /// Whether any file was ever tracked.
    seen: bool,
    /// The window is gone: the sampler ends.
    closed: bool,
}

impl Track {
    /// Files the sampler may ask (it has nothing to do without any).
    fn has_handles(&self) -> bool {
        self.files.values().any(|f| f.handle.is_some())
    }
}

/// One window's on-disk progress. Shared between the window's coordinator
/// (which tracks, settles and closes), its sampler thread (which asks) and
/// the executor's progress sampler (which reads [`Self::on_disk`]).
#[derive(Default)]
pub(crate) struct DiskProgress {
    track: Mutex<Track>,
    /// Wakes the sampler: a file was tracked, or the window closed.
    wake: Condvar,
    /// Mirrors `Track::degraded`, readable without the lock (so the
    /// system-wide figure is read before taking it).
    degraded: AtomicBool,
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
    fn lock(&self) -> MutexGuard<'_, Track> {
        self.track.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Bytes of the tracked content known written back or confirmed;
    /// `None` without a source.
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
    /// `handle` (if any). Starts the sampler asking.
    pub(crate) fn track(&self, key: u64, bytes: u64, handle: Option<Arc<dyn SyncHandle>>) {
        let mut track = self.lock();
        track.seen = true;
        if handle.is_none() {
            track.degraded = true;
            self.degraded.store(true, Ordering::Release);
        }
        if let Some(old) = track.files.insert(
            key,
            Tracked {
                bytes,
                handle,
                written: 0,
            },
        ) {
            // Keys are never reused; be safe all the same.
            track.waiting -= old.bytes;
            track.written -= old.written;
        }
        track.waiting = track.waiting.saturating_add(bytes);
        self.publish(&mut track, None);
        drop(track);
        self.wake.notify_one();
    }

    /// The window answered the file `key`: durable (`ok`), or not -- its
    /// share is removed, and if it is staged again it is tracked afresh
    /// under a new key, from what is really pending then. The window's
    /// clone of the handle goes with the waiter; the tracker's goes here
    /// (a scan holds one only for the call it is making).
    ///
    /// Returns how many bytes it counted as confirmed (0 when `ok` is false
    /// or the file was not tracked), for [`Self::retract`] if the answer
    /// then reaches no one.
    pub(crate) fn settle(&self, key: u64, ok: bool) -> u64 {
        let mut track = self.lock();
        let mut confirmed = 0;
        if let Some(file) = track.files.remove(&key) {
            track.waiting -= file.bytes;
            track.written -= file.written;
            if ok {
                track.confirmed = track.confirmed.saturating_add(file.bytes);
                confirmed = file.bytes;
            } else {
                track.system_floor = track.system_floor.saturating_sub(file.bytes);
            }
        }
        self.publish(&mut track, None);
        confirmed
    }

    /// A file the window confirmed (`settle(key, true)`, `bytes` of it)
    /// belongs to a copy attempt that is not kept after all -- its rename
    /// failed and it is staged again, it was cancelled, its entry flush
    /// failed, a conflict answer skipped it. Its confirmed share goes, or
    /// the figure would count it twice after a retry, or count a file that
    /// is not there.
    pub(crate) fn retract(&self, bytes: u64) {
        let mut track = self.lock();
        track.confirmed = track.confirmed.saturating_sub(bytes);
        track.system_floor = track.system_floor.saturating_sub(bytes);
        self.publish(&mut track, None);
    }

    /// Bytes counted as confirmed, for tests of the window's bookkeeping.
    #[cfg(test)]
    pub(crate) fn confirmed(&self) -> u64 {
        self.lock().confirmed
    }

    /// The window is gone: the sampler ends at once.
    pub(crate) fn close(&self) {
        self.lock().closed = true;
        self.wake.notify_all();
    }

    /// Asks every tracked file still pending, one at a time, then
    /// republishes. Neither the handles' syscalls nor the system-wide
    /// figure (`system_pending`, a `/proc/meminfo` read) run under the
    /// lock, so the coordinator is never held up by them.
    pub(crate) fn scan(&self, system_pending: &dyn Fn() -> Option<u64>) {
        let started = Instant::now();
        let keys: Vec<u64> = {
            let track = self.lock();
            track
                .files
                .iter()
                .filter(|(_, file)| file.handle.is_some())
                .map(|(key, _)| *key)
                .collect()
        };
        for key in keys {
            // Still tracked, and only now cloned: a file settled meanwhile
            // is not asked, and its descriptor is not kept open by us.
            let Some(handle) = self.lock().files.get(&key).and_then(|f| f.handle.clone()) else {
                continue;
            };
            let answer = handle.pending_bytes();
            drop(handle);
            let mut track = self.lock();
            let Some(file) = track.files.get_mut(&key) else {
                continue;
            };
            match answer {
                PendingBytes::Bytes(pending) => {
                    let written = file.bytes - pending.min(file.bytes);
                    let gained = written.saturating_sub(file.written);
                    file.written += gained;
                    if pending == 0 {
                        // Written back whole: not asked again.
                        file.handle = None;
                    }
                    track.written += gained;
                }
                _ => {
                    file.handle = None;
                    track.degraded = true;
                    self.degraded.store(true, Ordering::Release);
                }
            }
        }
        let system = if self.degraded.load(Ordering::Acquire) {
            system_pending()
        } else {
            None
        };
        let mut track = self.lock();
        self.publish(&mut track, system);
        drop(track);
        self.scans.fetch_add(1, Ordering::Relaxed);
        self.scan_nanos.fetch_add(
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Recomputes the figure and its source from `track`'s running sums
    /// (`system`: the current system-wide pending bytes, when degraded and
    /// read by this scan). O(1).
    fn publish(&self, track: &mut Track, system: Option<u64>) {
        let (mode, on_disk) = if !track.seen {
            (DiskMode::None, 0)
        } else if !track.degraded {
            (
                DiskMode::PerFile,
                track.confirmed.saturating_add(track.written),
            )
        } else {
            match system {
                Some(system) => {
                    // All of the machine's backlog counted as ours: never
                    // more on disk than is true.
                    let bound = track
                        .confirmed
                        .saturating_add(track.waiting - system.min(track.waiting));
                    // A floor that holds while the files stay the same
                    // (written pages stay written); lowered on removal.
                    let figure = bound.max(
                        track
                            .system_floor
                            .min(track.confirmed.saturating_add(track.waiting)),
                    );
                    track.system_floor = figure;
                    (DiskMode::SystemWide, figure)
                }
                // Not read this time (a track or settle between scans):
                // the last bound, lowered as `settle` lowered its floor.
                None if self.mode() == DiskMode::SystemWide => (
                    DiskMode::SystemWide,
                    track
                        .system_floor
                        .min(track.confirmed.saturating_add(track.waiting)),
                ),
                None => (DiskMode::None, 0),
            }
        };
        self.on_disk.store(on_disk, Ordering::Release);
        self.mode.store(mode as u8, Ordering::Release);
    }

    /// Starts the sampler thread for `progress`: it scans every
    /// [`SAMPLE_INTERVAL`] while there is something to ask, sleeps until
    /// woken while there is not, and ends when [`Self::close`] is called.
    /// If the thread cannot be started there is simply no on-disk figure
    /// beyond what tracking and settling publish.
    pub(crate) fn spawn_sampler(progress: &Arc<DiskProgress>, fs: Arc<dyn FileSystem>) {
        let progress = Arc::clone(progress);
        let _ = std::thread::Builder::new()
            .name("duet-disk-progress".into())
            .spawn(move || {
                let system = move || fs.pending_writeback_upper_bound();
                // Whether the system-wide source exists at all, asked once
                // (outside the lock) when it is first needed.
                let mut system_known: Option<bool> = None;
                loop {
                    {
                        let mut track = progress.lock();
                        loop {
                            if track.closed {
                                return;
                            }
                            let work = if track.degraded {
                                !track.files.is_empty() && system_known != Some(false)
                            } else {
                                track.has_handles()
                            };
                            if work {
                                break;
                            }
                            track = progress.wake.wait(track).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    if progress.degraded.load(Ordering::Acquire) && system_known.is_none() {
                        system_known = Some(system().is_some());
                        continue;
                    }
                    progress.scan(&system);
                    // The full interval, whatever `track` notifies meanwhile
                    // (a burst of parks would otherwise rescan after each);
                    // only `close` ends it early.
                    let deadline = Instant::now() + SAMPLE_INTERVAL;
                    let mut track = progress.lock();
                    loop {
                        if track.closed {
                            return;
                        }
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        track = progress
                            .wake
                            .wait_timeout(track, left)
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    }
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A handle whose pending bytes a test sets, optionally slow to answer.
    struct FakeHandle {
        pending: Mutex<PendingBytes>,
        asked: AtomicU64,
        dropped: Arc<AtomicBool>,
        delay: Duration,
    }

    impl FakeHandle {
        fn new(pending: PendingBytes) -> (Arc<FakeHandle>, Arc<AtomicBool>) {
            FakeHandle::slow(pending, Duration::ZERO)
        }
        fn slow(pending: PendingBytes, delay: Duration) -> (Arc<FakeHandle>, Arc<AtomicBool>) {
            let dropped = Arc::new(AtomicBool::new(false));
            (
                Arc::new(FakeHandle {
                    pending: Mutex::new(pending),
                    asked: AtomicU64::new(0),
                    dropped: Arc::clone(&dropped),
                    delay,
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
            std::thread::sleep(self.delay);
            *self.pending.lock().unwrap()
        }
    }

    fn no_system() -> Option<u64> {
        None
    }

    fn dyn_handle(h: &Arc<FakeHandle>) -> Option<Arc<dyn SyncHandle>> {
        Some(Arc::clone(h) as Arc<dyn SyncHandle>)
    }

    /// The figure is the sum of what each file has written back plus what
    /// the window confirmed; a file is no longer asked once nothing of it
    /// is pending.
    #[test]
    fn on_disk_sums_each_file_and_drops_a_file_once_clean() {
        let progress = DiskProgress::default();
        assert_eq!(progress.on_disk(), None, "nothing tracked yet");
        let (a, a_dropped) = FakeHandle::new(PendingBytes::Bytes(100));
        let (b, _) = FakeHandle::new(PendingBytes::Bytes(300));
        progress.track(1, 100, dyn_handle(&a));
        progress.track(2, 300, dyn_handle(&b));
        assert_eq!(
            progress.on_disk(),
            Some(0),
            "not asked yet: nothing on disk"
        );
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), Some(0));

        a.set(PendingBytes::Bytes(40));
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

    /// A file the window answers "not durable" has its share removed; when
    /// it is staged again it starts from what is really pending then, not
    /// from what the failed attempt had written (review of B: the old
    /// never-backwards maximum kept it and read high).
    #[test]
    fn a_failed_settle_then_a_restage_does_not_keep_the_old_bytes() {
        let progress = DiskProgress::default();
        let (a, _) = FakeHandle::new(PendingBytes::Bytes(0));
        progress.track(1, 100, dyn_handle(&a));
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), Some(100));
        progress.settle(1, false);
        assert_eq!(
            progress.on_disk(),
            Some(0),
            "the failed attempt's share is gone"
        );
        // Staged afresh: all of it dirty.
        let (again, _) = FakeHandle::new(PendingBytes::Bytes(100));
        progress.track(2, 100, dyn_handle(&again));
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), Some(0));
        again.set(PendingBytes::Bytes(30));
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), Some(70));
    }

    /// `ENOSYS`/`EPERM`: the per-file figure is given up for the
    /// system-wide bound -- the machine's whole Dirty+Writeback counted as
    /// ours, up to what waits.
    #[test]
    fn unsupported_or_refused_falls_back_to_the_system_wide_bound() {
        for answer in [PendingBytes::Unsupported, PendingBytes::Refused] {
            let progress = DiskProgress::default();
            let system = AtomicU64::new(1_400);
            let read = || Some(system.load(Ordering::SeqCst));
            let (a, _) = FakeHandle::new(answer);
            progress.track(1, 500, dyn_handle(&a));
            progress.scan(&read);
            assert_eq!(progress.mode(), DiskMode::SystemWide, "{answer:?}");
            assert_eq!(progress.on_disk(), Some(0), "backlog above what waits");
            system.store(300, Ordering::SeqCst);
            progress.scan(&read);
            assert_eq!(progress.on_disk(), Some(200), "{answer:?}");
            // Other programs start writing: the bound holds its floor.
            system.store(9_000, Ordering::SeqCst);
            progress.scan(&read);
            assert_eq!(progress.on_disk(), Some(200), "{answer:?}");
        }
    }

    /// Other programs' dirty data drains while ours is still pending: the
    /// figure must not rise for it (review of B: a start-of-job baseline
    /// credited their drain to us and showed "confirming…" while ours was
    /// all still dirty).
    #[test]
    fn other_programs_draining_does_not_raise_the_figure() {
        let progress = DiskProgress::default();
        // 1 000 of other programs' dirty data before our copy.
        let system = AtomicU64::new(1_000);
        let read = || Some(system.load(Ordering::SeqCst));
        let (a, _) = FakeHandle::new(PendingBytes::Unsupported);
        progress.track(1, 500, dyn_handle(&a));
        // Ours all dirty: 1 500 in all.
        system.store(1_500, Ordering::SeqCst);
        progress.scan(&read);
        assert_eq!(progress.on_disk(), Some(0));
        // Theirs drains completely; ours is all still dirty (500 left).
        system.store(500, Ordering::SeqCst);
        progress.scan(&read);
        assert_eq!(
            progress.on_disk(),
            Some(0),
            "their drain is not our progress"
        );
        // Ours drains.
        system.store(100, Ordering::SeqCst);
        progress.scan(&read);
        assert_eq!(progress.on_disk(), Some(400));
    }

    /// A failed settle lowers the system-wide floor too.
    #[test]
    fn a_failed_settle_lowers_the_system_wide_figure() {
        let progress = DiskProgress::default();
        let read = || Some(0);
        progress.track(1, 500, None);
        progress.scan(&read);
        assert_eq!(progress.on_disk(), Some(500));
        progress.settle(1, false);
        assert_eq!(progress.on_disk(), Some(0));
        progress.track(2, 500, None);
        assert_eq!(
            progress.on_disk(),
            Some(0),
            "the re-stage starts from nothing"
        );
    }

    /// Neither source: no figure (the UI shows the plain finishing stage).
    #[test]
    fn no_source_at_all_reports_nothing() {
        let progress = DiskProgress::default();
        let (a, _) = FakeHandle::new(PendingBytes::Refused);
        progress.track(1, 500, dyn_handle(&a));
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), None);
        assert_eq!(progress.mode(), DiskMode::None);
        // A file parked without a handle degrades the same way.
        let progress = DiskProgress::default();
        progress.track(1, 500, None);
        progress.scan(&no_system);
        assert_eq!(progress.on_disk(), None);
    }

    /// A file settled while a scan is busy with a slow handle is not asked
    /// and its descriptor not kept: the tracker lets go of it at the
    /// settle, so the next window is not starved of handles.
    #[test]
    fn a_settle_during_a_slow_scan_lets_go_of_the_handle_at_once() {
        let progress = Arc::new(DiskProgress::default());
        let (slow, _) = FakeHandle::slow(PendingBytes::Bytes(10), Duration::from_millis(400));
        let (other, other_dropped) = FakeHandle::new(PendingBytes::Bytes(10));
        // `slow` is asked first whatever the map's order: track it alone,
        // scan, then add `other` while the scan is in `slow`'s call.
        progress.track(1, 10, dyn_handle(&slow));
        drop(slow);
        let scanning = {
            let progress = Arc::clone(&progress);
            std::thread::spawn(move || progress.scan(&no_system))
        };
        std::thread::sleep(Duration::from_millis(100));
        progress.track(2, 10, dyn_handle(&other));
        let asked_before = other.asked.load(Ordering::SeqCst);
        drop(other);
        let settled = Instant::now();
        progress.settle(2, false);
        assert!(
            settled.elapsed() < Duration::from_millis(100),
            "settle waited for the scan"
        );
        assert!(
            other_dropped.load(Ordering::SeqCst),
            "the settled file's handle was kept open by the scan"
        );
        scanning.join().unwrap();
        assert_eq!(asked_before, 0);
    }

    /// The system-wide figure is read outside the lock: a slow
    /// `/proc/meminfo` does not hold up the window's settle.
    #[test]
    fn a_slow_system_figure_does_not_hold_up_settle() {
        let progress = Arc::new(DiskProgress::default());
        progress.track(1, 100, None);
        progress.track(2, 100, None);
        let scanning = {
            let progress = Arc::clone(&progress);
            std::thread::spawn(move || {
                progress.scan(&|| {
                    std::thread::sleep(Duration::from_millis(400));
                    Some(0)
                })
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        let settled = Instant::now();
        progress.settle(1, true);
        assert!(
            settled.elapsed() < Duration::from_millis(100),
            "settle waited for the system figure"
        );
        scanning.join().unwrap();
    }

    /// The sampler thread sleeps while nothing is tracked, scans once a
    /// file is, and ends at once when the window closes it.
    #[test]
    fn the_sampler_waits_for_work_and_ends_on_close() {
        let progress = Arc::new(DiskProgress::default());
        DiskProgress::spawn_sampler(&progress, Arc::new(duet_vfs::LocalFs));
        std::thread::sleep(Duration::from_millis(1_200));
        assert_eq!(progress.scan_stats().0, 0, "woke with nothing to ask");
        let (a, _) = FakeHandle::new(PendingBytes::Bytes(5));
        progress.track(1, 10, dyn_handle(&a));
        let deadline = Instant::now() + Duration::from_secs(5);
        while a.asked.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "tracking did not wake the sampler"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let weak = Arc::downgrade(&progress);
        progress.close();
        drop(progress);
        // Well under the sampler's own interval would do; 2 s leaves room
        // for a loaded CI machine.
        let deadline = Instant::now() + Duration::from_secs(2);
        while weak.strong_count() > 0 {
            assert!(Instant::now() < deadline, "the sampler outlived its window");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A burst of parks does not make the sampler rescan after each: only
    /// the first track wakes it from idle, and the timed wait between
    /// scans runs its full interval.
    #[test]
    fn a_burst_of_tracks_does_not_rescan_after_each() {
        let progress = Arc::new(DiskProgress::default());
        DiskProgress::spawn_sampler(&progress, Arc::new(duet_vfs::LocalFs));
        let handles: Vec<_> = (0..200)
            .map(|_| FakeHandle::new(PendingBytes::Bytes(5)).0)
            .collect();
        for (key, handle) in handles.iter().enumerate() {
            progress.track(key as u64, 10, dyn_handle(handle));
        }
        std::thread::sleep(Duration::from_millis(200));
        let scans = progress.scan_stats().0;
        progress.close();
        assert!(scans <= 2, "{scans} scans for one burst of 200 parks");
    }

    /// A confirmed file whose copy attempt is not kept (its rename failed,
    /// a conflict skipped it) is retracted: the figure drops by it, in
    /// either mode, and a retry is not counted twice.
    #[test]
    fn a_retracted_confirmation_is_not_counted_twice() {
        // Per file.
        let progress = DiskProgress::default();
        let (a, _) = FakeHandle::new(PendingBytes::Bytes(0));
        let (b, _) = FakeHandle::new(PendingBytes::Bytes(100));
        progress.track(1, 100, dyn_handle(&a));
        progress.track(2, 100, dyn_handle(&b));
        progress.scan(&no_system);
        progress.settle(1, true);
        assert_eq!(progress.on_disk(), Some(100));
        progress.retract(100);
        assert_eq!(progress.on_disk(), Some(0), "B is all dirty, A is gone");
        // A staged again and confirmed again: once, not twice.
        let (again, _) = FakeHandle::new(PendingBytes::Bytes(0));
        progress.track(3, 100, dyn_handle(&again));
        progress.scan(&no_system);
        progress.settle(3, true);
        assert_eq!(progress.on_disk(), Some(100));

        // System-wide: the floor goes too.
        let progress = DiskProgress::default();
        progress.track(1, 100, None);
        progress.track(2, 100, None);
        progress.scan(&|| Some(100));
        progress.settle(1, true);
        assert_eq!(progress.on_disk(), Some(100));
        progress.retract(100);
        assert_eq!(progress.on_disk(), Some(0));
    }
}
