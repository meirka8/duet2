// SPDX-License-Identifier: MIT
//! T-5.2.7's Shift+F6 "rename in place" dialog (FR-OPS-01,
//! `docs/keymap-tc.csv`'s `ops.rename_in_place` row -- a "known" TC
//! binding: "Rename the file/dir under cursor in place (no move dialog;
//! target directory fixed to current)").
//!
//! # "Selects the stem, not the extension"
//!
//! The field holds the whole name, as Total Commander's does, with the stem
//! selected (`duet_widgets::input::focus_and_select`): the first character
//! typed replaces it and leaves the extension alone, which can still be
//! edited like the rest. Where the extension begins is what
//! `std::path::Path::extension()` says ([`split_stem_extension`]), as for
//! "select same extension": of `a.tar.gz` only `.gz` stays out of the
//! selection, and a dotfile like `.bashrc` has none and is selected whole. So
//! is a folder: what follows a dot in its name says nothing about it.
//!
//! # Scope: the cursor entry, one at a time
//!
//! Unlike F5/F6/F8, this does *not* use
//! `FileTableDelegate::file_targets`' selection-or-cursor
//! fallback. Shift+F6 renames exactly one thing --
//! `docs/commands.md`'s own row says "Rename the cursor entry in place" --
//! so `Workspace::open_rename_dialog` resolves
//! `FileTableDelegate::cursor_entry_name()` and nothing else, whatever is
//! marked; the title says which file that is. Batch
//! renaming is `tool.multi_rename`'s (F2-style multi-rename tool) own,
//! separate command, not this one.
//!
//! # Overlay architecture and keyboard handling
//!
//! Identical to `crate::mkdir_dialog`'s -- see that module's doc comment,
//! and `copy_move_dialog.rs`'s for the full "why Enter/Escape need no
//! `KeyBinding` of this module's own" reasoning.

use std::path::PathBuf;
use std::sync::Arc;

use duet_ops::{ConflictResolver, JobKind, PlanOptions, QueueManager, plan_rename_in_place};
use duet_types::VPath;
use duet_widgets::input::{Escape, InputEvent, InputState, NameField, focus_and_select};
use duet_widgets::theme::TokenPalette;
use gpui::{
    Context, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    Styled as _, Subscription, WeakEntity, Window, div, px,
};

use crate::as_shown::AsShown;
use crate::delete_dialog::why_line;
use crate::dialog_job::{
    Handover, JobStart, NotPrepared, Planning, Plans, checked, hint_or_preparing, planning_cover,
    prepare, start_job,
};
use crate::flat_source::FlatSource;
use crate::workspace::Workspace;

/// Splits an entry name into its stem and its extension, if it has one: the
/// conflict dialog's new name is selected by it too.
///
/// `Path::extension()` decides where the boundary is (so `.bashrc` and
/// `README` both come back as `(whole name, None)`, and `archive.tar.gz`
/// as `("archive.tar", Some("gz"))`).
pub(crate) fn split_stem_extension(name: &str) -> (String, Option<String>) {
    match std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
    {
        // `+ 1` for the `.` that `extension()` excludes; the subtraction
        // cannot underflow, since an extension of length `n` implies a
        // name of length at least `n + 1`.
        Some(ext) => (
            name[..name.len() - ext.len() - 1].to_string(),
            Some(ext.to_string()),
        ),
        None => (name.to_string(), None),
    }
}

/// Shift+F6's dialog. See the module doc comment for the full architecture;
/// `Workspace::open_rename_dialog` is the only constructor call site and
/// has already resolved everything below.
pub(crate) struct RenameDialogState {
    /// The entry being renamed, resolved at open time. Fixed: Shift+F6
    /// never relocates anything, and `plan_rename_in_place` rejects a
    /// `new_name` containing `/` for exactly that reason.
    source: VPath,
    /// The entry's original, complete name -- used for the dialog title
    /// and to detect a confirm that wouldn't change anything.
    original_name: String,
    /// The whole new name.
    name_input: NameField,
    /// What the files were when the key was pressed.
    shown: Option<AsShown>,
    /// See [`crate::file_table::FileTargets::why`].
    why: Vec<String>,
    /// See [`crate::own_removals::started_from`].
    panel: Option<gpui::EntityId>,
    /// Whether the job is being prepared.
    planning: Planning,
    workspace: WeakEntity<Workspace>,
    tokio_handle: tokio::runtime::Handle,
    queue: Arc<QueueManager>,
    state_dir: Option<PathBuf>,
    conflict_resolver: Arc<dyn ConflictResolver>,
    /// T-6.1.13: the flat listing the target comes from, if any: its
    /// folders are checked before planning (`crate::flat_source`).
    flat: Option<FlatSource>,
    _subscriptions: Vec<Subscription>,
}

impl Plans for RenameDialogState {
    fn planning(&mut self) -> &mut Planning {
        &mut self.planning
    }
}

impl RenameDialogState {
    /// See the `panel` field.
    pub(crate) fn set_panel(&mut self, panel: gpui::EntityId) {
        self.panel = Some(panel);
    }

    /// T-6.1.13: see the `flat` field.
    pub(crate) fn set_flat_source(&mut self, flat: Option<FlatSource>) {
        self.flat = flat;
    }

    /// Why the dialog is about a file the user did not choose, if it is.
    pub(crate) fn set_why(&mut self, why: Vec<String>) {
        self.why = why;
    }

    #[cfg(test)]
    pub(crate) fn why(&self) -> &[String] {
        &self.why
    }

    /// What the panel showed of the files.
    pub(crate) fn set_shown(&mut self, shown: AsShown) {
        self.shown = Some(shown);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        source: VPath,
        original_name: String,
        is_folder: bool,
        workspace: WeakEntity<Workspace>,
        tokio_handle: tokio::runtime::Handle,
        queue: Arc<QueueManager>,
        state_dir: Option<PathBuf>,
        conflict_resolver: Arc<dyn ConflictResolver>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let selected = if is_folder {
            usize::MAX
        } else {
            split_stem_extension(&original_name).0.chars().count()
        };
        let name_input = NameField::new(&original_name, "New name", window, cx);
        let _subscriptions = vec![cx.subscribe_in(name_input.state(), window, Self::on_name_event)];
        name_input.state().update(cx, |state, cx| {
            focus_and_select(state, selected, window, cx)
        });

        Self {
            source,
            original_name,
            name_input,
            shown: None,
            why: Vec::new(),
            panel: None,
            planning: Planning::default(),
            workspace,
            tokio_handle,
            queue,
            state_dir,
            conflict_resolver,
            flat: None,
            _subscriptions,
        }
    }

    /// Test-only accessors -- same reasoning as `DeleteDialogState`'s own
    /// `#[cfg(test)]` block.
    #[cfg(test)]
    pub(crate) fn name_value(&self, cx: &gpui::App) -> String {
        self.name_input.value(cx)
    }

    #[cfg(test)]
    pub(crate) fn source(&self) -> &VPath {
        &self.source
    }

    /// Test-only: see `MkdirDialogState::set_destination_value`'s doc
    /// comment for why the tests set the field this way rather than
    /// simulating keystrokes.
    #[cfg(test)]
    pub(crate) fn set_name_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.name_input.set_value(value, window, cx);
    }

    fn on_name_event(
        &mut self,
        _emitter: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } => self.confirm(window, cx),
            InputEvent::Change if self.planning.forget_failure() => cx.notify(),
            _ => {}
        }
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.planning.end();
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_rename_dialog(window, cx);
        });
    }

    /// Enter: plans the rename, enqueues it --
    /// the plan itself is synchronous and infallible-ish
    /// (`plan_rename_in_place` needs no `FileSystem` at all), but it still
    /// goes through `crate::dialog_job::prepare` because
    /// `QueueManager::enqueue` synchronously opens the job's journal file,
    /// and design.md §8.2's "main thread does no I/O, ever" covers that.
    ///
    /// A confirm that doesn't change the name closes the dialog without
    /// enqueuing anything -- renaming `a.txt` to `a.txt` is not an error
    /// worth a toast, but it is also not worth a journal entry and a
    /// `rename(2)` (which under the executor's `Skip` default would be
    /// reported as a skipped step, i.e. visible noise in the operation
    /// manager for a request that meant nothing).
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.planning.takes_enter(cx) {
            return;
        }

        let new_name = self.name_input.value(cx);
        if new_name == self.original_name {
            let workspace = self.workspace.clone();
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.close_rename_dialog_deferred(cx);
            });
            return;
        }
        if new_name.is_empty() {
            self.planning.refuse("A new name is required.");
            cx.notify();
            return;
        }
        let not_a_name = if new_name.contains('/') {
            Some("A name can\u{2019}t contain \u{201c}/\u{201d}. F6 moves to another folder.")
        } else if matches!(new_name.as_str(), "." | "..") {
            Some(
                "\u{201c}.\u{201d} and \u{201c}..\u{201d} can\u{2019}t be names: they mean folders.",
            )
        } else {
            None
        };
        if let Some(why) = not_a_name {
            self.planning.refuse(why);
            cx.notify();
            return;
        }
        let Some(state_dir) = self.state_dir.clone() else {
            self.planning.refuse(crate::dialog_job::NO_STATE_DIR);
            cx.notify();
            return;
        };

        let source = self.source.clone();
        let work = prepare(
            // A rename *is* a move, as far as the queue's own vocabulary
            // goes (`JobKind` has no `Rename` variant, and `plan_move`
            // emits the very same `Step::Rename` for a same-device move) --
            // the operation manager labels this "Move", which is honest.
            JobKind::Move,
            state_dir,
            self.conflict_resolver.clone(),
            self.flat.clone().map(|flat| (flat, vec![source.clone()])),
            move |_fs| async move { plan_rename_in_place(&source, &new_name, PlanOptions::default()) },
        );
        let handover = Handover::new().of_panel(self.panel);
        let work = checked::<NotPrepared, _>(self.shown.clone(), work, handover.token().clone());
        let start = JobStart {
            tokio_handle: self.tokio_handle.clone(),
            queue: self.queue.clone(),
            workspace: self.workspace.clone(),
            handover,
        };
        let started = |workspace: &mut Workspace, _, cx: &mut Context<Workspace>| {
            workspace.close_rename_dialog_deferred(cx)
        };
        start_job(self, start, work, started, window, cx);
    }
}

impl Render for RenameDialogState {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::dialog_job::drawn(self, cx);
        let tokens = TokenPalette::current(cx);
        div()
            .id("rename-dialog")
            .relative()
            .key_context("RenameDialog")
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(
                div()
                    .font_weight(FontWeight::BOLD)
                    .child(format!("Rename \u{201c}{}\u{201d} to:", self.original_name)),
            )
            .children(self.why.iter().cloned().map(|why| why_line(why, tokens)))
            .child(self.name_input.element(cx))
            .child(hint_or_preparing(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child("Enter to confirm, Esc to cancel."),
                &self.planning,
                "Preparing the rename\u{2026} (Esc cancels)",
                tokens,
            ))
            .children(planning_cover(&self.planning))
            .on_action(cx.listener(|this, _: &Escape, window, cx| this.cancel(window, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_an_ordinary_name_at_the_last_dot() {
        assert_eq!(
            split_stem_extension("photo.jpg"),
            ("photo".to_string(), Some("jpg".to_string()))
        );
    }

    /// The `select_same_extension` convention this borrows: only the
    /// *last* dot separates a name from its extension, so a doubly-suffixed
    /// archive has the stem `archive.tar`.
    #[test]
    fn splits_a_double_extension_at_the_last_dot_only() {
        assert_eq!(
            split_stem_extension("archive.tar.gz"),
            ("archive.tar".to_string(), Some("gz".to_string()))
        );
    }

    /// This is the case that makes `Path::extension()` the right primitive
    /// rather than a hand-rolled `rsplit_once('.')`: a dotfile has no
    /// extension, so the whole name is selected.
    #[test]
    fn a_dotfile_has_no_extension() {
        assert_eq!(
            split_stem_extension(".bashrc"),
            (".bashrc".to_string(), None)
        );
    }

    #[test]
    fn an_extensionless_name_is_all_stem() {
        assert_eq!(split_stem_extension("README"), ("README".to_string(), None));
    }

    #[test]
    fn the_split_loses_nothing() {
        for name in [
            "photo.jpg",
            "archive.tar.gz",
            ".bashrc",
            "README",
            "trailing.",
            ".hidden.txt",
        ] {
            let again = match split_stem_extension(name) {
                (stem, Some(ext)) => format!("{stem}.{ext}"),
                (stem, None) => stem,
            };
            assert_eq!(again, name);
        }
    }
}
