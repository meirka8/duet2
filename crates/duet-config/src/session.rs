// SPDX-License-Identifier: MIT
//! `~/.local/state/duet/session.json` -- panes, tabs, and cwds (T-4.3.2's
//! slice of design.md §10's session file; cursor position, sort, view mode,
//! and the splitter ratio are T-4.3.7's job, added to this same file
//! later). Plain `serde_json`, not `duet_config::document`'s round-trip
//! `toml_edit` machinery: this file is app state a user never hand-edits,
//! so there's nothing to preserve across a save the way a config file's
//! comments/formatting/unknown-keys need to be.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{ConfigError, Result};
use crate::io;

/// Bumped whenever [`Session`]'s shape changes incompatibly. No migration
/// chain exists yet (unlike the TOML config files' [`crate::migrate`]) --
/// there is only one version so far, and a session file, unlike a config
/// file, is disposable: a version this build doesn't understand is treated
/// as absent (see [`load`]'s doc comment) rather than migrated, since
/// losing a session's tab layout is a minor inconvenience, not a data-loss
/// event worth a backup-and-migrate pipeline over.
pub const SESSION_SCHEMA_VERSION: u32 = 1;

/// Which column a tab was last sorted by, for [`SessionTab::sort_column`].
/// Mirrors `duet_index::SortColumn`'s Name/Size/Modified/Extension/
/// Attributes variants (the columns `duet-ui`'s `FileTableDelegate` can
/// render and sort by) -- `Kind` is a real `SortColumn` variant but
/// isn't reachable through any column or key, and `Unsorted` is stored
/// as [`SessionTab::unsorted`] instead -- without this crate depending on
/// `duet-index` just for a persistence enum; `duet-ui` translates between the two
/// explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SessionSortColumn {
    #[default]
    Name,
    Size,
    Modified,
    /// T-4.2.4's Ext column (`duet_index::SortColumn::Extension`).
    Extension,
    /// T-4.2.4's Attr column (`duet_index::SortColumn::Attributes`).
    Attributes,
}

impl SessionSortColumn {
    /// The variant named `name`, or `Name` for a name this build does not
    /// know -- one written by a newer build. Lenient on purpose: an
    /// unknown variant would otherwise fail the whole `session.json`
    /// parse and lose every tab (see `docs/config-schema.md`, "Schema
    /// versioning", forward compatibility).
    fn from_name_lenient(name: &str) -> Self {
        match name {
            "Size" => Self::Size,
            "Modified" => Self::Modified,
            "Extension" => Self::Extension,
            "Attributes" => Self::Attributes,
            _ => Self::Name,
        }
    }
}

/// `deserialize_with` for [`SessionTab::sort_column`]: any string is
/// accepted, see [`SessionSortColumn::from_name_lenient`].
fn lenient_sort_column<'de, D>(deserializer: D) -> std::result::Result<SessionSortColumn, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let name = String::deserialize(deserializer)?;
    Ok(SessionSortColumn::from_name_lenient(&name))
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn default_true() -> bool {
    true
}

/// One tab's persisted state: which directory it's showing, its two TC
/// lock flags (T-4.3.2), and its cursor position + sort state (T-4.3.7).
/// T-4.2.5 added `view` once view modes existed to persist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTab {
    /// The tab's directory. For a tab locked with directory changes
    /// allowed (`lock_dir_change`), its locked directory -- the one TC
    /// restores such a tab at after a restart -- not the directory it
    /// was showing when saved; `duet-ui` reads it back as the lock's
    /// base. No separate base field: the file stays the shape T-4.3.2
    /// wrote, so older and newer builds read each other's files alike.
    pub dir: PathBuf,
    #[serde(default)]
    pub locked: bool,
    /// "Locked, but directory changes allowed" (FR-NAV-03). Implies
    /// `locked`; `duet-ui` treats it as set even when `locked` is not.
    #[serde(default)]
    pub lock_dir_change: bool,
    /// The name of the entry under the cursor when last saved. `None` for
    /// an empty listing, the synthetic ".." row, or a tab that's never had
    /// its cursor position observed. `#[serde(default)]` so a
    /// `session.json` written by T-4.3.2 (before this field existed)
    /// still loads. Restored by name, not row index -- directory contents
    /// can change between runs; a name that no longer exists on restore
    /// just falls back to row 0, the same graceful-miss behavior
    /// `FileTableDelegate::select_row_by_name` already has for T-4.3.1's
    /// "cursor restores to the child directory when going up".
    #[serde(default)]
    pub cursor_name: Option<String>,
    /// The file the cursor was on before, if it moved to `cursor_name` by
    /// itself: delete then asks after a restart too (FR-SEL-04). Omitted
    /// from the file when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_moved_from: Option<String>,
    /// Sort column + direction (T-4.3.7). Both default (missing key =
    /// `Name` ascending, `duet_index::SortOptions::default()`'s own
    /// answer) for the same backward-compatibility reason as
    /// `cursor_name`.
    ///
    /// Read leniently: a column name this build does not know (written by
    /// a newer one) restores as `Name` instead of failing the file.
    #[serde(default, deserialize_with = "lenient_sort_column")]
    pub sort_column: SessionSortColumn,
    #[serde(default = "default_true")]
    pub sort_ascending: bool,
    /// FR-NAV-06: the tab shows the listing unsorted (Ctrl+F7). Kept apart
    /// from `sort_column` -- which then still holds `Name` -- so a build
    /// that predates the field reads the file and shows that one tab
    /// sorted by name, rather than rejecting an unknown column and losing
    /// every tab. Omitted from the file when false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unsorted: bool,
    /// T-4.2.5: the tab's view mode -- `full` | `brief` | `thumbnails` |
    /// `tree` (`duet_ui`'s `ViewMode` keys); `"full"` when missing, for
    /// the same backward-compatibility reason as the fields above.
    #[serde(default = "default_view")]
    pub view: String,
}

fn default_view() -> String {
    "full".to_string()
}

/// One panel's persisted tab list plus which tab was active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPanel {
    pub tabs: Vec<SessionTab>,
    #[serde(default)]
    pub active_tab: usize,
}

/// The full `session.json` document: both panels, each with their own tabs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub schema_version: u32,
    pub left: SessionPanel,
    pub right: SessionPanel,
}

/// Loads `session.json` from `path`.
///
/// Any failure -- the file doesn't exist yet (first launch), isn't valid
/// JSON, doesn't match [`Session`]'s shape, or names a future
/// `schema_version` this build predates -- is reported as
/// [`ConfigError::SessionParse`], [`ConfigError::NewerSchema`] or
/// [`ConfigError::Read`] rather than crashing
/// or discarding anything: session state is the kind of thing a fresh
/// default degrades to gracefully (matching T-4.3.7's own explicit AC, "a
/// corrupt session file degrades to defaults with a notice", applied here
/// a task early since there's no reason to wait). Callers should log the
/// error and fall back to a single default tab per panel, never propagate
/// it as a startup failure.
pub fn load(path: &Path) -> Result<Session> {
    let text = io::read_to_string(path)?;
    // First, as a newer one may have another shape altogether.
    #[derive(Deserialize)]
    struct Version {
        schema_version: u32,
    }
    if let Ok(Version { schema_version }) = serde_json::from_str(&text)
        && schema_version > SESSION_SCHEMA_VERSION
    {
        return Err(ConfigError::NewerSchema {
            path: path.to_path_buf(),
            found: schema_version,
            supported: SESSION_SCHEMA_VERSION,
        });
    }
    let session: Session =
        serde_json::from_str(&text).map_err(|source| ConfigError::SessionParse {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(session)
}

/// Copies the file at `path`, which this build can't use, to `<file>.kept`
/// beside it (in place of an earlier one, once the copy is whole), before the
/// first save takes its place: a newer Duet may want it back. Gives the copy.
pub fn keep_copy(path: &Path) -> Result<PathBuf> {
    crate::guard::assert_not_ui_thread(path);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".kept");
    let copy = path.with_file_name(name);
    let failed = |source| ConfigError::Backup {
        path: copy.clone(),
        source,
    };
    // (Not `io::atomic_write`: it need not be text.)
    let mut unfinished = copy.clone().into_os_string();
    unfinished.push(format!(".tmp-{}", std::process::id()));
    let copied = std::fs::copy(path, &unfinished)
        .and_then(|_| std::fs::File::open(&unfinished)?.sync_all())
        .and_then(|()| std::fs::rename(&unfinished, &copy));
    if let Err(source) = copied {
        let _ = std::fs::remove_file(&unfinished);
        return Err(failed(source));
    }
    Ok(copy)
}

/// Writes `session` to `path` atomically (via [`io::atomic_write`], the
/// same write-temp/fsync/renameat2/fsync-dir sequence every other config
/// kind in this crate uses -- NFR-08's data-safety posture applies to
/// "don't corrupt session.json on a kill -9 mid-write" just as much as it
/// does to settings.toml, even though losing it is lower-stakes than
/// losing user data).
pub fn save(path: &Path, session: &Session) -> Result<()> {
    let text =
        serde_json::to_string_pretty(session).map_err(|source| ConfigError::SessionParse {
            path: path.to_path_buf(),
            source,
        })?;
    io::atomic_write(path, &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Session {
        Session {
            schema_version: SESSION_SCHEMA_VERSION,
            left: SessionPanel {
                tabs: vec![
                    SessionTab {
                        dir: PathBuf::from("/home/user"),
                        locked: false,
                        lock_dir_change: false,
                        cursor_name: Some("Documents".to_string()),
                        cursor_moved_from: None,
                        sort_column: SessionSortColumn::Modified,
                        sort_ascending: false,
                        unsorted: false,
                        view: "full".to_string(),
                    },
                    SessionTab {
                        dir: PathBuf::from("/home/user/projects"),
                        locked: true,
                        lock_dir_change: false,
                        cursor_name: None,
                        cursor_moved_from: None,
                        sort_column: SessionSortColumn::Name,
                        sort_ascending: true,
                        unsorted: false,
                        view: "full".to_string(),
                    },
                ],
                active_tab: 1,
            },
            right: SessionPanel {
                tabs: vec![SessionTab {
                    dir: PathBuf::from("/tmp"),
                    locked: false,
                    lock_dir_change: true,
                    // How duet-ui writes a name that isn't valid UTF-8.
                    cursor_name: Some("scr\u{FFFD}tch.txt\0".to_string()),
                    cursor_moved_from: None,
                    sort_column: SessionSortColumn::Size,
                    sort_ascending: true,
                    unsorted: false,
                    view: "full".to_string(),
                }],
                active_tab: 0,
            },
        }
    }

    #[test]
    fn round_trips_through_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let session = sample();

        save(&path, &session).unwrap();
        let loaded = load(&path).unwrap();

        assert_eq!(loaded, session);
    }

    #[test]
    fn load_of_missing_file_is_a_read_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        assert!(matches!(load(&path), Err(ConfigError::Read { .. })));
    }

    #[test]
    fn load_of_garbage_bytes_is_a_session_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(&path, "not json at all { [ }").unwrap();
        assert!(matches!(load(&path), Err(ConfigError::SessionParse { .. })));
    }

    #[test]
    fn load_of_a_future_schema_version_is_rejected_not_silently_misread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(
            &path,
            r#"{"schema_version":9999,"left":{"tabs":[],"active_tab":0},"right":{"tabs":[],"active_tab":0}}"#,
        )
        .unwrap();
        assert!(matches!(
            load(&path),
            Err(ConfigError::NewerSchema { found: 9999, .. })
        ));
    }

    #[test]
    fn missing_lock_flags_default_to_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(
            &path,
            r#"{"schema_version":1,"left":{"tabs":[{"dir":"/a"}],"active_tab":0},"right":{"tabs":[],"active_tab":0}}"#,
        )
        .unwrap();
        let session = load(&path).unwrap();
        assert!(!session.left.tabs[0].locked);
        assert!(!session.left.tabs[0].lock_dir_change);
    }

    /// T-4.3.7: a `session.json` written by T-4.3.2 (before cursor_name/
    /// sort_column/sort_ascending existed) must still load, with those
    /// three fields defaulting to "no cursor position recorded, Name
    /// ascending" -- the same answer a fresh listing starts at anyway, so
    /// an old session file degrades to indistinguishable-from-normal, not
    /// broken.
    #[test]
    fn missing_cursor_and_sort_fields_default_to_name_ascending_no_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(
            &path,
            r#"{"schema_version":1,"left":{"tabs":[{"dir":"/a"}],"active_tab":0},"right":{"tabs":[],"active_tab":0}}"#,
        )
        .unwrap();
        let session = load(&path).unwrap();
        assert_eq!(session.left.tabs[0].cursor_name, None);
        assert_eq!(session.left.tabs[0].sort_column, SessionSortColumn::Name);
        assert!(session.left.tabs[0].sort_ascending);
    }

    #[test]
    fn saving_twice_leaves_no_leftover_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        save(&path, &sample()).unwrap();
        save(&path, &sample()).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp file(s) leaked: {leftovers:?}");
    }

    /// Forward compatibility: a column name from a newer build restores
    /// as `Name` and the rest of the file -- every other tab -- survives.
    #[test]
    fn an_unknown_sort_column_restores_as_name_instead_of_failing_the_file() {
        let json = r#"{"dir":"/a","sort_column":"Camera","sort_ascending":false}"#;
        let tab: SessionTab = serde_json::from_str(json).unwrap();
        assert_eq!(tab.sort_column, SessionSortColumn::Name);
        assert!(!tab.sort_ascending);
        assert!(!tab.unsorted);
        let known: SessionTab =
            serde_json::from_str(r#"{"dir":"/a","sort_column":"Extension"}"#).unwrap();
        assert_eq!(known.sort_column, SessionSortColumn::Extension);
    }

    /// FR-NAV-03: a "locked, but directory changes allowed" tab is stored
    /// at its locked directory, in the same two flags and `dir` T-4.3.2
    /// already wrote, so such a tab from a T-4.3.2-era file -- no
    /// cursor, sort or view fields -- loads unchanged.
    #[test]
    fn a_t_4_3_2_lock_dir_change_tab_still_loads() {
        let tab: SessionTab =
            serde_json::from_str(r#"{"dir":"/a","locked":true,"lock_dir_change":true}"#).unwrap();
        assert_eq!(tab.dir, PathBuf::from("/a"));
        assert!(tab.locked && tab.lock_dir_change);
        assert_eq!(tab.cursor_name, None);
        assert_eq!(tab.view, "full");
    }

    /// FR-NAV-06: an unsorted tab is stored as `"Name"` plus a flag, so a
    /// build that predates the flag reads it as a name sort; the flag is
    /// left out of the file when false, so ordinary tabs are unchanged.
    #[test]
    fn an_unsorted_tab_is_name_plus_a_flag_on_disk() {
        let mut tab = sample().left.tabs[1].clone();
        tab.unsorted = true;
        let json = serde_json::to_value(&tab).unwrap();
        assert_eq!(json["sort_column"], "Name");
        assert_eq!(json["unsorted"], true);
        let back: SessionTab = serde_json::from_value(json).unwrap();
        assert!(back.unsorted);

        tab.unsorted = false;
        let json = serde_json::to_value(&tab).unwrap();
        assert!(json.get("unsorted").is_none());
    }

    /// A copy that can't be made costs neither the file nor the last copy.
    #[test]
    fn a_failed_copy_leaves_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(&path, "one").unwrap();
        let kept = keep_copy(&path).unwrap();
        std::fs::write(&path, "two").unwrap();
        // As if the disk were full: the unfinished copy can't be written.
        let mut unfinished = kept.clone().into_os_string();
        unfinished.push(format!(".tmp-{}", std::process::id()));
        std::fs::create_dir(&unfinished).unwrap();
        assert!(keep_copy(&path).is_err());
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        std::fs::remove_dir(&unfinished).unwrap();
        assert_eq!(keep_copy(&path).unwrap(), kept);
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "two");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
