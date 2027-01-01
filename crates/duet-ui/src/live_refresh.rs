//! T-3.2.5: a panel follows changes other programs make to the directory
//! it shows ("live refresh", TC's "Automatically refresh file lists",
//! `panels.auto_refresh`).
//!
//! The pieces, all free of GPUI so they test without a window:
//!
//! - [`PanelWatch`] is one panel's watch, for the panel's whole life:
//!   one `duet-index` [`DirWatcher`] (inotify, 50 ms debounce,
//!   `IN_Q_OVERFLOW` → rescan) re-pointed at whatever directory the
//!   panel's visible tab shows, plus an [`AdaptivePoller`] (T-3.2.6) on a
//!   network or FUSE mount, whose changes made elsewhere inotify never
//!   sees, or instead of inotify when the system is out of watches. Both
//!   hand their updates straight to the panel's channel; nothing wakes
//!   while nothing changes. Pointing it is done on the core runtime's
//!   blocking pool (`statfs`, `inotify_add_watch`), at most one setup per
//!   panel at a time.
//! - [`RefreshThrottle`] turns a stream of change signals into rereads: at
//!   most one per interval (500 ms, longer when rereading this listing is
//!   itself expensive), the last change always followed by one (trailing
//!   edge), and none while the panel is in a state a reread would disrupt.
//! - [`PendingChanges`] collects which entries changed between rereads, so
//!   the reread knows which computed directory sizes to drop.
//! - [`ListingFingerprint`] summarises a listing, so a tab can tell whether
//!   what it shows still matches the disk (when it is shown again, and
//!   once its watch is in place).
//!
//! `FileTable` does the reread itself (`FileTable::live_reread`): the fresh
//! listing replaces the model whole (`DirectoryModel::apply_diff`, T-3.2.7's
//! minimal-diff path, is not built), keeping the selection, the cursor,
//! the range anchor, computed directory sizes and the walks still
//! computing them, by name.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use duet_index::{
    AdaptivePoller, DirWatcher, LocalDirPoller, PollConfig, RecursiveMode, WatchLimit, WatchUpdate,
    watch_error_kind, watch_limit,
};
use duet_types::{Caps, EntryKind};
use duet_vfs::DirEntry;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// The shortest time between two live rereads of one panel.
pub(crate) const MIN_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// The longest: even a listing that is very slow to rebuild is refreshed
/// this often while it keeps changing.
const MAX_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// The longest wait between two looks at an archive that keeps changing. A
/// large one takes seconds to read again; F2 does not wait.
const MAX_ARCHIVE_INTERVAL: Duration = Duration::from_secs(60);

/// The interval is at least this many times what the last reread cost on
/// the UI thread, so a huge directory under constant churn (an extraction
/// into it) spends at most about an eighth of the UI thread on rereads.
const COST_FACTOR: u32 = 8;

/// More changed names than this between two rereads and the set is
/// dropped for "something changed" -- see [`PendingChanges`].
const MAX_TRACKED_NAMES: usize = 4096;

/// Set once running out of an inotify limit has been logged, so a user
/// with many windows and a low limit gets one warning, not one per
/// navigation.
static WATCH_LIMIT_LOGGED: AtomicBool = AtomicBool::new(false);

static SEQ: AtomicU64 = AtomicU64::new(1);

/// A process-wide increasing number, to order "the watch was in place"
/// against "a listing began reading" ([`LiveEvent::Ready`]).
pub(crate) fn next_seq() -> u64 {
    SEQ.fetch_add(1, Ordering::SeqCst)
}

/// Why a directory could not be listed or watched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListFailure {
    /// It no longer exists, or is no longer a directory (`ENOENT`,
    /// `ENOTDIR`): the panel moves up to the nearest ancestor that does.
    Gone,
    /// It cannot be read (`EACCES`, `EPERM`): the panel keeps what it
    /// shows and stops watching.
    Denied,
    /// Anything else (`EIO`, a mount whose server stopped answering): a
    /// panel that has rows keeps them, says once that it shows the folder
    /// as it was, and marks them out of date in its footer until a
    /// listing succeeds; it goes on watching. A watch that fails so is
    /// checked with one listing.
    Other,
}

impl ListFailure {
    pub(crate) fn of_io(err: &std::io::Error) -> Self {
        Self::of_kind(err.kind())
    }

    fn of_kind(kind: std::io::ErrorKind) -> Self {
        match kind {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => ListFailure::Gone,
            std::io::ErrorKind::PermissionDenied => ListFailure::Denied,
            _ => ListFailure::Other,
        }
    }

    pub(crate) fn of_vfs(kind: duet_types::ErrorKind) -> Self {
        match kind {
            // `ENOTDIR` is classified as a conflict by the VFS taxonomy.
            duet_types::ErrorKind::NotFound | duet_types::ErrorKind::Conflict => ListFailure::Gone,
            duet_types::ErrorKind::Permission => ListFailure::Denied,
            _ => ListFailure::Other,
        }
    }
}

/// What a panel's watch reports, always about one directory (`dir`); the
/// panel's visible tab acts on it only if that is still the directory it
/// shows.
#[derive(Debug)]
pub(crate) enum LiveEvent {
    /// Something in `dir` changed.
    Changed { dir: PathBuf, update: WatchUpdate },
    /// The watch of `dir` is in place: changes made from now on are
    /// reported. `polling`: by an [`AdaptivePoller`] (a network or FUSE
    /// mount, or out of inotify watches), so possibly seconds late.
    /// `seq`: from [`next_seq`], taken once the watch was in place -- a
    /// listing whose read began with a later number already saw every
    /// change the watch could have missed.
    /// `dir_id`: the watched directory's `(dev, ino)` -- a listing of a
    /// different one means the directory was replaced since.
    Ready {
        dir: PathBuf,
        polling: bool,
        seq: u64,
        dir_id: Option<(u64, u64)>,
    },
    /// `dir` could not be watched.
    Failed { dir: PathBuf, failure: ListFailure },
}

/// One panel's watch -- see the module doc. Cheap to clone; every tab of
/// the panel holds one, and only the visible tab points it.
#[derive(Clone)]
pub(crate) struct PanelWatch {
    inner: Arc<Inner>,
}

struct Inner {
    tx: UnboundedSender<LiveEvent>,
    /// What the panel wants watched, and whether a setup job is running.
    desired: Mutex<Desired>,
    /// The directory the watcher currently reports for, read by its sink.
    /// `None` while being re-pointed.
    target: Arc<Mutex<Option<PathBuf>>>,
    /// Touched only by the (single) setup job.
    backend: Mutex<Backend>,
}

#[derive(Default)]
struct Desired {
    dir: Option<PathBuf>,
    /// Bumped on every [`PanelWatch::point_at`], so asking for the same
    /// directory again (a tab shown again) still reports `Ready`.
    request: u64,
    setup_running: bool,
}

#[derive(Default)]
struct Backend {
    watcher: Option<DirWatcher>,
    poller: Option<(PathBuf, AdaptivePoller)>,
}

impl PanelWatch {
    /// A watch of nothing yet, and the receiving end of its events.
    pub(crate) fn new() -> (Self, UnboundedReceiver<LiveEvent>) {
        let (tx, rx) = unbounded_channel();
        let watch = PanelWatch {
            inner: Arc::new(Inner {
                tx,
                desired: Mutex::new(Desired::default()),
                target: Arc::new(Mutex::new(None)),
                backend: Mutex::new(Backend::default()),
            }),
        };
        (watch, rx)
    }

    /// Watch `dir` from now on (`None`: nothing). Never blocks: the work
    /// runs on `runtime`'s blocking pool, one job per panel at a time --
    /// a request made while one runs is picked up by that job when it is
    /// done, so a hung mount (a hard NFS mount whose server is gone can
    /// block `statfs` or `inotify_add_watch` indefinitely) ties up one
    /// blocking thread per panel, never one per navigation.
    pub(crate) fn point_at(&self, dir: Option<PathBuf>, runtime: &tokio::runtime::Handle) {
        let mut desired = lock(&self.inner.desired);
        desired.dir = dir;
        desired.request += 1;
        if desired.setup_running {
            return;
        }
        desired.setup_running = true;
        drop(desired);
        let inner = Arc::clone(&self.inner);
        runtime.spawn_blocking(move || setup_loop(&inner));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The setup job: applies the latest request until no newer one came in
/// meanwhile.
fn setup_loop(inner: &Arc<Inner>) {
    loop {
        let (dir, request) = {
            let desired = lock(&inner.desired);
            (desired.dir.clone(), desired.request)
        };
        // A panic in one setup must not leave `setup_running` set, which
        // would stop the panel's watch from ever being pointed again.
        let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            apply(inner, dir.clone());
        }));
        if applied.is_err() {
            tracing::error!(
                target: "duet_ui::live_refresh",
                "setting up the directory watch panicked; live refresh is off for this directory"
            );
            if let Some(dir) = dir {
                let _ = inner.tx.send(LiveEvent::Failed {
                    dir,
                    failure: ListFailure::Other,
                });
            }
        }
        let mut desired = lock(&inner.desired);
        if desired.request == request {
            desired.setup_running = false;
            return;
        }
    }
}

/// Points the watcher (and the poller) at `dir`.
fn apply(inner: &Arc<Inner>, dir: Option<PathBuf>) {
    *lock(&inner.target) = None;
    let mut backend = lock(&inner.backend);
    let Some(dir) = dir else {
        if let Some(watcher) = &mut backend.watcher {
            let _ = watcher.set_path(None, RecursiveMode::NonRecursive);
        }
        backend.poller = None;
        return;
    };
    let fail = |failure| {
        let _ = inner.tx.send(LiveEvent::Failed {
            dir: dir.clone(),
            failure,
        });
    };
    let remote = match duet_vfs::local::changes_may_bypass_inotify(&dir) {
        Ok(remote) => remote,
        Err(err) => {
            tracing::debug!(
                target: "duet_ui::live_refresh",
                "not watching {}: {err}",
                dir.display()
            );
            if let Some(watcher) = &mut backend.watcher {
                let _ = watcher.set_path(None, RecursiveMode::NonRecursive);
            }
            backend.poller = None;
            fail(ListFailure::of_io(&err));
            return;
        }
    };
    if backend.watcher.is_none() {
        let tx = inner.tx.clone();
        let target = Arc::clone(&inner.target);
        match DirWatcher::with_sink(move |update| forward(&tx, &target, update)) {
            Ok(watcher) => backend.watcher = Some(watcher),
            Err(err) => log_watch_error(&dir, &err),
        }
    }
    let mut inotify = false;
    if let Some(watcher) = &mut backend.watcher {
        match watcher.set_path(Some(&dir), RecursiveMode::NonRecursive) {
            Ok(()) => inotify = true,
            Err(err) => {
                if watch_limit(&err).is_some() {
                    log_watch_error(&dir, &err);
                } else {
                    tracing::debug!(
                        target: "duet_ui::live_refresh",
                        "not watching {}: {err}",
                        dir.display()
                    );
                    backend.poller = None;
                    fail(watch_error_kind(&err).map_or(ListFailure::Other, ListFailure::of_kind));
                    return;
                }
            }
        }
    }
    if !inotify || remote {
        let same = backend.poller.as_ref().is_some_and(|(at, _)| *at == dir);
        if !same {
            let tx = inner.tx.clone();
            let poll_dir = dir.clone();
            // `Caps::empty()`: this poller exists because the mount cannot
            // be trusted to push changes, whatever `LocalFs` reports.
            let poller = AdaptivePoller::with_sink(
                Arc::new(LocalDirPoller::new(dir.clone(), Caps::empty())),
                PollConfig::default(),
                move |update| {
                    tx.send(LiveEvent::Changed {
                        dir: poll_dir.clone(),
                        update,
                    })
                    .is_ok()
                },
            );
            match poller {
                Ok(poller) => backend.poller = Some((dir.clone(), poller)),
                Err(err) => {
                    tracing::warn!(
                        target: "duet_ui::live_refresh",
                        "cannot start polling {}: {err}",
                        dir.display()
                    );
                    backend.poller = None;
                    if !inotify {
                        fail(ListFailure::Other);
                        return;
                    }
                }
            }
        }
    } else {
        backend.poller = None;
    }
    let polling = backend.poller.is_some();
    drop(backend);
    *lock(&inner.target) = Some(dir.clone());
    tracing::debug!(
        target: "duet_ui::live_refresh",
        inotify,
        polling,
        "watching {}",
        dir.display()
    );
    let dir_id = {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(&dir).ok().map(|m| (m.dev(), m.ino()))
    };
    let _ = inner.tx.send(LiveEvent::Ready {
        dir,
        polling,
        seq: next_seq(),
        dir_id,
    });
}

/// The inotify watcher's sink: labels an update with the directory being
/// watched, dropping paths outside it (updates of the previous directory
/// still coalescing when the watcher was re-pointed).
fn forward(
    tx: &UnboundedSender<LiveEvent>,
    target: &Mutex<Option<PathBuf>>,
    update: WatchUpdate,
) -> bool {
    let Some(dir) = lock(target).clone() else {
        return !tx.is_closed();
    };
    let update = match update {
        WatchUpdate::RescanNeeded => WatchUpdate::RescanNeeded,
        WatchUpdate::Changed(paths) => {
            let paths: Vec<PathBuf> = paths
                .into_iter()
                .filter(|path| path == &dir || path.parent() == Some(dir.as_path()))
                .collect();
            if paths.is_empty() {
                return !tx.is_closed();
            }
            WatchUpdate::Changed(paths)
        }
    };
    tx.send(LiveEvent::Changed { dir, update }).is_ok()
}

/// Logs running out of an inotify limit once per session (later ones at
/// debug level); anything else at debug level.
fn log_watch_error(dir: &Path, err: &duet_index::WatchError) {
    let Some(limit) = watch_limit(err) else {
        tracing::debug!(
            target: "duet_ui::live_refresh",
            "cannot watch {}: {err}",
            dir.display()
        );
        return;
    };
    if WATCH_LIMIT_LOGGED.swap(true, Ordering::Relaxed) {
        tracing::debug!(
            target: "duet_ui::live_refresh",
            "polling {}: {err}",
            dir.display()
        );
        return;
    }
    let what = match limit {
        WatchLimit::Watches => {
            "out of inotify watches; raising fs.inotify.max_user_watches restores immediate updates"
        }
        WatchLimit::Instances => {
            "out of inotify instances; raising fs.inotify.max_user_instances restores immediate \
             updates"
        }
        WatchLimit::OpenFiles => {
            "Duet is at its open-file limit (RLIMIT_NOFILE); raising it (ulimit -n) restores \
             immediate updates"
        }
    };
    tracing::warn!(
        target: "duet_ui::live_refresh",
        "{what}. Panels poll for changes instead ({err})"
    );
}

/// An order-independent summary of a listing: the name, kind, size and
/// modification time of every entry. Equal fingerprints mean the panel
/// shows what is on disk (up to hash collisions, and to a change that
/// kept both size and modification time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ListingFingerprint(u64);

impl ListingFingerprint {
    pub(crate) fn of(entries: &[DirEntry]) -> Self {
        let mut acc = entries.len() as u64;
        for entry in entries {
            let mut h = DefaultHasher::new();
            entry.name.hash(&mut h);
            (entry.metadata.kind == EntryKind::Directory).hash(&mut h);
            entry.metadata.size.hash(&mut h);
            entry
                .metadata
                .modified
                .map(|t| (t.secs, t.nanos))
                .hash(&mut h);
            // Another file under the same name, too.
            entry
                .metadata
                .identity()
                .map(|file| file.key())
                .hash(&mut h);
            // XOR-fold: `read_dir` order does not matter.
            acc ^= h.finish();
        }
        ListingFingerprint(acc)
    }
}

/// What to do after a change signal or a timer: see [`RefreshThrottle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThrottleStep {
    /// Nothing to do (nothing changed, or a timer is already set).
    Idle,
    /// Reread now.
    Refresh,
    /// Call [`RefreshThrottle::fired`] at this time.
    WaitUntil(Instant),
}

/// Rate-limits live rereads: the first change after a quiet spell is
/// reread at once, later ones at most once per interval, and the last
/// change of a burst is always reread (trailing edge) -- so a burst of a
/// thousand creates costs a handful of rereads and still ends showing all
/// thousand files. While the panel is `blocked` (a quick search, a listing
/// already loading) the reread waits one interval and asks again.
///
/// Times come from the caller (GPUI's executor clock), so tests drive it
/// with a fake clock.
#[derive(Debug)]
pub(crate) struct RefreshThrottle {
    interval: Duration,
    #[cfg(test)]
    longest: Duration,
    last: Option<Instant>,
    dirty: bool,
    scheduled: bool,
}

impl Default for RefreshThrottle {
    fn default() -> Self {
        RefreshThrottle {
            interval: MIN_REFRESH_INTERVAL,
            #[cfg(test)]
            longest: Duration::ZERO,
            last: None,
            dirty: false,
            scheduled: false,
        }
    }
}

impl RefreshThrottle {
    /// Something changed.
    pub(crate) fn signal(&mut self, now: Instant, blocked: bool) -> ThrottleStep {
        self.dirty = true;
        if self.scheduled {
            return ThrottleStep::Idle;
        }
        self.next(now, blocked)
    }

    /// The time a [`ThrottleStep::WaitUntil`] named has come.
    pub(crate) fn fired(&mut self, now: Instant, blocked: bool) -> ThrottleStep {
        self.scheduled = false;
        self.next(now, blocked)
    }

    /// Forgets pending changes: the panel is about to show a fresh
    /// listing anyway (navigation, an explicit reread). A timer already
    /// set still fires, and finds nothing to do.
    pub(crate) fn clear(&mut self) {
        self.dirty = false;
    }

    /// Whether a change is waiting for a reread.
    #[cfg(test)]
    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// The last reread cost `cost` on the UI thread: the interval becomes
    /// [`COST_FACTOR`] times that, within
    /// [`MIN_REFRESH_INTERVAL`]..=[`MAX_REFRESH_INTERVAL`].
    pub(crate) fn record_cost(&mut self, cost: Duration) {
        self.interval = cost
            .saturating_mul(COST_FACTOR)
            .clamp(MIN_REFRESH_INTERVAL, MAX_REFRESH_INTERVAL);
    }

    /// The last look at an archive took `elapsed` off the UI thread:
    /// reopening one that is being written costs its whole index each time.
    /// As [`Self::record_cost`], up to [`MAX_ARCHIVE_INTERVAL`].
    pub(crate) fn record_archive(&mut self, elapsed: Duration) {
        self.interval = elapsed
            .saturating_mul(COST_FACTOR)
            .clamp(MIN_REFRESH_INTERVAL, MAX_ARCHIVE_INTERVAL);
        #[cfg(test)]
        {
            self.longest = self.longest.max(self.interval);
        }
    }

    /// The longest interval an archive has asked for so far: the next look,
    /// at one that is not being written any more, is quick again.
    #[cfg(test)]
    pub(crate) fn longest(&self) -> Duration {
        self.longest
    }

    /// Another place is shown: what the last one cost says nothing.
    pub(crate) fn forget_cost(&mut self) {
        self.interval = MIN_REFRESH_INTERVAL;
    }

    #[cfg(test)]
    pub(crate) fn interval(&self) -> Duration {
        self.interval
    }

    fn next(&mut self, now: Instant, blocked: bool) -> ThrottleStep {
        if !self.dirty {
            return ThrottleStep::Idle;
        }
        let due = self.last.map_or(now, |last| last + self.interval);
        if blocked || now < due {
            self.scheduled = true;
            return ThrottleStep::WaitUntil(if blocked {
                due.max(now + self.interval)
            } else {
                due
            });
        }
        self.dirty = false;
        self.last = Some(now);
        ThrottleStep::Refresh
    }
}

/// The entries of the watched directory that changed since the last
/// reread, by name -- so the reread drops the computed sizes of exactly
/// those directories. `None` from [`Self::take`] means "unknown" (an
/// inotify overflow, a poll, more than [`MAX_TRACKED_NAMES`] names): the
/// reread then judges by modification time alone.
#[derive(Debug, Default)]
pub(crate) struct PendingChanges {
    names: HashSet<String>,
    unknown: bool,
}

impl PendingChanges {
    /// Folds in one update from a watch of `dir`.
    pub(crate) fn add(&mut self, dir: &Path, update: WatchUpdate) {
        match update {
            WatchUpdate::RescanNeeded => self.mark_unknown(),
            WatchUpdate::Changed(paths) => {
                if self.unknown {
                    return;
                }
                for path in paths {
                    // The directory itself (its own attributes) or, in a
                    // non-recursive watch, nothing deeper: only direct
                    // children name an entry of the listing.
                    if path.parent() != Some(dir) {
                        continue;
                    }
                    if let Some(name) = path.file_name() {
                        self.names.insert(crate::entry_key::os_key(name));
                    }
                }
                if self.names.len() > MAX_TRACKED_NAMES {
                    self.mark_unknown();
                }
            }
        }
    }

    /// The changes so far, leaving this empty.
    pub(crate) fn take(&mut self) -> Option<HashSet<String>> {
        let names = std::mem::take(&mut self.names);
        let unknown = std::mem::replace(&mut self.unknown, false);
        (!unknown).then_some(names)
    }

    pub(crate) fn clear(&mut self) {
        self.names.clear();
        self.unknown = false;
    }

    fn mark_unknown(&mut self) {
        self.unknown = true;
        self.names.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn the_first_change_rereads_at_once() {
        let t0 = Instant::now();
        let mut throttle = RefreshThrottle::default();
        assert_eq!(throttle.signal(t0, false), ThrottleStep::Refresh);
        assert!(!throttle.is_dirty());
    }

    /// A burst of changes signalled every millisecond for two seconds
    /// costs one reread per interval, and the last change is followed by
    /// one (trailing edge).
    #[test]
    fn a_burst_rereads_once_per_interval_and_after_the_last_change() {
        let t0 = Instant::now();
        let mut throttle = RefreshThrottle::default();
        let mut rereads = Vec::new();
        let mut timer: Option<Instant> = None;
        for i in 0..=2000u64 {
            let now = t0 + ms(i);
            if let Some(at) = timer
                && now >= at
            {
                timer = None;
                match throttle.fired(now, false) {
                    ThrottleStep::Refresh => rereads.push(now),
                    ThrottleStep::WaitUntil(at) => timer = Some(at),
                    ThrottleStep::Idle => {}
                }
            }
            match throttle.signal(now, false) {
                ThrottleStep::Refresh => rereads.push(now),
                ThrottleStep::WaitUntil(at) => timer = Some(at),
                ThrottleStep::Idle => {}
            }
        }
        // The burst ends at t0+2000 ms; the trailing reread comes due.
        let at = timer.expect("the last change leaves a timer set");
        assert_eq!(throttle.fired(at, false), ThrottleStep::Refresh);
        rereads.push(at);
        assert!(
            rereads.len() <= 6,
            "2 s of churn at a 500 ms interval: {rereads:?}"
        );
        for pair in rereads.windows(2) {
            assert!(pair[1] - pair[0] >= MIN_REFRESH_INTERVAL, "{rereads:?}");
        }
        assert!(*rereads.last().unwrap() >= t0 + ms(2000));
        assert!(!throttle.is_dirty());
    }

    #[test]
    fn a_blocked_panel_waits_and_rereads_once_unblocked() {
        let t0 = Instant::now();
        let mut throttle = RefreshThrottle::default();
        let ThrottleStep::WaitUntil(at) = throttle.signal(t0, true) else {
            panic!("a blocked panel does not reread");
        };
        assert!(at >= t0 + MIN_REFRESH_INTERVAL);
        assert_eq!(throttle.signal(t0 + ms(10), true), ThrottleStep::Idle);
        let ThrottleStep::WaitUntil(again) = throttle.fired(at, true) else {
            panic!("still blocked");
        };
        assert_eq!(throttle.fired(again, false), ThrottleStep::Refresh);
    }

    #[test]
    fn a_cleared_change_is_not_reread() {
        let t0 = Instant::now();
        let mut throttle = RefreshThrottle::default();
        assert_eq!(throttle.signal(t0, false), ThrottleStep::Refresh);
        let ThrottleStep::WaitUntil(at) = throttle.signal(t0 + ms(1), false) else {
            panic!("within the interval");
        };
        throttle.clear();
        assert_eq!(throttle.fired(at, false), ThrottleStep::Idle);
    }

    #[test]
    fn an_expensive_reread_lengthens_the_interval_within_bounds() {
        let t0 = Instant::now();
        let mut throttle = RefreshThrottle::default();
        throttle.record_cost(ms(200));
        assert_eq!(throttle.signal(t0, false), ThrottleStep::Refresh);
        assert_eq!(
            throttle.signal(t0 + ms(1), false),
            ThrottleStep::WaitUntil(t0 + ms(1600))
        );
        throttle.record_cost(Duration::from_secs(10));
        assert_eq!(throttle.interval, MAX_REFRESH_INTERVAL);
        // An archive may take longer to be read again than a folder.
        throttle.record_archive(Duration::from_secs(1));
        assert_eq!(throttle.interval(), Duration::from_secs(8));
        throttle.record_archive(Duration::from_secs(100));
        assert_eq!(throttle.interval(), MAX_ARCHIVE_INTERVAL);
        throttle.record_cost(ms(1));
        assert_eq!(throttle.interval, MIN_REFRESH_INTERVAL);
    }

    #[test]
    fn pending_changes_keep_direct_children_by_name() {
        let dir = Path::new("/d");
        let mut changes = PendingChanges::default();
        changes.add(
            dir,
            WatchUpdate::Changed(vec![
                PathBuf::from("/d/a"),
                PathBuf::from("/d/sub/deep"),
                PathBuf::from("/d"),
                PathBuf::from("/elsewhere/b"),
            ]),
        );
        changes.add(dir, WatchUpdate::Changed(vec![PathBuf::from("/d/c")]));
        let names = changes.take().expect("known names");
        let mut names: Vec<_> = names.into_iter().collect();
        names.sort();
        assert_eq!(names, ["a", "c"]);
        assert_eq!(changes.take(), Some(HashSet::new()), "take empties it");
    }

    #[test]
    fn a_rescan_or_too_many_names_is_unknown() {
        let dir = Path::new("/d");
        let mut changes = PendingChanges::default();
        changes.add(dir, WatchUpdate::Changed(vec![PathBuf::from("/d/a")]));
        changes.add(dir, WatchUpdate::RescanNeeded);
        assert_eq!(changes.take(), None);

        let many = (0..=MAX_TRACKED_NAMES)
            .map(|i| PathBuf::from(format!("/d/f{i}")))
            .collect();
        changes.add(dir, WatchUpdate::Changed(many));
        assert_eq!(changes.take(), None);
        assert_eq!(changes.take(), Some(HashSet::new()));
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    fn next_event(rx: &mut UnboundedReceiver<LiveEvent>) -> LiveEvent {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(event) = rx.try_recv() {
                return event;
            }
            assert!(Instant::now() < deadline, "no event within 60 s");
            std::thread::sleep(ms(10));
        }
    }

    /// A panel's watch, pointed at one directory and then another: each
    /// pointing reports `Ready`, changes are reported for the directory
    /// watched now, and pointing at nothing stops them.
    #[test]
    fn a_panel_watch_follows_point_at() {
        let rt = runtime();
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        let (watch, mut rx) = PanelWatch::new();

        watch.point_at(Some(one.path().to_path_buf()), rt.handle());
        let LiveEvent::Ready { dir, polling, .. } = next_event(&mut rx) else {
            panic!("expected Ready");
        };
        assert_eq!((dir.as_path(), polling), (one.path(), false));
        std::fs::write(one.path().join("a"), b"x").unwrap();
        let LiveEvent::Changed { dir, .. } = next_event(&mut rx) else {
            panic!("expected Changed");
        };
        assert_eq!(dir, one.path());

        watch.point_at(Some(two.path().to_path_buf()), rt.handle());
        loop {
            if let LiveEvent::Ready { dir, .. } = next_event(&mut rx) {
                assert_eq!(dir, two.path());
                break;
            }
        }
        std::fs::write(two.path().join("b"), b"x").unwrap();
        loop {
            if let LiveEvent::Changed { dir, .. } = next_event(&mut rx) {
                assert_eq!(dir, two.path());
                break;
            }
        }
        // Pointed at the same directory again: `Ready` again.
        watch.point_at(Some(two.path().to_path_buf()), rt.handle());
        loop {
            if let LiveEvent::Ready { dir, .. } = next_event(&mut rx) {
                assert_eq!(dir, two.path());
                break;
            }
        }
    }

    /// A directory that does not exist is reported as gone.
    #[test]
    fn pointing_at_a_missing_directory_reports_it_gone() {
        let rt = runtime();
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let (watch, mut rx) = PanelWatch::new();
        watch.point_at(Some(missing.clone()), rt.handle());
        let LiveEvent::Failed { dir, failure } = next_event(&mut rx) else {
            panic!("expected Failed");
        };
        assert_eq!((dir, failure), (missing, ListFailure::Gone));
    }

    /// What a listing's error says to the panel: an I/O error or a server
    /// that stops answering is neither a folder gone nor one denied (the
    /// panel keeps its rows, marked out of date).
    #[test]
    fn listing_errors_are_classified_by_errno() {
        use duet_types::ErrorKind;
        use duet_types::errno::{EACCES, ECONNRESET, EIO, ENOENT, ENOTDIR, EPERM, ETIMEDOUT};
        let of = |errno| {
            let vfs = ListFailure::of_vfs(ErrorKind::from_errno(errno));
            let io = ListFailure::of_io(&std::io::Error::from_raw_os_error(errno));
            assert_eq!(vfs, io, "errno {errno}");
            vfs
        };
        assert_eq!(of(ENOENT), ListFailure::Gone);
        assert_eq!(of(ENOTDIR), ListFailure::Gone);
        assert_eq!(of(EACCES), ListFailure::Denied);
        assert_eq!(of(EPERM), ListFailure::Denied);
        for errno in [EIO, ETIMEDOUT, ECONNRESET] {
            assert_eq!(of(errno), ListFailure::Other, "errno {errno}");
        }
    }

    #[test]
    fn a_listing_fingerprint_ignores_order_and_sees_a_size_change() {
        use duet_types::Metadata;
        let entry = |name: &str, size| {
            let mut metadata = Metadata::minimal(EntryKind::File);
            metadata.size = size;
            DirEntry::new(name, metadata)
        };
        let a = [entry("a", 1), entry("b", 2)];
        let b = [entry("b", 2), entry("a", 1)];
        let c = [entry("a", 1), entry("b", 3)];
        assert_eq!(ListingFingerprint::of(&a), ListingFingerprint::of(&b));
        assert_ne!(ListingFingerprint::of(&a), ListingFingerprint::of(&c));
        assert_ne!(ListingFingerprint::of(&a), ListingFingerprint::of(&a[..1]));
    }
}
