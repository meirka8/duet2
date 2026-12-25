// SPDX-License-Identifier: MIT
//! T-5.2.7's two link-creation dialogs (FR-OPS-01,
//! `docs/commands.md`'s `ops.create_symlink`/`ops.create_hardlink` rows):
//! one [`LinkDialogState`] type driving both, distinguished by a
//! [`LinkKind`] captured at open time.
//!
//! One type rather than two because the two dialogs differ in exactly
//! three places -- their title, which planner runs, and which `JobKind`
//! gets enqueued -- and are identical in every other respect (a single
//! source entry, a single editable link path, the same Enter/Escape
//! handling, the same off-thread plan-and-enqueue). Two near-identical
//! `Render` impls would have been a copy, not an abstraction.
//!
//! # Keybindings: this codebase's own defaults, not verified TC chords
//!
//! `docs/commands.md` catalogues both commands, but `docs/keymap-tc.csv`
//! -- the TC keymap *survey*, and the only source of "known" bindings in
//! this repo -- has no row for either, so there is no Total Commander
//! chord to match here. `Ctrl+Shift+S` (Symlink) and `Ctrl+Shift+H`
//! (Hardlink) are this codebase's own reasonable defaults, chosen for the
//! obvious mnemonic and confirmed unclaimed against every other
//! `KeyBinding::new` call site in this crate. Same disclosed-default
//! pattern `NavigateHome`'s `Alt+Home`, `OpenCommandPalette`'s
//! `Ctrl+Shift+P` and the hotlist's own `Ctrl+Shift+D` already establish.
//! The bindings themselves live in `workspace::bind_workspace_keys`
//! alongside every other overlay-opening chord.
//!
//! # Disclosed scope boundary: one entry, not a selection
//!
//! Both dialogs operate on the **cursor entry** only
//! (`FileTableDelegate::cursor_entry_name()`), not on a multi-selection --
//! deliberately, and worth stating rather than leaving as a silent
//! limitation. `duet_ops::plan_symlink`/`plan_hardlink` are single-step
//! planners with no multi-source concept; "one link per selected file"
//! would mean batching several `Step::Symlink`/`Step::Link` into one
//! `Plan` and deciding each link's own name, which is real design work
//! this task's AC (which does not mention links at all beyond "create
//! symlink/hardlink dialogs") does not ask for. A later task can widen
//! this without changing anything here except how `source` is resolved.
//!
//! # The symlink target is a plain absolute path
//!
//! `plan_symlink` stores its `target` string in the link *verbatim*, never
//! resolving it -- so the choice of what string to store is this dialog's,
//! and it is simply the source entry's own absolute path
//! (`duet_vfs::local::local_path`, which refuses a source that is not on the
//! local disk; `VPath`'s `Display` impl produces the URI form
//! `file:///...`, which is right for error messages and wrong for a
//! symlink target). No relative-path computation and no
//! absolute/relative toggle: the simplest thing that is unambiguously
//! correct wherever the link ends up. A "relative link" option is a
//! reasonable later addition, not something this task's AC asks for.
//!
//! # Overlay architecture and keyboard handling
//!
//! Identical to `crate::mkdir_dialog`'s -- see that module's doc comment,
//! and `copy_move_dialog.rs`'s for the full "why Enter/Escape need no
//! `KeyBinding` of this module's own" reasoning.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_ops::{ConflictResolver, JobKind, QueueManager, plan_hardlink, plan_symlink};
use duet_types::VPath;
use duet_widgets::input::{Escape, Input, InputEvent, InputState};
use duet_widgets::theme::TokenPalette;
use gpui::{
    AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Styled as _, Subscription, WeakEntity, Window, div, px,
};

use crate::dialog_job::{
    Handover, JobStart, Planning, Plans, focus_at_end, hint_or_preparing, planning_cover, prepare,
    start_job,
};
use crate::file_table::local_vpath;
use crate::flat_source::FlatSource;
use crate::workspace::{NoticeLevel, Workspace};

/// Which of the two link commands opened this dialog. Fixed at open time
/// -- there is deliberately no in-dialog toggle between the two: a symlink
/// and a hardlink are different enough operations (different constraints,
/// different failure modes, a directory source legal for one and rejected
/// at plan time by the other) that flipping between them mid-dialog would
/// be a footgun, not a convenience.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkKind {
    Symlink,
    Hardlink,
}

impl LinkKind {
    fn noun(self) -> &'static str {
        match self {
            LinkKind::Symlink => "symlink",
            LinkKind::Hardlink => "hardlink",
        }
    }

    fn job_kind(self) -> JobKind {
        match self {
            LinkKind::Symlink => JobKind::CreateSymlink,
            LinkKind::Hardlink => JobKind::CreateHardlink,
        }
    }
}

/// `Ctrl+Shift+S` / `Ctrl+Shift+H`'s dialog. See the module doc comment
/// for the full architecture; `Workspace::open_link_dialog` is the only
/// constructor call site and has already resolved everything below.
pub(crate) struct LinkDialogState {
    kind: LinkKind,
    /// The cursor entry's already-resolved absolute path, captured at open
    /// time and not editable -- there is nothing to browse for here, it is
    /// always whatever the cursor was on.
    source: VPath,
    /// The source's own basename, for the title line.
    source_name: String,
    /// The editable half: where the new link itself goes. Pre-filled with
    /// the *other* panel's current directory plus `source_name`, matching
    /// F5/F6's own "destination defaults to the other panel" convention.
    link_path: Entity<InputState>,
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

impl Plans for LinkDialogState {
    fn planning(&mut self) -> &mut Planning {
        &mut self.planning
    }
}

impl LinkDialogState {
    /// T-6.1.13: see the `flat` field.
    pub(crate) fn set_flat_source(&mut self, flat: Option<FlatSource>) {
        self.flat = flat;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        kind: LinkKind,
        source: VPath,
        source_name: String,
        initial_link_path: String,
        workspace: WeakEntity<Workspace>,
        tokio_handle: tokio::runtime::Handle,
        queue: Arc<QueueManager>,
        state_dir: Option<PathBuf>,
        conflict_resolver: Arc<dyn ConflictResolver>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let link_path = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial_link_path)
                .placeholder("Path of the new link")
        });
        let _subscriptions = vec![cx.subscribe_in(&link_path, window, Self::on_link_path_event)];
        link_path.update(cx, |state, cx| focus_at_end(state, window, cx));

        Self {
            kind,
            source,
            source_name,
            link_path,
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
    pub(crate) fn kind(&self) -> LinkKind {
        self.kind
    }

    #[cfg(test)]
    pub(crate) fn source(&self) -> &VPath {
        &self.source
    }

    #[cfg(test)]
    pub(crate) fn link_path_value(&self, cx: &gpui::App) -> String {
        self.link_path.read(cx).value().to_string()
    }

    /// Test-only: UAT regression check -- see
    /// `MkdirDialogState::destination_cursor_at_end`'s own doc comment.
    #[cfg(test)]
    pub(crate) fn link_path_cursor_at_end(&self, cx: &gpui::App) -> bool {
        let state = self.link_path.read(cx);
        state.cursor() == state.value().len()
    }

    /// Test-only: see `MkdirDialogState::set_destination_value`'s doc
    /// comment for why the tests set the field this way rather than
    /// simulating keystrokes.
    #[cfg(test)]
    pub(crate) fn set_link_path_value(
        &self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.link_path.update(cx, |state, cx| {
            state.set_value(value.to_string(), window, cx);
        });
    }

    fn on_link_path_event(
        &mut self,
        _emitter: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::PressEnter { .. } = event {
            self.confirm(window, cx);
        }
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.planning.end();
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_link_dialog(window, cx);
        });
    }

    /// Enter: plans and enqueues the link, off the UI thread. The two
    /// kinds diverge only here -- `plan_symlink` is pure, synchronous and
    /// infallible (the target string is stored verbatim, so there is
    /// nothing to validate), while `plan_hardlink` `stat`s the source so it
    /// can reject a directory before a doomed job ever reaches the
    /// executor.
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.planning.is_running() {
            return;
        }

        let text = self.link_path.read(cx).value().to_string();
        let Ok(link_path) = local_vpath(Path::new(text.as_str())) else {
            let workspace = self.workspace.clone();
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.push_pending_notice(
                    NoticeLevel::Error,
                    format!("\u{201c}{text}\u{201d} isn't a valid path for the new link."),
                    cx,
                );
            });
            return;
        };
        let Some(state_dir) = self.state_dir.clone() else {
            let workspace = self.workspace.clone();
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.push_pending_notice(
                    NoticeLevel::Error,
                    crate::dialog_job::NO_STATE_DIR.to_string(),
                    cx,
                );
            });
            return;
        };

        let kind = self.kind;
        let source = self.source.clone();
        let work = prepare(
            kind.job_kind(),
            state_dir,
            self.conflict_resolver.clone(),
            self.flat.clone().map(|flat| (flat, vec![source.clone()])),
            move |fs| async move {
                match kind {
                    // See the module doc comment: a plain absolute path,
                    // not the `file://` URI `VPath`'s `Display` renders.
                    LinkKind::Symlink => Ok(plan_symlink(symlink_target(&source)?, link_path)),
                    LinkKind::Hardlink => plan_hardlink(fs.as_ref(), &source, &link_path).await,
                }
            },
        );
        let start = JobStart {
            tokio_handle: self.tokio_handle.clone(),
            queue: self.queue.clone(),
            workspace: self.workspace.clone(),
            handover: Handover::new(),
        };
        let started = |workspace: &mut Workspace, _, cx: &mut Context<Workspace>| {
            workspace.close_link_dialog_deferred(cx)
        };
        start_job(self, start, work, started, window, cx);
    }
}

/// What a symlink to `source` holds: its plain absolute path. A source in
/// another mount (inside an archive) has none and is refused: a link holding
/// its inner path would point at an unrelated local file.
fn symlink_target(source: &VPath) -> Result<String, duet_ops::PlannerError> {
    duet_vfs::local::local_path(source)
        // Lossless: the text of a `VPath` is UTF-8.
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(duet_ops::PlannerError::Vfs)
}

impl Render for LinkDialogState {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = TokenPalette::current(cx);
        let title = format!(
            "Create {} to \u{201c}{}\u{201d} at:",
            self.kind.noun(),
            self.source_name
        );
        let detail = match self.kind {
            LinkKind::Symlink => format!("Target: {}", self.source.inner().as_str()),
            LinkKind::Hardlink => format!("Same inode as: {}", self.source.inner().as_str()),
        };

        div()
            .id("link-dialog")
            .relative()
            .key_context("LinkDialog")
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(div().font_weight(FontWeight::BOLD).child(title))
            .child(Input::new(&self.link_path))
            .child(
                div()
                    .text_size(px(11.))
                    // `min_w(0)` for the same reason `delete_dialog.rs`'s
                    // warning line carries it: a long, unbroken path would
                    // otherwise widen this flex child past the card
                    // instead of wrapping inside it.
                    .min_w(px(0.))
                    .text_color(tokens.color.statusbar_fg)
                    .child(detail),
            )
            .child(hint_or_preparing(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child("Enter to confirm, Esc to cancel"),
                &self.planning,
                "Preparing the link\u{2026} (Esc cancels)",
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
    fn a_symlink_to_something_inside_an_archive_is_refused() {
        let local: VPath = "file:///home/u/a%20b".parse().unwrap();
        assert_eq!(symlink_target(&local).ok().as_deref(), Some("/home/u/a b"));
        let nested: VPath = "zip:file:///a.zip!/etc/hosts".parse().unwrap();
        assert!(matches!(
            symlink_target(&nested),
            Err(duet_ops::PlannerError::Vfs(e)) if e.kind() == duet_types::ErrorKind::Fatal
        ));
    }
}
