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
//! the batch with one load, all sets and one atomic save. A missing file is
//! created; any other load or write error leaves the file untouched, keeps
//! the batch pending (a later patch, after the user fixes the file, writes
//! it all) and reports the error once per failure streak.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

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
    /// thread with the first error of each failure streak (a success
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
}

fn run(path: &Path, rx: &mpsc::Receiver<Message>, on_error: &dyn Fn(&ConfigError)) {
    // Latest value per key, carried over while saving fails.
    let mut pending: BTreeMap<Vec<String>, Value> = BTreeMap::new();
    let mut failing = false;
    while let Ok(first) = rx.recv() {
        let mut flushes = Vec::new();
        let mut take = |message: Message, pending: &mut BTreeMap<Vec<String>, Value>| match message
        {
            Message::Patch(patch) => {
                pending.insert(patch.key_path, patch.value);
            }
            Message::Flush(done) => flushes.push(done),
        };
        take(first, &mut pending);
        while let Ok(message) = rx.try_recv() {
            take(message, &mut pending);
        }
        if !pending.is_empty() {
            match apply(path, &pending) {
                Ok(()) => {
                    pending.clear();
                    failing = false;
                }
                Err(err) => {
                    tracing::warn!(
                        target: "duet_config::writer",
                        "settings not saved, {} change(s) kept for the next try: {err}",
                        pending.len()
                    );
                    if !failing {
                        on_error(&err);
                    }
                    failing = true;
                }
            }
        }
        for done in flushes {
            let _ = done.send(());
        }
    }
}

/// One load, every set, one atomic save. Only a missing file starts from
/// an empty document; any other load error is returned untouched.
fn apply(path: &Path, patches: &BTreeMap<Vec<String>, Value>) -> Result<()> {
    let mut file = match settings::load(path) {
        Ok(file) => file,
        Err(ConfigError::Read { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            SettingsFile::from_str(
                path,
                "schema_version = 1\n",
                &MigrationRegistry::settings(),
                SETTINGS_SCHEMA_VERSION,
            )?
        }
        Err(err) => return Err(err),
    };
    for (key_path, value) in patches {
        let key: Vec<&str> = key_path.iter().map(String::as_str).collect();
        file.try_set(&key, value.clone())?;
    }
    file.save()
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
    /// the error is reported once; once the file is fixed the kept
    /// changes are written into it.
    #[test]
    fn a_malformed_file_is_never_overwritten() {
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

        std::fs::write(&path, "schema_version = 1\n[panels]\nshow_hidden = true\n").unwrap();
        writer.send(SettingsPatch::new(&["panels", "splitter_ratio"], 0.35));
        writer.flush();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("show_hidden = true"), "{text}");
        assert!(text.contains("splitter_ratio = 0.35"), "{text}");
        assert!(text.contains("orientation = \"stacked\""), "{text}");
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
