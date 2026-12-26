// SPDX-License-Identifier: MIT
//! T-4.1.5's live theme system: builds Duet's [`duet_widgets::theme::TokenPalette`]
//! from the built-in default plus an optional `themes/*.toml` override, and
//! keeps both live for the lifetime of the window:
//!
//! - **Follow-system**: [`gpui::Window::observe_window_appearance`] fires
//!   synchronously on the GPUI thread whenever the desktop's light/dark
//!   preference changes; the observer here rebuilds and reinstalls the
//!   palette for the new mode and re-points the theme-file watch at that
//!   mode's file. This supersedes T-4.1.1's one-shot
//!   `sync_theme_with_window` (still called once, for the same
//!   Linux-`Window`-appearance-reliability reason its own doc comment
//!   explains) with something that keeps firing.
//! - **Theme file hot reload**: `duet_config::watch` runs `notify` on a
//!   dedicated background thread (never the UI thread, per T-3.1.6) and
//!   calls back with an already-deserialized [`duet_config::ThemeTokensDocument`];
//!   the callback hands it to GPUI's foreground executor over a
//!   `tokio::sync::mpsc` channel (a channel `Receiver` polls fine under any
//!   executor, GPUI's included -- it only needs a `Waker`, not a live Tokio
//!   runtime underfoot).
//!
//! A file that is there and can't be used is told in a notification, at the
//! start, on the switch to its mode and when it is saved. It stays until it is
//! dismissed or the file can be used.
//!
//! The UI thread reads no theme file ("the UI thread does no I/O"): both
//! modes' files are read once before the window opens ([`ThemeFiles::load`],
//! part of `workspace::StartupConfig`), and a desktop light/dark switch
//! applies the copy read then at once and re-reads the new mode's file on
//! the core runtime, applying it when it arrives (an edit made while the
//! other mode was active, and so unwatched, is not missed).

use std::path::{Path, PathBuf};

use duet_config::{ConfigError, ThemeTokensDocument};
use duet_widgets::theme::{Theme, ThemeMode, TokenPalette};
use gpui::{App, Context, Entity, Subscription, Window};

use crate::location::escape_for_display;
use crate::workspace::Workspace;

/// Keeps the live theme system alive for as long as the window is open.
/// Lives inside [`Workspace`]; dropping it (window close) cancels the
/// appearance observer and stops the file watcher.
pub struct ThemeController {
    mode: ThemeMode,
    /// Each mode's theme file as read at startup or at the last switch to
    /// that mode (a hot reload applies without updating it; the re-read on
    /// the next switch does).
    files: ThemeFiles,
    /// The last word on a file that can't be used, and the file's mode: not
    /// said again however often the desktop says which mode it is in.
    told: Option<(ThemeMode, String)>,
    _appearance_sub: Option<Subscription>,
    _file_watch: Option<duet_config::ConfigWatcher>,
}

impl ThemeController {
    /// Builds and installs the initial palette from `files` (read before
    /// the window opened; T-4.1.1's pre-window + post-window appearance
    /// sync has already run by the time this is called, so
    /// `window.appearance()` is reliable), then registers the live
    /// follow-system observer and the active theme file's hot-reload
    /// watch. `workspace` is used only by the live callbacks (to
    /// `.update()` and `cx.notify()` after a live change); this function
    /// itself does not touch it. `tokio_handle` runs the re-read a
    /// light/dark switch starts.
    pub fn install(
        window: &mut Window,
        cx: &mut App,
        workspace: Entity<Workspace>,
        files: ThemeFiles,
        tokio_handle: tokio::runtime::Handle,
    ) -> Self {
        let mode = Theme::global(cx).mode;
        build_and_install(mode, files.get(mode), cx);
        let told = files.unusable(mode).map(|why| (mode, why.to_string()));
        if let Some((_, why)) = &told {
            workspace.update(cx, |ws, cx| ws.set_theme_notice(Some(why.clone()), cx));
        }

        let appearance_sub = {
            let workspace = workspace.clone();
            window.observe_window_appearance(move |window, cx| {
                let new_mode = window.appearance().into();
                tracing::info!(
                    target: "duet_ui::theme_controller",
                    "desktop appearance changed -> {} mode",
                    if new_mode == ThemeMode::Dark { "dark" } else { "light" }
                );
                duet_widgets::compat::sync_theme_with_window(window, cx);
                let cached = workspace.read(cx).theme_files(new_mode).cloned();
                build_and_install(new_mode, cached.as_ref(), cx);
                let new_watch = spawn_file_watch(new_mode, workspace.clone(), cx);
                workspace.update(cx, |ws, cx| {
                    ws.theme_mut().mode = new_mode;
                    ws.theme_mut()._file_watch = new_watch;
                    cx.notify();
                });
                spawn_reread(new_mode, cached, workspace.clone(), &tokio_handle, cx);
                window.refresh();
            })
        };

        // Watched unconditionally on the *resolved path* for this mode,
        // regardless of whether a file exists there yet: `duet_config::watch`
        // watches the parent directory (not the file inode), so a file
        // authored *after* startup still triggers a reload the moment it's
        // created -- not only a file that already existed at launch.
        let file_watch = spawn_file_watch(mode, workspace, cx);

        Self {
            mode,
            files,
            told,
            _appearance_sub: Some(appearance_sub),
            _file_watch: file_watch,
        }
    }
}

/// `~/.config/duet/themes/duet-{dark,light}.toml` -- matches
/// `duet_config::Settings::appearance`'s documented default
/// `theme_light`/`theme_dark` names (`docs/config-schema.md` §1).
fn theme_file_name(mode: ThemeMode) -> &'static str {
    if mode.is_dark() {
        "duet-dark"
    } else {
        "duet-light"
    }
}

/// The XDG-resolved path for `mode`'s theme file, regardless of whether
/// anything is there yet. `None` only if `$HOME`/`$XDG_CONFIG_HOME` can't
/// be resolved at all (the same rare condition `duet_config::paths`
/// already reports).
fn resolve_theme_path(mode: ThemeMode) -> Option<PathBuf> {
    duet_config::paths::theme_path(theme_file_name(mode)).ok()
}

/// One mode's theme override file as read: its path and its tokens.
pub(crate) type ThemeFile = (PathBuf, ThemeTokensDocument);

/// A mode's theme override file, `None` where there is none (the common
/// case: Duet ships no themes/*.toml), or why it can't be used.
type ReadTheme = Result<Option<ThemeFile>, String>;

/// Both modes' theme override files, read before the window opens -- see
/// this module's doc comment.
#[derive(Debug, Clone)]
pub(crate) struct ThemeFiles {
    dark: ReadTheme,
    light: ReadTheme,
}

impl Default for ThemeFiles {
    fn default() -> Self {
        Self {
            dark: Ok(None),
            light: Ok(None),
        }
    }
}

impl ThemeFiles {
    /// Reads both files. Blocking I/O: never on the UI thread.
    pub(crate) fn load() -> Self {
        Self {
            dark: read_theme_file(ThemeMode::Dark),
            light: read_theme_file(ThemeMode::Light),
        }
    }

    fn of(&self, mode: ThemeMode) -> &ReadTheme {
        if mode.is_dark() {
            &self.dark
        } else {
            &self.light
        }
    }

    pub(crate) fn get(&self, mode: ThemeMode) -> Option<&ThemeFile> {
        self.of(mode).as_ref().ok()?.as_ref()
    }

    pub(crate) fn unusable(&self, mode: ThemeMode) -> Option<&str> {
        self.of(mode).as_ref().err().map(String::as_str)
    }

    fn set(&mut self, mode: ThemeMode, file: ReadTheme) {
        if mode.is_dark() {
            self.dark = file;
        } else {
            self.light = file;
        }
    }
}

/// Whether `err` says only that there is no such file.
fn is_missing(err: &ConfigError) -> bool {
    err.is_missing()
}

/// The name of the file at `path` and why it can't be used, in one line.
pub(crate) fn reason(path: &Path, err: &ConfigError) -> (String, String) {
    let name = path.file_name().unwrap_or(path.as_os_str());
    let why = match err {
        ConfigError::Read { source, .. }
        | ConfigError::Write { source, .. }
        | ConfigError::NotSynced { source, .. } => source.to_string(),
        ConfigError::Kept { .. } => "another program changed it at the same moment".to_string(),
        ConfigError::NewerSchema { .. } => "a newer Duet wrote the file".to_string(),
        ConfigError::Parse {
            line,
            column,
            message,
            ..
        } => format!("line {line}, column {column}: {message}"),
        ConfigError::Deserialize {
            line: 0, source, ..
        } => expected(source.message()),
        ConfigError::Deserialize {
            line,
            column,
            source,
            ..
        } => format!(
            "line {line}, column {column}: {}",
            expected(source.message())
        ),
        ConfigError::SessionParse { source, .. } if source.is_eof() => {
            "it ends too early".to_string()
        }
        ConfigError::SessionParse { source, .. } => format!(
            "there is a mistake in line {}, column {}",
            source.line(),
            source.column()
        ),
        other => other.to_string(),
    };
    let why = why.lines().next().unwrap_or_default().trim();
    // The number of a system's error says nothing to who reads this.
    let why = match why.rsplit_once(" (os error ") {
        Some((words, number)) if number.trim_end_matches(')').parse::<i32>().is_ok() => words,
        _ => why,
    };
    (
        escape_for_display(&name.to_string_lossy()).into_owned(),
        escape_for_display(why).into_owned(),
    )
}

/// What `serde` says of a value of the wrong kind, in plain words.
fn expected(message: &str) -> String {
    let of_kind = message
        .strip_prefix("invalid type: ")
        .or_else(|| message.strip_prefix("invalid value: "))
        .and_then(|rest| rest.rsplit_once(", expected "));
    let Some((found, wanted)) = of_kind else {
        let missing = message.strip_prefix("missing field `");
        return match missing.and_then(|rest| rest.split_once('`')) {
            Some((key, _)) => format!("\u{201c}{key}\u{201d} is missing"),
            None => message.to_string(),
        };
    };
    let quoted = found
        .split_once('`')
        .and_then(|(_, rest)| rest.rsplit_once('`'));
    let text = found
        .strip_prefix("string \"")
        .and_then(|rest| rest.strip_suffix('"'));
    let found = match (found, quoted, text) {
        (_, _, Some(text)) => format!("the text \u{201c}{text}\u{201d}"),
        (_, Some((value, _)), _) if found.starts_with("boolean") => value.to_string(),
        (_, Some((value, _)), _) => format!("the number {value}"),
        ("map", ..) => "a section".to_string(),
        ("sequence", ..) => "a list".to_string(),
        _ => found.to_string(),
    };
    let wanted = match wanted {
        "a map" => "a section",
        "a sequence" => "a list",
        "a boolean" => "true or false",
        "a string" => "a text in quotes",
        "f32" | "f64" => "a number",
        "u8" | "u16" | "u32" | "u64" | "usize" => "a whole number that is not negative",
        "i8" | "i16" | "i32" | "i64" | "isize" => "a whole number",
        wanted if wanted.starts_with("struct ") => "a section",
        wanted => wanted,
    };
    format!("{wanted} is expected here, not {found}")
}

/// The word on a theme file that can't be used when its mode begins.
fn unusable_text(path: &Path, err: &ConfigError) -> String {
    let (name, why) = reason(path, err);
    format!("The theme file {name} can\u{2019}t be used, so Duet shows its own colours: {why}")
}

/// The same when it was edited while in use.
fn not_reloaded_text(path: &Path, err: &ConfigError) -> String {
    let (name, why) = reason(path, err);
    format!("The theme file {name} can\u{2019}t be used, so the colours stay as they were: {why}")
}

/// `mode`'s file can't be used (`Some`: why), or can again.
fn tell(ws: &mut Workspace, mode: ThemeMode, why: Option<String>, cx: &mut Context<Workspace>) {
    let told = &mut ws.theme_mut().told;
    match why {
        Some(why) => {
            if *told != Some((mode, why.clone())) {
                *told = Some((mode, why.clone()));
                ws.set_theme_notice(Some(why), cx);
            }
        }
        None if told.as_ref().is_some_and(|(of, _)| *of == mode) => {
            *told = None;
            ws.set_theme_notice(None, cx);
        }
        None => {}
    }
}

/// [`tell`] after a save: a mistake that is still there is said again.
pub(crate) fn tell_saved(
    ws: &mut Workspace,
    mode: ThemeMode,
    why: Option<String>,
    cx: &mut Context<Workspace>,
) {
    if why.is_some() {
        ws.theme_mut().told = None;
    }
    tell(ws, mode, why, cx);
}

impl ThemeController {
    pub(crate) fn files(&self) -> &ThemeFiles {
        &self.files
    }
}

/// Reads `mode`'s theme override file. The built-in default covers one that
/// can't be read, parsed or matched to the schema, as `duet-config::watch`'s
/// "a malformed reload does not tear down the running config" does. Blocking
/// I/O: never on the UI thread.
fn read_theme_file(mode: ThemeMode) -> ReadTheme {
    let Some(path) = resolve_theme_path(mode) else {
        return Ok(None);
    };
    match duet_config::theme::load_tokens(&path).and_then(|file| file.typed()) {
        Ok(doc) => Ok(Some((path, doc))),
        Err(err) if is_missing(&err) => Ok(None),
        Err(err) => {
            tracing::warn!(
                target: "duet_ui::theme_controller",
                path = %path.display(),
                "theme file can't be used, using the built-in default: {err}"
            );
            Err(unusable_text(&path, &err))
        }
    }
}

/// Builds the built-in palette for `mode`, merges `file`'s overrides on
/// top if there is one, installs the result as the process-wide
/// [`TokenPalette`] (and onto `gpui-component`'s own `Theme`). No I/O.
fn build_and_install(mode: ThemeMode, file: Option<&ThemeFile>, cx: &mut App) {
    let mut palette = TokenPalette::built_in(mode);
    if let Some((path, doc)) = file {
        palette.apply_overrides(&doc.color, &doc.syntax, &doc.spacing);
        tracing::info!(
            target: "duet_ui::theme_controller",
            path = %path.display(),
            name = %doc.name,
            "loaded custom theme file override"
        );
    }
    palette.install(cx);
}

/// After a light/dark switch: re-reads `mode`'s file on the core runtime
/// and, when it differs from `cached` (the copy just applied) and `mode`
/// is still the active one, applies it.
pub(crate) fn spawn_reread(
    mode: ThemeMode,
    cached: Option<ThemeFile>,
    workspace: Entity<Workspace>,
    tokio_handle: &tokio::runtime::Handle,
    cx: &mut App,
) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio_handle.spawn_blocking(move || {
        let _ = tx.send(read_theme_file(mode));
    });
    cx.spawn(async move |cx| {
        let Ok(fresh) = rx.await else {
            return;
        };
        let _ = workspace.update(cx, |ws, cx| {
            ws.theme_mut().files.set(mode, fresh.clone());
            if ws.theme_mut().mode != mode {
                return;
            }
            let (fresh, why) = match fresh {
                Ok(fresh) => (fresh, None),
                Err(why) => (None, Some(why)),
            };
            tell(ws, mode, why, cx);
            if fresh == cached {
                return;
            }
            build_and_install(mode, fresh.as_ref(), cx);
            cx.notify();
        });
    })
    .detach();
}

/// Starts a hot-reload watch on `mode`'s theme file path, bridging
/// `duet-config`'s background-thread callback into GPUI's foreground
/// executor over a `tokio::sync::mpsc` channel -- see this module's doc
/// comment for why that bridge is safe to poll from GPUI's own executor
/// without a live Tokio runtime. Watches the path unconditionally (even if
/// no file exists there yet -- `duet_config::watch` watches the *parent
/// directory*, so a file created later while the app is running still
/// triggers a reload); `None` only if the path can't be resolved at all or
/// its parent directory can't be created/watched.
fn spawn_file_watch(
    mode: ThemeMode,
    workspace: Entity<Workspace>,
    cx: &mut App,
) -> Option<duet_config::ConfigWatcher> {
    let path = resolve_theme_path(mode)?;
    if let Some(parent) = path.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        tracing::warn!(
            target: "duet_ui::theme_controller",
            path = %parent.display(),
            "could not create themes/ directory, theme file hot-reload disabled: {err}"
        );
        return None;
    }
    let (tx, mut rx) =
        tokio::sync::mpsc::unbounded_channel::<Result<ThemeTokensDocument, Option<String>>>();
    let failed = tx.clone();

    let watch_result = duet_config::watch::<duet_config::ThemeTokensDocument>(
        path.clone(),
        duet_config::MigrationRegistry::generic_v0_to_v1(),
        duet_config::theme::THEME_SCHEMA_VERSION,
        move |doc| {
            let _ = tx.send(Ok(doc));
        },
        {
            let path = path.clone();
            move |err| {
                tracing::warn!(
                    target: "duet_ui::theme_controller",
                    path = %path.display(),
                    "theme file hot-reload error (kept previous palette): {err}"
                );
                // (Nor is one that is gone unusable.)
                let why = (!is_missing(&err)).then(|| not_reloaded_text(&path, &err));
                let _ = failed.send(Err(why));
            }
        },
    );

    let watcher = match watch_result {
        Ok(w) => w,
        Err(err) => {
            tracing::warn!(
                target: "duet_ui::theme_controller",
                path = %path.display(),
                "failed to start theme file watch: {err}"
            );
            return None;
        }
    };

    cx.spawn(async move |cx| {
        while let Some(read) = rx.recv().await {
            let doc = match read {
                Ok(doc) => doc,
                Err(why) => {
                    if workspace
                        .update(cx, |ws, cx| tell_saved(ws, mode, why, cx))
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
            };
            // `mode` is fixed to whichever mode this watch was started for
            // (this file's own path is `theme_file_name(mode)`); the
            // document's own `variant` field is metadata, not re-consulted
            // here, so a hand-edited file with a mismatched `variant`
            // string still applies to the mode it's actually *watched*
            // under rather than silently going to the wrong palette.
            let updated = cx.update(|cx| {
                let mut palette = TokenPalette::built_in(mode);
                palette.apply_overrides(&doc.color, &doc.syntax, &doc.spacing);
                palette.install(cx);
            });
            if updated.is_err() {
                break; // App shut down mid-reload.
            }
            let notified = workspace.update(cx, |ws, cx| {
                tell_saved(ws, mode, None, cx);
                cx.notify();
            });
            tracing::info!(target: "duet_ui::theme_controller", "theme file hot-reload applied");
            if notified.is_err() {
                break;
            }
        }
    })
    .detach();

    Some(watcher)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<ThemeTokensDocument, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("duet-dark.toml");
        std::fs::write(&path, text).unwrap();
        duet_config::theme::load_tokens(&path).and_then(|file| file.typed())
    }

    #[test]
    fn a_theme_file_that_cannot_be_used_is_told_in_one_line() {
        let path = Path::new("/somewhere/duet-dark.toml");
        for (text, says) in [
            ("schema_version = 1\n[color\n", "line 2, column "),
            (
                "schema_version = 1\ncolor = 3\n",
                "line 2, column 9: a section is expected here, not the number 3",
            ),
        ] {
            let err = read(text).unwrap_err();
            assert!(!is_missing(&err));
            for told in [unusable_text(path, &err), not_reloaded_text(path, &err)] {
                assert!(told.starts_with("The theme file duet-dark.toml "), "{told}");
                assert!(told.contains(says), "{told}");
                assert_eq!(told.lines().count(), 1, "{told}");
            }
        }
        let none = duet_config::theme::load_tokens(Path::new("/nowhere/at/all.toml"));
        assert!(none.is_err_and(|err| is_missing(&err)));
    }
}
