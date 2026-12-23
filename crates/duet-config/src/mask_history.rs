// SPDX-License-Identifier: MIT
//! `mask_history.toml`: the masks typed into the "Select group" /
//! "Unselect group" dialogs (Num + / Num −, FR-SEL-03's "mask history").
//!
//! App state, not configuration, so it lives under `$XDG_STATE_HOME/duet`
//! next to the command-line history and the job journals (design.md §10),
//! and it gets none of [`crate::ConfigFile`]'s round-trip machinery: the
//! whole file is rewritten from the list on every save, the way
//! `session.json` is. A file that does not parse is reported to the caller,
//! which falls back to an empty history rather than refusing to open the
//! dialog.
//!
//! ```toml
//! schema_version = 1
//! masks = ["*.rs", "*.jpg *.png", "*.* | *.bak"]
//! ```
//!
//! `masks` is newest first, which is the order the dialog lists them in.
//!
//! Like every loader in this crate, [`load`] and [`save`] do blocking I/O:
//! call them from the core runtime, never from the UI thread.

use std::path::Path;

use serde::Deserialize;
use toml_edit::{Array, DocumentMut, value};

use crate::error::{ConfigError, Result};

/// Current schema version of `mask_history.toml`.
pub const MASK_HISTORY_SCHEMA_VERSION: u32 = 1;

/// How many masks are kept. TC keeps a short drop-down list; enough to
/// scroll through with the arrow keys, not a log.
pub const MASK_HISTORY_CAP: usize = 30;

/// The mask history: newest first, no duplicates, at most
/// [`MASK_HISTORY_CAP`] entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaskHistory {
    masks: Vec<String>,
}

#[derive(Deserialize)]
struct OnDisk {
    #[serde(default)]
    masks: Vec<String>,
}

impl MaskHistory {
    /// Builds a history from `masks` given newest first, applying the same
    /// trimming, de-duplication and cap as [`Self::push`].
    pub fn from_newest_first<I, S>(masks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut history = Self::default();
        let masks: Vec<S> = masks.into_iter().collect();
        for mask in masks.iter().rev() {
            history.push(mask.as_ref());
        }
        history
    }

    /// Records `mask` as the newest entry, moving an identical older entry
    /// to the front instead of keeping two. Blank masks are ignored.
    pub fn push(&mut self, mask: &str) {
        let mask = mask.trim();
        if mask.is_empty() {
            return;
        }
        self.masks.retain(|m| m != mask);
        self.masks.insert(0, mask.to_string());
        self.masks.truncate(MASK_HISTORY_CAP);
    }

    /// Adds every entry of `older` that this history does not have yet,
    /// after its own entries. Used when the file arrives after the user
    /// already confirmed a mask: what was typed this session stays newest.
    pub fn merge_older(&mut self, older: &MaskHistory) {
        for mask in &older.masks {
            if self.masks.len() >= MASK_HISTORY_CAP {
                break;
            }
            if !self.masks.contains(mask) {
                self.masks.push(mask.clone());
            }
        }
    }

    /// The masks, newest first.
    pub fn masks(&self) -> &[String] {
        &self.masks
    }

    pub fn is_empty(&self) -> bool {
        self.masks.is_empty()
    }

    /// The TOML text [`save`] writes.
    pub fn to_toml(&self) -> String {
        let mut doc = DocumentMut::new();
        doc["schema_version"] = value(i64::from(MASK_HISTORY_SCHEMA_VERSION));
        let mut array = Array::new();
        for mask in &self.masks {
            array.push(mask.as_str());
        }
        doc["masks"] = value(array);
        doc.to_string()
    }

    /// Parses the text of a `mask_history.toml`. `path` is only used in
    /// the error.
    pub fn from_toml(text: &str, path: &Path) -> Result<Self> {
        let on_disk: OnDisk =
            toml_edit::de::from_str(text).map_err(|source| ConfigError::Deserialize {
                path: path.to_path_buf(),
                source,
            })?;
        Ok(Self::from_newest_first(on_disk.masks))
    }
}

/// Reads `path`. A missing file is an empty history, not an error.
pub fn load(path: &Path) -> Result<MaskHistory> {
    crate::guard::assert_not_ui_thread(path);
    match std::fs::read_to_string(path) {
        Ok(text) => MaskHistory::from_toml(&text, path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(MaskHistory::default()),
        Err(source) => Err(ConfigError::Read {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Writes `history` to `path` atomically, creating the parent directory.
pub fn save(path: &Path, history: &MaskHistory) -> Result<()> {
    crate::atomic_write(path, &history.to_toml())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_puts_the_newest_first_and_moves_a_repeat_to_the_front() {
        let mut h = MaskHistory::default();
        h.push("*.rs");
        h.push("*.jpg");
        h.push("  *.rs  ");
        h.push("   ");
        assert_eq!(h.masks(), ["*.rs", "*.jpg"]);
    }

    #[test]
    fn push_keeps_at_most_the_cap() {
        let mut h = MaskHistory::default();
        for i in 0..MASK_HISTORY_CAP + 5 {
            h.push(&format!("*.{i}"));
        }
        assert_eq!(h.masks().len(), MASK_HISTORY_CAP);
        assert_eq!(h.masks()[0], format!("*.{}", MASK_HISTORY_CAP + 4));
    }

    #[test]
    fn merge_older_keeps_this_sessions_entries_newest() {
        let mut session = MaskHistory::default();
        session.push("*.md");
        let on_disk = MaskHistory::from_newest_first(["*.rs", "*.md", "*.toml"]);
        session.merge_older(&on_disk);
        assert_eq!(session.masks(), ["*.md", "*.rs", "*.toml"]);
    }

    #[test]
    fn round_trips_through_a_real_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("duet").join("mask_history.toml");
        let history = MaskHistory::from_newest_first([
            "*.rs",
            "\"my notes*\" *.txt",
            "*.* | *.bak .git/",
            "ü*.jpg",
        ]);
        save(&path, &history).unwrap();
        assert_eq!(load(&path).unwrap(), history);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("schema_version = 1"), "{text}");
    }

    #[test]
    fn a_missing_file_is_an_empty_history() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            load(&dir.path().join("missing.toml")).unwrap(),
            MaskHistory::default()
        );
    }

    #[test]
    fn a_malformed_file_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mask_history.toml");
        std::fs::write(&path, "masks = 42\n").unwrap();
        assert!(matches!(load(&path), Err(ConfigError::Deserialize { .. })));
    }

    #[test]
    fn a_hand_edited_file_is_normalised_on_load() {
        let path = Path::new("mask_history.toml");
        let h =
            MaskHistory::from_toml("masks = [\"*.a\", \"\", \"*.a\", \"*.b\"]\n", path).unwrap();
        assert_eq!(h.masks(), ["*.a", "*.b"]);
    }
}
