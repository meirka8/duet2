//! T-3.2.5: a panel follows changes other programs make to the directory
//! it shows ("live refresh", TC's "Automatically refresh file lists",
//! `panels.auto_refresh`).
//!
//! The pieces, all free of GPUI so they test without a window:
//!
//! - [`LiveWatch`] watches one directory on a background thread of its
//!   own -- `duet-index`'s [`DirWatcher`] (inotify, 50 ms debounce,
//!   `IN_Q_OVERFLOW` → rescan), plus its [`AdaptivePoller`] (T-3.2.6) on a
//!   network or FUSE mount, whose changes made elsewhere inotify never
//!   sees, and instead of inotify when the system is out of inotify
//!   watches. Setting up either makes syscalls, so none of it runs on the
//!   UI thread; updates come back over a channel.
//! - [`RefreshThrottle`] turns a stream of change signals into rereads: at
//!   most one per interval (500 ms, longer when rereading this listing is
//!   itself expensive), the last change always followed by one (trailing
//!   edge), and none while the panel is in a state a reread would disrupt.
//! - [`PendingChanges`] collects which entries changed between rereads, so
//!   the reread knows which computed directory sizes to drop.
//!
//! `FileTable` owns one of each for its visible tab and does the reread
//! itself (`FileTable::live_reread`): the fresh listing replaces the model
//! whole (`DirectoryModel::apply_diff`, T-3.2.7's minimal-diff path, is not
//! built), keeping the selection, the cursor, computed directory sizes and
//! the walks still computing them, by name.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use duet_index::{
    AdaptivePoller, DirWatcher, LocalDirPoller, PollConfig, RecursiveMode, WatchUpdate,
    is_watch_limit_error,
};
use duet_types::Caps;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// The shortest time between two live rereads of one panel.
pub(crate) const MIN_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// The longest: even a listing that is very slow to rebuild is refreshed
/// this often while it keeps changing.
const MAX_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// The interval is at least this many times what the last reread cost on
/// the UI thread, so a huge directory under constant churn (an extraction
/// into it) spends at most about an eighth of the UI thread on rereads.
const COST_FACTOR: u32 = 8;

/// How often the watch thread looks at its stop flag and the poller.
const WATCH_TICK: Duration = Duration::from_millis(100);

/// More changed names than this between two rereads and the set is
/// dropped for "something changed" -- see [`PendingChanges`].
const MAX_TRACKED_NAMES: usize = 4096;

/// Set once "out of inotify watches" has been logged, so a user with many
/// tabs and a low `max_user_watches` gets one warning, not one per
/// navigation.
static WATCH_LIMIT_LOGGED: AtomicBool = AtomicBool::new(false);

/// The background watch of one directory. Dropping it stops the watch
/// (within [`WATCH_TICK`]); its channel then closes.
pub(crate) struct LiveWatch {
    stop: Arc<AtomicBool>,
    /// Set once the watch (or the poller) is in place: a change made after
    /// that is reported. Only the tests wait for it.
    #[cfg_attr(not(test), allow(dead_code))]
    ready: Arc<AtomicBool>,
}

impl Drop for LiveWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl LiveWatch {
    /// Starts watching `dir` on a thread of its own and returns the
    /// receiving end of its updates. Never blocks: deciding between inotify
    /// and polling (`statfs`) and setting either up happen on that thread.
    /// If the directory cannot be watched at all (gone, unreadable) the
    /// channel just closes.
    pub(crate) fn start(dir: PathBuf) -> (Self, UnboundedReceiver<WatchUpdate>) {
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let (tx, rx) = unbounded_channel();
        let thread_stop = Arc::clone(&stop);
        let thread_ready = Arc::clone(&ready);
        let spawned = std::thread::Builder::new()
            .name("duet-ui-live-watch".into())
            .spawn(move || watch_loop(&dir, &thread_stop, &thread_ready, &tx));
        if let Err(err) = spawned {
            tracing::warn!(
                target: "duet_ui::live_refresh",
                "cannot start a thread to watch the directory: {err}"
            );
        }
        (LiveWatch { stop, ready }, rx)
    }

    /// Whether changes made from now on are reported.
    #[cfg(test)]
    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
}

/// The watch thread: sets up the watcher and/or poller for `dir` and
/// forwards their updates until `stop` is set or the receiver goes away.
fn watch_loop(
    dir: &Path,
    stop: &AtomicBool,
    ready: &AtomicBool,
    tx: &UnboundedSender<WatchUpdate>,
) {
    let remote = match duet_vfs::local::changes_may_bypass_inotify(dir) {
        Ok(remote) => remote,
        Err(err) => {
            tracing::debug!(
                target: "duet_ui::live_refresh",
                "not watching {}: {err}",
                dir.display()
            );
            return;
        }
    };
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let watcher = match DirWatcher::watch(dir, RecursiveMode::NonRecursive) {
        Ok(watcher) => Some(watcher),
        Err(err) if is_watch_limit_error(&err) => {
            if !WATCH_LIMIT_LOGGED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    target: "duet_ui::live_refresh",
                    "out of inotify watches ({err}); panels poll for changes instead. \
                     Raising fs.inotify.max_user_watches / max_user_instances restores \
                     immediate updates"
                );
            }
            None
        }
        Err(err) => {
            tracing::debug!(
                target: "duet_ui::live_refresh",
                "not watching {}: {err}",
                dir.display()
            );
            return;
        }
    };
    let poller = (watcher.is_none() || remote).then(|| {
        tracing::debug!(
            target: "duet_ui::live_refresh",
            "polling {} for changes",
            dir.display()
        );
        // `Caps::empty()`: this poller exists because the mount cannot be
        // trusted to push changes, whatever `LocalFs` reports.
        AdaptivePoller::start(
            Arc::new(LocalDirPoller::new(dir.to_path_buf(), Caps::empty())),
            PollConfig::default(),
        )
    });
    tracing::debug!(
        target: "duet_ui::live_refresh",
        inotify = watcher.is_some(),
        polling = poller.is_some(),
        "watching {}",
        dir.display()
    );
    ready.store(true, Ordering::Release);
    while !stop.load(Ordering::Relaxed) && !tx.is_closed() {
        match &watcher {
            Some(watcher) => {
                if let Some(update) = watcher.recv_timeout(WATCH_TICK)
                    && tx.send(update).is_err()
                {
                    return;
                }
            }
            None => std::thread::sleep(WATCH_TICK),
        }
        if let Some(poller) = &poller {
            while let Some(update) = poller.try_recv() {
                if tx.send(update).is_err() {
                    return;
                }
            }
        }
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
    last: Option<Instant>,
    dirty: bool,
    scheduled: bool,
}

impl Default for RefreshThrottle {
    fn default() -> Self {
        RefreshThrottle {
            interval: MIN_REFRESH_INTERVAL,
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
                        self.names.insert(name.to_string_lossy().into_owned());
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

    /// The watch thread reports a file created in the directory, and stops
    /// when the handle is dropped (its channel closes).
    #[test]
    fn a_live_watch_reports_a_change_and_stops_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (watch, mut rx) = LiveWatch::start(dir.path().to_path_buf());
        let deadline = Instant::now() + Duration::from_secs(60);
        while !watch.is_ready() {
            assert!(
                Instant::now() < deadline,
                "the watch was not set up within 60 s"
            );
            std::thread::sleep(ms(10));
        }
        std::fs::write(dir.path().join("created"), b"x").unwrap();
        let update = loop {
            if let Ok(update) = rx.try_recv() {
                break update;
            }
            assert!(Instant::now() < deadline, "no update within 60 s");
            std::thread::sleep(ms(10));
        };
        assert!(matches!(
            update,
            WatchUpdate::Changed(_) | WatchUpdate::RescanNeeded
        ));
        drop(watch);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match rx.try_recv() {
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
                _ => std::thread::sleep(ms(20)),
            }
            assert!(Instant::now() < deadline, "the watch thread did not stop");
        }
    }
}
