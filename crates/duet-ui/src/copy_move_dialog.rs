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
use std::time::Duration;

use duet_index::DirectoryModel;
use duet_ops::{
    ConflictPolicy, ConflictResolver, JobKind, OtherDrive, PlanOptions, PlannerError, QueueManager,
    ShownFolder, Target, plan_copy, plan_move,
};
use duet_types::{EntryKind, VPath};
use duet_vfs::{FileSystem, LocalFs, Vfs};
use duet_widgets::input::{
    Escape, IndentInline, InputEvent, InputState, NameField, focus_and_select,
};
use duet_widgets::theme::TokenPalette;
use gpui::{
    App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, KeyBinding,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, WeakEntity, Window,
    actions, div, px,
};

use gpui::prelude::FluentBuilder as _;

use crate::archives::{Archives, OpenTicket, PasswordNeed, ToUnlock, Why};
use crate::as_shown::AsShown;
use crate::copy_out::{self, ArchiveSource, CopyOut, Found, Held, Reads};
use crate::delete_dialog::{whole_name_line, why_line};
use crate::dialog_job::{
    DestinationNow, Enter, Handover, JobStart, NoPlan, NotPrepared, Planning, Plans, Prepared,
    checked, hint_or_preparing, planning_cover, start_job,
};
use crate::file_table::local_vpath;
use crate::flat_source::{FlatSource, STILL_LISTING, check_flat, single_name};
use crate::location::{name_for_title, title_line};
use crate::password_dialog::Question;
use crate::workspace::{Asking, Workspace};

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
        ToggleQueued,
        GivePassword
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
        KeyBinding::new("alt-p", GivePassword, Some("CopyMoveDialog")),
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
            Self::Policy(ConflictPolicy::OverwriteIfDifferentSize) => "Overwrite if different size",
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
    /// -- see `FileTableDelegate::file_targets`'s doc comment for the selection-or-
    /// cursor-fallback logic that produced these.
    sources: Vec<VPath>,
    destination: NameField,
    conflict_choice: ConflictChoice,
    verify: bool,
    /// `false` = run now (`enqueue`'s `priority: 0`), `true` = queued
    /// (`priority: 10`) -- `QueueManager`'s own doc comment: "lower runs
    /// first," so queuing something is choosing a *worse* (higher)
    /// priority than whatever's already running now, not a separate
    /// concept from priority itself.
    queued: bool,
    /// Whether the job is being prepared.
    planning: Planning,
    workspace: WeakEntity<Workspace>,
    tokio_handle: tokio::runtime::Handle,
    queue: Arc<QueueManager>,
    /// `duet_config::paths::duet_state_dir()`'s result, captured once at
    /// open time -- `None` under the same rare XDG-resolution failure
    /// `Workspace`'s other config paths already tolerate. `confirm`
    /// refuses to enqueue (and the dialog says why) rather than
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
    /// The archive the sources are in, if they are.
    archive: Option<ArchiveSource>,
    /// The next Enter is about the archive as it is now: the user was told that
    /// it is another one.
    archive_as_it_is: bool,
    /// The version of it the last Enter was about. The next one is, too.
    pinned: Option<Vfs>,
    /// The job that waits for what the user says to [`Planning::failure`].
    held: Option<Held>,
    /// While the password is asked for: dropped, the question goes too.
    asking: Option<tokio::sync::watch::Sender<()>>,
    /// How far the archive is opened that the job is prepared from.
    opening: Option<OpenTicket>,
    /// What the files were when the key was pressed.
    shown: Option<AsShown>,
    /// See [`crate::own_removals::started_from`].
    panel: Option<gpui::EntityId>,
    /// See [`crate::file_table::FileTargets::why`].
    why: Vec<String>,
    /// What the field started with.
    initial: String,
    /// The folder that is, and which one it was, as the other panel
    /// shows it. Only what is typed after it is made.
    starts_in: Option<VPath>,
    /// Which folder is meant: at `starts_in`, and wherever the user was told that
    /// it is another one or is gone.
    meant: Vec<Meant>,
    /// The only source is a folder, as its panel shows it.
    one_folder: bool,
    /// Keeps `destination`'s `PressEnter` subscription alive for as long
    /// as this view exists -- dropped (and the subscription cancelled)
    /// when `Workspace` sets `copy_move_dialog` back to `None`.
    _subscriptions: Vec<Subscription>,
}

/// Which folder the one at a path has to be, as far as that is known. It has to be
/// there in any case.
#[derive(Debug, Clone)]
struct Meant {
    folder: VPath,
    which: Option<ShownFolder>,
    /// Or this one, which the user was told of.
    or: Option<ShownFolder>,
}

impl Meant {
    /// The one that decides on `path`: at it, or the nearest above it.
    fn of<'a>(all: &'a [Meant], path: &VPath) -> Option<&'a Meant> {
        let mut above = std::iter::successors(Some(path.clone()), VPath::parent);
        above.find_map(|at| all.iter().find(|meant| meant.folder == at))
    }
}

impl Plans for CopyMoveDialogState {
    fn planning(&mut self) -> &mut Planning {
        &mut self.planning
    }

    /// (One that takes the place of `now` is refused again, whether the panel
    /// shows it by then or not: nobody was told of it.)
    fn destination_was_replaced(&mut self, now: DestinationNow, cx: &mut Context<Self>) {
        let DestinationNow { folder, was, enter } = now;
        let known = self.meant.iter().position(|meant| meant.folder == folder);
        let at = known.unwrap_or_else(|| {
            self.meant.push(Meant {
                folder,
                which: None,
                or: None,
            });
            self.meant.len() - 1
        });
        let meant = &mut self.meant[at];
        meant.which = meant.which.or(was);
        match enter {
            Enter::Also(now) => meant.or = Some(now),
            Enter::Only(now) => (meant.which, meant.or) = (Some(now), None),
            Enter::TheOneBefore => {}
        }
        let _ = self
            .workspace
            .update(cx, |workspace, cx| workspace.request_panel_refresh(cx));
    }

    fn found(&mut self, found: Found, _cx: &mut Context<Self>) {
        match found {
            Found::ArchiveChanged => {
                self.archive_as_it_is = true;
                self.pinned = None;
            }
            Found::Held(held) => {
                self.pinned = Some(held.vfs.clone());
                self.held = Some(held);
            }
        }
    }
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
        let destination = NameField::new(&initial_destination, "Destination directory", window, cx);
        let _subscriptions =
            vec![cx.subscribe_in(destination.state(), window, Self::on_destination_event)];
        destination.state().update(cx, |state, cx| {
            focus_and_select(state, usize::MAX, window, cx)
        });

        let starts_in = local_vpath(Path::new(&initial_destination)).ok();
        Self {
            kind,
            sources,
            destination,
            conflict_choice: initial_conflict_choice,
            verify: false,
            queued: false,
            planning: Planning::default(),
            workspace,
            tokio_handle,
            queue,
            state_dir,
            conflict_resolver,
            flat: None,
            archive: None,
            archive_as_it_is: false,
            pinned: None,
            held: None,
            asking: None,
            opening: None,
            shown: None,
            panel: None,
            why: Vec::new(),
            meant: starts_in
                .iter()
                .map(|folder| Meant {
                    folder: folder.clone(),
                    which: None,
                    or: None,
                })
                .collect(),
            starts_in,
            initial: initial_destination,
            one_folder: false,
            _subscriptions,
        }
    }

    pub(crate) fn kind(&self) -> JobKind {
        self.kind
    }

    /// T-6.1.13: the sources come from this flat listing: the folders
    /// between it and each source are checked before planning, and the
    /// dialog says when the listing is not complete yet.
    pub(crate) fn set_flat_source(&mut self, flat: Option<FlatSource>) {
        self.flat = flat;
    }

    /// The sources are in this archive.
    pub(crate) fn set_archive(&mut self, archive: Option<ArchiveSource>) {
        self.archive = archive;
    }

    /// The file on disk of the archive the sources are in.
    pub(crate) fn archive_file(&self) -> Option<PathBuf> {
        self.archive.as_ref().and_then(ArchiveSource::file)
    }

    fn still_listing(&self) -> bool {
        let archive = self.archive.as_ref();
        self.flat.as_ref().is_some_and(|flat| flat.still_listing)
            || archive.is_some_and(|archive| archive.still_listing)
    }

    #[cfg(test)]
    pub(crate) fn says_still_listing(&self) -> bool {
        self.still_listing()
    }

    /// The panel the files are in.
    pub(crate) fn set_panel(&mut self, panel: gpui::EntityId) {
        self.panel = Some(panel);
    }

    /// What the panel showed of the files.
    pub(crate) fn set_shown(&mut self, shown: AsShown) {
        self.shown = Some(shown);
    }

    /// Why the dialog is about a file the user did not choose, if it is.
    pub(crate) fn set_why(&mut self, why: Vec<String>) {
        self.why = why;
    }

    /// Which folder the one the field started with is.
    pub(crate) fn set_shown_folder(&mut self, which: Option<ShownFolder>) {
        for meant in &mut self.meant {
            if Some(&meant.folder) == self.starts_in.as_ref() {
                meant.which = which;
            }
        }
    }

    /// Whether the only source is a folder, and not a link to one.
    pub(crate) fn set_one_folder(&mut self, one_folder: bool) {
        self.one_folder = one_folder;
    }

    #[cfg(test)]
    pub(crate) fn why(&self) -> &[String] {
        &self.why
    }

    /// Test-only: exposes `kind`/`sources`/`destination`'s live text so
    /// `workspace.rs`'s F5/F6 tests can assert the dialog opened with the
    /// right defaults without reaching into otherwise-private fields --
    /// same reasoning as `FileTable::new_tab_handler`'s own `#[cfg(test)]`
    /// accessor.
    #[cfg(test)]
    pub(crate) fn sources(&self) -> &[VPath] {
        &self.sources
    }

    #[cfg(test)]
    pub(crate) fn conflict_choice(&self) -> ConflictChoice {
        self.conflict_choice
    }

    /// Everything the job is made from, for the tests.
    #[cfg(test)]
    pub(crate) fn chosen(&self, cx: &App) -> String {
        let destination = self.destination_value(cx);
        let (choice, verify, queued) = (self.conflict_choice, self.verify, self.queued);
        format!("{destination} {choice:?} verify {verify} queued {queued}")
    }

    #[cfg(test)]
    pub(crate) fn destination_is_focused(&self, window: &Window, cx: &App) -> bool {
        gpui::Focusable::focus_handle(self.destination.state().read(cx), cx).is_focused(window)
    }

    #[cfg(test)]
    pub(crate) fn set_destination(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.destination.set_value(text, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn destination_value(&self, cx: &App) -> String {
        self.destination.value(cx)
    }

    /// See the module doc comment's "Catching Enter/Escape/Tab" section:
    /// `InputState::enter` always emits `PressEnter`, live-`Window` or
    /// not (this callback always has one -- it only ever fires from a
    /// real keypress).
    fn on_destination_event(
        &mut self,
        _emitter: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } => self.confirm(window, cx),
            InputEvent::Change => self.the_job_is_another(cx),
            _ => {}
        }
    }

    fn set_conflict_choice(&mut self, choice: ConflictChoice, cx: &mut Context<Self>) {
        if self.planning.is_running() {
            return;
        }
        self.conflict_choice = choice;
        if self.held.is_some() {
            self.the_job_is_another(cx);
        }
        cx.notify();
    }

    /// What was said, and the job that waited for an answer, was about what the
    /// dialog had before.
    fn the_job_is_another(&mut self, cx: &mut Context<Self>) {
        self.held = None;
        if self.planning.forget_failure() {
            cx.notify();
        }
    }

    fn toggle_verify(&mut self, cx: &mut Context<Self>) {
        if self.planning.is_running() {
            return;
        }
        self.verify = !self.verify;
        if self.held.is_some() {
            self.the_job_is_another(cx);
        }
        cx.notify();
    }

    fn toggle_queued(&mut self, cx: &mut Context<Self>) {
        if self.planning.is_running() {
            return;
        }
        self.queued = !self.queued;
        cx.notify();
    }

    /// Escape: cancel without doing anything, exactly like
    /// `HotlistDelegate::cancel`.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.planning.end();
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_copy_move_dialog(window, cx);
        });
    }

    /// Tab, inside the destination field -- see the module doc comment's
    /// "Tab-completion" section for the full, deliberately narrow scope.
    fn try_complete_destination(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.planning.is_running() {
            return;
        }
        let text = self.destination.value(cx);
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
            self.destination.set_value(&completed, window, cx);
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
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.planning.takes_enter(cx) {
            return;
        }
        // Nothing could be copied without it.
        if self.held.as_ref().is_some_and(|held| held.nothing_else) {
            self.give_password(window, cx);
            return;
        }
        self.prepare_the_job(true, window, cx);
    }

    /// `goes_on`: the user knows what was said of the job that is held.
    fn prepare_the_job(&mut self, goes_on: bool, window: &mut Window, cx: &mut Context<Self>) {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let dest_text = what_was_typed(&self.destination.value(cx), &self.initial, home.as_deref());
        let Ok(dest_vpath) = local_vpath(Path::new(dest_text.as_str())) else {
            self.planning.refuse(format!(
                "\u{201c}{dest_text}\u{201d} isn't a valid destination path."
            ));
            cx.notify();
            return;
        };
        let Some(state_dir) = self.state_dir.clone() else {
            self.planning.refuse(crate::dialog_job::NO_STATE_DIR);
            cx.notify();
            return;
        };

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
        let archives = Archives::current(&self.tokio_handle, cx);
        let archive = self.archive.as_ref().map(|archive| {
            if let Some(vfs) = self.pinned.clone() {
                Reads::Pinned(vfs)
            } else if self.archive_as_it_is {
                archive.now()
            } else {
                archive.shown()
            }
        });
        let held = self.held.take();
        let held = held.filter(|held| goes_on && !held.nothing_else);
        self.opening = match &archive {
            Some(Reads::Now(_, ticket)) => Some(ticket.clone()),
            _ => None,
        };
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let flat = self.flat.clone();
        let moved = self.sources.clone();
        let starts_in = self.starts_in.clone();
        let meant = Meant::of(&self.meant, &dest_vpath).cloned();

        let handover = Handover::new().of_panel(self.panel);
        let cancel = handover.token().clone();
        let work = async move {
            if let Some(held) = held {
                let mut prepared = copy_out::go_on(&archives, held).await?;
                prepared.priority = priority;
                return Ok(prepared);
            }
            check_flat(flat.clone(), &sources)
                .await
                .map_err(NoPlan::from)?;
            let mut dest = Target::typed(&dest_vpath, &dest_text);
            if let Some(meant) = &meant {
                dest = dest.starting_from(&meant.folder, meant.which);
                dest = dest.or_else(meant.or);
            }
            if let Some(reads) = archive {
                let job = CopyOut {
                    archives,
                    reads,
                    sources,
                    dest,
                    folder: &dest_vpath,
                    options,
                    starts_in,
                };
                let prepare = |plan, vfs| Prepared {
                    kind,
                    plan,
                    priority,
                    fs: Arc::new(vfs),
                    state_dir,
                    resolver: conflict_resolver,
                    goes_on_with: None,
                };
                return job.prepare(&cancel, prepare).await;
            }
            let plan_result = match kind {
                JobKind::Copy => plan_copy(fs.as_ref(), &sources, dest, options, &cancel).await,
                JobKind::Move => plan_move(fs.as_ref(), &sources, dest, options, &cancel).await,
                other => unreachable!(
                    "the copy/move dialog only ever plans JobKind::Copy/Move, got {other:?}"
                ),
            };
            let mut plan = match plan_result {
                Ok(plan) => plan,
                Err(_) if copy_out::is_in_an_archive(&archives, &dest_vpath).await => {
                    return Err(copy_out::into_an_archive(kind));
                }
                Err(err) => return Err(NoPlan::of_typed(kind, &err, starts_in.as_ref()).into()),
            };
            crate::flat_source::confine_plan(flat.as_ref(), &mut plan, fs.as_ref()).await;
            Ok::<_, NotPrepared>(Prepared {
                kind,
                plan,
                priority,
                fs,
                state_dir,
                resolver: conflict_resolver,
                goes_on_with: None,
            })
        };
        let work = checked::<NotPrepared, _>(self.shown.clone(), work, handover.token().clone());
        let start = JobStart {
            tokio_handle: self.tokio_handle.clone(),
            queue: self.queue.clone(),
            workspace: self.workspace.clone(),
            handover,
        };
        let started = move |workspace: &mut Workspace, job, cx: &mut Context<Workspace>| {
            if kind == JobKind::Move {
                workspace.files_go(&moved, job, cx);
            }
            workspace.close_copy_move_dialog_deferred(cx);
        };
        start_job(self, start, work, started, window, cx);
        self.follow_the_opening(cx);
    }

    /// Shows how far an archive is that is opened again.
    fn follow_the_opening(&self, cx: &mut Context<Self>) {
        if self.opening.is_none() {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PROGRESS_EVERY).await;
                let goes_on = this.update(cx, |this, cx| {
                    cx.notify();
                    this.planning.is_running()
                });
                if !goes_on.unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
    }

    /// The line while the job is prepared: one whole message per case.
    fn preparing(&self) -> SharedString {
        match (self.kind, &self.opening) {
            (JobKind::Move, _) => "Preparing the move\u{2026} (Esc cancels)".into(),
            (_, None) => "Preparing the copy\u{2026} (Esc cancels)".into(),
            (_, Some(opening)) => match opening.percent() {
                Some(percent) => {
                    format!("Reading the archive\u{2026} {percent}% (Esc cancels)").into()
                }
                None => "Reading the archive\u{2026} (Esc cancels)".into(),
            },
        }
    }

    /// Alt+P: asks for the password of the first file that is left out for want
    /// of one, and plans again with it.
    fn give_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.planning.is_running() || self.asking.is_some() {
            return;
        }
        let Some((at, lease)) = self.held.as_ref().and_then(|held| held.locked.clone()) else {
            return;
        };
        let (answer, answered) = tokio::sync::oneshot::channel();
        let (asking, wanted) = tokio::sync::watch::channel(());
        let question = Question {
            need: PasswordNeed {
                at: at.clone(),
                why: Why::Missing,
            },
            what: ToUnlock::Copy { at, lease },
            answer,
            wanted,
        };
        self.asking = Some(asking);
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let asked = workspace.update_in(cx, |workspace, window, cx| {
                workspace.ask_password(question, Asking::CopyDialog, window, cx)
            });
            let fits = matches!(asked, Ok(true)) && matches!(answered.await, Ok(Ok(_)));
            let _ = this.update_in(cx, |this, window, cx| {
                this.asking = None;
                if fits {
                    this.planning.forget_failure();
                    this.prepare_the_job(false, window, cx);
                }
            });
        })
        .detach();
    }
}

/// How often the progress shown follows.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);

impl CopyMoveDialogState {
    /// A single source's name, in a flat listing its path.
    fn single_name(&self) -> Option<String> {
        if let Some(archive) = &self.archive {
            return archive.only.clone();
        }
        match (&self.flat, self.sources.as_slice()) {
            (Some(flat), sources) => single_name(&flat.root, sources),
            (None, [only]) => only.inner().file_name().map(str::to_string),
            (None, _) => None,
        }
    }

    /// What becomes of a destination that is not there. (Whether it is, only
    /// the disk could tell.)
    pub(crate) fn what_is_made(&self) -> &'static str {
        if self.sources.len() == 1 && !self.one_folder {
            "A new path is a file\u{2019}s new name. End it with / to make a folder."
        } else {
            "A missing folder will be created."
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
        crate::dialog_job::drawn(self, cx);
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
            .relative()
            .key_context("CopyMoveDialog")
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(title_line(title).font_weight(FontWeight::BOLD))
            .children(self.why.iter().cloned().map(|why| why_line(why, tokens)))
            .children(whole_name.map(whole_name_line))
            .when(self.still_listing(), |this| {
                this.child(
                    div()
                        .text_size(px(11.))
                        .text_color(tokens.color.warning_fg)
                        .child(STILL_LISTING),
                )
            })
            .child(self.destination.element(cx))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child(self.what_is_made()),
            )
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
            .child(hint_or_preparing(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child("Enter to confirm, Esc to cancel, Tab to complete the destination"),
                &self.planning,
                self.preparing(),
                tokens,
            ))
            .children(planning_cover(&self.planning))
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
            .on_action(cx.listener(|this, _: &GivePassword, window, cx| {
                this.give_password(window, cx);
            }))
    }
}

/// The path in the field: without the spaces and line breaks around it, which come
/// with a paste, and with the home folder for `~`, as in the path bar. The text it
/// started with, `initial`, is that of a folder, whose name can end in them.
fn what_was_typed(text: &str, initial: &str, home: Option<&Path>) -> String {
    let blank = [' ', '\t', '\r', '\n'];
    let typed = text.trim_matches(blank);
    let around = text.split_once(initial).filter(|_| !initial.is_empty());
    if around.is_some_and(|(before, after)| {
        before.trim_matches(blank).is_empty() && after.trim_matches(blank).is_empty()
    }) {
        return initial.to_string();
    }
    let rest = typed.strip_prefix('~');
    match rest.filter(|rest| rest.is_empty() || rest.starts_with('/')) {
        // (Not a `..` in it, which can lead through a link.)
        Some(rest) => {
            let home = crate::path_bar::expand_path("~", Path::new("/"), home);
            match home.as_deref().and_then(Path::to_str) {
                Some(home) => format!("{home}{rest}"),
                None => typed.to_string(),
            }
        }
        None => typed.to_string(),
    }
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
/// GPUI state needed.
/// Case-sensitive, matching the Linux filesystem itself.
pub(crate) fn complete_against_model(
    model: &DirectoryModel,
    parent: &Path,
    prefix: &str,
) -> Option<String> {
    let mut matches = model
        .ordered_names()
        // As text, a name that is not valid UTF-8 leads to another folder.
        .filter(|(id, _)| !model.entries().flags(*id).name_lossy())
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

/// Renders a [`PlannerError`] for a user-facing message -- `PlannerError`
/// itself only derives `Debug` (there's no reason for `duet-ops` to carry
/// a `Display` impl purely for these callers), so this is the one place
/// that turns one into a readable message. `pub(crate)` because
/// `crate::delete_dialog` (T-5.2.6) surfaces `plan_delete`'s failures the
/// same way rather than duplicating this match.
pub(crate) fn describe_planner_error(err: &PlannerError) -> String {
    match err {
        PlannerError::Cancelled => "cancelled".to_string(),
        PlannerError::Vfs(e) => crate::plain_errors::why_not_begun(e),
        PlannerError::NoFileName(path) => format!("{path} has no file name"),
        PlannerError::Trash { target, message } => format!("{target}: {message}"),
        PlannerError::SameFile { source, dest } => format!(
            "{source} and {dest} are the same file; nothing can be copied or moved onto itself"
        ),
        PlannerError::IntoItself { folder, dest } => format!(
            "the folder {folder} can\u{2019}t be copied or moved into itself, and {dest} is that \
             folder or in it. Nothing was changed"
        ),
        PlannerError::MountedInside {
            folder,
            mount,
            moved,
        } => {
            let shown = |name: &str| crate::location::escape_for_display(name).into_owned();
            let folder = shown(folder.inner().file_name().unwrap_or("/"));
            let mount = shown(mount);
            match (mount.as_str(), moved) {
                ("", false) => format!(
                    "\u{201c}{folder}\u{201d} is a mounted drive; nothing was deleted. To empty \
                     it, open it and delete what is inside."
                ),
                ("", true) => format!(
                    "\u{201c}{folder}\u{201d} is a mounted drive; nothing was moved. Copy it, or \
                     open it and move what is inside."
                ),
                (mount, false) => format!(
                    "\u{201c}{mount}\u{201d} is a mounted drive inside the folder \
                     \u{201c}{folder}\u{201d}; nothing was deleted. Unmount it first, or leave \
                     \u{201c}{folder}\u{201d} out of the selection."
                ),
                (mount, true) => format!(
                    "\u{201c}{mount}\u{201d} is a mounted drive inside the folder \
                     \u{201c}{folder}\u{201d}; nothing was moved. Unmount it first, or copy \
                     \u{201c}{folder}\u{201d} instead."
                ),
            }
        }
        PlannerError::DestinationGone {
            folder,
            replaced,
            other_drive,
            ..
        } => {
            let folder = crate::location::escape_for_display(folder.inner().as_str());
            if let Some(drive) = other_drive {
                let is = match drive {
                    OtherDrive::System => {
                        "this computer\u{2019}s own disk now: the drive that was there was removed \
                         or changed"
                    }
                    OtherDrive::Another => {
                        "another drive now: the drive that was there was removed or changed, or \
                         mounted again"
                    }
                };
                format!("The folder \u{201c}{folder}\u{201d} is on {is}")
            } else if *replaced {
                format!(
                    "The folder \u{201c}{folder}\u{201d} is not the one that was shown: it was \
                     replaced, or its drive taken out or changed"
                )
            } else {
                format!("The folder \u{201c}{folder}\u{201d} is no longer there")
            }
        }
        PlannerError::OverItsArchive { archive, dest } if archive == dest => format!(
            "{} is the archive that is copied from; it can\u{2019}t be replaced by something \
             in it. Choose another folder. Nothing was changed",
            crate::location::shown_path(dest)
        ),
        PlannerError::OverItsArchive { archive, dest } => format!(
            "{} is the same file as {}, the archive that is copied from; it can\u{2019}t be \
             replaced by something in it. Choose another folder. Nothing was changed",
            crate::location::shown_path(dest),
            crate::location::shown_path(archive)
        ),
    }
}

#[cfg(test)]
mod tests {
    use duet_types::{EntryKind as Kind, Metadata, Timestamp};

    use super::*;

    fn meta(kind: Kind, size: u64) -> Metadata {
        let mut m = Metadata::minimal(kind);
        m.size = size;
        m.modified = Some(Timestamp::new(0, 0));
        m
    }

    #[test]
    fn a_mounted_drive_that_keeps_a_folder_from_going_is_named() {
        let said = |path: &str, mount: &str, moved| {
            describe_planner_error(&PlannerError::MountedInside {
                folder: Box::new(VPath::local(duet_types::UnixPathBuf::new(path).unwrap())),
                mount: mount.to_string(),
                moved,
            })
        };
        let inside = "\u{201c}sub/stick\u{201d} is a mounted drive inside the folder \
                      \u{201c}photos\u{201d}; nothing was";
        assert_eq!(
            said("/u/photos", "sub/stick", false),
            format!(
                "{inside} deleted. Unmount it first, or leave \u{201c}photos\u{201d} out of the \
                 selection."
            )
        );
        assert_eq!(
            said("/u/photos", "sub/stick", true),
            format!("{inside} moved. Unmount it first, or copy \u{201c}photos\u{201d} instead.")
        );
        assert_eq!(
            said("/u/stick", "", false),
            "\u{201c}stick\u{201d} is a mounted drive; nothing was deleted. To empty it, open it \
             and delete what is inside."
        );
        assert_eq!(
            said("/u/stick", "", true),
            "\u{201c}stick\u{201d} is a mounted drive; nothing was moved. Copy it, or open it and \
             move what is inside."
        );
        assert!(!said("/u/a\u{202e}b", "x\ny", false).contains(['\u{202e}', '\n']));
    }

    /// Another folder than the one the panel shows was typed: the panel has
    /// nothing to do with it, nor what Enter is about.
    #[test]
    fn a_typed_folder_that_was_replaced_is_not_the_one_the_panel_shows() {
        let at = |path| VPath::local(duet_types::UnixPathBuf::new(path).unwrap());
        let now = ShownFolder {
            dev: 1,
            ino: 2,
            created: None,
            mount: None,
        };
        let gone = |path| PlannerError::DestinationGone {
            folder: Box::new(at(path)),
            replaced: true,
            was: None,
            now: Some(Box::new(now)),
            other_drive: None,
        };
        let shown = at("/to/photos");
        for (path, is_shown) in [("/to/photos", true), ("/to/photos/x", false), ("/y", false)] {
            let why = NoPlan::of_typed(JobKind::Move, &gone(path), Some(&shown));
            let NotPrepared {
                message,
                destination,
                ..
            } = why.into();
            let told = DestinationNow {
                folder: at(path),
                was: None,
                enter: Enter::Also(now),
            };
            assert_eq!(destination.as_deref(), Some(&told), "{path}");
            assert_eq!(message.contains("shown"), is_shown, "{message}");
            assert_eq!(message.contains("the panel"), is_shown, "{message}");
            let end = match is_shown {
                true => "Press Enter to move into the one the panel shows now, Esc to cancel.",
                false => {
                    "Nothing was moved. Press Enter to move into the one that is there now, Esc \
                     to cancel."
                }
            };
            assert!(message.ends_with(end), "{message}");
        }
    }

    /// Whoever chose the folder: on the computer's own disk nobody would look for
    /// the files. Any other number of a drive can also be the same drive again.
    #[test]
    fn enter_is_not_about_a_folder_on_the_computers_own_disk() {
        let folder = VPath::local(duet_types::UnixPathBuf::new("/mnt/stick").unwrap());
        let [was, now] = [1, 2].map(|dev| ShownFolder {
            dev,
            ino: 2,
            created: None,
            mount: None,
        });
        for (drive, enter, is) in [
            (
                OtherDrive::System,
                Enter::TheOneBefore,
                "this computer\u{2019}s own disk now: the drive that was there was removed or \
                 changed. Nothing was moved. Connect the drive again and press Enter. To move \
                 into what is there now, press Esc and start again.",
            ),
            (
                OtherDrive::Another,
                Enter::Only(now),
                "another drive now: the drive that was there was removed or changed, or mounted \
                 again. Nothing was moved. Check that it is the right drive. Press Enter to move \
                 into the folder that is there now, Esc to cancel.",
            ),
        ] {
            let gone = PlannerError::DestinationGone {
                folder: Box::new(folder.clone()),
                replaced: true,
                was: Some(Box::new(was)),
                now: Some(Box::new(now)),
                other_drive: Some(drive),
            };
            for shown in [None, Some(&folder)] {
                let told: NotPrepared = NoPlan::of_typed(JobKind::Move, &gone, shown).into();
                let destination = DestinationNow {
                    folder: folder.clone(),
                    was: Some(was),
                    enter,
                };
                assert_eq!(told.destination.as_deref(), Some(&destination));
                let expected = format!("The folder \u{201c}/mnt/stick\u{201d} is on {is}");
                assert_eq!(told.message, expected);
            }
        }
    }

    /// The nearest decides, in whichever order they were told of.
    #[test]
    fn a_folder_above_does_not_hide_which_one_is_meant() {
        let at = |path| VPath::local(duet_types::UnixPathBuf::new(path).unwrap());
        let meant = |path| Meant {
            folder: at(path),
            which: None,
            or: None,
        };
        for all in [["/to/photos", "/to"], ["/to", "/to/photos"]] {
            let all = all.map(meant);
            let of = |path| Meant::of(&all, &at(path)).map(|meant| meant.folder.clone());
            assert_eq!(of("/to/photos/new/x"), Some(at("/to/photos")));
            assert_eq!(of("/to/photos"), Some(at("/to/photos")));
            assert_eq!(of("/to/photos2"), Some(at("/to")));
            assert_eq!(of("/other"), None);
        }
    }

    #[test]
    fn a_folder_that_would_go_into_itself_is_named() {
        let at = |path| Box::new(VPath::local(duet_types::UnixPathBuf::new(path).unwrap()));
        let (folder, dest) = (at("/src/a"), at("/mnt/sub"));
        let said = describe_planner_error(&PlannerError::IntoItself { folder, dest });
        assert!(said.contains("/src/a can\u{2019}t be copied or moved into itself"));
        assert!(said.contains("/mnt/sub is that folder or in it"), "{said}");
    }

    #[test]
    fn an_archive_that_would_be_replaced_by_its_member_is_named() {
        let at = |path| Box::new(VPath::local(duet_types::UnixPathBuf::new(path).unwrap()));
        let say = |archive, dest| {
            let (archive, dest) = (at(archive), at(dest));
            describe_planner_error(&PlannerError::OverItsArchive { archive, dest })
        };
        let said = say("/d/a.zip", "/d/a.zip");
        assert!(said.contains("/d/a.zip is the archive that is copied from"));
        assert!(said.contains("Nothing was changed"), "{said}");
        let said = say("/d/a.zip", "/d/A.ZIP");
        assert!(
            said.contains("/d/A.ZIP is the same file as /d/a.zip"),
            "{said}"
        );
    }

    fn model_with(entries: &[(&str, Kind)]) -> DirectoryModel {
        let mut model = DirectoryModel::new();
        for (name, kind) in entries {
            model.entries_mut().push(name, &meta(*kind, 0));
        }
        model.sort_by(duet_index::SortColumn::Name, true);
        model
    }

    #[test]
    fn what_was_typed_is_a_path_without_what_is_around_it() {
        let typed = |text| what_was_typed(text, "/to/photos ", Some(Path::new("/home/me")));
        for (text, path) in [
            ("/to/new ", "/to/new"),
            (" \t/to/new/\r\n", "/to/new/"),
            ("/to/a name", "/to/a name"),
            // The folder the field started with is called so.
            ("/to/photos ", "/to/photos "),
            ("/to/photos  ", "/to/photos "),
            ("\n/to/photos \n", "/to/photos "),
            // Another one.
            ("/to/photos", "/to/photos"),
            ("/to/photos\n", "/to/photos"),
            ("/to/photos /new ", "/to/photos /new"),
            ("~", "/home/me"),
            (" ~/x ", "/home/me/x"),
            ("~/x/", "/home/me/x/"),
            ("~/a/../x", "/home/me/a/../x"),
            ("~x", "~x"),
            ("/to/~", "/to/~"),
            ("", ""),
        ] {
            assert_eq!(typed(text), path, "{text:?}");
        }
        assert_eq!(what_was_typed("~/x", "/to", None), "~/x");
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

    #[test]
    fn tab_completes_no_name_that_is_not_valid_text() {
        for broken_first in [true, false] {
            let mut model = DirectoryModel::new();
            for lossy in [broken_first, !broken_first] {
                let mut meta = meta(Kind::Directory, 0);
                meta.name_is_lossy = lossy;
                model.entries_mut().push("x\u{FFFD}y", &meta);
            }
            model.sort_by(duet_index::SortColumn::Name, true);
            let completed = complete_against_model(&model, Path::new("/t"), "x");
            assert_eq!(completed.as_deref(), Some("/t/x\u{FFFD}y/"));
        }
        let mut model = DirectoryModel::new();
        let mut meta = meta(Kind::Directory, 0);
        meta.name_is_lossy = true;
        model.entries_mut().push("x\u{FFFD}y", &meta);
        model.sort_by(duet_index::SortColumn::Name, true);
        assert_eq!(complete_against_model(&model, Path::new("/t"), "x"), None);
    }
}
