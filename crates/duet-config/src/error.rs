// SPDX-License-Identifier: MIT
//! The error taxonomy for `duet-config`.

use std::path::PathBuf;

/// Everything that can go wrong loading, migrating, or saving a config file.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file could not be read from disk (missing, permission denied, …).
    #[error("failed to read {path}: {source}")]
    Read {
        /// The file that could not be read.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The file could not be written to disk.
    #[error("failed to write {path}: {source}")]
    Write {
        /// The file that could not be written.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The bytes on disk are not valid TOML.
    ///
    /// Carries the location the way `docs/config-schema.md`'s hot-reload
    /// section requires ("a non-blocking diagnostic (file, line, column) is
    /// surfaced"): [`toml_edit::TomlError::span`] is preserved and turned
    /// into a 1-based line/column pair against the source text.
    #[error("failed to parse {path} at line {line}, column {column}: {message}")]
    Parse {
        /// The file that failed to parse.
        path: PathBuf,
        /// 1-based line number of the parse failure, if known.
        line: usize,
        /// 1-based column number of the parse failure, if known.
        column: usize,
        /// The underlying parser message.
        message: String,
    },

    /// The document parsed as TOML but did not match the expected typed
    /// shape (e.g. a field with the wrong type).
    #[error(
        "failed to interpret {path} as its expected schema at line {line}, column {column}: {source}"
    )]
    Deserialize {
        /// The file whose contents didn't match the schema.
        path: PathBuf,
        /// 1-based line number of the value that doesn't match, 0 if unknown.
        line: usize,
        /// 1-based column number of that value, 0 if unknown.
        column: usize,
        /// The underlying deserialization error.
        #[source]
        source: Box<toml_edit::de::Error>,
    },

    /// A migration step declared a `(from_version, to_version)` pair that
    /// doesn't chain from the file's current `schema_version`, or no
    /// registered migration covers the gap. This is a programming error in
    /// the migration registry, not a user-facing data problem.
    #[error(
        "no migration registered from schema_version {from} (needed to reach {target}) for {path}"
    )]
    NoMigrationPath {
        /// The file that couldn't be migrated.
        path: PathBuf,
        /// The version the file is currently at.
        from: u32,
        /// The version the caller wanted to reach.
        target: u32,
    },

    /// A backup could not be written before a migration ran. Migrations
    /// never mutate the on-disk file without a backup landing first (§
    /// "Schema versioning and migration" in `docs/config-schema.md`).
    #[error("failed to write migration backup {path}: {source}")]
    Backup {
        /// The backup path that failed to write.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The watcher thread could not be started.
    #[error("failed to start config file watcher for {path}: {source}")]
    Watch {
        /// The path that could not be watched.
        path: PathBuf,
        /// The underlying `notify` error.
        #[source]
        source: notify::Error,
    },

    /// The XDG config directory could not be resolved (no `$HOME` and no
    /// `$XDG_CONFIG_HOME`).
    #[error(
        "could not resolve the XDG config directory: neither $XDG_CONFIG_HOME nor $HOME is set"
    )]
    NoConfigDir,

    /// The XDG state directory could not be resolved (no `$HOME` and no
    /// `$XDG_STATE_HOME`) -- see [`crate::paths::xdg_state_home`].
    #[error("could not resolve the XDG state directory: neither $XDG_STATE_HOME nor $HOME is set")]
    NoStateDir,

    /// The XDG data directory could not be resolved (no `$HOME` and no
    /// `$XDG_DATA_HOME`) -- see [`crate::paths::xdg_data_home`].
    #[error("could not resolve the XDG data directory: neither $XDG_DATA_HOME nor $HOME is set")]
    NoDataDir,

    /// `session.json`'s bytes are not valid JSON, or parsed JSON that
    /// doesn't match [`crate::session::Session`]'s shape.
    #[error("failed to parse {path} as session JSON: {source}")]
    SessionParse {
        /// The file that failed to parse.
        path: PathBuf,
        /// The underlying JSON error.
        #[source]
        source: serde_json::Error,
    },

    /// A key could not be written because one of its parent keys exists
    /// in the file but is not a table (e.g. a hand-edited `panels = 5`
    /// when writing `panels.orientation`). The file is left untouched.
    #[error("cannot write {key} in {path}: {segment} is not a table")]
    NotATable {
        /// The file being written.
        path: PathBuf,
        /// The dotted key being written.
        key: String,
        /// The parent key that is not a table.
        segment: String,
    },

    /// A value could not be written because its key already holds a
    /// table (e.g. a hand-edited `[panels.orientation]` section). The table
    /// is left as it is rather than replaced.
    #[error("cannot write {key} in {path}: it is a table in the file")]
    KeyIsATable {
        /// The file being written.
        path: PathBuf,
        /// The dotted key being written.
        key: String,
    },

    /// The file declares a `schema_version` newer than this build knows,
    /// so it was written by a newer Duet: this build will not rewrite it.
    #[error(
        "{path} has schema_version {found}, newer than this build supports ({supported}); not written"
    )]
    NewerSchema {
        /// The file that was not written.
        path: PathBuf,
        /// The file's `schema_version`.
        found: u32,
        /// The newest version this build supports.
        supported: u32,
    },

    /// The file is written, but the folder could not be synced: a crash (of the
    /// system) may bring the old one back.
    #[error("{path} is written, but a crash may still undo that: {source}")]
    NotSynced {
        /// The file that was written.
        path: PathBuf,
        /// Why the folder was not synced.
        #[source]
        source: std::io::Error,
    },

    /// Another program changed the file at the moment it was written, and a file
    /// that is, or may be, that program's is under another name now.
    #[error("another program changed {path} at the same moment; a version of it is in {kept}")]
    Kept {
        /// The file that was to be written.
        path: PathBuf,
        /// The one that was left.
        kept: PathBuf,
        /// Whether what was to be written is in place.
        is_saved: bool,
    },

    /// The file is not the one that was read any more (or is there by now, and
    /// was not), so what was made of the older text was not written.
    #[error("{path} was changed since it was read; not written")]
    Changed {
        /// The file that was not written.
        path: PathBuf,
    },

    /// A miscellaneous OS-level failure with no more specific variant above
    /// (e.g. the watcher's background thread failed to spawn).
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl ConfigError {
    /// Whether what was to be saved is in the file all the same.
    pub fn is_saved(&self) -> bool {
        match self {
            Self::NotSynced { .. } => true,
            Self::Kept { is_saved, .. } => *is_saved,
            _ => false,
        }
    }

    /// Whether the user has to look at a file that was left ([`Self::Kept`]).
    pub fn is_about_a_kept_file(&self) -> bool {
        matches!(self, Self::Kept { .. })
    }

    /// Whether there is no such file.
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Read { source, .. }
            if source.kind() == std::io::ErrorKind::NotFound)
    }

    /// Whether the file is there but can't be used as it is: its text has a
    /// mistake, it can't be read, or it is not to be written, as a newer Duet
    /// made it. (Not one that is missing.)
    pub fn is_a_broken_file(&self) -> bool {
        match self {
            Self::Read { .. } => !self.is_missing(),
            Self::Parse { .. }
            | Self::Deserialize { .. }
            | Self::NoMigrationPath { .. }
            | Self::NewerSchema { .. } => true,
            _ => false,
        }
    }
}

/// Convenience alias used throughout this crate.
pub type Result<T> = std::result::Result<T, ConfigError>;
