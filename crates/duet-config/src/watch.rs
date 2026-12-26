// SPDX-License-Identifier: MIT
//! Hot reload: watch a config file for external changes and reload it off
//! the UI thread, per `docs/config-schema.md`'s "Hot reload" section and
//! T-3.1.6's UI-thread blocking guard.
//!
//! The watch registration, the `notify` event loop, the debounce timer, and
//! every reload's parse/migrate/deserialize all happen on one dedicated
//! background thread spawned by [`watch`]. Nothing here ever runs on the
//! thread that owns the UI. Total edit-to-callback latency budget is
//! 200 ms (T-3.3.1 AC); the ~50 ms debounce plus a parse of a config file
//! (kilobytes, not gigabytes) comfortably fits inside that.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::de::DeserializeOwned;

use crate::document::ConfigFile;
use crate::error::{ConfigError, Result};
use crate::migrate::MigrationRegistry;

/// Debounce window absorbing editor save patterns (write-then-rename,
/// multiple writes within one logical save) -- `docs/config-schema.md`
/// specifies ~50 ms.
const DEBOUNCE: Duration = Duration::from_millis(50);

/// How long the watch loop blocks on the event channel when no reload is
/// pending. Just needs to be short enough that [`ConfigWatcher::drop`]
/// doesn't stall noticeably; it does not affect reload latency.
const IDLE_POLL: Duration = Duration::from_millis(200);

/// A background handle watching one config file for external changes.
///
/// Dropping it stops the watcher thread (best-effort join). The watch stays
/// active for as long as this value is alive.
pub struct ConfigWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Watches `path` for external changes. Whenever a burst of filesystem
/// activity touching `path` settles (after the debounce window), the file
/// is reloaded off-thread and `on_change` is called with the freshly
/// deserialized value.
///
/// A parse or migration failure calls `on_error` instead and does **not**
/// call `on_change` -- per `docs/config-schema.md`, "a malformed file on
/// reload does not tear down the running config": the caller's own
/// last-known-good value (whatever it captured from the previous
/// `on_change`, or the initial load) simply stays in effect since it's
/// never told to replace it.
///
/// `path`'s *parent directory* is what's actually watched (not the file
/// inode itself), because editors commonly save via write-to-temp +
/// rename-over-target, which would silently orphan a watch on the original
/// inode. If `path` is a link, so are the folders of all it leads to: that is
/// where a file in a dotfiles repository is edited.
///
/// Nothing is ever written: what is read can be the first half of a save.
pub fn watch<T>(
    path: impl Into<PathBuf>,
    migrations: MigrationRegistry,
    target_version: u32,
    on_change: impl Fn(T) + Send + 'static,
    on_error: impl Fn(ConfigError) + Send + 'static,
) -> Result<ConfigWatcher>
where
    T: DeserializeOwned + Send + 'static,
{
    let path = path.into();
    let watch_dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let mut watcher = notify::recommended_watcher(tx).map_err(|source| ConfigError::Watch {
        path: path.clone(),
        source,
    })?;
    watcher
        .watch(&watch_dir, RecursiveMode::NonRecursive)
        .map_err(|source| ConfigError::Watch {
            path: path.clone(),
            source,
        })?;

    let names = watch_links(&path, &mut watcher);

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let thread_path = path.clone();

    let handle = std::thread::Builder::new()
        .name("duet-config-watch".into())
        .spawn(move || {
            run_loop(
                &thread_path,
                watcher,
                names,
                &migrations,
                target_version,
                &rx,
                &stop_thread,
                &on_change,
                &on_error,
            )
        })
        .map_err(ConfigError::Io)?;

    Ok(ConfigWatcher {
        stop,
        handle: Some(handle),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_loop<T: DeserializeOwned>(
    path: &Path,
    mut watcher: RecommendedWatcher,
    mut names: Vec<OsString>,
    migrations: &MigrationRegistry,
    target_version: u32,
    rx: &mpsc::Receiver<notify::Result<Event>>,
    stop: &AtomicBool,
    on_change: &(impl Fn(T) + Send + 'static),
    on_error: &(impl Fn(ConfigError) + Send + 'static),
) {
    let mut pending_deadline: Option<Instant> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let wait = match pending_deadline {
            Some(deadline) => deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1)),
            None => IDLE_POLL,
        };
        match rx.recv_timeout(wait) {
            Ok(Ok(event)) => {
                if event_touches(&event, &names) {
                    pending_deadline = Some(Instant::now() + DEBOUNCE);
                }
            }
            Ok(Err(_)) => {
                // A notify-internal error (e.g. a transient inotify
                // hiccup). Nothing actionable; keep watching.
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(deadline) = pending_deadline
                    && Instant::now() >= deadline
                {
                    pending_deadline = None;
                    // It can lead somewhere else now.
                    names = watch_links(path, &mut watcher);
                    reload(path, migrations, target_version, on_change, on_error);
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Watches the folders of what `path` leads to (its own is already), and gives
/// the names to look for there. A folder that can't be watched is left out.
fn watch_links(path: &Path, watcher: &mut RecommendedWatcher) -> Vec<OsString> {
    let all = crate::io::links_from(path);
    for folder in all.iter().skip(1).filter_map(|link| link.parent()) {
        let _ = watcher.watch(folder, RecursiveMode::NonRecursive);
    }
    let names = all.iter().filter_map(|link| link.file_name());
    names.map(OsStr::to_owned).collect()
}

fn event_touches(event: &Event, names: &[OsString]) -> bool {
    if !matches!(
        event.kind,
        EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
    ) {
        return false;
    }
    let is_one = |p: &PathBuf| names.iter().any(|name| p.file_name() == Some(name));
    event.paths.iter().any(is_one)
}

fn reload<T: DeserializeOwned>(
    path: &Path,
    migrations: &MigrationRegistry,
    target_version: u32,
    on_change: &(impl Fn(T) + Send + 'static),
    on_error: &(impl Fn(ConfigError) + Send + 'static),
) {
    let text = match crate::io::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            on_error(e);
            return;
        }
    };
    match ConfigFile::<T>::from_str(path, &text, migrations, target_version) {
        Ok(file) => match file.typed() {
            Ok(value) => on_change(value),
            Err(e) => on_error(e),
        },
        Err(e) => on_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SETTINGS_SCHEMA_VERSION, Settings};
    use std::sync::mpsc::channel;
    use std::time::Instant;

    #[test]
    fn external_edit_applies_within_200ms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(
            &path,
            "schema_version = 1\n\n[panels]\nshow_hidden = false\n",
        )
        .unwrap();

        let (tx, rx) = channel::<Settings>();
        let _watcher = watch::<Settings>(
            &path,
            MigrationRegistry::settings(),
            SETTINGS_SCHEMA_VERSION,
            move |settings| {
                let _ = tx.send(settings);
            },
            |err| panic!("unexpected reload error: {err}"),
        )
        .unwrap();

        // Give the watcher a moment to finish registering with inotify
        // before we perform the edit we're timing.
        std::thread::sleep(Duration::from_millis(50));

        let start = Instant::now();
        // Simulate an external editor save: write-to-temp + rename-over,
        // the exact pattern docs/config-schema.md calls out as what the
        // debounce must absorb.
        let tmp = dir.path().join("settings.toml.tmp");
        std::fs::write(&tmp, "schema_version = 1\n\n[panels]\nshow_hidden = true\n").unwrap();
        std::fs::rename(&tmp, &path).unwrap();

        let settings = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reload callback did not fire");
        let elapsed = start.elapsed();
        eprintln!("hot reload latency: {elapsed:?}");

        assert!(
            settings.panels.show_hidden,
            "reloaded value should reflect the external edit"
        );
        assert!(
            elapsed <= Duration::from_millis(200),
            "hot reload took {elapsed:?}, budget is 200ms"
        );
    }

    #[test]
    fn malformed_external_edit_reports_error_not_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 1\n").unwrap();

        let (change_tx, change_rx) = channel::<Settings>();
        let (err_tx, err_rx) = channel::<()>();
        let _watcher = watch::<Settings>(
            &path,
            MigrationRegistry::settings(),
            SETTINGS_SCHEMA_VERSION,
            move |settings| {
                let _ = change_tx.send(settings);
            },
            move |_err| {
                let _ = err_tx.send(());
            },
        )
        .unwrap();

        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(&path, "this is not [ valid toml").unwrap();

        err_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected an error callback for malformed TOML");
        assert!(
            change_rx.try_recv().is_err(),
            "on_change must not fire for a malformed reload"
        );
    }

    /// A watcher that sends what `panels.show_hidden` is, or `None` for a
    /// mistake.
    fn watched(path: &Path) -> (ConfigWatcher, mpsc::Receiver<Option<bool>>) {
        let (tx, rx) = channel();
        let failed = tx.clone();
        let watcher = watch::<Settings>(
            path,
            MigrationRegistry::settings(),
            SETTINGS_SCHEMA_VERSION,
            move |settings| tx.send(Some(settings.panels.show_hidden)).unwrap_or(()),
            move |_| failed.send(None).unwrap_or(()),
        );
        (watcher.unwrap(), rx)
    }

    /// Waits for a reload that gives `wanted`.
    fn wait_for(rx: &mpsc::Receiver<Option<bool>>, wanted: Option<bool>) {
        let until = Instant::now() + Duration::from_secs(5);
        while let Ok(seen) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            if seen == wanted {
                return;
            }
        }
        panic!("{wanted:?} was not seen");
    }

    /// An editor that empties the file, and takes its time to write the rest
    /// through the same handle: whatever the watcher reads in between, it is
    /// not written, and the edit is not lost.
    #[test]
    fn a_file_that_is_written_in_two_steps_is_not_written_over() {
        use std::io::Write as _;
        let new = "[panels]\nshow_hidden = true\n# my edit\n";
        for cut in [0, "[panels]\n".len()] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.toml");
            std::fs::write(&path, "schema_version = 1\n").unwrap();
            let (_watcher, rx) = watched(&path);
            let mut file = std::fs::File::create(&path).unwrap();
            file.write_all(&new.as_bytes()[..cut]).unwrap();
            wait_for(&rx, Some(false));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), new[..cut]);
            file.write_all(&new.as_bytes()[cut..]).unwrap();
            drop(file);
            wait_for(&rx, Some(true));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), new);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    /// The file is linked into the config folder and edited where it is, also
    /// after the link was changed to lead to another.
    #[test]
    fn an_edit_of_what_a_link_leads_to_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        for name in ["config", "dotfiles", "others"] {
            std::fs::create_dir(at(name)).unwrap();
        }
        let good = "schema_version = 1\n[panels]\nshow_hidden = true\n";
        std::fs::write(at("dotfiles/s.toml"), good).unwrap();
        std::fs::write(at("others/t.toml"), "schema_version = 1\n").unwrap();
        let path = at("config/settings.toml");
        std::os::unix::fs::symlink("../dotfiles/s.toml", &path).unwrap();
        let (_watcher, rx) = watched(&path);
        std::fs::write(at("dotfiles/s.toml"), "[panels\n").unwrap();
        wait_for(&rx, None);
        std::fs::write(at("dotfiles/s.toml"), good).unwrap();
        wait_for(&rx, Some(true));

        std::os::unix::fs::symlink("../others/t.toml", at("config/new")).unwrap();
        std::fs::rename(at("config/new"), &path).unwrap();
        wait_for(&rx, Some(false));
        std::fs::write(at("others/t.toml"), good).unwrap();
        wait_for(&rx, Some(true));
    }
}
