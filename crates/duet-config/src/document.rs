// SPDX-License-Identifier: MIT
//! [`ConfigFile`]: the generic, round-trip-preserving, schema-versioned
//! document wrapper every config-file kind (`settings.toml`, `keymap.toml`,
//! `connections.toml`, `themes/*.toml`) is built from.
//!
//! The core trick for round-trip preservation (T-3.3.1 AC: "an unknown key
//! survives a rewrite") is that the [`toml_edit::DocumentMut`] is the
//! *only* thing ever written back to disk. Typed structs (like
//! [`crate::settings::Settings`]) are read-only projections obtained by
//! deserializing a snapshot of the document; they are never the source
//! truth used to re-serialize. Edits go through [`ConfigFile::set`], which
//! mutates one key path in the live document and leaves every other key --
//! recognized or not -- untouched.

use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use toml_edit::{DocumentMut, InlineTable, Item, Table, TableLike, Value};

use crate::error::{ConfigError, Result};
use crate::io::{self, Expect, Written};
use crate::migrate::{MigrationRegistry, read_schema_version};

/// A loaded, round-trip-preserving config file, generic over its typed read
/// view `T`.
///
/// `T` is only used by [`ConfigFile::typed`] to project the current
/// document into a concrete struct; `ConfigFile` itself doesn't otherwise
/// care what `T` is, which is what lets `duet-config` support four
/// differently-shaped file kinds (and let other crates, like `duet-commands`
/// for `keymap.toml`, supply their own type) from one implementation.
pub struct ConfigFile<T> {
    path: PathBuf,
    doc: DocumentMut,
    schema_version: u32,
    /// The file's text when it was last read or written; `None` if there was no
    /// file. Not the document's: that has it in another form.
    read: Option<String>,
    /// The version the file has, if the document was upgraded from it.
    migrated_from: Option<u32>,
    _marker: PhantomData<fn() -> T>,
}

impl<T: DeserializeOwned> ConfigFile<T> {
    /// Loads `path`, parses it as TOML, and migrates it up to
    /// `target_version` if it's older -- in memory: loading never writes, as
    /// what is read can be half of what an editor is just writing. The next
    /// [`Self::save`] writes the upgraded document, after a backup of the old
    /// one (see [`crate::migrate`]).
    /// Not a file with a mistake in it, whose [`Self::typed`] is an error:
    /// that is left as it is.
    ///
    /// Not for use on the UI thread (T-3.1.6): this performs blocking
    /// filesystem I/O. Callers on the I/O runtime, or the initial
    /// synchronous startup path before the UI is up, are the intended
    /// callers; [`crate::watch`] is the UI-safe path for reacting to
    /// changes after startup.
    pub fn load(path: &Path, migrations: &MigrationRegistry, target_version: u32) -> Result<Self> {
        let text = io::read_to_string(path)?;
        Self::from_str(path, &text, migrations, target_version)
    }

    /// As [`Self::load`], of a file whose `text` was read already -- used by
    /// [`crate::watch`] on every reload, and directly by tests.
    pub fn from_str(
        path: &Path,
        text: &str,
        migrations: &MigrationRegistry,
        target_version: u32,
    ) -> Result<Self> {
        let mut doc: DocumentMut = text.parse().map_err(|e| parse_error(path, text, &e))?;

        let before = read_schema_version(&doc);
        let original = doc.clone();
        let mut schema_version = migrations.run(&mut doc, path, target_version)?;
        let is_migrated = schema_version != before;
        // Another kind of version than a number is no version 0.
        let has_mistake = || {
            let version = original.get("schema_version");
            version.is_some_and(|v| v.as_integer().and_then(|v| u32::try_from(v).ok()).is_none())
                || toml_edit::de::from_document::<T>(doc.clone()).is_err()
        };
        if is_migrated && has_mistake() {
            doc = original.clone();
            schema_version = before;
        }
        // (Nothing is lost of a file that has no keys.)
        let migrated_from = (schema_version != before && !original.is_empty()).then_some(before);
        Ok(Self {
            path: path.to_path_buf(),
            doc,
            schema_version,
            read: Some(text.to_string()),
            migrated_from,
            _marker: PhantomData,
        })
    }

    /// For a `path` that is not there: begins with `text`, and
    /// [`Self::save`] makes the file, unless there is one by then.
    pub fn for_new_file(
        path: &Path,
        text: &str,
        migrations: &MigrationRegistry,
        target_version: u32,
    ) -> Result<Self> {
        let file = Self::from_str(path, text, migrations, target_version)?;
        Ok(Self { read: None, ..file })
    }

    /// The path this document was loaded from (and will be saved to).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The document's `schema_version` after any load-time migration.
    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    /// Deserializes the current document into `T`. Unknown keys are simply
    /// absent from the returned value (they still exist in the underlying
    /// document and survive a subsequent [`Self::save`]).
    pub fn typed(&self) -> Result<T> {
        toml_edit::de::from_document(self.doc.clone()).map_err(|err| {
            // The document no longer knows where its values were read; its
            // text does.
            let text = self.doc.to_string();
            let err = toml_edit::de::from_str::<T>(&text).err().unwrap_or(err);
            deserialize_error(&self.path, &text, err)
        })
    }

    /// Read-only access to the underlying round-trip document, for callers
    /// that need to inspect keys `T` doesn't model (e.g. a settings UI
    /// listing unrecognized keys for the user).
    pub fn raw(&self) -> &DocumentMut {
        &self.doc
    }

    /// Sets the value at a dotted key path (e.g. `&["panels",
    /// "show_hidden"]`), creating intermediate tables as needed. Every
    /// other key in the document -- sibling keys, unknown keys, comments,
    /// formatting -- is left exactly as it was.
    ///
    /// This is the primitive [`crate::settings::SettingsFile`]'s typed
    /// setters (and any future per-file-kind convenience API) are built on;
    /// it's exposed directly too since `keymap.toml`/`connections.toml`
    /// callers may not want a full typed setter surface yet.
    pub fn set(&mut self, key_path: &[&str], value: impl Into<Value>) {
        let mut table: &mut Table = self.doc.as_table_mut();
        let (leaf, ancestors) = key_path.split_last().expect("key_path must be non-empty");
        for segment in ancestors {
            table = table
                .entry(segment)
                .or_insert(Item::Table(Table::new()))
                .as_table_mut()
                .unwrap_or_else(|| {
                    panic!("config key path segment {segment:?} exists but is not a table")
                });
        }
        table[*leaf] = toml_edit::value(value);
    }

    /// As [`Self::set`], but for a long-lived writer (see
    /// [`crate::writer::SettingsWriter`]) that must survive any
    /// hand-edited file:
    ///
    /// - parent keys may be standard tables or inline tables
    ///   (`panels = { show_hidden = true }`); a missing parent is created
    ///   in the same style as its own parent;
    /// - a parent that exists and is not a table gives
    ///   [`ConfigError::NotATable`];
    /// - a leaf that already holds a table gives
    ///   [`ConfigError::KeyIsATable`] instead of being replaced;
    /// - an existing leaf value keeps its key's formatting.
    ///
    /// On error nothing is written to the leaf; empty parent tables
    /// created on the way may remain in the in-memory document (they
    /// serialize to nothing for an inline parent, and to a bare header
    /// otherwise).
    pub fn try_set(&mut self, key_path: &[&str], value: impl Into<Value>) -> Result<()> {
        let (leaf, ancestors) = key_path.split_last().expect("key_path must be non-empty");
        let path = self.path.clone();
        let mut table: &mut dyn TableLike = self.doc.as_table_mut();
        let mut inline = false;
        for segment in ancestors {
            if table.get(segment).is_none() {
                let fresh = if inline {
                    Item::Value(Value::InlineTable(InlineTable::new()))
                } else {
                    let mut fresh = Table::new();
                    fresh.set_implicit(true);
                    Item::Table(fresh)
                };
                table.insert(segment, fresh);
            }
            let item = table
                .get_mut(segment)
                .expect("the segment exists: it was there or was just inserted");
            let next_inline = item.is_inline_table();
            match item.as_table_like_mut() {
                Some(next) => {
                    table = next;
                    inline = next_inline;
                }
                None => {
                    return Err(ConfigError::NotATable {
                        path,
                        key: key_path.join("."),
                        segment: (*segment).to_string(),
                    });
                }
            }
        }
        match table.get_mut(leaf) {
            Some(existing) if existing.is_table_like() => Err(ConfigError::KeyIsATable {
                path,
                key: key_path.join("."),
            }),
            Some(existing) => {
                let decor = existing.as_value().map(|v| v.decor().clone());
                let mut value = value.into();
                if let Some(decor) = decor {
                    *value.decor_mut() = decor;
                }
                *existing = Item::Value(value);
                Ok(())
            }
            None => {
                table.insert(leaf, Item::Value(value.into()));
                Ok(())
            }
        }
    }

    /// Writes the document atomically (see [`crate::io::atomic_write`]) over
    /// the file it was made of. If that is not the file at the path any more,
    /// nothing is written and it is [`ConfigError::Changed`]. Of a file that was
    /// migrated the old text is kept beside it.
    ///
    /// The file keeps its kind of line breaks and its byte order mark.
    pub fn save(&mut self) -> Result<()> {
        let changed = || ConfigError::Changed {
            path: self.path.clone(),
        };
        let expected = self.read.as_deref().map_or(Expect::Nothing, Expect::Text);
        let mut backup = None;
        if let (Some(from), Some(old)) = (self.migrated_from, &self.read) {
            match io::read_to_string(&self.path) {
                Ok(now) if now == *old => {}
                Ok(_) => return Err(changed()),
                Err(err) if err.is_missing() => return Err(changed()),
                Err(err) => return Err(err),
            }
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let at = io::backup_path(&self.path, from, ts);
            backup = Some(io::write_backup(&at, old, &self.path)?);
        }
        let text = self.text();
        let written = io::atomic_write_over(&self.path, &text, expected);
        if matches!(written, Ok(Written::Not) | Err(_))
            && let Some(backup) = backup
        {
            // The old file is still there.
            let _ = std::fs::remove_file(backup);
        }
        let written = written?;
        if matches!(written, Written::Not) {
            return Err(changed());
        }
        // The new file is there, even if a crash may still undo that.
        self.read = Some(text);
        self.migrated_from = None;
        match written {
            Written::ButNotSynced(err) | Written::ButKept(err) => Err(err),
            _ => Ok(()),
        }
    }

    /// Whether the file that was read has nothing in it.
    pub(crate) fn was_empty(&self) -> bool {
        let read = self.read.as_deref();
        read.is_some_and(|text| text.trim_start_matches('\u{feff}').trim().is_empty())
    }

    /// The document as it is written: what `toml_edit` does not keep of the
    /// file that was read is put back.
    fn text(&self) -> String {
        let text = self.doc.to_string();
        let Some(read) = &self.read else {
            return text;
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let is_crlf = read.contains("\r\n") && !read.replace("\r\n", "").contains('\n');
        let text = match is_crlf {
            true => text.replace("\r\n", "\n").replace('\n', "\r\n"),
            false => text.to_string(),
        };
        match read.starts_with('\u{feff}') {
            true => format!("\u{feff}{text}"),
            false => text,
        }
    }
}

fn parse_error(path: &Path, text: &str, err: &toml_edit::TomlError) -> ConfigError {
    let (line, column) = err
        .span()
        .map(|span| offset_to_line_col(text, span.start))
        .unwrap_or((0, 0));
    ConfigError::Parse {
        path: path.to_path_buf(),
        line,
        column,
        message: err.message().to_string(),
    }
}

/// `err`, from reading `text` as the contents of `path`.
pub(crate) fn deserialize_error(
    path: &Path,
    text: &str,
    source: toml_edit::de::Error,
) -> ConfigError {
    let (line, column) = source
        .span()
        .map(|span| offset_to_line_col(text, span.start))
        .unwrap_or((0, 0));
    ConfigError::Deserialize {
        path: path.to_path_buf(),
        line,
        column,
        source: Box::new(source),
    }
}

/// Converts a byte offset into a 1-based (line, column) pair.
fn offset_to_line_col(text: &str, offset: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut col = 1usize;
    for ch in text[..offset.min(text.len())].chars() {
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SETTINGS_SCHEMA_VERSION, Settings};

    /// T-3.3.1 AC: "editing `settings.toml` ... an unknown key survives a
    /// rewrite". This is the literal test the acceptance criterion asks
    /// for: load a document with a key this schema version doesn't
    /// recognize (both a stray key in a known section and a whole unknown
    /// top-level table, covering both shapes a future-version or
    /// third-party addition could take), edit one *known* key through the
    /// typed API, save, and confirm on re-read that (a) the edit took
    /// effect and (b) both unrecognized additions are still there
    /// untouched, alongside a comment and custom formatting.
    #[test]
    fn editing_one_key_preserves_unknown_keys_comments_and_formatting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let original = r#"schema_version = 1

# a user's hand-written comment that should survive
[general]
locale = "system"
custom_field_this_version_does_not_know = "please keep me"

[panels]
show_hidden = false

# an entire section from a newer Duet version this build has never heard of
[future_feature]
some_new_key = 42
"#;
        std::fs::write(&path, original).unwrap();

        let mut file = ConfigFile::<Settings>::load(
            &path,
            &MigrationRegistry::settings(),
            SETTINGS_SCHEMA_VERSION,
        )
        .unwrap();

        // Edit exactly one known key.
        file.set(&["panels", "show_hidden"], true);
        file.save().unwrap();

        let after = std::fs::read_to_string(&path).unwrap();

        // The edit took effect...
        assert!(
            after.contains("show_hidden = true"),
            "edited key did not change:\n{after}"
        );
        // ...and everything this schema version doesn't recognize is still
        // there: an unknown key inside a known table, an entirely unknown
        // top-level table, and the user's comment.
        assert!(
            after.contains("custom_field_this_version_does_not_know = \"please keep me\""),
            "unknown key inside [general] was lost:\n{after}"
        );
        assert!(
            after.contains("[future_feature]"),
            "unknown top-level table was lost:\n{after}"
        );
        assert!(
            after.contains("some_new_key = 42"),
            "unknown table's contents were lost:\n{after}"
        );
        assert!(
            after.contains("# a user's hand-written comment that should survive"),
            "comment was lost:\n{after}"
        );
        assert!(
            after.contains(
                "# an entire section from a newer Duet version this build has never heard of"
            ),
            "comment above the unknown table was lost:\n{after}"
        );

        // And the unknown top-level table round-trips through a second
        // load/typed-view cycle too -- it's not just surviving as inert
        // text, the reloaded document is still fully valid TOML with it
        // present.
        let reloaded = ConfigFile::<Settings>::load(
            &path,
            &MigrationRegistry::settings(),
            SETTINGS_SCHEMA_VERSION,
        )
        .unwrap();
        assert!(reloaded.raw().get("future_feature").is_some());
        assert!(reloaded.typed().unwrap().panels.show_hidden);
    }

    /// A file with a mistake is the user's to mend, whatever version it is
    /// of, and the error is about their text.
    #[test]
    fn a_file_with_a_mistake_is_not_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        for (text, line) in [
            ("# mine\n[panels]\nshow_hidden = 3\n", 3),
            ("schema_version = \"1\"\n[panels]\n", 1),
            ("\nschema_version = 5000000000\n", 2),
            ("schema_version = -1\n", 1),
            ("schema_version = 0\n[panels]\nshow_hidden = 3\n", 3),
        ] {
            std::fs::write(&path, text).unwrap();
            let file = crate::settings::load(&path).unwrap();
            match file.typed() {
                Err(ConfigError::Deserialize { line: at, .. }) => assert_eq!(at, line, "{text}"),
                other => panic!("{text}: {other:?}"),
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "{text}");
        }
    }

    /// What was read is not written over what is there by now.
    #[test]
    fn a_file_changed_since_it_was_read_is_not_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "[panels\n").unwrap();
        let old = "[panels]\nshow_hidden = true\n";
        let mut file = ConfigFile::<Settings>::from_str(
            &path,
            old,
            &MigrationRegistry::settings(),
            SETTINGS_SCHEMA_VERSION,
        )
        .unwrap();
        assert!(file.typed().unwrap().panels.show_hidden);
        assert!(matches!(file.save(), Err(ConfigError::Changed { .. })));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[panels\n");
        // Nor in the last moment, and no backup is left of nothing.
        let theirs = "[panels]\nshow_hidden = false\n";
        std::fs::write(&path, old).unwrap();
        let at = path.clone();
        io::before::set(io::before::Point::Look, move || {
            std::fs::write(&at, theirs).unwrap()
        });
        assert!(matches!(file.save(), Err(ConfigError::Changed { .. })));
        io::before::clear();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// The new file is in place then: its backup stays, and the next save
    /// finds what it expects.
    #[test]
    fn a_folder_that_cannot_be_synced_does_not_undo_the_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "[panels]\nshow_hidden = true\n").unwrap();
        let mut file = crate::settings::load(&path).unwrap();
        io::tests::NO_SYNC.set(true);
        let saved = file.save();
        io::tests::NO_SYNC.set(false);
        assert!(
            matches!(saved, Err(ConfigError::NotSynced { .. })),
            "{saved:?}"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("schema_version = 1"), "{text}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        file.set(&["panels", "show_hidden"], false);
        file.save().unwrap();
        // No second backup of what is no old file any more.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// A file without keys has nothing to keep a copy of.
    #[test]
    fn an_empty_file_is_saved_without_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "# mine\n").unwrap();
        let mut file = crate::settings::load(&path).unwrap();
        file.set(&["panels", "show_hidden"], true);
        file.save().unwrap();
        // Twice: the second time over its own text.
        file.set(&["panels", "show_hidden"], false);
        file.save().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# mine") && text.contains("schema_version = 1"),
            "{text}"
        );
        assert!(text.contains("show_hidden = false"), "{text}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// T-3.3.1 AC: "a v0->v1 migration test passes with a backup written".
    /// A real v0-shaped `settings.toml` -- no `schema_version` field at
    /// all, which per `docs/config-schema.md` is exactly what "v0" means --
    /// loaded through the normal `SettingsFile::load` path. Confirms the
    /// migration actually happened (schema_version is now 1, content
    /// otherwise intact) *and* that a backup of the original v0 bytes
    /// exists on disk before the migrated file replaced it, named per the
    /// documented `<file>.v<N>.bak-<unix_ts>` convention.
    #[test]
    fn v0_to_v1_migration_writes_a_backup_and_upgrades_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let v0_content = "[general]\nlocale = \"de-DE\"\n\n[panels]\nshow_hidden = true\n";
        std::fs::write(&path, v0_content).unwrap();

        let mut file = ConfigFile::<Settings>::load(
            &path,
            &MigrationRegistry::settings(),
            SETTINGS_SCHEMA_VERSION,
        )
        .unwrap();

        // The in-memory result is correct: migrated to v1, original content
        // (a non-default locale, a non-default show_hidden) intact.
        assert_eq!(file.schema_version(), 1);
        let typed = file.typed().unwrap();
        assert_eq!(typed.schema_version, 1);
        assert_eq!(typed.general.locale, "de-DE");
        assert!(typed.panels.show_hidden);

        // Reading it changed nothing on the disk...
        assert_eq!(std::fs::read_to_string(&path).unwrap(), v0_content);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // ...a save did, with the migrated content...
        file.save().unwrap();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            on_disk.contains("schema_version = 1"),
            "on-disk file was not upgraded:\n{on_disk}"
        );

        // ...and exactly one backup of the pre-migration bytes exists,
        // named `settings.toml.v0.bak-<unix_ts>`, containing the original
        // v0 content verbatim.
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".v0.bak-"))
            .collect();
        assert_eq!(
            backups.len(),
            1,
            "expected exactly one v0 backup, found: {backups:?}"
        );
        let backup_name = backups[0].file_name();
        let backup_name = backup_name.to_string_lossy();
        assert!(
            backup_name.starts_with("settings.toml.v0.bak-"),
            "backup name {backup_name:?} doesn't match the documented <file>.v<N>.bak-<unix_ts> convention"
        );
        let backup_content = std::fs::read_to_string(backups[0].path()).unwrap();
        assert_eq!(
            backup_content, v0_content,
            "backup must contain the original pre-migration bytes verbatim"
        );
    }
}
