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
//! - a file that cannot be read or parsed, that has a value of the wrong
//!   kind (Duet runs on its own defaults then, which are not to end up in
//!   it), or that a newer Duet wrote (`schema_version` above
//!   [`SETTINGS_SCHEMA_VERSION`]), is left exactly
//!   as it is and the batch is **dropped**, not kept: the UI holds the current
//!   values and sends them again with the next change, while a
//!   kept batch would later overwrite whatever the user wrote while fixing
//!   the file;
//! - each key is set on its own, so one key that cannot be written (its
//!   parent is not a table, or it is itself a table in the file) is
//!   dropped and reported without holding back the others.
//!
//! - of a list of columns only what Duet changed is written, so that what
//!   the user did to it in the file meanwhile stays
//!   ([`SettingsPatch::instead_of`]).
//!
//! An error is reported once per failure streak (a clean batch ends it, and is
//! reported too: the file can be used again).
//! A file that changes between the load and the save is loaded again; what
//! another process writes in the moment of the save itself can still be
//! lost.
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

use crate::columns_by_hand::merged;
use crate::error::{ConfigError, Result};
use crate::migrate::MigrationRegistry;
use crate::settings::{self, SETTINGS_SCHEMA_VERSION, SettingsFile};

/// One key of `settings.toml` and the value to write there.
#[derive(Debug, Clone)]
pub struct SettingsPatch {
    key_path: Vec<String>,
    value: Value,
    was: Option<Value>,
}

impl SettingsPatch {
    /// `key_path` is the dotted path split into segments, e.g.
    /// `&["panels", "splitter_ratio"]`; it must not be empty.
    pub fn new(key_path: &[&str], value: impl Into<Value>) -> Self {
        assert!(!key_path.is_empty(), "a settings key path is never empty");
        Self {
            key_path: key_path.iter().map(|s| (*s).to_string()).collect(),
            value: value.into(),
            was: None,
        }
    }

    /// For a list of columns: the one Duet began with. What differs from it
    /// (or from the last one saved) is written; the rest is left as it is in
    /// the file by then.
    pub fn instead_of(mut self, was: impl Into<Value>) -> Self {
        self.was = Some(was.into());
        self
    }

    /// The key path, as given to [`Self::new`].
    pub fn key_path(&self) -> &[String] {
        &self.key_path
    }
}

enum Message {
    Patch(Box<SettingsPatch>),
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
    /// Starts the worker for `path`. `on_batch` is called on the worker
    /// thread with the first error of each failure streak, so the caller can
    /// surface it once, and with every clean batch, which ends the streak. And
    /// with every [`ConfigError::Kept`], which is no part of that, and every
    /// batch that is dropped because of what is in the file
    /// ([`ConfigError::is_a_broken_file`]).
    pub fn spawn(
        path: PathBuf,
        on_batch: impl Fn(Result<()>) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("duet-settings-writer".into())
            .spawn(move || run(&path, &rx, &on_batch))?;
        Ok(Self { tx })
    }

    /// Queues `patch`. Never blocks and never does I/O on the caller's
    /// thread; a send after the worker died is dropped (and logged).
    pub fn send(&self, patch: SettingsPatch) {
        if self.tx.send(Message::Patch(Box::new(patch))).is_err() {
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

fn run(path: &Path, rx: &mpsc::Receiver<Message>, on_batch: &dyn Fn(Result<()>)) {
    let mut failing = false;
    // What the file has as far as Duet knows, for the patches with a `was`.
    let mut known: BTreeMap<Vec<String>, Value> = BTreeMap::new();
    while let Ok(first) = rx.recv() {
        let mut pending: BTreeMap<Vec<String>, Value> = BTreeMap::new();
        let mut flushes = Vec::new();
        let mut take = |message: Message| match message {
            Message::Patch(patch) => {
                if let Some(was) = patch.was {
                    known.entry(patch.key_path.clone()).or_insert(was);
                }
                pending.insert(patch.key_path, patch.value);
            }
            Message::Flush(done) => flushes.push(done),
        };
        take(first);
        while let Ok(message) = rx.try_recv() {
            take(message);
        }
        if !pending.is_empty() {
            let errors = apply(path, &pending, &mut known);
            for err in &errors {
                tracing::warn!(
                    target: "duet_config::writer",
                    "settings change not saved (dropped; sent again with the next change): {err}"
                );
            }
            tell(errors, &mut failing, on_batch);
        }
        for done in flushes {
            let _ = done.send(());
        }
    }
}

/// Tells `on_batch` how a batch went ([`SettingsWriter::spawn`]).
fn tell(errors: Vec<ConfigError>, failing: &mut bool, on_batch: &dyn Fn(Result<()>)) {
    // Of each file that was left the user has to know.
    let (kept, errors): (Vec<_>, Vec<_>) = errors
        .into_iter()
        .partition(ConfigError::is_about_a_kept_file);
    let is_saved = kept.iter().all(ConfigError::is_saved);
    for err in kept {
        on_batch(Err(err));
    }
    match errors.into_iter().next() {
        // The user can do something about the file, and has to know of each
        // change it costs.
        Some(err) if err.is_a_broken_file() => {
            on_batch(Err(err));
            *failing = false;
        }
        Some(err) if !*failing => {
            on_batch(Err(err));
            *failing = true;
        }
        Some(_) => {}
        None if !is_saved => {}
        None => {
            *failing = false;
            on_batch(Ok(()));
        }
    }
}

/// One load, each key set on its own, one atomic save of what could be
/// set. Returns the errors: a load error or a newer schema means nothing
/// was written; a per-key error means that key was left out.
fn apply(
    path: &Path,
    patches: &BTreeMap<Vec<String>, Value>,
    known: &mut BTreeMap<Vec<String>, Value>,
) -> Vec<ConfigError> {
    // Someone who saves the file all the time is not waited for, nor is what
    // they save written over.
    const TRIES: usize = 5;
    for _ in 0..TRIES {
        if let Some(errors) = try_apply(path, patches, known) {
            return errors;
        }
    }
    let why = "another program keeps changing the file";
    vec![ConfigError::Write {
        path: path.to_path_buf(),
        source: std::io::Error::other(why),
    }]
}

/// How long an editor may take between emptying a file and writing it.
/// It is looked at this often: quitting does not wait for longer.
const EDITOR_WRITES: Duration = Duration::from_millis(100);
const READS_OF_EMPTY: usize = 3;

/// [`apply`]; `None` if the file was changed meanwhile.
fn try_apply(
    path: &Path,
    patches: &BTreeMap<Vec<String>, Value>,
    known: &mut BTreeMap<Vec<String>, Value>,
) -> Option<Vec<ConfigError>> {
    // Some editors empty the file and then write it: with only this change in
    // it by then, theirs would find another file, or all they had in it be
    // gone.
    let mut loaded = settings::load(path);
    for _ in 0..READS_OF_EMPTY {
        if !loaded.as_ref().is_ok_and(SettingsFile::was_empty) {
            break;
        }
        std::thread::sleep(EDITOR_WRITES);
        #[cfg(test)]
        crate::io::before::run(crate::io::before::Point::ReadAgain);
        loaded = settings::load(path);
    }
    let mut file = match loaded {
        Ok(file) => file,
        Err(err) if err.is_missing() => {
            match SettingsFile::for_new_file(
                path,
                "schema_version = 1\n",
                &MigrationRegistry::settings(),
                SETTINGS_SCHEMA_VERSION,
            ) {
                Ok(file) => file,
                Err(err) => return Some(vec![err]),
            }
        }
        Err(err) => return Some(vec![err]),
    };
    if file.schema_version() > SETTINGS_SCHEMA_VERSION {
        return Some(vec![ConfigError::NewerSchema {
            path: path.to_path_buf(),
            found: file.schema_version(),
            supported: SETTINGS_SCHEMA_VERSION,
        }]);
    }
    if let Err(err) = file.typed() {
        return Some(vec![err]);
    }
    let mut errors = Vec::new();
    let mut set = Vec::new();
    for (key_path, value) in patches {
        let key: Vec<&str> = key_path.iter().map(String::as_str).collect();
        let there = key
            .iter()
            .try_fold(file.raw().as_item(), |item, key| item.get(key))
            .and_then(|item| item.clone().into_value().ok());
        let merged = match &there {
            Some(there) => merged(known.get(key_path), value, there),
            None => value.clone(),
        };
        match file.try_set(&key, merged) {
            Ok(()) => set.push((key_path, value)),
            Err(err) => errors.push(err),
        }
    }
    if set.is_empty() {
        return Some(errors);
    }
    match file.save() {
        Err(ConfigError::Changed { .. }) => return None,
        how if how.as_ref().err().is_none_or(ConfigError::is_saved) => {
            for (key_path, value) in set {
                if let Some(known) = known.get_mut(key_path) {
                    *known = value.clone();
                }
            }
            if let Err(err) = how {
                errors.insert(0, err);
            }
        }
        how => errors.splice(0..0, how.err()).for_each(drop),
    }
    Some(errors)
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
/// newer one. Errors are logged and passed to `on_change` once per key
/// per failure streak, and so is the success that ends it.
#[derive(Clone)]
pub struct SerialWriter {
    tx: mpsc::Sender<SerialMessage>,
}

impl SerialWriter {
    /// Starts the worker, named `name` for diagnostics.
    pub fn spawn(
        name: &str,
        on_change: impl Fn(&str, std::result::Result<(), &ConfigError>) + Send + 'static,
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
                                if failing.remove(&key) {
                                    on_change(&key, Ok(()));
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    target: "duet_config::writer",
                                    "{key} not saved: {err}"
                                );
                                if failing.insert(key.clone()) {
                                    on_change(&key, Err(&err));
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
        let writer = SettingsWriter::spawn(path.to_path_buf(), move |saved| {
            if let Err(err) = saved {
                sink.lock().unwrap().push(err.to_string());
            }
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
    /// the error is reported for each change; the changes made while it was broken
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
        assert_eq!(errors.lock().unwrap().len(), 2, "each dropped change");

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

    /// Nor is one with a value of the wrong kind: Duet started with its own
    /// defaults then, and the columns it would write are not the user's.
    #[test]
    fn a_file_with_a_wrong_value_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let text = "schema_version = 1\n[panels]\nshow_hidden = 3 # yes\n";
        std::fs::write(&path, text).unwrap();
        let (writer, errors) = writer(&path);
        writer.send(SettingsPatch::new(&["panels", "splitter_ratio"], 0.3));
        writer.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let errors = errors.lock().unwrap();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("line 3, column 15"), "{errors:?}");
    }

    /// However it is written, a file without a mistake is saved, and again, and
    /// nothing of it is lost.
    #[test]
    fn every_kind_of_text_is_saved() {
        let v1 = "schema_version = 1\n";
        let kept = ["# mine", "show_hidden = true"];
        for text in [
            format!("{v1}# mine\n[panels]\nshow_hidden = true"),
            format!("{v1}[panels]\nshow_hidden = true\n# mine"),
            format!("{v1}# mine\n[panels]\nshow_hidden = true\n").replace('\n', "\r\n"),
            format!("\u{feff}{v1}# mine\n[panels]\nshow_hidden = true\n"),
            "\u{feff}# mine\n[panels]\nshow_hidden = true\n".replace('\n', "\r\n"),
            "# mine\n[panels]\nshow_hidden = true".to_string(),
            format!("{v1}# mine\npanels.show_hidden = true\nmine.x = 1\npanels.other = 2\n"),
            format!(
                "{v1}[trash]\nenabled = true # mine\n[panels]\nshow_hidden = true\n[trash.x]\n\
                 a = 1\n[panels.layouts.full]\n"
            ),
            format!("{v1}[ panels ]\n\tshow_hidden = true # mine\n\n\n"),
            format!("{v1}panels = {{ show_hidden = true }} # mine\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.toml");
            std::fs::write(&path, &text).unwrap();
            let (writer, errors) = writer(&path);
            for ratio in ["0.3", "0.4"] {
                let value: f64 = ratio.parse().unwrap();
                writer.send(SettingsPatch::new(&["panels", "splitter_ratio"], value));
                writer.flush();
                let now = std::fs::read_to_string(&path).unwrap();
                assert!(
                    now.contains(&format!("splitter_ratio = {ratio}")),
                    "{text:?}: {now:?}"
                );
                assert!(kept.iter().all(|k| now.contains(k)), "{text:?}: {now:?}");
                assert_eq!(now.starts_with('\u{feff}'), text.starts_with('\u{feff}'));
                let bare = now.replace("\r\n", "").contains('\n');
                assert_eq!(bare, !text.contains('\r'), "{now:?}");
                let typed = settings::load(&path).unwrap().typed().unwrap();
                assert!(typed.panels.show_hidden);
            }
            assert!(errors.lock().unwrap().is_empty(), "{text:?}: {errors:?}");
        }
    }

    /// An edit between Duet's own sync and its rename is kept, and Duet's
    /// change goes into it.
    #[test]
    fn an_edit_in_the_last_moment_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 1\n").unwrap();
        let patches = BTreeMap::from([(
            vec!["panels".to_string(), "splitter_ratio".to_string()],
            Value::from(0.3),
        )]);
        let (at, mut edits) = (path.clone(), 0);
        crate::io::before::set(crate::io::before::Point::Look, move || {
            if edits < 2 {
                edits += 1;
                let text = format!("schema_version = 1\n# edit {edits}\n");
                std::fs::write(&at, text).unwrap();
            }
        });
        let errors = apply(&path, &patches, &mut BTreeMap::new());
        assert!(errors.is_empty(), "{errors:?}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# edit 2") && text.contains("splitter_ratio = 0.3"),
            "{text}"
        );
        // One who never stops is told of, not written over.
        let (at, mut edits) = (path.clone(), 0);
        crate::io::before::set(crate::io::before::Point::Look, move || {
            edits += 1;
            std::fs::write(&at, format!("schema_version = 1\n# last {edits}\n")).unwrap();
        });
        assert_eq!(apply(&path, &patches, &mut BTreeMap::new()).len(), 1);
        crate::io::before::clear();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# last"), "{text}");
    }

    /// Some editors empty the file and write it then: Duet waits for that.
    #[test]
    fn a_file_just_emptied_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "").unwrap();
        let patches = BTreeMap::from([(
            vec!["panels".to_string(), "splitter_ratio".to_string()],
            Value::from(0.3),
        )]);
        let (at, mut looks) = (path.clone(), 0);
        crate::io::before::set(crate::io::before::Point::ReadAgain, move || {
            looks += 1;
            if looks == 2 {
                std::fs::write(&at, "schema_version = 1\n# mine\n").unwrap();
            }
        });
        let errors = apply(&path, &patches, &mut BTreeMap::new());
        crate::io::before::clear();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# mine") && text.contains("splitter_ratio = 0.3"),
            "{text}"
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// A clean batch is told as well, for a notice to go.
    #[test]
    fn a_mended_file_is_reported_with_the_next_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "[panels\n").unwrap();
        let told = Arc::new(Mutex::new(Vec::new()));
        let sink = told.clone();
        let writer = SettingsWriter::spawn(path.clone(), move |saved| {
            sink.lock().unwrap().push(saved.is_ok());
        })
        .unwrap();
        for text in ["[panels\n", "[panels\n", "[panels]\n"] {
            std::fs::write(&path, text).unwrap();
            writer.send(SettingsPatch::new(&["panels", "splitter_ratio"], 0.3));
            writer.flush();
        }
        assert_eq!(*told.lock().unwrap(), [false, false, true]);
    }

    /// Whatever keeps it from being read, the file is not written.
    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let texts: [&[u8]; 5] = [
            b"[panels\n",
            b"schema_version = 1\n# caf\xe9\n",
            b"schema_version = \"1\"\n",
            b"# no version\n[panels]\nshow_hidden = 3\n",
            b"schema_version = 1\n# fine\n",
        ];
        for (ix, text) in texts.into_iter().enumerate() {
            std::fs::write(&path, text).unwrap();
            let mode = |mode| std::fs::set_permissions(&path, PermissionsExt::from_mode(mode));
            // Nothing is wrong with the last one, but it can't be opened.
            let locked = ix + 1 == texts.len();
            if locked {
                mode(0o000).unwrap();
                if std::fs::read(&path).is_ok() {
                    return; // root
                }
            }
            let (writer, errors) = writer(&path);
            for ratio in [0.3, 0.4] {
                writer.send(SettingsPatch::new(&["panels", "splitter_ratio"], ratio));
                writer.flush();
            }
            mode(0o644).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), text, "{ix}");
            assert_eq!(errors.lock().unwrap().len(), 2, "{ix}: each change");
            let files = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(files, 1, "{ix}: and no copy beside it");
        }
    }

    /// What the user does to the columns while Duet runs stays, also when a
    /// width was changed in Duet while the file was broken.
    #[test]
    fn columns_changed_by_hand_meanwhile_stay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let columns = |size: u32, date: u32| -> Value {
            format!("[{{key = \"size\", width = {size}.0}}, {{key = \"date\", width = {date}.0}}]")
                .parse()
                .unwrap()
        };
        let (writer, _) = writer(&path);
        let send = |size, date| {
            let key = ["panels", "layouts", "full", "columns"];
            writer.send(SettingsPatch::new(&key, columns(size, date)).instead_of(columns(90, 130)));
            writer.flush();
        };
        std::fs::write(&path, "[panels\n").unwrap();
        send(100, 130);
        let mine = |size: &str| {
            format!(
                "schema_version = 1\n[panels.layouts.full]\ncolumns = [\n  \
                 {{ key = \"date\", width = 200 }}, # long\n  \
                 {{ key = \"size\", width = {size} }},\n]\n# end\n"
            )
        };
        std::fs::write(&path, mine("90")).unwrap();
        send(110, 130);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), mine("110.0"));
        // And what is changed after Duet's own save.
        std::fs::write(&path, mine("80")).unwrap();
        send(110, 140);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, mine("80").replace("200", "140.0"));
    }

    /// Also in the middle of a streak, and it neither ends nor begins one.
    #[test]
    fn every_kept_file_is_told_of() {
        let kept = |is_saved| ConfigError::Kept {
            path: "a".into(),
            kept: "b".into(),
            is_saved,
        };
        let other = || ConfigError::NoConfigDir;
        let said = std::cell::RefCell::new(Vec::new());
        let mut failing = false;
        for errors in [
            vec![kept(true)],
            vec![kept(false)],
            vec![other()],
            vec![kept(false)],
            vec![kept(true), other()],
            vec![other()],
            vec![],
        ] {
            said.borrow_mut().push("|");
            tell(errors, &mut failing, &|how| {
                said.borrow_mut().push(match how {
                    Ok(()) => "fine",
                    Err(err) if err.is_about_a_kept_file() => "kept",
                    Err(_) => "failed",
                });
            });
        }
        assert_eq!(
            said.into_inner().join(" "),
            "| kept fine | kept | failed | kept | kept | | fine"
        );
    }

    /// The change is in the file then, and what somebody else wrote beside it.
    #[test]
    fn a_save_that_leaves_a_file_is_a_save() {
        use crate::io::before;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 1\n").unwrap();
        let (own, at) = (dir.path().join("theirs"), path.clone());
        before::set(before::Point::Rename, move || {
            std::fs::write(&own, "schema_version = 1\n# theirs\n").unwrap();
            std::fs::rename(&own, &at).unwrap();
        });
        before::NO_WAY_BACK.set(true);
        let key = vec!["a".to_string()];
        let patches = BTreeMap::from([(key.clone(), Value::from(2))]);
        let mut known = BTreeMap::from([(key.clone(), Value::from(1))]);
        let errors = apply(&path, &patches, &mut known);
        before::NO_WAY_BACK.set(false);
        before::clear();
        assert!(errors.len() == 1 && errors[0].is_saved(), "{errors:?}");
        assert_eq!(known[&key].as_integer(), Some(2));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("a = 2"), "{text}");
        let kept = crate::kept_files(&path);
        assert_eq!(kept.len(), 1);
        let kept = std::fs::read_to_string(&kept[0]).unwrap();
        assert!(kept.contains("# theirs"), "{kept}");
    }

    /// It is in the file, if perhaps not for good: to take it back is a change.
    #[test]
    fn what_was_saved_without_the_folder_can_be_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 1\n").unwrap();
        let key = vec!["columns".to_string()];
        let columns = |size: u32| -> Value {
            let text = format!("[{{ key = \"size\", width = {size}.0 }}]");
            text.parse().unwrap()
        };
        let mut known = BTreeMap::from([(key.clone(), columns(90))]);
        for (size, is_synced) in [(90, true), (100, false), (90, true)] {
            crate::io::tests::NO_SYNC.set(!is_synced);
            let patches = BTreeMap::from([(key.clone(), columns(size))]);
            let errors = apply(&path, &patches, &mut known);
            crate::io::tests::NO_SYNC.set(false);
            assert_eq!(errors.is_empty(), is_synced, "{errors:?}");
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains(&format!("width = {size}.0")), "{text}");
        }
    }

    /// One key that cannot be written (its parent is not a table) is
    /// dropped and reported; the others in the batch are still saved.
    #[test]
    fn an_unwritable_key_does_not_hold_back_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 1\nmine = 7\n[panels]\n").unwrap();
        let (writer, errors) = writer(&path);
        writer.send(SettingsPatch::new(&["mine", "full"], 1));
        writer.send(SettingsPatch::new(&["panels", "orientation"], "stacked"));
        writer.flush();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("orientation = \"stacked\""), "{text}");
        assert!(text.contains("mine = 7"), "{text}");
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
        for orientation in ["stacked", "side_by_side"] {
            writer.send(SettingsPatch::new(&["panels", "orientation"], orientation));
            writer.flush();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let errors = errors.lock().unwrap();
        assert_eq!(errors.len(), 2, "each dropped change");
        assert!(errors.iter().all(|e| e.contains("newer")), "{errors:?}");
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
        let writer = SerialWriter::spawn("test", |_: &str, _| {}).unwrap();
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
        let writer = SerialWriter::spawn("test", |_: &str, _| {}).unwrap();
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

    #[test]
    fn a_failing_key_is_told_of_and_so_is_its_end() {
        let told = Arc::new(Mutex::new(Vec::new()));
        let sink = told.clone();
        let writer = SerialWriter::spawn("test", move |key: &str, how| {
            sink.lock().unwrap().push((key.to_string(), how.is_ok()));
        })
        .unwrap();
        for fails in [false, true, true, false, false] {
            writer.send("session", move || match fails {
                true => Err(ConfigError::NoStateDir),
                false => Ok(()),
            });
            assert!(writer.flush_timeout(Duration::from_secs(10)));
        }
        let expected = [
            ("session".to_string(), false),
            ("session".to_string(), true),
        ];
        assert_eq!(*told.lock().unwrap(), expected);
    }
}
