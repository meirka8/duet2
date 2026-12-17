// SPDX-License-Identifier: MIT
//! The "Select group" / "Unselect group" dialog (Num + / Num −,
//! FR-SEL-03, `sel.by_mask` / `unsel.by_mask`).
//!
//! One mask field, TC's syntax as `duet_search::NameMask` reads it:
//! several masks separated by spaces or `;` (`*.jpg *.png`), `?` and
//! `[a-z]` classes, `|` to exclude (`*.* | *.bak`), and a word without a
//! wildcard matching names that contain it. Matching ignores case, as TC
//! does.
//!
//! | Key | What it does |
//! | --- | --- |
//! | Enter | Apply the mask to the panel the dialog was opened from |
//! | Esc | Close, changing nothing |
//! | Up / Down | Step through the mask history (newest first) |
//! | Alt+D | Include directories (off by default: TC's Num + selects files) |
//!
//! The field opens holding the newest mask in the history, or `*.*` when
//! there is none. The history (`duet_config::mask_history`, at most
//! `MASK_HISTORY_CAP` masks) is listed under the field; clicking an entry
//! puts it in the field. The workspace owns the history: it reads the file
//! on the core runtime at startup and writes it there after every applied
//! mask, so this module never touches the filesystem.
//!
//! Enter and Escape come from `duet_widgets::input::InputState` itself
//! (see `crate::mkdir_dialog`'s module doc comment). Up and Down are bound
//! in the `MaskDialog > Input` context, after the widget's own bindings,
//! the same way the command line's history recall is.

use duet_search::NameMask;
use duet_widgets::input::{Escape, Input, InputEvent, InputState, Position};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, WeakEntity, Window, actions, div, px,
};

use crate::file_table::FileTable;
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
    /// `NameMask::parse` refused it (in practice only a pattern too big
    /// for the regex engine).
    Invalid(String),
}

pub(crate) fn parse_mask(text: &str) -> MaskOutcome {
    if text.trim().is_empty() {
        return MaskOutcome::Nothing;
    }
    match NameMask::parse(text.trim(), false) {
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
    workspace: WeakEntity<Workspace>,
    _subscriptions: Vec<Subscription>,
}

impl MaskDialogState {
    pub(crate) fn new(
        mode: MaskMode,
        history: Vec<String>,
        target: WeakEntity<FileTable>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial = history
            .first()
            .cloned()
            .unwrap_or_else(|| DEFAULT_MASK.to_string());
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial)
                .placeholder("Mask, e.g. *.jpg *.png")
        });
        let _subscriptions = vec![cx.subscribe_in(&input, window, Self::on_input_event)];
        input.update(cx, |state, cx| {
            state.set_cursor_position(Position::new(0, u32::MAX), window, cx);
        });
        Self {
            mode,
            input,
            include_dirs: false,
            history,
            recall: Recall::default(),
            programmatic_value: None,
            target,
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
        let select = self.mode == MaskMode::Select;
        let include_dirs = self.include_dirs;
        let changed = self
            .target
            .update(cx, |table, cx| {
                table.apply_mask(&mask, include_dirs, select, cx)
            })
            .unwrap_or(0);

        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |ws, cx| {
            ws.record_mask(&text, cx);
            if changed == 0 {
                let message = if select {
                    format!("No unselected name matches \u{201c}{text}\u{201d}.")
                } else {
                    format!("No selected name matches \u{201c}{text}\u{201d}.")
                };
                ws.push_pending_notice(NoticeLevel::Warning, message, cx);
            }
            ws.close_mask_dialog(window, cx);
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
                        this.hover(|style| style.bg(tokens.color.tab_active_bg))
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
                    .hover(|style| style.bg(tokens.color.tab_active_bg))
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
                .occlude()
                .w(px(420.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_mouse_down_out(cx.listener(|this, _event, window, cx| {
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
}
