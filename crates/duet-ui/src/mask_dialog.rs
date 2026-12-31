// SPDX-License-Identifier: MIT
//! The "Select group" / "Unselect group" dialog (Num + / Num −,
//! FR-SEL-03, `sel.by_mask` / `unsel.by_mask`; Shift+Num + opens Select
//! group with "Include directories" flipped on, as TC 11 does).
//!
//! One mask field, TC's syntax as `duet_search::NameMask::parse_exact`
//! reads it: several masks separated by spaces or `;` (`*.jpg *.png`),
//! `?` and `[a-z]` classes, `|` to exclude (`*.* | *.bak`). A word without
//! a wildcard is that exact name (`readme` selects `readme`, not
//! `readme.md`): unlike Find Files there is no "contains" widening here,
//! because selecting too much right before F8 is the risk. Matching
//! ignores case, as TC does.
//!
//! | Key | What it does |
//! | --- | --- |
//! | Enter | Apply the mask to the panel the dialog was opened from |
//! | Esc | Close, changing nothing |
//! | Up / Down | Step through the mask history (newest first) |
//! | Alt+D | Include directories (off by default: TC's Num + selects files) |
//!
//! The field opens holding the newest mask in the history, or `*.*` when
//! there is none, and the recall starts on that entry, so the first Up
//! goes to the one before it. The history (`duet_config::mask_history`, at most
//! `MASK_HISTORY_CAP` masks) is listed under the field; clicking an entry
//! puts it in the field. The workspace owns the history: it reads the file
//! on the core runtime at startup and writes it there after every applied
//! mask, so this module never touches the filesystem.
//!
//! Enter and Escape come from `duet_widgets::input::InputState` itself
//! (see `crate::mkdir_dialog`'s module doc comment). Up and Down are bound
//! in the `MaskDialog > Input` context, after the widget's own bindings,
//! the same way the command line's history recall is.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use duet_config::MaskHistory;
use duet_search::NameMask;
use duet_widgets::input::{Escape, Input, InputEvent, InputState, Position, focus_and_select};
use duet_widgets::layout::{ClearOfNotices as _, ClickOutside as _};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, WeakEntity, Window, actions, div, px,
};

use crate::file_table::{FileTable, MenuListing};
use crate::workspace::{NoticeLevel, Workspace};

actions!(
    duet_mask_dialog,
    [MaskHistoryOlder, MaskHistoryNewer, MaskToggleDirectories]
);

/// How many history entries the dialog lists under the field. The rest
/// are still reachable with Up/Down.
const HISTORY_ROWS: usize = 8;

/// The mask a fresh install opens with.
const DEFAULT_MASK: &str = "*.*";

/// Registers the dialog's chords. Called once from `workspace::run`.
pub(crate) fn bind_mask_dialog_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", MaskHistoryOlder, Some("MaskDialog > Input")),
        KeyBinding::new("down", MaskHistoryNewer, Some("MaskDialog > Input")),
        KeyBinding::new("alt-d", MaskToggleDirectories, Some("MaskDialog")),
    ]);
}

/// Which way the dialog changes the selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaskMode {
    Select,
    Unselect,
}

impl MaskMode {
    fn title(self) -> &'static str {
        match self {
            MaskMode::Select => "Select group",
            MaskMode::Unselect => "Unselect group",
        }
    }
}

/// The workspace's mask history and its file. Saves run on the core
/// runtime; each carries a sequence number and a save that finds a newer
/// one already written does nothing, so two quick confirms can never leave
/// the older list on disk, whatever order the blocking pool runs them in.
pub(crate) struct MaskHistoryStore {
    history: MaskHistory,
    path: Option<PathBuf>,
    last_seq: u64,
    written: Arc<Mutex<u64>>,
}

impl MaskHistoryStore {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        Self {
            history: MaskHistory::default(),
            path,
            last_seq: 0,
            written: Arc::new(Mutex::new(0)),
        }
    }

    pub(crate) fn masks(&self) -> &[String] {
        self.history.masks()
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.history.is_empty()
    }

    /// The file arrived: its entries go after this session's. Returns
    /// whether the session had already recorded masks, in which case the
    /// merged list must be saved (the session's save did not include the
    /// file's entries).
    pub(crate) fn merge_loaded(&mut self, loaded: &MaskHistory) -> bool {
        let had_session_entries = !self.history.is_empty();
        self.history.merge_older(loaded);
        had_session_entries
    }

    pub(crate) fn push(&mut self, mask: &str) {
        self.history.push(mask);
    }

    /// Writes the current list on `tokio`'s blocking pool. `None` when
    /// there is no state directory to write to.
    pub(crate) fn save(
        &mut self,
        tokio: &tokio::runtime::Handle,
    ) -> Option<tokio::sync::oneshot::Receiver<duet_config::Result<()>>> {
        let path = self.path.clone()?;
        self.last_seq += 1;
        let seq = self.last_seq;
        let history = self.history.clone();
        let written = self.written.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio.spawn_blocking(move || {
            let result = write_if_newer(&written, seq, || {
                duet_config::mask_history::save(&path, &history)
            });
            let _ = tx.send(result);
        });
        Some(rx)
    }
}

/// Runs `write` unless a save numbered `seq` or later already succeeded,
/// holding `written` throughout so writes never interleave. Blocking: the
/// caller is on the blocking pool.
fn write_if_newer(
    written: &Mutex<u64>,
    seq: u64,
    write: impl FnOnce() -> duet_config::Result<()>,
) -> duet_config::Result<()> {
    let mut last = written.lock().unwrap_or_else(|e| e.into_inner());
    if *last >= seq {
        return Ok(());
    }
    write()?;
    *last = seq;
    Ok(())
}

/// Up/Down recall over a newest-first history: `None` is the text the
/// user typed (the draft), `Some(i)` the `i`-th newest mask.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Recall {
    position: Option<usize>,
    draft: String,
}

impl Recall {
    /// Up: one mask older. Returns the text to show, or `None` at the
    /// oldest entry (or with no history), where the field is left alone.
    pub(crate) fn older(&mut self, history: &[String], current: &str) -> Option<String> {
        let next = match self.position {
            None => 0,
            Some(i) => i + 1,
        };
        let mask = history.get(next)?;
        if self.position.is_none() {
            self.draft = current.to_string();
        }
        self.position = Some(next);
        Some(mask.clone())
    }

    /// Down: one mask newer, and past the newest back to the draft.
    /// `None` when already on the draft.
    pub(crate) fn newer(&mut self, history: &[String]) -> Option<String> {
        match self.position? {
            0 => {
                self.position = None;
                Some(std::mem::take(&mut self.draft))
            }
            i => {
                self.position = Some(i - 1);
                history.get(i - 1).cloned()
            }
        }
    }

    pub(crate) fn position(&self) -> Option<usize> {
        self.position
    }

    /// The dialog opened on the newest history entry: Up goes on to the
    /// second newest, Down back to an empty field.
    pub(crate) fn on_newest() -> Self {
        Self {
            position: Some(0),
            draft: String::new(),
        }
    }

    /// The user edited the field: whatever is there is the new draft.
    pub(crate) fn reset(&mut self) {
        self.position = None;
        self.draft.clear();
    }
}

/// What confirming `text` should do, decided without GPUI.
#[derive(Debug)]
pub(crate) enum MaskOutcome {
    /// Nothing typed: close without touching the selection or history.
    Nothing,
    Apply(NameMask),
    /// `NameMask::parse_exact` refused it (in practice only a pattern too big
    /// for the regex engine).
    Invalid(String),
}

pub(crate) fn parse_mask(text: &str) -> MaskOutcome {
    if text.trim().is_empty() {
        return MaskOutcome::Nothing;
    }
    match NameMask::parse_exact(text.trim(), false) {
        Ok(mask) => MaskOutcome::Apply(mask),
        Err(err) => MaskOutcome::Invalid(err.to_string()),
    }
}

pub(crate) struct MaskDialogState {
    mode: MaskMode,
    input: Entity<InputState>,
    include_dirs: bool,
    /// The workspace's history as it was when the dialog opened, newest
    /// first.
    history: Vec<String>,
    recall: Recall,
    /// Set while this dialog writes the field itself, so the resulting
    /// `Change` event does not reset the recall position.
    programmatic_value: Option<String>,
    /// The table of the panel that had focus when the dialog opened.
    target: WeakEntity<FileTable>,
    /// What that table showed then: the mask is for those files.
    listing: Option<MenuListing>,
    workspace: WeakEntity<Workspace>,
    _subscriptions: Vec<Subscription>,
}

impl MaskDialogState {
    pub(crate) fn new(
        mode: MaskMode,
        include_dirs: bool,
        history: Vec<String>,
        target: WeakEntity<FileTable>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (initial, recall) = match history.first() {
            Some(newest) => (newest.clone(), Recall::on_newest()),
            None => (DEFAULT_MASK.to_string(), Recall::default()),
        };
        // Whatever `Change` the initial text and cursor placement may emit
        // must not reset the recall position.
        let initial_echo = initial.clone();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial)
                .placeholder("Mask, e.g. *.jpg *.png")
        });
        let _subscriptions = vec![cx.subscribe_in(&input, window, Self::on_input_event)];
        input.update(cx, |state, cx| {
            focus_and_select(state, usize::MAX, window, cx);
        });
        let listing = target
            .read_with(cx, |table, _| table.state().clone())
            .ok()
            .map(|state| state.update(cx, |state, cx| MenuListing::of(state.delegate(), cx)));
        Self {
            mode,
            input,
            include_dirs,
            history,
            recall,
            programmatic_value: Some(initial_echo),
            target,
            listing,
            workspace,
            _subscriptions,
        }
    }

    #[cfg(test)]
    pub(crate) fn mode(&self) -> MaskMode {
        self.mode
    }

    #[cfg(test)]
    pub(crate) fn value(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    #[cfg(test)]
    pub(crate) fn include_dirs(&self) -> bool {
        self.include_dirs
    }

    /// Test-only: types into the field without `simulate_keystrokes`;
    /// see `MkdirDialogState::set_destination_value` for why.
    #[cfg(test)]
    pub(crate) fn set_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |state, cx| {
            state.set_value(value.to_string(), window, cx);
        });
    }

    fn on_input_event(
        &mut self,
        _input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } => self.confirm(window, cx),
            InputEvent::Change => {
                let current = self.input.read(cx).value().to_string();
                if self
                    .programmatic_value
                    .take()
                    .is_some_and(|ours| ours == current)
                {
                    return;
                }
                if self.recall.position().is_some() {
                    self.recall.reset();
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    fn set_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.programmatic_value = Some(text.clone());
        self.input.update(cx, |state, cx| {
            state.set_value(text, window, cx);
            state.set_cursor_position(Position::new(0, u32::MAX), window, cx);
        });
        cx.notify();
    }

    fn history_older(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.input.read(cx).value().to_string();
        if let Some(text) = self.recall.older(&self.history, &current) {
            self.set_text(text, window, cx);
        }
    }

    fn history_newer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.recall.newer(&self.history) {
            self.set_text(text, window, cx);
        }
    }

    fn pick_history(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.history.get(ix).cloned() {
            self.recall.reset();
            self.set_text(text, window, cx);
        }
    }

    fn toggle_dirs(&mut self, cx: &mut Context<Self>) {
        self.include_dirs = !self.include_dirs;
        cx.notify();
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_mask_dialog(window, cx);
        });
    }

    /// Enter: applies the mask to the target table, records it in the
    /// history and closes. A mask the regex engine refuses leaves the
    /// dialog open with the error as a toast.
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().trim().to_string();
        let mask = match parse_mask(&text) {
            MaskOutcome::Nothing => {
                self.cancel(window, cx);
                return;
            }
            MaskOutcome::Invalid(err) => {
                let _ = self.workspace.update(cx, |ws, cx| {
                    ws.push_pending_notice(NoticeLevel::Error, err, cx);
                });
                return;
            }
            MaskOutcome::Apply(mask) => mask,
        };
        if !self.listing.as_ref().is_some_and(|l| l.is_current(cx)) {
            let _ = self.workspace.update(cx, |ws, cx| {
                ws.push_pending_notice(
                    NoticeLevel::Warning,
                    "The listing changed while the dialog was open; nothing was changed."
                        .to_string(),
                    cx,
                );
            });
            self.cancel(window, cx);
            return;
        }
        let reading = self
            .target
            .update(cx, |table, cx| table.tell_still_reading(window, cx));
        if reading.unwrap_or(false) {
            self.cancel(window, cx);
            return;
        }
        let select = self.mode == MaskMode::Select;
        let include_dirs = self.include_dirs;
        let Ok(applied) = self.target.update(cx, |table, cx| {
            table.apply_mask(mask, include_dirs, select, cx)
        }) else {
            self.cancel(window, cx);
            return;
        };

        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |ws, cx| {
            ws.record_mask(&text, cx);
            ws.close_mask_dialog(window, cx);
            // The dialog is gone by the time the match comes back; the
            // outcome is reported by the workspace.
            cx.spawn(async move |ws, cx| {
                let message = match applied.await {
                    Ok(Some(0)) if select => {
                        format!("No unselected name matches \u{201c}{text}\u{201d}.")
                    }
                    Ok(Some(0)) => format!("No selected name matches \u{201c}{text}\u{201d}."),
                    Ok(Some(_)) => return,
                    Ok(None) | Err(_) => format!(
                        "The listing changed before \u{201c}{text}\u{201d} was applied; \
                         nothing was changed. Press the key again."
                    ),
                };
                let _ = ws.update(cx, |ws, cx| {
                    ws.push_pending_notice(NoticeLevel::Warning, message, cx);
                });
            })
            .detach();
        });
    }
}

impl Render for MaskDialogState {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = TokenPalette::current(cx);
        let dirs_state = if self.include_dirs { "on" } else { "off" };
        let recalled = self.recall.position();
        let history_rows = self
            .history
            .iter()
            .take(HISTORY_ROWS)
            .enumerate()
            .map(|(ix, mask)| {
                let current = recalled == Some(ix);
                div()
                    .id(("mask-history", ix))
                    .px_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .when(current, |this| {
                        this.bg(tokens.color.cursor_bg)
                            .text_color(tokens.color.cursor_fg)
                    })
                    .when(!current, |this| {
                        this.hover(|style| {
                            style
                                .bg(tokens.color.tab_active_bg)
                                .text_color(tokens.color.panel_fg_active)
                        })
                    })
                    .child(SharedString::from(mask.clone()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pick_history(ix, window, cx);
                    }))
            })
            .collect::<Vec<_>>();
        let has_history = !history_rows.is_empty();

        div()
            .id("mask-dialog")
            .key_context("MaskDialog")
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(div().font_weight(FontWeight::BOLD).child(self.mode.title()))
            .child(Input::new(&self.input))
            .child(
                div()
                    .id("mask-include-dirs")
                    .px_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| {
                        style
                            .bg(tokens.color.tab_active_bg)
                            .text_color(tokens.color.panel_fg_active)
                    })
                    .when(self.include_dirs, |this| {
                        this.text_color(tokens.color.accent)
                    })
                    .child(SharedString::from(format!(
                        "Include directories: {dirs_state} (Alt+D)"
                    )))
                    .on_click(cx.listener(|this, _, _window, cx| this.toggle_dirs(cx))),
            )
            .when(has_history, |this| {
                this.child(
                    div()
                        .text_size(px(11.))
                        .text_color(tokens.color.statusbar_fg)
                        .child("History (Up/Down):"),
                )
                .child(div().flex().flex_col().children(history_rows))
            })
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child(
                        "Several masks: *.jpg *.png. ? is one character. \
                         | excludes: *.* | *.bak. Enter applies, Esc cancels.",
                    ),
            )
            .on_action(cx.listener(|this, _: &Escape, window, cx| this.cancel(window, cx)))
            .on_action(cx.listener(|this, _: &MaskHistoryOlder, window, cx| {
                this.history_older(window, cx);
            }))
            .on_action(cx.listener(|this, _: &MaskHistoryNewer, window, cx| {
                this.history_newer(window, cx);
            }))
            .on_action(cx.listener(|this, _: &MaskToggleDirectories, _window, cx| {
                this.toggle_dirs(cx);
            }))
    }
}

/// The dialog's backdrop and card -- the same chrome as
/// `workspace::mkdir_dialog_overlay`: a click outside cancels, since
/// nothing has changed until Enter.
pub(crate) fn mask_dialog_overlay(
    state: &Entity<MaskDialogState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    div()
        .id("mask-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            div()
                .id("mask-dialog-card")
                .clear_of_notices()
                .occlude()
                .w(px(420.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_mask_dialog(window, cx);
                })),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> Vec<String> {
        vec!["*.rs".into(), "*.jpg".into(), "*.md".into()]
    }

    #[test]
    fn recall_walks_older_then_back_to_the_draft() {
        let h = history();
        let mut r = Recall::default();
        assert_eq!(r.older(&h, "draft").as_deref(), Some("*.rs"));
        assert_eq!(r.older(&h, "*.rs").as_deref(), Some("*.jpg"));
        assert_eq!(r.older(&h, "*.jpg").as_deref(), Some("*.md"));
        assert_eq!(r.older(&h, "*.md"), None, "stays on the oldest");
        assert_eq!(r.position(), Some(2));
        assert_eq!(r.newer(&h).as_deref(), Some("*.jpg"));
        assert_eq!(r.newer(&h).as_deref(), Some("*.rs"));
        assert_eq!(r.newer(&h).as_deref(), Some("draft"));
        assert_eq!(r.newer(&h), None, "already on the draft");
    }

    #[test]
    fn recall_with_no_history_leaves_the_field_alone() {
        let mut r = Recall::default();
        assert_eq!(r.older(&[], "x"), None);
        assert_eq!(r.position(), None);
        assert_eq!(r.newer(&[]), None);
    }

    #[test]
    fn parse_mask_treats_blank_as_nothing_and_compiles_the_rest() {
        assert!(matches!(parse_mask("   "), MaskOutcome::Nothing));
        let MaskOutcome::Apply(mask) = parse_mask("*.jpg *.png | thumb*") else {
            panic!("a plain mask must compile");
        };
        assert!(mask.matches(b"IMG_1.JPG"), "case-insensitive, as TC");
        assert!(mask.matches(b"a.png"));
        assert!(!mask.matches(b"thumb.png"), "excluded");
        assert!(!mask.matches(b"a.gif"));
    }

    #[test]
    fn recall_opened_on_the_newest_entry_goes_on_to_the_next_one() {
        let h = history();
        let mut r = Recall::on_newest();
        assert_eq!(
            r.older(&h, "*.rs").as_deref(),
            Some("*.jpg"),
            "not *.rs again"
        );
        assert_eq!(r.newer(&h).as_deref(), Some("*.rs"));
        assert_eq!(r.newer(&h).as_deref(), Some(""), "then an empty field");
    }

    #[test]
    fn parse_mask_takes_a_plain_word_as_the_exact_name() {
        let MaskOutcome::Apply(mask) = parse_mask("readme") else {
            panic!("a plain word must compile");
        };
        assert!(mask.matches(b"README"));
        assert!(!mask.matches(b"readme.md"));
    }

    #[test]
    fn an_older_save_never_overwrites_a_newer_one() {
        let written = Mutex::new(0);
        let mut disk = Vec::new();
        write_if_newer(&written, 2, || {
            disk.push(2);
            Ok(())
        })
        .unwrap();
        write_if_newer(&written, 1, || {
            disk.push(1);
            Ok(())
        })
        .unwrap();
        write_if_newer(&written, 3, || {
            disk.push(3);
            Ok(())
        })
        .unwrap();
        assert_eq!(disk, [2, 3], "save 1 ran last and was skipped");
    }

    #[test]
    fn a_failed_save_does_not_count_as_written() {
        let written = Mutex::new(0);
        let failed = write_if_newer(&written, 1, || Err(duet_config::ConfigError::NoStateDir));
        assert!(failed.is_err());
        let mut ran = false;
        write_if_newer(&written, 1, || {
            ran = true;
            Ok(())
        })
        .unwrap();
        assert!(ran);
    }
}
