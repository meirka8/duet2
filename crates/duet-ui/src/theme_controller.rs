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
//!   `tokio::sync::mpsc` channel, the same executor-bridging shape
//!   `workspace`'s T-4.1.1 demo already established (a channel `Receiver`
//!   polls fine under any executor, GPUI's included -- it only needs a
//!   `Waker`, not a live Tokio runtime underfoot).
//!
//! The UI thread reads no theme file ("the UI thread does no I/O"): both
//! modes' files are read once before the window opens ([`ThemeFiles::load`],
//! part of `workspace::StartupConfig`), and a desktop light/dark switch
//! applies the copy read then at once and re-reads the new mode's file on
//! the core runtime, applying it when it arrives (an edit made while the
//! other mode was active, and so unwatched, is not missed).

use std::path::PathBuf;

use duet_config::ThemeTokensDocument;
use duet_widgets::theme::{Theme, ThemeMode, TokenPalette};
use gpui::{App, Entity, Subscription, Window};

use crate::workspace::Workspace;

/// Keeps the live theme system alive for as long as the window is open.
/// Lives inside [`Workspace`]; dropping it (window close) cancels the
/// appearance observer and stops the file watcher.
pub struct ThemeController {
    mode: ThemeMode,
    active_file: Option<PathBuf>,
    /// Each mode's theme file as read at startup or at the last switch to
    /// that mode (a hot reload applies without updating it; the re-read on
    /// the next switch does).
    files: ThemeFiles,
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
        let active_file = build_and_install(mode, files.get(mode), cx);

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
                let new_active_file = build_and_install(new_mode, cached.as_ref(), cx);
                let new_watch = spawn_file_watch(new_mode, workspace.clone(), cx);
                workspace.update(cx, |ws, cx| {
                    ws.theme_mut().mode = new_mode;
                    ws.theme_mut().active_file = new_active_file;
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
            active_file,
            files,
            _appearance_sub: Some(appearance_sub),
            _file_watch: file_watch,
        }
    }

    pub fn mode(&self) -> ThemeMode {
        self.mode
    }

    pub fn active_file(&self) -> Option<&PathBuf> {
        self.active_file.as_ref()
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

/// Both modes' theme override files (`None` where there is no usable
/// file), read before the window opens -- see this module's doc comment.
#[derive(Debug, Clone, Default)]
pub(crate) struct ThemeFiles {
    dark: Option<ThemeFile>,
    light: Option<ThemeFile>,
}

impl ThemeFiles {
    /// Reads both files. Blocking I/O: never on the UI thread.
    pub(crate) fn load() -> Self {
        Self {
            dark: read_theme_file(ThemeMode::Dark),
            light: read_theme_file(ThemeMode::Light),
        }
    }

    pub(crate) fn get(&self, mode: ThemeMode) -> Option<&ThemeFile> {
        if mode.is_dark() {
            self.dark.as_ref()
        } else {
            self.light.as_ref()
        }
    }

    fn set(&mut self, mode: ThemeMode, file: Option<ThemeFile>) {
        if mode.is_dark() {
            self.dark = file;
        } else {
            self.light = file;
        }
    }
}

impl ThemeController {
    pub(crate) fn files(&self) -> &ThemeFiles {
        &self.files
    }
}

/// Reads `mode`'s theme override file: `None` if there is none (the
/// common case -- Duet ships no built-in themes/*.toml) or it failed to
/// read, parse or match the schema; the built-in default covers all of
/// those, matching `duet-config::watch`'s "a malformed reload does not
/// tear down the running config" posture. Blocking I/O: never on the UI
/// thread.
fn read_theme_file(mode: ThemeMode) -> Option<ThemeFile> {
    let path = resolve_theme_path(mode)?;
    let file = duet_config::theme::load_tokens(&path).ok()?;
    match file.typed() {
        Ok(doc) => Some((path, doc)),
        Err(err) => {
            tracing::warn!(
                target: "duet_ui::theme_controller",
                path = %path.display(),
                "theme file did not match the expected schema, using built-in default: {err}"
            );
            None
        }
    }
}

/// Builds the built-in palette for `mode`, merges `file`'s overrides on
/// top if there is one, installs the result as the process-wide
/// [`TokenPalette`] (and onto `gpui-component`'s own `Theme`), and returns
/// the path of the file that was applied. No I/O.
fn build_and_install(mode: ThemeMode, file: Option<&ThemeFile>, cx: &mut App) -> Option<PathBuf> {
    let mut palette = TokenPalette::built_in(mode);
    let applied_path = file.map(|(path, doc)| {
        palette.apply_overrides(&doc.color, &doc.syntax, &doc.spacing);
        tracing::info!(
            target: "duet_ui::theme_controller",
            path = %path.display(),
            name = %doc.name,
            "loaded custom theme file override"
        );
        path.clone()
    });
    palette.install(cx);
    applied_path
}

/// After a light/dark switch: re-reads `mode`'s file on the core runtime
/// and, when it differs from `cached` (the copy just applied) and `mode`
/// is still the active one, applies it.
fn spawn_reread(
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
            if fresh == cached || ws.theme_mut().mode != mode {
                return;
            }
            let applied = build_and_install(mode, fresh.as_ref(), cx);
            ws.theme_mut().active_file = applied;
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
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<duet_config::ThemeTokensDocument>();

    let watch_result = duet_config::watch::<duet_config::ThemeTokensDocument>(
        path.clone(),
        duet_config::MigrationRegistry::generic_v0_to_v1(),
        duet_config::theme::THEME_SCHEMA_VERSION,
        move |doc| {
            let _ = tx.send(doc);
        },
        {
            let path = path.clone();
            move |err| {
                tracing::warn!(
                    target: "duet_ui::theme_controller",
                    path = %path.display(),
                    "theme file hot-reload error (kept previous palette): {err}"
                );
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
        while let Some(doc) = rx.recv().await {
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
            let notified = workspace.update(cx, |_ws, cx| cx.notify());
            tracing::info!(target: "duet_ui::theme_controller", "theme file hot-reload applied");
            if notified.is_err() {
                break;
            }
        }
    })
    .detach();

    Some(watcher)
}
