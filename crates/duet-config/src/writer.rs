// SPDX-License-Identifier: MIT
//! [`SettingsWriter`]: the one place the running app writes `settings.toml`.
//!
//! The UI changes a few keys of `settings.toml` while it runs (the splitter
//! ratio, the panel orientation, column layouts). Each change used to load
//! the file, set one key and save it from its own background task, which
//! had two faults:
//!
//! - two saves running at once each read the file before the other wrote
//!   it, so one change was lost;
//! - any load error -- including a typo in a hand-edited file -- fell back
//!   to a fresh `schema_version = 1` document, so the next resize replaced
//!   the user's whole `settings.toml` with one key.
//!
//! The writer is one worker thread fed by a channel of [`SettingsPatch`]es.
//! It drains everything queued, keeps the latest value per key, and applies
//! the batch with one load, the sets and one atomic save:
//!
//! - a missing file is created;
//! - a file that cannot be read or parsed, or that a newer Duet wrote
//!   (`schema_version` above [`SETTINGS_SCHEMA_VERSION`]), is left exactly
//!   as it is and the batch is **dropped**, not kept: the UI holds the
//!   current values and sends them again with the next change, while a
//!   kept batch would later overwrite whatever the user wrote while fixing
//!   the file;
//! - each key is set on its own, so one key that cannot be written (its
//!   parent is not a table, or it is itself a table in the file) is
//!   dropped and reported without holding back the others.
//!
//! An error is reported once per failure streak (a clean batch ends it).
//! Another process editing the file between the load and the save can
//! still lose its change (`known_issues.md`).
//!
//! [`SerialWriter`] is the same idea for files the app rewrites whole
//! (`hotlist.toml`, `session.json`): one worker that runs the latest job
//! per key, one after another, so an older save never lands after a newer
//! one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use toml_edit::Value;

use crate::error::{ConfigError, Result};
use crate::migrate::MigrationRegistry;
use crate::settings::{self, SETTINGS_SCHEMA_VERSION, SettingsFile};

/// One key of `settings.toml` and the value to write there.
#[derive(Debug, Clone)]
pub struct SettingsPatch {
    key_path: Vec<String>,
    value: Value,
}

impl SettingsPatch {
    /// `key_path` is the dotted path split into segments, e.g.
    /// `&["panels", "splitter_ratio"]`; it must not be empty.
    pub fn new(key_path: &[&str], value: impl Into<Value>) -> Self {
        assert!(!key_path.is_empty(), "a settings key path is never empty");
        Self {
            key_path: key_path.iter().map(|s| (*s).to_string()).collect(),
            value: value.into(),
        }
    }

    /// The key path, as given to [`Self::new`].
    pub fn key_path(&self) -> &[String] {
        &self.key_path
    }
}

enum Message {
    Patch(SettingsPatch),
    /// Answered once every message queued before it has been applied (or
    /// has failed). For tests and shutdown; never sent from a UI thread.
    Flush(mpsc::Sender<()>),
}

/// Handle to the worker; cheap to clone. The worker exits when every
/// handle is dropped, after applying what was queued.
#[derive(Clone)]
pub struct SettingsWriter {
    tx: mpsc::Sender<Message>,
}

impl SettingsWriter {
    /// Starts the worker for `path`. `on_error` is called on the worker
    /// thread with the first error of each failure streak (a clean batch
    /// ends the streak), so the caller can surface it once.
    pub fn spawn(
        path: PathBuf,
        on_error: impl Fn(&ConfigError) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("duet-settings-writer".into())
            .spawn(move || run(&path, &rx, &on_error))?;
        Ok(Self { tx })
    }

    /// Queues `patch`. Never blocks and never does I/O on the caller's
    /// thread; a send after the worker died is dropped (and logged).
    pub fn send(&self, patch: SettingsPatch) {
        if self.tx.send(Message::Patch(patch)).is_err() {
            tracing::warn!(target: "duet_config::writer", "settings writer is gone; change not saved");
        }
    }

    /// Blocks until everything queued before this call has been applied
    /// or has failed. Not for a UI thread.
    pub fn flush(&self) {
        let (done_tx, done_rx) = mpsc::channel();
        if self.tx.send(Message::Flush(done_tx)).is_ok() {
            let _ = done_rx.recv();
        }
    }

    /// [`Self::flush`], waiting at most `timeout`; `false` if the queue
    /// was not written in time. For quitting: bounded, so a stuck disk
    /// cannot hang the exit.
    pub fn flush_timeout(&self, timeout: Duration) -> bool {
        let (done_tx, done_rx) = mpsc::channel();
        self.tx.send(Message::Flush(done_tx)).is_ok() && done_rx.recv_timeout(timeout).is_ok()
    }
}

fn run(path: &Path, rx: &mpsc::Receiver<Message>, on_error: &dyn Fn(&ConfigError)) {
    let mut failing = false;
    while let Ok(first) = rx.recv() {
        let mut pending: BTreeMap<Vec<String>, Value> = BTreeMap::new();
        let mut flushes = Vec::new();
        let mut take = |message: Message| match message {
            Message::Patch(patch) => {
                pending.insert(patch.key_path, patch.value);
            }
            Message::Flush(done) => flushes.push(done),
        };
        take(first);
        while let Ok(message) = rx.try_recv() {
            take(message);
        }
        if !pending.is_empty() {
            let errors = apply(path, &pending);
            for err in &errors {
                tracing::warn!(
                    target: "duet_config::writer",
                    "settings change not saved (dropped; sent again with the next change): {err}"
                );
            }
            match errors.first() {
                Some(err) if !failing => {
                    on_error(err);
                    failing = true;
                }
                Some(_) => {}
                None => failing = false,
            }
        }
        for done in flushes {
            let _ = done.send(());
        }
    }
}

/// One load, each key set on its own, one atomic save of what could be
/// set. Returns the errors: a load error or a newer schema means nothing
/// was written; a per-key error means that key was left out.
fn apply(path: &Path, patches: &BTreeMap<Vec<String>, Value>) -> Vec<ConfigError> {
    let mut file = match settings::load(path) {
        Ok(file) => file,
        Err(ConfigError::Read { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            match SettingsFile::from_str(
                path,
                "schema_version = 1\n",
                &MigrationRegistry::settings(),
                SETTINGS_SCHEMA_VERSION,
            ) {
                Ok(file) => file,
                Err(err) => return vec![err],
            }
        }
        Err(err) => return vec![err],
    };
    if file.schema_version() > SETTINGS_SCHEMA_VERSION {
        return vec![ConfigError::NewerSchema {
            path: path.to_path_buf(),
            found: file.schema_version(),
            supported: SETTINGS_SCHEMA_VERSION,
        }];
    }
    let mut errors = Vec::new();
    let mut changed = false;
    for (key_path, value) in patches {
        let key: Vec<&str> = key_path.iter().map(String::as_str).collect();
        match file.try_set(&key, value.clone()) {
            Ok(()) => changed = true,
            Err(err) => errors.push(err),
        }
    }
    if changed && let Err(err) = file.save() {
        errors.insert(0, err);
    }
    errors
}

type Job = Box<dyn FnOnce() -> Result<()> + Send>;

enum SerialMessage {
    Job(String, Job),
    Flush(mpsc::Sender<()>),
}

/// One worker that runs file-writing jobs one after another, keeping
/// only the latest job queued per key -- for files the app rewrites
/// whole (`hotlist.toml`, `session.json`), where the newest content is
/// the only one worth writing and an older save must never land after a
/// newer one. Errors are logged and passed to `on_error` once per key
/// per failure streak.
#[derive(Clone)]
pub struct SerialWriter {
    tx: mpsc::Sender<SerialMessage>,
}

impl SerialWriter {
    /// Starts the worker, named `name` for diagnostics.
    pub fn spawn(
        name: &str,
        on_error: impl Fn(&str, &ConfigError) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<SerialMessage>();
        std::thread::Builder::new()
            .name(format!("duet-{name}-writer"))
            .spawn(move || {
                let mut failing: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                while let Ok(first) = rx.recv() {
                    let mut jobs: BTreeMap<String, Job> = BTreeMap::new();
                    let mut flushes = Vec::new();
                    let mut take = |message: SerialMessage| match message {
                        SerialMessage::Job(key, job) => {
                            jobs.insert(key, job);
                        }
                        SerialMessage::Flush(done) => flushes.push(done),
                    };
                    take(first);
                    while let Ok(message) = rx.try_recv() {
                        take(message);
                    }
                    for (key, job) in jobs {
                        match job() {
                            Ok(()) => {
                                failing.remove(&key);
                            }
                            Err(err) => {
                                tracing::warn!(
                                    target: "duet_config::writer",
                                    "{key} not saved: {err}"
                                );
                                if failing.insert(key.clone()) {
                                    on_error(&key, &err);
                                }
                            }
                        }
                    }
                    for done in flushes {
                        let _ = done.send(());
                    }
                }
            })?;
        Ok(Self { tx })
    }

    /// Queues `job` under `key`, replacing a job for the same key that
    /// has not started yet.
    pub fn send(&self, key: &str, job: impl FnOnce() -> Result<()> + Send + 'static) {
        if self
            .tx
            .send(SerialMessage::Job(key.to_string(), Box::new(job)))
            .is_err()
        {
            tracing::warn!(target: "duet_config::writer", "{key} writer is gone; not saved");
        }
    }

    /// Waits at most `timeout` for everything queued before this call;
    /// `false` if it was not done in time.
    pub fn flush_timeout(&self, timeout: Duration) -> bool {
        let (done_tx, done_rx) = mpsc::channel();
        self.tx.send(SerialMessage::Flush(done_tx)).is_ok() && done_rx.recv_timeout(timeout).is_ok()
    }
}

/// Flushes every writer in `writers` within one overall `budget`; the
/// names of those that did not finish in time come back (for a log
/// line at quit).
pub fn flush_all(
    settings: Option<&SettingsWriter>,
    serial: Option<&SerialWriter>,
    budget: Duration,
) -> Vec<&'static str> {
    let deadline = Instant::now() + budget;
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut late = Vec::new();
    if let Some(writer) = settings
        && !writer.flush_timeout(left())
    {
        late.push("settings.toml");
    }
    if let Some(writer) = serial
        && !writer.flush_timeout(left())
    {
        late.push("state files");
    }
    late
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn writer(path: &Path) -> (SettingsWriter, Arc<Mutex<Vec<String>>>) {
        let errors = Arc::new(Mutex::new(Vec::new()));
        let sink = errors.clone();
        let writer = SettingsWriter::spawn(path.to_path_buf(), move |err| {
            sink.lock().unwrap().push(err.to_string());
        })
        .unwrap();
        (writer, errors)
    }

    #[test]
    fn a_missing_file_is_created_with_every_patch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let (writer, errors) = writer(&path);
        writer.send(SettingsPatch::new(&["panels", "orientation"], "stacked"));
        writer.send(SettingsPatch::new(&["panels", "splitter_ratio"], 0.3));
        writer.flush();

        let typed = settings::load(&path).unwrap().typed().unwrap();
        assert_eq!(typed.panels.orientation, "stacked");
        assert_eq!(typed.panels.splitter_ratio, 0.3);
        assert!(errors.lock().unwrap().is_empty());
    }

    /// Two different keys written close together both survive: the old
    /// one-task-per-save code lost one of them when the saves overlapped.
    #[test]
    fn orientation_and_ratio_written_together_both_survive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(
            &path,
            "schema_version = 1\n# mine\n[panels]\nshow_hidden = true\n",
        )
        .unwrap();
        let (writer, _) = writer(&path);
        for _ in 0..20 {
            writer.send(SettingsPatch::new(&["panels", "orientation"], "stacked"));
            writer.send(SettingsPatch::new(&["panels", "splitter_ratio"], 0.4));
        }
        writer.flush();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine"), "{text}");
        assert!(text.contains("show_hidden = true"), "{text}");
        assert!(text.contains("orientation = \"stacked\""), "{text}");
        assert!(text.contains("splitter_ratio = 0.4"), "{text}");
    }

    #[test]
    fn the_latest_value_of_a_key_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let (writer, _) = writer(&path);
        for step in 0..50 {
            writer.send(SettingsPatch::new(
                &["panels", "splitter_ratio"],
                0.15 + f64::from(step) * 0.01,
            ));
        }
        writer.flush();
        let typed = settings::load(&path).unwrap().typed().unwrap();
        assert!((typed.panels.splitter_ratio - 0.64).abs() < 1e-6);
    }

    /// A file that does not parse (a hand-edit typo) is never replaced;
    /// the error is reported once; the changes made while it was broken
    /// are dropped, so fixing the file by hand is not undone by them, and
    /// the next change after the fix is written.
    #[test]
    fn a_malformed_file_is_never_overwritten_and_stale_changes_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let broken = "schema_version = 1\n[panels\nshow_hidden = true\n";
        std::fs::write(&path, broken).unwrap();
        let (writer, errors) = writer(&path);

        writer.send(SettingsPatch::new(&["panels", "splitter_ratio"], 0.3));
        writer.flush();
        writer.send(SettingsPatch::new(&["panels", "orientation"], "stacked"));
        writer.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        assert_eq!(errors.lock().unwrap().len(), 1, "reported once per streak");

        // The user fixes the file, choosing their own orientation.
        let fixed =
            "schema_version = 1\n[panels]\nshow_hidden = true\norientation = \"side_by_side\"\n";
        std::fs::write(&path, fixed).unwrap();
        writer.send(SettingsPatch::new(&["panels", "splitter_ratio"], 0.35));
        writer.flush();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("show_hidden = true"), "{text}");
        assert!(text.contains("splitter_ratio = 0.35"), "{text}");
        assert!(
            text.contains("orientation = \"side_by_side\""),
            "the change dropped while the file was broken must not undo the fix: {text}"
        );
    }

    /// One key that cannot be written (its parent is not a table) is
    /// dropped and reported; the others in the batch are still saved.
    #[test]
    fn an_unwritable_key_does_not_hold_back_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(
            &path,
            "schema_version = 1\nlayouts = 5\n[panels]\nlayouts = 7\n",
        )
        .unwrap();
        let (writer, errors) = writer(&path);
        writer.send(SettingsPatch::new(
            &["panels", "layouts", "full", "columns"],
            1,
        ));
        writer.send(SettingsPatch::new(&["panels", "orientation"], "stacked"));
        writer.flush();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("orientation = \"stacked\""), "{text}");
        assert!(text.contains("layouts = 7"), "{text}");
        assert_eq!(errors.lock().unwrap().len(), 1);
    }

    /// `panels = { ... }` (an inline table) is written into, not replaced.
    #[test]
    fn an_inline_parent_table_is_written_into() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(
            &path,
            "schema_version = 1\npanels = { show_hidden = true }\n",
        )
        .unwrap();
        let (writer, errors) = writer(&path);
        writer.send(SettingsPatch::new(&["panels", "orientation"], "stacked"));
        writer.send(SettingsPatch::new(
            &["panels", "layouts", "full", "note"],
            "nested",
        ));
        writer.flush();
        assert!(
            errors.lock().unwrap().is_empty(),
            "{:?}",
            errors.lock().unwrap()
        );
        let typed = settings::load(&path).unwrap().typed().unwrap();
        assert!(typed.panels.show_hidden);
        assert_eq!(typed.panels.orientation, "stacked");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("show_hidden = true"), "{text}");
        assert!(text.contains("note = \"nested\""), "{text}");
        assert!(
            !text.contains("[panels"),
            "the inline table stays inline: {text}"
        );
    }

    /// A key that is a table in the file is reported, never replaced.
    #[test]
    fn a_key_that_is_a_table_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let text = "schema_version = 1\n[panels.orientation]\nmine = 1\n";
        std::fs::write(&path, text).unwrap();
        let (writer, errors) = writer(&path);
        writer.send(SettingsPatch::new(&["panels", "orientation"], "stacked"));
        writer.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(errors.lock().unwrap().len(), 1);
    }

    /// A file written by a newer Duet is left alone and reported.
    #[test]
    fn a_newer_schema_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let text = "schema_version = 99\n[panels]\nshow_hidden = true\n";
        std::fs::write(&path, text).unwrap();
        let (writer, errors) = writer(&path);
        writer.send(SettingsPatch::new(&["panels", "orientation"], "stacked"));
        writer.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert!(
            errors.lock().unwrap()[0].contains("newer"),
            "{:?}",
            errors.lock().unwrap()
        );
    }

    #[test]
    fn flush_timeout_reports_a_finished_queue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let (writer, _) = writer(&path);
        writer.send(SettingsPatch::new(&["panels", "orientation"], "stacked"));
        assert!(writer.flush_timeout(Duration::from_secs(5)));
        assert!(path.exists());
    }

    /// Two keys sent interleaved, across several batches (a flush between
    /// rounds), each end with their own latest content.
    #[test]
    fn the_serial_writer_keeps_each_keys_latest_across_batches() {
        let dir = tempfile::tempdir().unwrap();
        let hotlist = dir.path().join("hotlist.toml");
        let session = dir.path().join("session.json");
        let writer = SerialWriter::spawn("test", |_: &str, _: &ConfigError| {}).unwrap();
        for round in 0..5 {
            for n in 0..10 {
                let (h, s) = (hotlist.clone(), session.clone());
                writer.send("hotlist", move || {
                    crate::io::atomic_write(&h, &format!("h{round}-{n}"))
                });
                writer.send("session", move || {
                    crate::io::atomic_write(&s, &format!("s{round}-{n}"))
                });
            }
            if round % 2 == 0 {
                assert!(writer.flush_timeout(Duration::from_secs(5)));
            }
        }
        assert!(writer.flush_timeout(Duration::from_secs(5)));
        assert_eq!(std::fs::read_to_string(&hotlist).unwrap(), "h4-9");
        assert_eq!(std::fs::read_to_string(&session).unwrap(), "s4-9");
    }

    /// The serial writer runs the latest job per key, in order.
    #[test]
    fn the_serial_writer_keeps_the_latest_job_per_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let writer = SerialWriter::spawn("test", |_: &str, _: &ConfigError| {}).unwrap();
        for n in 0..50 {
            let path = path.clone();
            writer.send("session", move || {
                crate::io::atomic_write(&path, &n.to_string())
            });
        }
        assert!(writer.flush_timeout(Duration::from_secs(5)));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "49");
    }

    /// A parent key that is not a table (`panels = 5`) fails the batch
    /// without panicking the worker or touching the file.
    #[test]
    fn a_parent_key_that_is_not_a_table_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let odd = "schema_version = 1\npanels = 5\n";
        std::fs::write(&path, odd).unwrap();
        let (writer, errors) = writer(&path);
        writer.send(SettingsPatch::new(&["panels", "splitter_ratio"], 0.3));
        writer.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), odd);
        assert_eq!(errors.lock().unwrap().len(), 1);
        // The worker is still alive.
        writer.flush();
    }
}
