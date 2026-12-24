// SPDX-License-Identifier: MIT
//! The F5 (copy) / F6 (move) dialog (T-5.2.1, FR-OPS-01) -- the first
//! thing in `duet-ui` to drive `duet-ops`'s planner/executor/queue
//! (T-5.1.1..T-5.1.13, already real, tested, and merged). This module is
//! only the UI wiring on top: resolving what to operate on, a destination
//! field with a narrow, disclosed form of Tab-completion, a small set of
//! TC-standard options, and handing the result to
//! `duet_ops::QueueManager::enqueue`.
//!
//! # Overlay architecture
//!
//! Mirrors `crate::hotlist`'s `HotlistDelegate`/`Workspace::hotlist`
//! shape (see that module's own doc comment for the full reasoning) with
//! one structural difference: the hotlist overlay's real content is a
//! `duet_widgets::list::List` over a `ListDelegate`, so `Workspace` owns a
//! `ListState<HotlistDelegate>`. This dialog has no list to browse -- a
//! destination text field plus a few keyboard-toggled options -- so
//! there's no upstream widget whose `Delegate` trait this can slot into.
//! [`CopyMoveDialogState`] is instead a small, hand-rolled `Render`-
//! implementing view of its own (the same shape `Panel`/`FileTable`
//! already are), and `Workspace` holds `Option<Entity<CopyMoveDialogState>>`
//! directly rather than wrapping it in a upstream `*State` type.
//! `workspace::copy_move_dialog_overlay` builds the actual backdrop/card
//! chrome around it, identical to `hotlist_overlay`'s own (`.occlude()` on
//! both layers, `.on_mouse_down_out` on the card -- see that function's
//! doc comment for the real regression this pattern exists to avoid: a
//! click falling through to the panel underneath while the overlay stayed
//! rendered but no longer the thing anything was actually talking to).
//!
//! # Catching Enter/Escape/Tab inside the destination field
//!
//! `duet_widgets::input::InputState` (a passthrough facade over the
//! underlying `gpui-component` crate's own `input::InputState`, per R-G7)
//! already binds all three within its own `"Input"` key context
//! (`gpui-component-0.5.1/src/input/state.rs`):
//!
//! - **Enter** always emits `InputEvent::PressEnter` (even though, for a
//!   single-line field, it also lets the bound `Enter` action itself
//!   propagate) -- confirmed by reading `InputState::enter`'s body. So
//!   [`CopyMoveDialogState::new`] subscribes to `destination`'s events via
//!   `cx.subscribe_in` and treats `PressEnter` as confirm, rather than
//!   fighting the action-bubbling for a bound `"enter"` keystroke.
//! - **Escape** propagates unconditionally as long as `clean_on_escape`
//!   is left at its default `false` (confirmed by reading
//!   `InputState::escape`'s body) -- this dialog never sets it, so Escape
//!   always bubbles, unhandled, up the view tree as the *action instance*
//!   `duet_widgets::input::Escape`. [`CopyMoveDialogState::render`]
//!   registers its own `.on_action::<Escape>` on the card's own render
//!   root to catch that bubbled dispatch.
//! - **Tab**, for a *single-line* input, resolves to `IndentInline`
//!   (`InputState`'s own `"tab"` binding), whose handler
//!   (`InputMode::is_indentable()` is `false` for a single-line field)
//!   calls `cx.propagate()` immediately and does nothing -- confirmed by
//!   reading `gpui-component-0.5.1/src/input/indent.rs`. `IndentInline`
//!   then bubbles exactly like `Escape` above, and
//!   `gpui-component-0.5.1/src/input/search.rs`'s own `SearchPanel`
//!   already establishes this "catch the bubbled `IndentInline`" pattern
//!   for Tab-completion inside a search box -- this dialog mirrors it.
//!
//! None of the three needs a `KeyBinding` registered anywhere in this
//! module -- the binding already exists inside `InputState`'s own
//! `"Input"` context (installed once, at app start, by
//! `duet_widgets::init`, which forwards to the underlying widget crate's
//! own top-level init, in turn initializing its `input` module); this
//! module only ever registers `on_action` handlers for the *bubbled,
//! already-existing* action types. The dialog's own options (conflict
//! policy / verify / queue-vs-run) are the only bindings this module adds
//! (`bind_copy_move_dialog_keys`), deliberately chosen as `Ctrl+<key>`
//! chords unclaimed anywhere else in this app's keymap and unlikely to
//! ever be typed into a path -- plain digits are deliberately *not* used
//! for the conflict-policy choice, since those need to keep working as
//! ordinary characters inside the destination field itself.
//!
//! # Tab-completion: a disclosed scope cut, not an oversight
//!
//! "Destination with completion" (this task's own AC) is satisfied here
//! by the narrowest form that's honest without inventing new I/O this
//! task doesn't ask for in enough detail to justify: on Tab, split the
//! current text into a candidate parent directory and a partial last
//! segment ([`split_parent_prefix`]); if that parent exactly equals
//! either panel's *already-loaded* folder, look up that panel's
//! already-in-memory `DirectoryModel::ordered_names()` for names starting
//! with the prefix ([`complete_against_model`]). Exactly one match
//! completes the field (plus a trailing `/` for a directory); zero or
//! multiple matches is a silent no-op -- no popup, no cycling, no new
//! directory listing kicked off. A real completion popup (browsing
//! directories the destination doesn't already have loaded) is left for
//! a later task.
//!
//! # What this dialog deliberately does not do
//!
//! Live per-conflict prompting is *not* this dialog's own job (T-5.2.3
//! built it as `crate::conflict_dialog::ConflictDialogState`, a separate
//! overlay `Workspace` opens on demand). This dialog only chooses *whether*
//! that prompt is used, through its [`ConflictChoice`]:
//!
//! - [`ConflictChoice::Ask`] hands `QueueManager::enqueue` the workspace's
//!   one live, UI-backed `ConflictResolver`, so every conflict reaches the
//!   prompt (where all seven `ConflictPolicy` answers, and "apply to all",
//!   are offered).
//! - [`ConflictChoice::Policy`] hands it `None` and makes the policy the
//!   plan's `PlanOptions::default_conflict`, so every conflict is resolved
//!   by that policy with no prompt. Passing the resolver here too would be
//!   wrong: `duet_ops::executor::resolve_conflict` consults a resolver
//!   *before* the job-level default, so the default would never apply
//!   (the G3 gate report's finding, fixed here).
//!
//! The choice starts from `operations.default_conflict_policy`
//! ([`ConflictChoice::from_setting`]), which defaults to `"ask"`: an
//! overwrite is never reached unless the user chose it, here or in
//! `settings.toml`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_index::DirectoryModel;
use duet_ops::{
    CancelToken, ConflictPolicy, ConflictResolver, JobKind, PlanOptions, PlannerError,
    QueueManager, plan_copy, plan_move,
};
use duet_types::{EntryKind, VPath};
use duet_vfs::{FileSystem, LocalFs};
use duet_widgets::input::{Escape, IndentInline, Input, InputEvent, InputState};
use duet_widgets::theme::TokenPalette;
use gpui::{
    App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, Styled as _, Subscription, WeakEntity, Window, actions,
    div, px,
};

use gpui::prelude::FluentBuilder as _;

use crate::delete_dialog::whole_name_line;
use crate::file_table::{FileTableDelegate, local_vpath};
use crate::flat_source::{FlatSource, STILL_LISTING, check_flat, single_name};
use crate::location::name_for_title;
use crate::workspace::Workspace;

// This dialog's own options -- see the module doc comment's "Catching
// Enter/Escape/Tab" section for why Enter/Escape/Tab themselves need no
// binding here. `Ctrl+0/1/2/3` for the conflict choice (numbered,
// matching the option list `docs/commands.md`'s catalogue has no
// entry for -- this whole dialog's options are this codebase's own
// reasonable defaults, not a verified TC binding survey; TC's own
// per-conflict dialog bindings, `Alt+Y`/`Alt+A`/`Esc`/`Alt+S` in
// `docs/keymap-tc.csv`, apply to a *different*, later dialog -- T-5.2.3's
// live per-conflict prompt -- not this one's blanket default). `Ctrl+K`
// or "checKsum" for verify, `Ctrl+J` for "Job queue" (run now vs.
// queued). `Ctrl+0` is Ask, the per-conflict prompt. None of these six
// collide with any existing binding in this codebase (checked against
// every other `KeyBinding::new` call site; all are scoped to this dialog's
// own key context) and
// none are digits/letters a destination path would ordinarily need to
// type without a modifier held.
actions!(
    duet_copy_move_dialog,
    [
        SetConflictAsk,
        SetConflictSkip,
        SetConflictOverwrite,
        SetConflictAutoRename,
        ToggleVerify,
        ToggleQueued
    ]
);

/// Registers this dialog's own keybindings, scoped to `"CopyMoveDialog"`
/// (set on [`CopyMoveDialogState::render`]'s own root `div`). Called once
/// from `workspace::run`, alongside every other `bind_*_keys` function.
pub(crate) fn bind_copy_move_dialog_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-0", SetConflictAsk, Some("CopyMoveDialog")),
        KeyBinding::new("ctrl-1", SetConflictSkip, Some("CopyMoveDialog")),
        KeyBinding::new("ctrl-2", SetConflictOverwrite, Some("CopyMoveDialog")),
        KeyBinding::new("ctrl-3", SetConflictAutoRename, Some("CopyMoveDialog")),
        KeyBinding::new("ctrl-k", ToggleVerify, Some("CopyMoveDialog")),
        KeyBinding::new("ctrl-j", ToggleQueued, Some("CopyMoveDialog")),
    ]);
}

/// A per-job worker-concurrency hint passed to `QueueManager::enqueue`'s
/// own `concurrency` argument (distinct from the *queue-wide*
/// `max_concurrent` `Workspace` constructs `QueueManager` with -- see
/// that constant's own doc comment). `executor::suggested_concurrency`
/// would give a real, device-aware answer, but needs a `FsProps` probe
/// this dialog has no reason to perform just to open -- `4` matches that
/// function's own non-rotational default, a reasonable, documented
/// placeholder pending real device detection at this call site.
/// `pub(crate)` because `crate::delete_dialog` (T-5.2.6) enqueues its own
/// jobs with the identical, identically-justified value.
pub(crate) const JOB_CONCURRENCY: usize = 4;

/// What the F5/F6 dialog does when a destination name already exists --
/// see the module doc comment's "What this dialog deliberately does not
/// do" section for how each choice reaches `duet-ops`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConflictChoice {
    /// Open the per-conflict prompt for each conflict.
    Ask,
    /// Resolve every conflict with this policy, without a prompt.
    Policy(ConflictPolicy),
}

impl ConflictChoice {
    /// Maps `operations.default_conflict_policy` (`docs/config-schema.md`)
    /// to the dialog's starting choice. `"rename"` maps to [`Self::Ask`]:
    /// `RenameTarget` needs a name typed by the user, and the prompt is
    /// where that happens (as a job-level default with no prompt it fails
    /// every conflicting step). An unrecognised value also maps to
    /// [`Self::Ask`], the choice that never changes a file unasked.
    pub(crate) fn from_setting(value: &str) -> Self {
        match value {
            "skip" => Self::Policy(ConflictPolicy::Skip),
            "overwrite" => Self::Policy(ConflictPolicy::Overwrite),
            "overwrite_if_older" => Self::Policy(ConflictPolicy::OverwriteIfOlder),
            "overwrite_if_different_size" => Self::Policy(ConflictPolicy::OverwriteIfDifferentSize),
            "auto_rename" => Self::Policy(ConflictPolicy::AutoRename),
            "abort" => Self::Policy(ConflictPolicy::Abort),
            _ => Self::Ask,
        }
    }

    /// The dialog's label for this choice.
    fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Policy(ConflictPolicy::Skip) => "Skip",
            Self::Policy(ConflictPolicy::Overwrite) => "Overwrite",
            Self::Policy(ConflictPolicy::OverwriteIfOlder) => "Overwrite if older",
            Self::Policy(ConflictPolicy::OverwriteIfDifferentSize) => "Overwrite if size differs",
            Self::Policy(ConflictPolicy::RenameTarget) => "Rename",
            Self::Policy(ConflictPolicy::AutoRename) => "Auto-rename",
            Self::Policy(ConflictPolicy::Abort) => "Stop the job",
        }
    }

    /// Whether this choice replaces existing files without asking -- the
    /// dialog shows it in the theme's warning colour (the label itself
    /// still says so; colour is not the only signal).
    fn overwrites_unasked(self) -> bool {
        matches!(
            self,
            Self::Policy(
                ConflictPolicy::Overwrite
                    | ConflictPolicy::OverwriteIfOlder
                    | ConflictPolicy::OverwriteIfDifferentSize
            )
        )
    }

    /// The plan's job-level default and the resolver to hand
    /// `QueueManager::enqueue` for this choice: the live prompt only for
    /// [`Self::Ask`] (the default policy is then never consulted, since a
    /// resolver always answers first), otherwise no resolver and the
    /// chosen policy as the default. `Policy(RenameTarget)` is treated as
    /// Ask: without a prompt there is no new name, and the executor would
    /// fail every conflicting step.
    fn engine_inputs(
        self,
        live_resolver: &Arc<dyn ConflictResolver>,
    ) -> (ConflictPolicy, Option<Arc<dyn ConflictResolver>>) {
        match self {
            Self::Ask | Self::Policy(ConflictPolicy::RenameTarget) => {
                (ConflictPolicy::Skip, Some(Arc::clone(live_resolver)))
            }
            Self::Policy(policy) => (policy, None),
        }
    }
}

/// F5/F6's dialog (T-5.2.1): destination field, a narrow set of
/// TC-standard options, and the confirm/cancel actions that hand off to
/// `duet-ops`. See the module doc comment for the full architecture.
pub(crate) struct CopyMoveDialogState {
    kind: JobKind,
    /// Resolved once, at open time, by `Workspace::open_copy_move_dialog`
    /// -- see `resolve_source_names`'s doc comment for the selection-or-
    /// cursor-fallback logic that produced these.
    sources: Vec<VPath>,
    destination: Entity<InputState>,
    conflict_choice: ConflictChoice,
    verify: bool,
    /// `false` = run now (`enqueue`'s `priority: 0`), `true` = queued
    /// (`priority: 10`) -- `QueueManager`'s own doc comment: "lower runs
    /// first," so queuing something is choosing a *worse* (higher)
    /// priority than whatever's already running now, not a separate
    /// concept from priority itself.
    queued: bool,
    /// Guards against a double-`Enter` re-entering `confirm` while a
    /// previous plan is still being computed off the UI thread -- there's
    /// no progress indicator in this dialog (T-5.2.2's job), so nothing
    /// else stops a second Enter from starting a second, redundant
    /// `plan_copy`/`plan_move` against the same sources.
    planning_in_progress: bool,
    workspace: WeakEntity<Workspace>,
    tokio_handle: tokio::runtime::Handle,
    queue: Arc<QueueManager>,
    /// `duet_config::paths::duet_state_dir()`'s result, captured once at
    /// open time -- `None` under the same rare XDG-resolution failure
    /// `Workspace`'s other config paths already tolerate. `confirm`
    /// refuses to enqueue (with a toast, dialog left open) rather than
    /// guessing a fallback location for a job's crash-safety journal.
    state_dir: Option<PathBuf>,
    /// T-5.2.3: the live, interactive `ConflictResolver` `Workspace`
    /// itself owns one instance of (see that struct's own
    /// `conflict_resolver` field) -- handed to `QueueManager::enqueue` by
    /// `Self::confirm` only when `conflict_choice` is
    /// [`ConflictChoice::Ask`]. See the module doc comment's "What this
    /// dialog deliberately does not do" section.
    conflict_resolver: Arc<dyn ConflictResolver>,
    /// T-6.1.13: set when the sources come from a flat listing (a branch
    /// view or fed search results) -- see `crate::flat_source`.
    flat: Option<FlatSource>,
    /// Keeps `destination`'s `PressEnter` subscription alive for as long
    /// as this view exists -- dropped (and the subscription cancelled)
    /// when `Workspace` sets `copy_move_dialog` back to `None`.
    _subscriptions: Vec<Subscription>,
}

impl CopyMoveDialogState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        kind: JobKind,
        sources: Vec<VPath>,
        initial_destination: String,
        workspace: WeakEntity<Workspace>,
        tokio_handle: tokio::runtime::Handle,
        queue: Arc<QueueManager>,
        state_dir: Option<PathBuf>,
        conflict_resolver: Arc<dyn ConflictResolver>,
        initial_conflict_choice: ConflictChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let destination = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial_destination)
                .placeholder("Destination directory")
        });
        let _subscriptions =
            vec![cx.subscribe_in(&destination, window, Self::on_destination_event)];
        destination.update(cx, |state, cx| state.focus(window, cx));

        Self {
            kind,
            sources,
            destination,
            conflict_choice: initial_conflict_choice,
            verify: false,
            queued: false,
            planning_in_progress: false,
            workspace,
            tokio_handle,
            queue,
            state_dir,
            conflict_resolver,
            flat: None,
            _subscriptions,
        }
    }

    /// T-6.1.13: the sources come from this flat listing: the folders
    /// between it and each source are checked before planning, and the
    /// dialog says when the listing is not complete yet.
    pub(crate) fn set_flat_source(&mut self, flat: Option<FlatSource>) {
        self.flat = flat;
    }

    /// Test-only: exposes `kind`/`sources`/`destination`'s live text so
    /// `workspace.rs`'s F5/F6 tests can assert the dialog opened with the
    /// right defaults without reaching into otherwise-private fields --
    /// same reasoning as `FileTable::new_tab_handler`'s own `#[cfg(test)]`
    /// accessor.
    #[cfg(test)]
    pub(crate) fn kind(&self) -> JobKind {
        self.kind
    }

    #[cfg(test)]
    pub(crate) fn sources(&self) -> &[VPath] {
        &self.sources
    }

    #[cfg(test)]
    pub(crate) fn conflict_choice(&self) -> ConflictChoice {
        self.conflict_choice
    }

    #[cfg(test)]
    pub(crate) fn destination_is_focused(&self, window: &Window, cx: &App) -> bool {
        gpui::Focusable::focus_handle(self.destination.read(cx), cx).is_focused(window)
    }

    #[cfg(test)]
    pub(crate) fn destination_value(&self, cx: &App) -> String {
        self.destination.read(cx).value().to_string()
    }

    /// See the module doc comment's "Catching Enter/Escape/Tab" section:
    /// `InputState::enter` always emits `PressEnter`, live-`Window` or
    /// not (this callback always has one -- it only ever fires from a
    /// real keypress). `confirm` itself needs no `Window` -- it only ever
    /// reads/spawns, and defers its one close-path `Window` need (see
    /// `Workspace::close_copy_move_dialog_deferred`'s doc comment) -- so
    /// `_window` here is `subscribe_in`'s callback shape, not something
    /// this handler itself uses.
    fn on_destination_event(
        &mut self,
        _emitter: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::PressEnter { .. } = event {
            self.confirm(cx);
        }
    }

    fn set_conflict_choice(&mut self, choice: ConflictChoice, cx: &mut Context<Self>) {
        self.conflict_choice = choice;
        cx.notify();
    }

    fn toggle_verify(&mut self, cx: &mut Context<Self>) {
        self.verify = !self.verify;
        cx.notify();
    }

    fn toggle_queued(&mut self, cx: &mut Context<Self>) {
        self.queued = !self.queued;
        cx.notify();
    }

    /// Escape: cancel without doing anything, exactly like
    /// `HotlistDelegate::cancel`.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_copy_move_dialog(window, cx);
        });
    }

    /// Tab, inside the destination field -- see the module doc comment's
    /// "Tab-completion" section for the full, deliberately narrow scope.
    fn try_complete_destination(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.destination.read(cx).value().to_string();
        let Some((parent, prefix)) = split_parent_prefix(&text) else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let completed = workspace
            .read(cx)
            .completion_candidate(&parent, &prefix, cx);
        if let Some(completed) = completed {
            self.destination.update(cx, |state, cx| {
                state.set_value(completed, window, cx);
            });
        }
    }

    /// Enter: builds `PlanOptions` from the dialog's current option
    /// state, runs `plan_copy`/`plan_move` off the UI thread
    /// (`tokio_handle`, the established `oneshot`-bridge shape every
    /// other background query in `duet-ui` already uses -- see
    /// `file_table::spawn_directory_load`), and on success hands the
    /// materialised `Plan` to `QueueManager::enqueue` -- also off the UI
    /// thread, in the same spawned task, since `enqueue` synchronously
    /// opens the job's journal file (`Journal::open`, real file I/O) and
    /// design.md §8.2's "main thread does no I/O, ever" applies here just
    /// as much as it does to `plan_copy`/`plan_move` themselves.
    ///
    /// On success the dialog closes immediately without waiting for the
    /// job itself to finish (TC's own "dialog closes, operation proceeds
    /// in background" convention) -- but *does* wait for planning (a
    /// walk of the source tree, not the actual copy) to complete first,
    /// since a failure there (e.g. an unwritable/nonexistent destination)
    /// is something the user can still fix in the same dialog. On
    /// failure the dialog stays open and the error is surfaced via
    /// `Workspace::push_pending_notice` (this callback has no live
    /// `Window` -- see that method's own doc comment for why) rather than
    /// closing and losing the sources/options the user already set up.
    fn confirm(&mut self, cx: &mut Context<Self>) {
        if self.planning_in_progress {
            return;
        }

        let dest_text = self.destination.read(cx).value().to_string();
        let Ok(dest_vpath) = local_vpath(Path::new(dest_text.as_str())) else {
            let workspace = self.workspace.clone();
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.push_pending_notice(
                    crate::workspace::NoticeLevel::Error,
                    format!("\u{201c}{dest_text}\u{201d} isn't a valid destination path."),
                    cx,
                );
            });
            return;
        };
        let Some(state_dir) = self.state_dir.clone() else {
            let workspace = self.workspace.clone();
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.push_pending_notice(
                    crate::workspace::NoticeLevel::Error,
                    crate::dialog_job::NO_STATE_DIR.to_string(),
                    cx,
                );
            });
            return;
        };

        self.planning_in_progress = true;

        let kind = self.kind;
        let sources = self.sources.clone();
        let (default_conflict, conflict_resolver) =
            self.conflict_choice.engine_inputs(&self.conflict_resolver);
        let options = PlanOptions {
            default_conflict,
            verify: self.verify,
            ..PlanOptions::default()
        };
        let priority = if self.queued { 10 } else { 0 };
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let queue = self.queue.clone();
        let workspace = self.workspace.clone();
        let this_entity = cx.entity();
        let flat = self.flat.clone();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tokio_handle.spawn(async move {
            if let Err(message) = check_flat(flat.clone(), &sources).await {
                let _ = tx.send(Err(message));
                return;
            }
            let cancel = CancelToken::new();
            let plan_result = match kind {
                JobKind::Copy => {
                    plan_copy(fs.as_ref(), &sources, &dest_vpath, options, &cancel).await
                }
                JobKind::Move => {
                    plan_move(fs.as_ref(), &sources, &dest_vpath, options, &cancel).await
                }
                other => unreachable!(
                    "the copy/move dialog only ever plans JobKind::Copy/Move, got {other:?}"
                ),
            };
            let outcome = match plan_result {
                Ok(mut plan) => Ok({
                    crate::flat_source::confine_plan(flat.as_ref(), &mut plan, fs.as_ref()).await;
                    queue.enqueue(
                        kind,
                        plan,
                        priority,
                        fs,
                        state_dir,
                        JOB_CONCURRENCY,
                        conflict_resolver,
                    )
                }),
                Err(err) => Err(describe_planner_error(&err)),
            };
            let _ = tx.send(outcome);
        });

        cx.spawn(async move |_this, cx| {
            let outcome = rx.await;
            let _ = this_entity.update(cx, |this, cx| {
                this.planning_in_progress = false;
                cx.notify();
            });
            match outcome {
                Ok(Ok(_job_id)) => {
                    let _ = workspace.update(cx, |workspace, cx| {
                        workspace.close_copy_move_dialog_deferred(cx);
                    });
                }
                Ok(Err(message)) => {
                    let _ = workspace.update(cx, |workspace, cx| {
                        workspace.push_pending_notice(
                            crate::workspace::NoticeLevel::Error,
                            format!("Couldn't plan the operation: {message}"),
                            cx,
                        );
                    });
                }
                Err(_) => {
                    let _ = workspace.update(cx, |workspace, cx| {
                        workspace.push_pending_notice(
                            crate::workspace::NoticeLevel::Error,
                            crate::dialog_job::NOT_STARTED.to_string(),
                            cx,
                        );
                    });
                }
            }
        })
        .detach();
    }
}

impl CopyMoveDialogState {
    /// A single source's name, in a flat listing its path.
    fn single_name(&self) -> Option<String> {
        match (&self.flat, self.sources.as_slice()) {
            (Some(flat), sources) => single_name(&flat.root, sources),
            (None, [only]) => only.inner().file_name().map(str::to_string),
            (None, _) => None,
        }
    }

    /// The question: a single source by name, as in the delete dialog;
    /// several are counted.
    pub(crate) fn headline(&self) -> String {
        let name = self.single_name().map(|name| name_for_title(&name).0);
        let count = self.sources.len();
        match (self.kind, name) {
            (JobKind::Move, Some(name)) => format!("Move \u{201c}{name}\u{201d} to:"),
            (JobKind::Move, None) => format!("Move {count} items to:"),
            (_, Some(name)) => format!("Copy \u{201c}{name}\u{201d} to:"),
            (_, None) => format!("Copy {count} items to:"),
        }
    }
}

impl Render for CopyMoveDialogState {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = TokenPalette::current(cx);
        let title = self.headline();
        let whole_name = self.single_name().and_then(|name| name_for_title(&name).1);
        let conflict_label = self.conflict_choice.label();
        let conflict_color = if self.conflict_choice.overwrites_unasked() {
            tokens.color.warning_fg
        } else {
            tokens.color.statusbar_fg
        };
        let mode_label = if self.queued { "Queued" } else { "Run now" };
        let verify_label = if self.verify { "on" } else { "off" };

        div()
            .id("copy-move-dialog")
            .key_context("CopyMoveDialog")
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(div().font_weight(FontWeight::BOLD).child(title))
            .children(whole_name.map(whole_name_line))
            .when(
                self.flat.as_ref().is_some_and(|f| f.still_listing),
                |this| {
                    this.child(
                        div()
                            .text_size(px(11.))
                            .text_color(tokens.color.warning_fg)
                            .child(STILL_LISTING),
                    )
                },
            )
            .child(Input::new(&self.destination))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(conflict_color)
                    .child(format!(
                        "If a name exists: {conflict_label} (Ctrl+0\u{2013}3)"
                    )),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child("Ctrl+0 Ask, Ctrl+1 Skip, Ctrl+2 Overwrite, Ctrl+3 Auto-rename"),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child(format!(
                        "Verify: {verify_label} (Ctrl+K)    Mode: {mode_label} (Ctrl+J)"
                    )),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child("Enter to confirm, Esc to cancel, Tab to complete the destination"),
            )
            .on_action(cx.listener(|this, _: &Escape, window, cx| this.cancel(window, cx)))
            .on_action(cx.listener(|this, _: &IndentInline, window, cx| {
                this.try_complete_destination(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SetConflictAsk, _window, cx| {
                this.set_conflict_choice(ConflictChoice::Ask, cx);
            }))
            .on_action(cx.listener(|this, _: &SetConflictSkip, _window, cx| {
                this.set_conflict_choice(ConflictChoice::Policy(ConflictPolicy::Skip), cx);
            }))
            .on_action(cx.listener(|this, _: &SetConflictOverwrite, _window, cx| {
                this.set_conflict_choice(ConflictChoice::Policy(ConflictPolicy::Overwrite), cx);
            }))
            .on_action(cx.listener(|this, _: &SetConflictAutoRename, _window, cx| {
                this.set_conflict_choice(ConflictChoice::Policy(ConflictPolicy::AutoRename), cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleVerify, _window, cx| this.toggle_verify(cx)))
            .on_action(cx.listener(|this, _: &ToggleQueued, _window, cx| this.toggle_queued(cx)))
    }
}

/// F5/F6's "what to operate on" resolution (T-5.2.1): every selected
/// entry's name, in display order, or -- if nothing is selected -- the
/// cursor row's own entry, matching how Total Commander (and this app's
/// own context menu, `FileTableDelegate::context_menu`) already treat "no
/// explicit selection" as "the thing the cursor is on." Returns an empty
/// `Vec` if there's nothing usable either way (an empty listing, or the
/// cursor parked on the synthetic ".." row -- see
/// `FileTableDelegate::cursor_entry_name`'s own doc comment for why that
/// case deliberately returns `None` rather than the parent directory's
/// own name).
///
/// A plain function over `&FileTableDelegate` rather than a `Workspace`
/// method specifically so it's unit-testable without any GPUI harness --
/// `FileTableDelegate::new` and every method this calls are plain,
/// GPUI-free Rust (confirmed by reading `file_table.rs`'s own test
/// module, which already constructs delegates this way).
pub(crate) fn resolve_source_names(delegate: &FileTableDelegate) -> Vec<String> {
    let model = delegate.model();
    let selected: Vec<String> = model
        .order()
        .iter()
        .filter_map(|&ix| {
            let id = duet_types::EntryId::new(ix);
            model
                .is_selected(id)
                .then(|| model.entries().name(id).to_string())
        })
        .collect();
    if !selected.is_empty() {
        return selected;
    }
    delegate.cursor_entry_name().into_iter().collect()
}

/// Splits the destination field's current text into a candidate parent
/// directory and the partial last segment to complete -- see the module
/// doc comment's "Tab-completion" section. A trailing `/` means the user
/// hasn't typed anything for the next segment yet, so the whole string is
/// the parent and the prefix is empty (`Path::file_name` would otherwise
/// return `None` for a path ending in `/`, which would wrongly treat
/// "already typed a full directory, hit Tab" as unparseable).
fn split_parent_prefix(text: &str) -> Option<(PathBuf, String)> {
    let path = Path::new(text);
    if text.ends_with('/') {
        return Some((path.to_path_buf(), String::new()));
    }
    let parent = path.parent()?;
    let prefix = path.file_name()?.to_str()?;
    Some((parent.to_path_buf(), prefix.to_string()))
}

/// The actual "does exactly one name in `model` start with `prefix`"
/// check -- factored out from `Workspace::completion_candidate` so it's
/// unit-testable against a plain `DirectoryModel` with no live panel/
/// GPUI state needed, same reasoning as `resolve_source_names`.
/// Case-sensitive, matching the Linux filesystem itself.
pub(crate) fn complete_against_model(
    model: &DirectoryModel,
    parent: &Path,
    prefix: &str,
) -> Option<String> {
    let mut matches = model
        .ordered_names()
        .filter(|(_, name)| name.starts_with(prefix));
    let (id, name) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let mut completed = parent.join(name).to_string_lossy().into_owned();
    if model.entries().kind(id) == EntryKind::Directory && !completed.ends_with('/') {
        completed.push('/');
    }
    Some(completed)
}

/// Renders a [`PlannerError`] for a user-facing toast -- `PlannerError`
/// itself only derives `Debug` (there's no reason for `duet-ops` to carry
/// a `Display` impl purely for these callers), so this is the one place
/// that turns one into a readable message. `pub(crate)` because
/// `crate::delete_dialog` (T-5.2.6) surfaces `plan_delete`'s failures the
/// same way rather than duplicating this match.
pub(crate) fn describe_planner_error(err: &PlannerError) -> String {
    match err {
        PlannerError::Cancelled => "cancelled".to_string(),
        PlannerError::Vfs(e) => e.to_string(),
        PlannerError::NoFileName(path) => format!("{path} has no file name"),
        PlannerError::Trash { target, message } => format!("{target}: {message}"),
        PlannerError::SameFile { source, dest } => format!(
            "{source} and {dest} are the same file; nothing can be copied or moved onto itself"
        ),
    }
}

#[cfg(test)]
mod tests {
    use duet_types::{EntryKind as Kind, Metadata, Timestamp};

    use super::*;
    use crate::file_table::FileTableDelegate;

    fn meta(kind: Kind, size: u64) -> Metadata {
        let mut m = Metadata::minimal(kind);
        m.size = size;
        m.modified = Some(Timestamp::new(0, 0));
        m
    }

    fn model_with(entries: &[(&str, Kind)]) -> DirectoryModel {
        let mut model = DirectoryModel::new();
        for (name, kind) in entries {
            model.entries_mut().push(name, &meta(*kind, 0));
        }
        model.sort_by(duet_index::SortColumn::Name, true);
        model
    }

    // -- resolve_source_names --------------------------------------------

    #[test]
    fn resolve_source_names_prefers_the_real_selection() {
        let model = model_with(&[
            ("a.txt", Kind::File),
            ("b.txt", Kind::File),
            ("c.txt", Kind::File),
        ]);
        let mut delegate = FileTableDelegate::new(model);
        // Select "a.txt" and "c.txt" (rows 0 and 2 in name-ascending
        // order) directly on the model -- `toggle_cursor_selection` is
        // private to `file_table` (keyboard-only), so this goes through
        // `model_mut()` instead, same as `examples/bench_file_table.rs`
        // already does for the same reason (see that method's own doc
        // comment).
        let order = delegate.model().order().to_vec();
        delegate
            .model_mut()
            .select(duet_types::EntryId::new(order[0]));
        delegate
            .model_mut()
            .select(duet_types::EntryId::new(order[2]));

        let mut names = resolve_source_names(&delegate);
        names.sort();
        assert_eq!(names, vec!["a.txt".to_string(), "c.txt".to_string()]);
    }

    #[test]
    fn resolve_source_names_falls_back_to_the_cursor_row_when_nothing_selected() {
        let model = model_with(&[("only.txt", Kind::File)]);
        let delegate = FileTableDelegate::new(model);
        assert_eq!(
            resolve_source_names(&delegate),
            vec!["only.txt".to_string()]
        );
    }

    #[test]
    fn resolve_source_names_is_empty_when_cursor_is_on_the_parent_row() {
        let model = model_with(&[("dir", Kind::Directory)]);
        let mut delegate = FileTableDelegate::new(model);
        delegate.set_has_parent_row(true);
        delegate.move_cursor_to(0); // lands on the synthetic ".." row
        assert!(resolve_source_names(&delegate).is_empty());
    }

    #[test]
    fn resolve_source_names_is_empty_for_an_empty_listing() {
        let delegate = FileTableDelegate::new(DirectoryModel::new());
        assert!(resolve_source_names(&delegate).is_empty());
    }

    // -- split_parent_prefix ---------------------------------------------

    #[test]
    fn split_parent_prefix_splits_a_partial_last_segment() {
        assert_eq!(
            split_parent_prefix("/home/user/doc"),
            Some((PathBuf::from("/home/user"), "doc".to_string()))
        );
    }

    #[test]
    fn split_parent_prefix_treats_a_trailing_slash_as_an_empty_prefix() {
        assert_eq!(
            split_parent_prefix("/home/user/"),
            Some((PathBuf::from("/home/user/"), String::new()))
        );
    }

    // -- complete_against_model -------------------------------------------

    #[test]
    fn complete_against_model_completes_a_single_match() {
        let model = model_with(&[
            ("documents", Kind::Directory),
            ("downloads", Kind::Directory),
        ]);
        let completed = complete_against_model(&model, Path::new("/home/user"), "doc");
        assert_eq!(completed, Some("/home/user/documents/".to_string()));
    }

    #[test]
    fn complete_against_model_appends_no_slash_for_a_file() {
        let model = model_with(&[("report.txt", Kind::File)]);
        let completed = complete_against_model(&model, Path::new("/home/user"), "rep");
        assert_eq!(completed, Some("/home/user/report.txt".to_string()));
    }

    #[test]
    fn complete_against_model_is_a_noop_on_zero_matches() {
        let model = model_with(&[("documents", Kind::Directory)]);
        assert_eq!(
            complete_against_model(&model, Path::new("/home/user"), "zzz"),
            None
        );
    }

    // -- ConflictChoice ---------------------------------------------------

    struct NeverAsked;
    impl ConflictResolver for NeverAsked {
        fn resolve(&self, _prompt: &duet_ops::ConflictPrompt) -> duet_ops::ConflictResolution {
            unreachable!("only handed over, never called, in these tests")
        }
    }

    #[test]
    fn conflict_choice_from_setting_maps_every_documented_value() {
        let cases = [
            ("ask", ConflictChoice::Ask),
            ("skip", ConflictChoice::Policy(ConflictPolicy::Skip)),
            (
                "overwrite",
                ConflictChoice::Policy(ConflictPolicy::Overwrite),
            ),
            (
                "overwrite_if_older",
                ConflictChoice::Policy(ConflictPolicy::OverwriteIfOlder),
            ),
            (
                "overwrite_if_different_size",
                ConflictChoice::Policy(ConflictPolicy::OverwriteIfDifferentSize),
            ),
            // `rename` needs a typed name, which only the prompt asks for.
            ("rename", ConflictChoice::Ask),
            (
                "auto_rename",
                ConflictChoice::Policy(ConflictPolicy::AutoRename),
            ),
            ("abort", ConflictChoice::Policy(ConflictPolicy::Abort)),
        ];
        for (value, expected) in cases {
            assert_eq!(ConflictChoice::from_setting(value), expected, "{value}");
        }
    }

    #[test]
    fn conflict_choice_from_setting_falls_back_to_ask_for_an_unknown_value() {
        assert_eq!(ConflictChoice::from_setting(""), ConflictChoice::Ask);
        assert_eq!(
            ConflictChoice::from_setting("Overwrite"),
            ConflictChoice::Ask
        );
        assert_eq!(ConflictChoice::from_setting("yes"), ConflictChoice::Ask);
    }

    #[test]
    fn ask_hands_the_engine_the_live_prompt() {
        let live: Arc<dyn ConflictResolver> = Arc::new(NeverAsked);
        let (_default, resolver) = ConflictChoice::Ask.engine_inputs(&live);
        assert!(
            resolver.is_some_and(|r| Arc::ptr_eq(&r, &live)),
            "Ask must pass the live resolver"
        );
    }

    #[test]
    fn a_chosen_policy_is_the_default_and_no_prompt_is_passed() {
        let live: Arc<dyn ConflictResolver> = Arc::new(NeverAsked);
        for policy in [
            ConflictPolicy::Skip,
            ConflictPolicy::Overwrite,
            ConflictPolicy::OverwriteIfOlder,
            ConflictPolicy::OverwriteIfDifferentSize,
            ConflictPolicy::AutoRename,
            ConflictPolicy::Abort,
        ] {
            let (default, resolver) = ConflictChoice::Policy(policy).engine_inputs(&live);
            assert_eq!(default, policy);
            assert!(
                resolver.is_none(),
                "{policy:?}: a resolver would be asked before the default ever applies"
            );
        }
    }

    #[test]
    fn a_rename_target_choice_still_gets_the_prompt() {
        let live: Arc<dyn ConflictResolver> = Arc::new(NeverAsked);
        let (_default, resolver) =
            ConflictChoice::Policy(ConflictPolicy::RenameTarget).engine_inputs(&live);
        assert!(
            resolver.is_some(),
            "RenameTarget needs a typed name; it must never reach the engine as a bare default"
        );
    }

    #[test]
    fn only_the_overwriting_choices_are_flagged() {
        assert!(!ConflictChoice::Ask.overwrites_unasked());
        for policy in [
            ConflictPolicy::Overwrite,
            ConflictPolicy::OverwriteIfOlder,
            ConflictPolicy::OverwriteIfDifferentSize,
        ] {
            assert!(
                ConflictChoice::Policy(policy).overwrites_unasked(),
                "{policy:?}"
            );
        }
        for policy in [
            ConflictPolicy::Skip,
            ConflictPolicy::AutoRename,
            ConflictPolicy::Abort,
        ] {
            assert!(
                !ConflictChoice::Policy(policy).overwrites_unasked(),
                "{policy:?}"
            );
        }
    }

    #[test]
    fn complete_against_model_is_a_noop_on_multiple_matches() {
        let model = model_with(&[
            ("documents", Kind::Directory),
            ("downloads", Kind::Directory),
        ]);
        assert_eq!(
            complete_against_model(&model, Path::new("/home/user"), "do"),
            None
        );
    }
}
