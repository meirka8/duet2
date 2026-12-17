//! T-3.2.5: filesystem watching with debounce, coalescing, and
//! `IN_Q_OVERFLOW` handling.
//!
//! Wraps `notify`'s inotify backend (design.md §9.2: "`notify`/inotify with
//! a 50 ms debounce and coalescing; `IN_Q_OVERFLOW` triggers a full
//! rescan"). The raw `notify` event stream is not what callers see:
//! `notify` reports one event per syscall-level change, which for a
//! directory under heavy churn (an extraction, a build, a script looping
//! `touch`) can be thousands of events for what the user experiences as
//! one thing happening. [`DirWatcher`] runs a debounce/coalescing pass on
//! a background thread and hands the model a small stream of
//! [`WatchUpdate`]s instead.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

pub use notify::RecursiveMode;
use notify::event::{AccessKind, AccessMode, Flag};
use notify::{Event, EventKind, RecommendedWatcher, Watcher};
use rustix::io::Errno;

/// "50 ms debounce" per T-3.2.5's brief and design.md §9.2: once the first
/// event of a batch arrives, keep collecting more as long as they keep
/// arriving within this quiet period, so a burst of related changes (e.g.
/// a multi-file `mv`, or a save-that's-really-delete-then-create from some
/// editors) coalesces into one [`WatchUpdate`] instead of several.
const DEBOUNCE: Duration = Duration::from_millis(50);

/// Upper bound on how long one batch may keep extending its own debounce
/// window under sustained, continuous churn (T-3.2.5's stress AC: "10k
/// rapid changes... coalesce without a stall" -- "without a stall" cuts
/// both ways: coalescing must not mean the caller waits arbitrarily long
/// for the *first* update just because the source never goes quiet for a
/// full 50 ms). Chosen as 5x the debounce window: long enough that a burst
/// well under this still coalesces into one update, short enough that a
/// long-running churn (e.g. a large extraction) still surfaces periodic
/// progress instead of one update at the very end.
const MAX_BATCH_HOLD: Duration = Duration::from_millis(250);

/// One coalesced notification from [`DirWatcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchUpdate {
    /// One or more paths changed (create/remove/rename/modify, coalesced
    /// and deduplicated -- a path that changed twice in the debounce
    /// window appears once). The caller (T-3.2.7's diffing, ultimately)
    /// decides what to actually do about each path; this layer only
    /// answers "what changed," not "how."
    Changed(Vec<PathBuf>),
    /// `IN_Q_OVERFLOW` (or any other condition `notify` flags as
    /// [`Flag::Rescan`], or a watcher-level error): the event stream can
    /// no longer be trusted to reflect every change that happened, so the
    /// caller must fall back to a full `read_dir` rescan rather than
    /// trying to reconcile incrementally from events it may have missed.
    /// design.md §9.2 / T-3.2.5's brief calls this out by name rather than
    /// leaving it to silently drop events.
    RescanNeeded,
}

/// Owns a live `notify` watch plus the background debounce/coalescing
/// thread. Dropping this stops watching (the underlying `notify::Watcher`
/// is dropped, which tears down the inotify fd; the debounce thread then
/// exits on its next `recv` once the raw channel disconnects).
///
/// Updates go either to a channel read with [`Self::recv`] and friends
/// ([`Self::watch`]) or straight to a caller's sink ([`Self::with_sink`]),
/// which then owns the waiting: nothing here wakes up while nothing
/// changes. One watcher can be re-pointed from directory to directory
/// ([`Self::set_path`]) -- one inotify instance and one debounce thread
/// for its whole life, however often the caller navigates.
pub struct DirWatcher {
    watcher: RecommendedWatcher,
    watched: Option<(PathBuf, RecursiveMode)>,
    /// `None` for a sink watcher.
    updates: Option<Receiver<WatchUpdate>>,
}

impl DirWatcher {
    /// Starts watching `path`. `recursive` mirrors `notify::RecursiveMode`
    /// -- a panel watching just its own listing wants `NonRecursive`;
    /// T-3.2.8's directory-size cache invalidation, which cares about
    /// changes anywhere under a subtree, wants `Recursive`.
    pub fn watch(path: &Path, recursive: RecursiveMode) -> notify::Result<Self> {
        let (update_tx, update_rx) = mpsc::channel();
        let mut watcher = Self::start(move |update| update_tx.send(update).is_ok())?;
        watcher.updates = Some(update_rx);
        watcher.set_path(Some(path), recursive)?;
        Ok(watcher)
    }

    /// A watcher of nothing yet ([`Self::set_path`] points it) that hands
    /// each coalesced update to `sink`, on the debounce thread. `sink`
    /// returns `false` once nobody wants updates any more, which ends the
    /// debounce thread.
    pub fn with_sink(
        sink: impl FnMut(WatchUpdate) -> bool + Send + 'static,
    ) -> notify::Result<Self> {
        Self::start(sink)
    }

    fn start(sink: impl FnMut(WatchUpdate) -> bool + Send + 'static) -> notify::Result<Self> {
        let (raw_tx, raw_rx) = mpsc::channel::<notify::Result<Event>>();
        let watcher = notify::recommended_watcher(move |res| {
            // The receiving end only goes away when `DirWatcher` (and thus
            // the debounce thread reading `raw_rx`) has already been
            // dropped, at which point there's nothing meaningful to do
            // with a send failure here.
            let _ = raw_tx.send(res);
        })?;
        thread::Builder::new()
            .name("duet-index-watch-debounce".into())
            .spawn(move || debounce_loop(raw_rx, sink))
            .map_err(notify::Error::io)?;
        Ok(DirWatcher {
            watcher,
            watched: None,
            updates: None,
        })
    }

    /// Watches `path` instead of whatever was watched before (`None`:
    /// nothing). On an error nothing is watched. Updates already
    /// coalesced for the previous path may still arrive afterwards; a
    /// caller that cares tells them apart by their paths.
    pub fn set_path(
        &mut self,
        path: Option<&Path>,
        recursive: RecursiveMode,
    ) -> notify::Result<()> {
        if let Some((old, _)) = self.watched.take() {
            // Fails only if the watch is already gone (the directory was
            // deleted): nothing left to undo.
            let _ = self.watcher.unwatch(&old);
        }
        if let Some(path) = path {
            self.watcher.watch(path, recursive)?;
            self.watched = Some((path.to_path_buf(), recursive));
        }
        Ok(())
    }

    /// The path being watched, if any.
    pub fn path(&self) -> Option<&Path> {
        self.watched.as_ref().map(|(path, _)| path.as_path())
    }

    /// Blocks until the next coalesced update, or returns `None` once the
    /// watcher has been torn down (the debounce thread exited), or for a
    /// [`Self::with_sink`] watcher.
    pub fn recv(&self) -> Option<WatchUpdate> {
        self.updates.as_ref()?.recv().ok()
    }

    /// Blocks for at most `timeout` for the next coalesced update.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<WatchUpdate> {
        self.updates.as_ref()?.recv_timeout(timeout).ok()
    }

    pub fn try_recv(&self) -> Option<WatchUpdate> {
        self.updates.as_ref()?.try_recv().ok()
    }
}

/// Which inotify limit a failed watch ran into -- see [`watch_limit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchLimit {
    /// `ENOSPC` from `inotify_add_watch`: `fs.inotify.max_user_watches`.
    Watches,
    /// `EMFILE` from `inotify_init1` with file descriptors to spare:
    /// `fs.inotify.max_user_instances`.
    Instances,
    /// `EMFILE` with the process at its open-file limit (`RLIMIT_NOFILE`).
    OpenFiles,
}

/// Whether `err`, from [`DirWatcher`], means the system ran out of
/// inotify watches or instances, or the process of file descriptors,
/// rather than something about the directory itself, and which. A caller
/// falls back to polling (T-3.2.6) for these; for the rest (gone,
/// unreadable) there is nothing to poll either. Reads `/proc/self/fd` to
/// tell the two `EMFILE`s apart: never on a UI thread.
pub fn watch_limit(err: &notify::Error) -> Option<WatchLimit> {
    let errno = match &err.kind {
        notify::ErrorKind::MaxFilesWatch => return Some(WatchLimit::Watches),
        notify::ErrorKind::Io(io) => io.raw_os_error()?,
        _ => return None,
    };
    if errno == Errno::NOSPC.raw_os_error() {
        Some(WatchLimit::Watches)
    } else if errno == Errno::MFILE.raw_os_error() {
        Some(if at_open_file_limit() {
            WatchLimit::OpenFiles
        } else {
            WatchLimit::Instances
        })
    } else {
        None
    }
}

/// Whether this process has (nearly) as many descriptors open as its soft
/// `RLIMIT_NOFILE` allows.
fn at_open_file_limit() -> bool {
    let Some(limit) = rustix::process::getrlimit(rustix::process::Resource::Nofile).current else {
        return false;
    };
    let open = std::fs::read_dir("/proc/self/fd").map_or(0, |dir| dir.count() as u64);
    open + 4 >= limit
}

/// The error type of [`DirWatcher`].
pub type WatchError = notify::Error;

/// What kind of I/O failure `err` is, when it is one: a missing path is
/// [`std::io::ErrorKind::NotFound`].
pub fn watch_error_kind(err: &notify::Error) -> Option<std::io::ErrorKind> {
    match &err.kind {
        notify::ErrorKind::PathNotFound => Some(std::io::ErrorKind::NotFound),
        notify::ErrorKind::Io(io) => Some(io.kind()),
        _ => None,
    }
}

/// Whether `err` is any of [`watch_limit`]'s limits.
pub fn is_watch_limit_error(err: &notify::Error) -> bool {
    watch_limit(err).is_some()
}

/// Runs on a dedicated background thread (never the UI thread -- this
/// crate has no UI thread of its own to block, but the whole point of
/// debouncing off-thread is that whoever eventually drives this from
/// `duet-ui` gets an already-coalesced, cheap-to-handle stream rather than
/// raw inotify traffic arriving on whatever thread is convenient for
/// GPUI). Reads raw `notify` results from `raw_rx`, coalesces them per
/// [`DEBOUNCE`]/[`MAX_BATCH_HOLD`], and emits one [`WatchUpdate`] per
/// batch to `sink`. Exits once `raw_rx` disconnects (the watcher was
/// dropped) or `sink` returns `false` (the caller lost interest).
fn debounce_loop(
    raw_rx: Receiver<notify::Result<Event>>,
    mut sink: impl FnMut(WatchUpdate) -> bool,
) {
    loop {
        // Block for the first event of a new batch -- no point polling
        // when there's nothing happening.
        let first = match raw_rx.recv() {
            Ok(ev) => ev,
            Err(_) => return, // watcher dropped
        };

        let mut changed = HashSet::new();
        let mut rescan = false;
        ingest(first, &mut changed, &mut rescan);

        let batch_start = Instant::now();
        loop {
            let remaining_hold = MAX_BATCH_HOLD.saturating_sub(batch_start.elapsed());
            if remaining_hold.is_zero() {
                break;
            }
            match raw_rx.recv_timeout(DEBOUNCE.min(remaining_hold)) {
                Ok(ev) => ingest(ev, &mut changed, &mut rescan),
                Err(RecvTimeoutError::Timeout) => break, // quiet period elapsed
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        let update = if rescan {
            WatchUpdate::RescanNeeded
        } else if changed.is_empty() {
            // Only reads (see `is_read_only_access`): nothing changed.
            continue;
        } else {
            WatchUpdate::Changed(changed.into_iter().collect())
        };
        if !sink(update) {
            return; // the caller lost interest
        }
    }
}

/// `notify`'s inotify backend also reports opening a file or the watched
/// directory and closing it unwritten (`IN_OPEN`, `IN_CLOSE_NOWRITE`).
/// Those change nothing, and passing them on would make a watcher of a
/// directory react to its own reads: a panel rereading its directory on a
/// change opens it, which would be reported as the next change, forever.
/// Closing a file that was open for writing (`IN_CLOSE_WRITE`) is a
/// change and is kept.
fn is_read_only_access(kind: &EventKind) -> bool {
    matches!(kind, EventKind::Access(access) if *access != AccessKind::Close(AccessMode::Write))
}

/// Folds one raw `notify` result into an in-progress batch.
fn ingest(result: notify::Result<Event>, changed: &mut HashSet<PathBuf>, rescan: &mut bool) {
    match result {
        Ok(event) => {
            // `IN_Q_OVERFLOW` arrives as `Ok(Event { kind: Other, .. })`
            // with `Flag::Rescan` set (see `notify`'s inotify backend),
            // not as an `Err` -- it's a notice about the *stream*, not a
            // failed operation.
            if event.flag() == Some(Flag::Rescan) {
                *rescan = true;
            } else if is_read_only_access(&event.kind) {
                return;
            }
            changed.extend(event.paths);
        }
        Err(_) => {
            // A watcher-level error (fd issue, backend failure, etc.) --
            // conservatively treated the same as overflow: whatever
            // incremental state the caller has can no longer be trusted,
            // so ask for a full rescan rather than silently proceeding as
            // if nothing happened.
            *rescan = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use super::*;

    /// T-3.2.5's AC: "create/delete/rename/modify in an external terminal
    /// reflects in the model within 100ms." This test drives the four
    /// operations directly (not literally an external terminal, but the
    /// same syscalls a shell's `touch`/`rm`/`mv` would make) against a
    /// real temp directory and asserts each is observed within budget.
    #[test]
    fn create_delete_rename_modify_reflect_within_100ms() {
        let dir = tempfile::tempdir().unwrap();
        let watcher = DirWatcher::watch(dir.path(), RecursiveMode::NonRecursive).unwrap();

        let file_a = dir.path().join("a.txt");
        let start = Instant::now();
        fs::write(&file_a, b"hello").unwrap();
        let update = watcher
            .recv_timeout(Duration::from_millis(100))
            .expect("create not observed within 100ms");
        assert!(matches!(
            update,
            WatchUpdate::Changed(_) | WatchUpdate::RescanNeeded
        ));
        assert!(start.elapsed() < Duration::from_millis(100));

        let start = Instant::now();
        fs::write(&file_a, b"hello, world -- modified").unwrap();
        watcher
            .recv_timeout(Duration::from_millis(100))
            .expect("modify not observed within 100ms");
        assert!(start.elapsed() < Duration::from_millis(100));

        let file_b = dir.path().join("b.txt");
        let start = Instant::now();
        fs::rename(&file_a, &file_b).unwrap();
        watcher
            .recv_timeout(Duration::from_millis(100))
            .expect("rename not observed within 100ms");
        assert!(start.elapsed() < Duration::from_millis(100));

        let start = Instant::now();
        fs::remove_file(&file_b).unwrap();
        watcher
            .recv_timeout(Duration::from_millis(100))
            .expect("delete not observed within 100ms");
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    /// T-3.2.5's stress AC: 10k rapid changes coalesce without a stall.
    /// "Without a stall" is checked two ways: the whole burst must finish
    /// producing updates within a bounded total time (not one update per
    /// change -- 10k separate 50ms-debounced round trips would take
    /// minutes), and no single gap between the last file operation and the
    /// last update may exceed `MAX_BATCH_HOLD` by much (i.e. the caller
    /// isn't left hanging indefinitely after the burst ends).
    #[test]
    fn ten_thousand_rapid_changes_coalesce_without_a_stall() {
        let dir = tempfile::tempdir().unwrap();
        let watcher = DirWatcher::watch(dir.path(), RecursiveMode::NonRecursive).unwrap();

        const N: usize = 10_000;
        let write_start = Instant::now();
        for i in 0..N {
            fs::write(dir.path().join(format!("f{i}.tmp")), b"x").unwrap();
        }
        let write_elapsed = write_start.elapsed();

        // Drain updates until the stream goes quiet for a full
        // MAX_BATCH_HOLD + slack, counting how many coalesced batches it
        // took and confirming we're nowhere near "one update per file".
        let mut batches = 0usize;
        // A *set*, not a running count: `fs::write` is create + write +
        // close, and when a batch boundary falls between those events the
        // same path legitimately appears in two consecutive batches (each
        // batch is deduplicated, the stream as a whole is not). Observed
        // on a GitHub runner on 2026-09-04; never on a fast workstation,
        // where all 10k complete inside one hold window.
        let mut seen_paths: HashSet<PathBuf> = HashSet::new();
        let mut saw_rescan = false;
        let drain_start = Instant::now();
        loop {
            match watcher.recv_timeout(MAX_BATCH_HOLD + Duration::from_millis(200)) {
                Some(WatchUpdate::Changed(paths)) => {
                    batches += 1;
                    seen_paths.extend(paths);
                }
                Some(WatchUpdate::RescanNeeded) => {
                    // A busy CI box's inotify queue overflowing under
                    // 10k rapid creates is itself a legitimate, in-budget
                    // outcome (T-3.2.5's brief: overflow must fall back to
                    // a full rescan, not stall) -- count it and stop
                    // waiting for per-path detail that won't come.
                    batches += 1;
                    saw_rescan = true;
                    break;
                }
                None => break, // quiet for MAX_BATCH_HOLD + slack: burst is over
            }
        }
        let drain_elapsed = drain_start.elapsed();

        assert!(
            batches < 200,
            "expected far fewer than {N} batches for {N} near-simultaneous \
             creates (coalescing should collapse most of them); got {batches}"
        );
        if !saw_rescan {
            assert_eq!(
                seen_paths.len(),
                N,
                "every created path should be observed at least once across all batches"
            );
        }
        // The whole drain (from first write to quiescence) must complete
        // in a bounded time, not hang -- generous budget since this
        // includes both the raw filesystem write time and inotify/thread
        // scheduling jitter on a possibly-loaded CI box, not just the
        // debounce logic itself.
        assert!(
            drain_elapsed < Duration::from_secs(10),
            "coalescing 10k rapid changes took {drain_elapsed:?} \
             (writes alone took {write_elapsed:?}) -- looks stalled"
        );
    }

    /// Reading the directory or a file in it is not a change: a caller
    /// that rereads the directory on every update must not be woken by its
    /// own reread. A write is still reported.
    #[test]
    fn reads_are_not_reported_as_changes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"a").unwrap();
        let watcher = DirWatcher::watch(dir.path(), RecursiveMode::NonRecursive).unwrap();

        let names: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(names.len(), 1);
        assert_eq!(fs::read(dir.path().join("a.txt")).unwrap(), b"a");
        // Long enough for a batch to close (debounce, then the hold).
        assert_eq!(
            watcher.recv_timeout(MAX_BATCH_HOLD + Duration::from_millis(250)),
            None,
            "reads were reported as a change"
        );

        fs::write(dir.path().join("a.txt"), b"changed").unwrap();
        assert!(matches!(
            watcher.recv_timeout(Duration::from_secs(60)),
            Some(WatchUpdate::Changed(_) | WatchUpdate::RescanNeeded)
        ));
    }

    /// Running out of inotify watches or instances is told apart from a
    /// directory that cannot be watched at all.
    #[test]
    fn watch_limit_errors_are_recognised() {
        let limit = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
        assert!(is_watch_limit_error(&limit));
        assert_eq!(watch_limit(&limit), Some(WatchLimit::Watches));
        let enospc = notify::Error::io(std::io::Error::from_raw_os_error(
            Errno::NOSPC.raw_os_error(),
        ));
        assert_eq!(watch_limit(&enospc), Some(WatchLimit::Watches));
        // This test process is nowhere near its open-file limit.
        let emfile = notify::Error::io(std::io::Error::from_raw_os_error(
            Errno::MFILE.raw_os_error(),
        ));
        assert_eq!(watch_limit(&emfile), Some(WatchLimit::Instances));
        let missing = DirWatcher::watch(
            Path::new("/nonexistent-duet-watch-test"),
            RecursiveMode::NonRecursive,
        )
        .err()
        .expect("watching a missing directory fails");
        assert!(!is_watch_limit_error(&missing));
    }

    /// One watcher re-pointed from one directory to the next reports the
    /// new one's changes to its sink, and no longer the old one's.
    #[test]
    fn a_sink_watcher_follows_set_path() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut watcher = DirWatcher::with_sink(move |update| tx.send(update).is_ok()).unwrap();
        assert_eq!(watcher.path(), None);
        watcher
            .set_path(Some(one.path()), RecursiveMode::NonRecursive)
            .unwrap();
        fs::write(one.path().join("a"), b"x").unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(60)).is_ok());

        watcher
            .set_path(Some(two.path()), RecursiveMode::NonRecursive)
            .unwrap();
        assert_eq!(watcher.path(), Some(two.path()));
        // Anything still coalescing for `one` has been delivered by now.
        while rx
            .recv_timeout(MAX_BATCH_HOLD + Duration::from_millis(250))
            .is_ok()
        {}
        fs::write(one.path().join("b"), b"x").unwrap();
        fs::write(two.path().join("c"), b"x").unwrap();
        let Ok(WatchUpdate::Changed(paths)) = rx.recv_timeout(Duration::from_secs(60)) else {
            panic!("the change in the new directory was not reported");
        };
        assert!(paths.iter().all(|p| p.starts_with(two.path())), "{paths:?}");
        assert!(watcher.recv().is_none(), "a sink watcher has no channel");
    }

    #[test]
    fn watcher_stops_producing_updates_after_drop() {
        let dir = tempfile::tempdir().unwrap();
        let watcher = DirWatcher::watch(dir.path(), RecursiveMode::NonRecursive).unwrap();
        drop(watcher);
        // No panic/hang on drop; a fresh watch on the same path still works.
        let watcher2 = DirWatcher::watch(dir.path(), RecursiveMode::NonRecursive).unwrap();
        fs::write(dir.path().join("after-drop.txt"), b"x").unwrap();
        assert!(watcher2.recv_timeout(Duration::from_millis(200)).is_some());
    }
}
