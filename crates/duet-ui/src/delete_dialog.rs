// SPDX-License-Identifier: MIT
//! T-5.2.6's delete confirmation (FR-OPS-01, `docs/keymap-tc.csv`'s
//! `ops.delete`/`ops.delete_permanent` rows): F8/`Delete` confirm-then-run,
//! `Shift+F8`/`Shift+Delete` the same with trash explicitly bypassed.
//!
//! # What this module owns, and what it deliberately doesn't
//!
//! The planning half is already real, tested, and merged
//! (`duet_ops::plan_delete`, T-5.1.8) -- this module is only the UI on top:
//! a small keyboard-driven confirmation, the trash-versus-permanent choice
//! and its configured default, the non-empty-directory warning, and the
//! hand-off to `duet_ops::QueueManager::enqueue`. Deciding *whether* to
//! show the dialog at all (`operations.confirm_delete`'s three policies)
//! belongs to `Workspace::open_delete_dialog`, not here: this view is
//! constructed only once that decision has already been made.
//!
//! "Trash" here means exactly what `duet_ops::deleter`'s own module doc
//! comment says it means at the planner layer -- since T-5.3.1, that is the
//! *real* freedesktop trash spec (`.trashinfo` sidecars, `$topdir/
//! .Trash{,-$uid}` for a target on another filesystem, all resolved by
//! `duet_platform::trash`), not the earlier T-5.1.8/T-5.2.6 placeholder
//! ("move into a fixed directory") this comment used to describe. This
//! module's own job stays exactly as narrow as before, though: resolve
//! `duet_config::paths::xdg_data_home()` once and hand it to `plan_delete`
//! as `DeleteMode::Trash { data_home }` -- per-target routing (which
//! filesystem a target is actually on, which of the two per-mount trash
//! methods applies there) is entirely `duet_ops::deleter`/
//! `duet_platform::trash`'s job now, not something this dialog precomputes
//! or creates a directory for itself. A trash browser/restore view is
//! still T-5.3.2's own, later, separate scope.
//!
//! # No `ConflictResolver`, deliberately
//!
//! Every other job this crate enqueues passes `Workspace`'s live,
//! interactive `ConflictResolver` (T-5.2.3). A delete job passes `None`,
//! and that is not an oversight in either mode: permanent delete has no
//! conflict concept at all (nothing is being written anywhere), and
//! `plan_delete` force-overrides `PlanOptions::default_conflict` to
//! `ConflictPolicy::AutoRename` for trash mode regardless of what the
//! caller asks for (`deleter.rs`'s own "one thing this module *does* still
//! own" paragraph), so a trashed name colliding with an
//! already-trashed one disambiguates itself with no human in the loop.
//!
//! # Overlay architecture
//!
//! Mirrors `crate::conflict_dialog::ConflictDialogState`, not
//! `crate::copy_move_dialog::CopyMoveDialogState`: there is no destination
//! to type here, only keyboard choices, so this view owns its own
//! `FocusHandle` and `.track_focus`es its render root rather than parking
//! focus in a `duet_widgets::input::InputState` delegate. With no
//! `InputState` anywhere in this tree, Enter/Escape need no bubbled-action
//! catching either (the dance `copy_move_dialog.rs`'s module doc comment
//! explains) -- plain `KeyBinding`s in this dialog's own `"DeleteDialog"`
//! key context are enough. `Workspace` owns `Option<Entity<
//! DeleteDialogState>>` and builds the backdrop/card chrome around it
//! (`workspace::delete_dialog_overlay`), same as every sibling overlay.
//!
//! # Write-protected files (T-5.1.8)
//!
//! A permanent delete asks before it removes a selected file the user
//! cannot write, as `rm` does (`duet_ops::deleter`'s module doc comment).
//! [`spawn_delete_job`] plans the delete and runs
//! `duet_ops::write_protected_targets` on the core runtime (in
//! `spawn_blocking`: one `lstat` and one `faccessat` per file); when that
//! finds any, it hands the plan back instead of enqueueing it, and this
//! dialog
//! switches to a second state, [`WriteProtectedPrompt`]: "Delete them too"
//! (Alt+D) enqueues the plan as it is, "Skip them" (Alt+S, and the focused
//! default, since it is the choice that loses nothing) enqueues it through
//! `duet_ops::skip_write_protected`, and "Cancel" (Esc) closes the dialog
//! with nothing deleted. Tab/Shift+Tab and Left/Right move between the
//! three, Enter takes the focused one. The `confirm_delete` policies that
//! show no confirmation still show this prompt: they skip a question about
//! the selection, not one about files the user may not have meant to lose.
//!
//! The answer is acted on in the same kind of core-runtime task, which
//! checks the files again first: the plan may have been waiting while the
//! user read the question. "Skip" skips every file asked about and any
//! that became write-protected since. A folder of the selection that such a
//! file is in stays with it, since a folder is deleted as a whole. If the job
//! does not start after all, both are out of the selection: they stay in either
//! mode, whatever is there by then. "Delete them too" comes back to the
//! prompt if a file it was not asked about became write-protected. The
//! mode of the job is the one the plan was made for, whatever the dialog's
//! toggle says by then, and Ctrl+T does nothing once Enter was pressed.
//!
//! Every request carries a [`Handover`]. Esc, a click outside the dialog, or
//! the dialog going away for any other reason gives it up, and a request
//! given up enqueues nothing: planning and the check look at its token, and
//! right before the enqueue it is settled which came first. A job that was
//! already handed over is stopped, and the user is told.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use duet_ops::{
    CancelToken, DeleteMode, FOLDER_OF_SKIPPED_REASON, JobId, JobKind, Plan, PlanOptions,
    PlannerError, QueueManager, Step, WRITE_PROTECTED_SKIP_REASON, plan_delete,
    skip_write_protected, write_protected_targets,
};
use duet_search::FileNumbers;
use duet_types::{EntryKind, FileIdentity, FileKey, VPath};
use duet_vfs::{FileSystem, ListOpts, LocalFs};
use duet_widgets::theme::TokenPalette;
use futures_util::StreamExt as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _,
    WeakEntity, Window, actions, div, px,
};
use tokio::sync::watch;

use crate::copy_move_dialog::{JOB_CONCURRENCY, describe_planner_error};
use crate::dialog_job::{
    Handover, Planning, Plans, begin_planning, hint_or_preparing, outcome_of, tell_stopped_late,
};
use crate::file_table::TargetFile;
use crate::flat_source::{FlatSource, STILL_LISTING, check_flat, scope_lines, single_name};
use crate::location::{escape_to_tell_apart, name_for_title, title_line};
use crate::pause::Pause;
use crate::workspace::Workspace;

// This dialog's own three actions. Enter/Escape are the same
// confirm/cancel keys every dialog in this app already uses. `Ctrl+T` for
// the trash/permanent toggle is this codebase's own reasonable default --
// Total Commander offers no in-dialog toggle at all (its own delete
// confirmation is a fixed yes/no whose *mode* was already decided by which
// key opened it), so `docs/keymap-tc.csv` has no row to follow here. It
// does not collide with `crate::panel`'s own `Ctrl+T` ("new tab"): that
// binding is scoped to the `"Panel"` key context, which is not in the
// dispatch path while this dialog -- a sibling of the panels under
// `Workspace`'s root, not a descendant of either -- holds focus.
//
// The write-protected prompt's own keys follow `crate::conflict_dialog`'s
// convention: Alt+letter for each answer, Tab/Shift+Tab between them.
actions!(
    duet_delete_dialog,
    [
        ToggleTrashPermanent,
        ConfirmDelete,
        CancelDelete,
        DeleteWriteProtectedToo,
        SkipWriteProtected,
        DeleteDialogFocusNext,
        DeleteDialogFocusPrev,
    ]
);

/// Registers this dialog's own keybindings, scoped to `"DeleteDialog"`
/// (set on [`DeleteDialogState::render`]'s own root `div`). Called once
/// from `workspace::run` (and from that module's own `with_workspace` test
/// harness), alongside every other `bind_*_keys` function.
pub(crate) fn bind_delete_dialog_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-t", ToggleTrashPermanent, Some("DeleteDialog")),
        KeyBinding::new("enter", ConfirmDelete, Some("DeleteDialog")),
        KeyBinding::new("escape", CancelDelete, Some("DeleteDialog")),
        KeyBinding::new("alt-d", DeleteWriteProtectedToo, Some("DeleteDialog")),
        KeyBinding::new("alt-s", SkipWriteProtected, Some("DeleteDialog")),
        KeyBinding::new("tab", DeleteDialogFocusNext, Some("DeleteDialog")),
        KeyBinding::new("right", DeleteDialogFocusNext, Some("DeleteDialog")),
        KeyBinding::new("shift-tab", DeleteDialogFocusPrev, Some("DeleteDialog")),
        KeyBinding::new("left", DeleteDialogFocusPrev, Some("DeleteDialog")),
    ]);
}

/// T-5.2.6's delete confirmation view. See the module doc comment for the
/// full architecture; `Workspace::open_delete_dialog` is the only
/// constructor call site and has already resolved everything below.
pub(crate) struct DeleteDialogState {
    /// Resolved once, at open time, by `Workspace::open_delete_dialog` --
    /// the same selection-or-cursor-fallback logic F5/F6 use
    /// (`FileTableDelegate::file_targets`), not a second,
    /// parallel answer to "what am I operating on".
    targets: Vec<VPath>,
    /// The dialog's current choice: `true` removes content, `false` trashes
    /// it per the freedesktop spec (`duet_platform::trash`, via
    /// `resolve_delete_mode`/`plan_delete` -- for a target that stays on
    /// `$XDG_DATA_HOME`'s own filesystem, this lands at the same
    /// `duet_config::paths::trash_files_dir()` path as always). Defaults
    /// from `operations.delete_default` (and `trash.enabled`, see
    /// `workspace::delete_default_permanent`) unless
    /// `permanent_forced` is set.
    permanent: bool,
    /// `true` when opened via `Shift+F8`/`Shift+Delete` -- this task's own
    /// AC clause "Shift+Del bypasses trash with an explicit confirmation."
    /// Suppresses the in-dialog toggle entirely (see
    /// [`Self::toggle_trash_permanent`]) rather than merely pre-setting
    /// `permanent`.
    permanent_forced: bool,
    /// Names of the directory targets found to be non-empty, computed by
    /// `Workspace::open_delete_dialog` *before* this dialog was
    /// constructed (it is one of the inputs to the "should a dialog even
    /// show" decision under `confirm_delete = "non_empty_dirs"`). Empty
    /// when nothing non-empty was found -- or when there were no directory
    /// targets to check in the first place. Used only for the warning
    /// line.
    non_empty_dir_names: Vec<String>,
    focus_handle: FocusHandle,
    /// A request is running.
    planning: Planning,
    workspace: WeakEntity<Workspace>,
    tokio_handle: tokio::runtime::Handle,
    queue: Arc<QueueManager>,
    /// `duet_config::paths::duet_state_dir()`'s result, captured at open
    /// time -- `None` under the same rare XDG-resolution failure
    /// `Workspace`'s other config paths already tolerate. [`Self::confirm`]
    /// refuses to enqueue (and the dialog says why) rather than
    /// guessing a location for a job's crash-safety journal.
    state_dir: Option<PathBuf>,
    /// Set once planning found write-protected files: the dialog then
    /// asks about them instead of confirming the delete. See the module
    /// doc comment's "Write-protected files" section.
    write_protected: Option<WriteProtectedPrompt>,
    /// The write-protected files that the user said stay, and the folders
    /// that stay because of them. They are no [`Self::targets`] any more.
    skipped: Vec<VPath>,
    kept_folders: Vec<VPath>,
    /// T-6.1.13: the flat listing the targets come from, if any.
    flat: Option<FlatSource>,
    /// See [`crate::own_removals::started_from`].
    panel: Option<gpui::EntityId>,
    /// See [`crate::file_table::FileTargets::why`].
    why: Vec<String>,
    /// What the user knows about the targets.
    known: Known,
    /// Targets that turned out to be something else on Enter.
    replaced: Vec<ReplacedTarget>,
    /// See [`Self::hold_enter`].
    pause: Pause,
    /// A key was not taken; the dialog says so, and which one to press again.
    ignored: Option<Ignored>,
}

/// A key that came too early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ignored {
    /// Enter, or another answer.
    Answer,
    /// Ctrl+T. (Enter would delete in the mode the user meant to change.)
    Mode,
}

/// A question that comes later than this after its key was not waited for.
pub(crate) const LATE: Duration = Duration::from_millis(100);

/// The planned delete, held while the user answers the write-protected
/// prompt, and the files it is about.
pub(crate) struct WriteProtectedPrompt {
    /// `None` while an answer is being acted on.
    plan: Option<Plan>,
    paths: Vec<VPath>,
    /// How many targets are none of `paths`, and which of those are folders
    /// that one of `paths` is in.
    others: usize,
    folders: Vec<VPath>,
    /// The mode `plan` was made for -- what the job will be, whatever the
    /// dialog's own toggle says.
    permanent: bool,
    focused: WriteProtectedChoice,
}

/// The write-protected prompt's three answers, in on-screen order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteProtectedChoice {
    DeleteToo,
    Skip,
    Cancel,
}

impl WriteProtectedChoice {
    const ORDER: [Self; 3] = [Self::DeleteToo, Self::Skip, Self::Cancel];

    fn step(self, forward: bool) -> Self {
        let i = Self::ORDER.iter().position(|c| *c == self).unwrap_or(0);
        let n = Self::ORDER.len();
        Self::ORDER[if forward {
            (i + 1) % n
        } else {
            (i + n - 1) % n
        }]
    }
}

/// What a delete request did on the core runtime.
pub(crate) enum DeleteStart {
    /// The job is in the queue.
    Enqueued(JobId),
    /// Nothing enqueued: these files are write-protected; ask first.
    WriteProtected {
        /// Boxed: a plan is far larger than the other variants.
        plan: Box<Plan>,
        paths: Vec<VPath>,
        permanent: bool,
    },
    /// Nothing enqueued: these are not the files the user was asked about.
    Replaced(Vec<ReplacedTarget>),
    /// The request was cancelled; nothing enqueued.
    Cancelled,
}

/// A target that is not the file the user was asked about any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplacedTarget {
    path: VPath,
    /// What is there.
    now: FileIdentity,
    /// It is a folder now, and was not one.
    now_folder: bool,
    /// It is a folder with something in it.
    non_empty: bool,
    /// It is the same folder, only not empty any more.
    same: bool,
}

/// An answer to the write-protected prompt, with the files it was given
/// about.
pub(crate) enum WriteProtectedAnswer {
    DeleteToo(Vec<VPath>),
    Skip(Vec<VPath>),
}

impl Plans for DeleteDialogState {
    fn planning(&mut self) -> &mut Planning {
        &mut self.planning
    }
}

impl DeleteDialogState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        targets: Vec<VPath>,
        permanent: bool,
        permanent_forced: bool,
        non_empty_dir_names: Vec<String>,
        workspace: WeakEntity<Workspace>,
        tokio_handle: tokio::runtime::Handle,
        queue: Arc<QueueManager>,
        state_dir: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        // Unlike `ConflictDialogState` (constructed from a background
        // consumer loop with no `Window` at all -- see that module's own
        // doc comment), every path that opens *this* dialog ends with a
        // live `Window`, so focus can be taken immediately here rather
        // than deferred to the next render.
        window.focus(&focus_handle);
        let known = Known {
            seen: Some(look_at(&tokio_handle, targets.clone())),
            said_full: Some(HashSet::new()),
            ..Known::default()
        };
        Self {
            targets,
            permanent,
            permanent_forced,
            non_empty_dir_names,
            focus_handle,
            planning: Planning::default(),
            workspace,
            tokio_handle,
            queue,
            state_dir,
            write_protected: None,
            skipped: Vec::new(),
            kept_folders: Vec::new(),
            flat: None,
            panel: None,
            why: Vec::new(),
            known,
            replaced: Vec::new(),
            pause: Pause::default(),
            ignored: None,
        }
    }

    /// T-6.1.13: the targets come from this flat listing -- see
    /// `crate::flat_source`. The title then names a single target by its
    /// path, and lists where several come from.
    pub(crate) fn set_flat_source(&mut self, flat: Option<FlatSource>) {
        self.flat = flat;
    }

    /// The panel the files are in.
    pub(crate) fn set_panel(&mut self, panel: Option<gpui::EntityId>) {
        self.panel = panel;
    }

    /// What the panel showed of the targets. `full_unsaid`: a folder with
    /// something in it is nothing to ask about.
    pub(crate) fn set_listed(&mut self, listed: Arc<HashMap<VPath, Listed>>, full_unsaid: bool) {
        self.known.listed = listed;
        if full_unsaid {
            self.known.said_full = None;
        }
    }

    /// The question came late: an Enter on its way was meant for something
    /// else, and is not taken for the answer before the user could see it.
    pub(crate) fn hold_enter(&mut self, cx: &mut Context<Self>) {
        self.pause = Pause::begun();
        cx.notify();
    }

    /// What to delete, as asked about.
    fn request(&self, permanent: bool) -> DeleteRequest {
        DeleteRequest {
            targets: self.targets.clone(),
            permanent,
            flat: self.flat.clone(),
            known: Known {
                said_full: self.known.said_full.as_ref().map(|_| self.said_full()),
                ..self.known.clone()
            },
            skipped: self.skipped.clone(),
            kept_folders: self.kept_folders.clone(),
        }
    }

    /// The answer that Enter goes by when the delete is planned once more, in
    /// either mode: whatever has the name of a skipped file stays.
    pub(crate) fn skipped_line(&self) -> Option<String> {
        match self.skipped.len() {
            0 => None,
            1 => Some("The write-protected file you skipped stays.".to_string()),
            n => Some(format!("The {n} write-protected files you skipped stay.")),
        }
    }

    /// What stays with them.
    pub(crate) fn kept_folders_line(&self) -> Option<String> {
        match self.kept_folders.as_slice() {
            [] => None,
            [only] => Some(format!(
                "The folder \u{201c}{}\u{201d} stays too: a file you skipped is in it.",
                name_for_title(&self.shown_name(only)?).0
            )),
            many => Some(format!(
                "{} selected folders stay too: files you skipped are in them.",
                many.len()
            )),
        }
    }

    /// The user said that `files` stay, and so do `folders`
    /// ([`Plan::folders_that_stay_with`]).
    pub(crate) fn skip(&mut self, files: &[VPath], folders: &HashSet<VPath>) {
        let names: Vec<Option<String>> = files
            .iter()
            .chain(folders)
            .map(|path| self.shown_name(path))
            .collect();
        let names: HashSet<&String> = names.iter().flatten().collect();
        self.non_empty_dir_names
            .retain(|name| !names.contains(name));
        let skipped: HashSet<&VPath> = files.iter().collect();
        let stays = |path: &VPath| skipped.contains(path) || folders.contains(path);
        self.replaced.retain(|target| !stays(&target.path));
        let kept = self.targets.extract_if(.., |path| stays(path));
        let kept = kept.filter(|path| !skipped.contains(path));
        self.kept_folders.extend(kept);
        self.skipped.extend(files.iter().cloned());
    }

    /// Everything the user chose stays.
    fn nothing_goes(&self) -> bool {
        self.targets.is_empty()
    }

    /// The targets the dialog says are folders with something in them.
    fn said_full(&self) -> HashSet<VPath> {
        if self.non_empty_dir_names.is_empty() {
            return HashSet::new();
        }
        let names: HashSet<&String> = self.non_empty_dir_names.iter().collect();
        let said = |target: &&VPath| {
            let name = self.shown_name(target);
            name.is_some_and(|name| names.contains(&name))
        };
        self.targets.iter().filter(said).cloned().collect()
    }

    /// An Enter pressed for this question before it was there is not the
    /// answer to it.
    pub(crate) fn ignore_early_enter(&mut self, cx: &mut Context<Self>) {
        self.hold_enter(cx);
        self.ignored = Some(Ignored::Answer);
        cx.notify();
    }

    /// Some targets are not what the user was asked about any more: the
    /// dialog says so and asks again, about what is there now.
    pub(crate) fn ask_about_replaced(
        &mut self,
        replaced: Vec<ReplacedTarget>,
        cx: &mut Context<Self>,
    ) {
        for target in &replaced {
            let Some(name) = self.shown_name(&target.path) else {
                continue;
            };
            // What the warning said was about the old one.
            self.non_empty_dir_names.retain(|other| *other != name);
            if target.non_empty {
                self.non_empty_dir_names.push(name);
            }
        }
        for target in &replaced {
            let again = self.known.accepted.contains_key(&target.path);
            let file = target.now;
            let accepted = Accepted { file, again };
            self.known.accepted.insert(target.path.clone(), accepted);
        }
        self.replaced = replaced;
        // Not the second half of a double Enter, however quick this was.
        self.hold_enter(cx);
        self.write_protected = None;
        cx.notify();
    }

    /// FR-SEL-04: why the question is about a file the user did not choose,
    /// if it is.
    pub(crate) fn set_why(&mut self, why: Vec<String>) {
        self.why = why;
    }

    /// A single target's name, in a flat listing its path.
    fn single_name(&self) -> Option<String> {
        match self.targets.as_slice() {
            [only] => self.shown_name(only),
            _ => None,
        }
    }

    /// The name of `target` in the listing it comes from.
    fn shown_name(&self, target: &VPath) -> Option<String> {
        match &self.flat {
            Some(flat) => single_name(&flat.root, std::slice::from_ref(target)),
            None => target.inner().file_name().map(str::to_string),
        }
    }

    /// The headline: a single target by its name, in a flat listing by its
    /// path; several are counted.
    fn headline(&self) -> String {
        if self.nothing_goes() {
            return NOTHING_GOES.to_string();
        }
        delete_title(
            self.single_name().as_deref(),
            self.targets.len(),
            self.permanent,
        )
    }

    /// The keys, and that an Enter was not taken.
    pub(crate) fn hint(&self) -> &'static str {
        if self.nothing_goes() {
            "Enter or Esc to close"
        } else if self.ignored.is_some() && self.write_protected.is_some() {
            "Too early for this question. Press the key again to answer, Esc to cancel"
        } else {
            match self.ignored {
                Some(Ignored::Answer) => "Press Enter again to confirm, Esc to cancel",
                Some(Ignored::Mode) => {
                    "Too early: the delete mode didn't change. Press Ctrl+T again."
                }
                None => "Enter to confirm, Esc to cancel",
            }
        }
    }

    /// The whole name when the headline has it shortened.
    pub(crate) fn whole_name(&self) -> Option<String> {
        name_for_title(&self.single_name()?).1
    }

    /// Where a flat listing's targets come from, and whether it is still
    /// listing (see `crate::flat_source::scope_lines`).
    pub(crate) fn scope_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(flat) = &self.flat {
            lines = scope_lines(&flat.root, &self.targets);
            if flat.still_listing {
                lines.push(STILL_LISTING.to_string());
            }
        }
        lines
    }

    /// Switches the dialog to the write-protected prompt, Skip focused.
    /// Called when a request comes back with
    /// [`DeleteStart::WriteProtected`], including from
    /// `Workspace::start_delete_job` on a dialog it opens only to ask this.
    pub(crate) fn ask_about_write_protected(
        &mut self,
        plan: Plan,
        paths: Vec<VPath>,
        permanent: bool,
        cx: &mut Context<Self>,
    ) {
        self.permanent = permanent;
        // The Enter that asked for the delete may have been a double one.
        self.hold_enter(cx);
        let above = plan.folders_that_stay_with(&paths);
        let folders = self.targets.iter().filter(|path| above.contains(path));
        self.write_protected = Some(WriteProtectedPrompt {
            plan: Some(plan),
            others: self.targets.len().saturating_sub(paths.len()),
            folders: folders.cloned().collect(),
            paths,
            permanent,
            focused: WriteProtectedChoice::Skip,
        });
        cx.notify();
    }

    /// Test-only accessors -- same reasoning as `CopyMoveDialogState`'s own
    /// `#[cfg(test)]` block: `workspace.rs`'s end-to-end tests need to read
    /// this otherwise-private state without a public API surface
    /// production code would never use.
    #[cfg(test)]
    pub(crate) fn targets(&self) -> &[VPath] {
        &self.targets
    }

    /// A request (planning, enqueueing) is running.
    #[cfg(test)]
    pub(crate) fn is_busy(&self) -> bool {
        self.planning.is_running()
    }

    /// What is known of the targets, for a request that cannot check them.
    #[cfg(test)]
    pub(crate) fn exchange_seen(&mut self, seen: Option<Seen>) -> Option<Seen> {
        std::mem::replace(&mut self.known.seen, seen)
    }

    #[cfg(test)]
    pub(crate) fn permanent(&self) -> bool {
        self.permanent
    }

    #[cfg(test)]
    pub(crate) fn non_empty_dir_names(&self) -> &[String] {
        &self.non_empty_dir_names
    }

    #[cfg(test)]
    pub(crate) fn warning_text(&self) -> Option<String> {
        non_empty_warning(&self.non_empty_dir_names)
    }

    /// Whether it is known what the targets are.
    #[cfg(test)]
    pub(crate) fn has_looked(&self) -> bool {
        let seen = self.known.seen.as_ref();
        seen.is_some_and(|seen| seen.borrow().is_some())
    }

    #[cfg(test)]
    pub(crate) fn replaced_text(&self) -> Option<String> {
        replaced_line(&self.replaced)
    }

    #[cfg(test)]
    pub(crate) fn why(&self) -> &[String] {
        &self.why
    }

    #[cfg(test)]
    pub(crate) fn title_text(&self) -> String {
        self.headline()
    }

    /// The files the write-protected prompt is asking about, or `None`
    /// while the dialog is still the ordinary confirmation.
    #[cfg(test)]
    pub(crate) fn write_protected_paths(&self) -> Option<&[VPath]> {
        self.write_protected.as_ref().map(|p| p.paths.as_slice())
    }

    #[cfg(test)]
    pub(crate) fn kept_if_skipped_line(&self) -> Option<String> {
        write_protected_folders_line(&self.write_protected.as_ref()?.folders)
    }

    #[cfg(test)]
    pub(crate) fn focused_write_protected_choice(&self) -> Option<WriteProtectedChoice> {
        self.write_protected.as_ref().map(|p| p.focused)
    }

    /// Enter, returning the new request's token -- read in the same turn,
    /// before the request can finish, so a test of what cancels it is
    /// deterministic.
    #[cfg(test)]
    pub(crate) fn confirm_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<CancelToken> {
        self.confirm(window, cx);
        self.planning.handover().map(|h| h.token().clone())
    }

    /// `Ctrl+T`: flips between trash and permanent. A deliberate no-op when
    /// `permanent_forced` -- `Shift+Del`'s whole point is that it does
    /// *not* offer the trash option, so a dialog opened that way has no
    /// path back to it (the render below shows no toggle hint in that
    /// state either) -- and once Enter was pressed: the request already
    /// running was planned for the mode shown when it started.
    fn toggle_trash_permanent(&mut self, cx: &mut Context<Self>) {
        if self.permanent_forced || self.planning.is_running() || self.write_protected.is_some() {
            return;
        }
        // Like Enter: what it changes is what Enter does then.
        if !self.pause.takes_a_press(cx) {
            // (Else it is held down after it did change the mode.)
            if !self.pause.is_over(cx) {
                self.ignored = Some(Ignored::Mode);
                cx.notify();
            }
            return;
        }
        self.ignored = None;
        self.permanent = !self.permanent;
        cx.notify();
    }

    /// Escape: cancels the running request, if any, then closes the
    /// dialog, mirroring `CopyMoveDialogState::cancel`. Nothing is
    /// enqueued after this (see the module doc comment).
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.planning.end();
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_delete_dialog(window, cx);
        });
    }

    /// Whether a key or a click came too early to be meant for the question,
    /// or the key is held down: it answers none that it was not pressed for.
    /// The dialog says so then.
    fn is_no_answer(&mut self, cx: &mut Context<Self>) -> bool {
        if self.pause.takes_a_press(cx) {
            return false;
        }
        self.ignored = Some(Ignored::Answer);
        cx.notify();
        true
    }

    /// Enter: runs `plan_delete` + `QueueManager::enqueue` off the UI
    /// thread ([`spawn_delete_job`], the same background half
    /// `Workspace::start_delete_job` uses for the no-confirmation policy)
    /// and bridges the result back with `cx.spawn`. On success the dialog
    /// closes immediately without waiting for the job itself (TC's own
    /// "dialog closes, operation proceeds in background" convention); on
    /// failure it stays open and says why. With the
    /// write-protected prompt showing, Enter takes its focused answer.
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.planning.takes_enter(cx) {
            return;
        }
        if self.is_no_answer(cx) {
            return;
        }
        if let Some(prompt) = &self.write_protected {
            let choice = prompt.focused;
            self.answer_write_protected(choice, window, cx);
            return;
        }
        if self.nothing_goes() {
            self.cancel(window, cx);
            return;
        }
        let Some(state_dir) = self.state_dir.clone() else {
            self.planning.refuse(crate::dialog_job::NO_STATE_DIR);
            cx.notify();
            return;
        };

        let handover = Handover::new().of_panel(self.panel);
        let rx = spawn_delete_job(
            &self.tokio_handle,
            self.request(self.permanent),
            self.queue.clone(),
            state_dir,
            handover.clone(),
        );
        self.await_request(rx, handover, window, cx);
    }

    /// Marks a request as running and bridges its outcome back: a new
    /// question re-opens the prompt, an enqueued job closes the dialog, a
    /// failure is said in the dialog, which stays open, and a cancelled
    /// request changes nothing (the dialog is already gone).
    fn await_request(
        &mut self,
        rx: tokio::sync::oneshot::Receiver<Result<DeleteStart, String>>,
        handover: Handover,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Its work looks at the token all the way.
        drop(begin_planning(self, handover, cx));
        self.ignored = None;
        let queue = self.queue.clone();
        let workspace = self.workspace.clone();
        let targets = self.targets.clone();
        // Weak, so that a closed dialog is dropped (and its request
        // cancelled) without waiting for this task.
        cx.spawn_in(window, async move |this, cx| {
            let outcome = match rx.await {
                Ok(Ok(DeleteStart::WriteProtected {
                    plan,
                    paths,
                    permanent,
                })) => {
                    let _ = this.update(cx, |this, cx| {
                        this.planning.end();
                        this.ask_about_write_protected(*plan, paths, permanent, cx);
                    });
                    return;
                }
                Ok(Ok(DeleteStart::Replaced(paths))) => {
                    let _ = this.update(cx, |this, cx| {
                        this.planning.end();
                        this.ask_about_replaced(paths, cx);
                    });
                    return;
                }
                Ok(Ok(DeleteStart::Cancelled)) => return,
                Ok(Ok(DeleteStart::Enqueued(job))) => {
                    // Esc came just as it got into the queue.
                    let wanted = this.update(cx, |this, _| this.planning.is_running());
                    if !wanted.unwrap_or(false) {
                        tell_stopped_late(&queue, job, &workspace, cx);
                        return;
                    }
                    // Only now: until here nothing was done to them, and the
                    // user could still say no.
                    let _ = workspace.update(cx, |workspace, cx| {
                        workspace.files_go(&targets, job, cx);
                    });
                    Ok(Ok(job))
                }
                Ok(Err(message)) => Ok(Err(message)),
                Err(e) => Err(e),
            };
            let outcome = outcome_of(outcome);
            let done = outcome.is_ok();
            let covered = this.update_in(cx, |this, window, cx| {
                match outcome {
                    Ok(_) => this.planning.end(),
                    Err(why) => {
                        this.planning.fail(why);
                        // Its plan is spent: Enter plans the delete again,
                        // and asks again.
                        this.write_protected = None;
                    }
                }
                cx.notify();
                !this.focus_handle.is_focused(window)
            });
            if done {
                let _ = workspace.update(cx, |workspace, cx| {
                    workspace.close_delete_dialog_deferred(cx);
                    workspace.focus_restore_waits = covered.unwrap_or(false);
                });
            }
        })
        .detach();
    }

    /// Moves the write-protected prompt's focus one answer along.
    fn move_write_protected_focus(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.planning.is_running() {
            return;
        }
        if let Some(prompt) = &mut self.write_protected {
            prompt.focused = prompt.focused.step(forward);
            cx.notify();
        }
    }

    /// Acts on an answer to the write-protected prompt: Cancel closes the
    /// dialog with nothing deleted; the other two hand the held plan and
    /// the answer to [`spawn_answer`], which checks again and enqueues on
    /// the core runtime. A no-op when the prompt is not showing or an
    /// answer is already being acted on.
    fn answer_write_protected(
        &mut self,
        choice: WriteProtectedChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.planning.is_running() {
            return;
        }
        if choice == WriteProtectedChoice::Cancel {
            if self.write_protected.is_some() {
                self.cancel(window, cx);
            }
            return;
        }
        // The question may have come back with more files than it had.
        if self.write_protected.is_none() || self.is_no_answer(cx) {
            return;
        }
        let Some(state_dir) = self.state_dir.clone() else {
            self.planning.refuse(crate::dialog_job::NO_STATE_DIR);
            cx.notify();
            return;
        };
        let Some(prompt) = &mut self.write_protected else {
            return;
        };
        let Some(plan) = prompt.plan.take() else {
            return;
        };
        let permanent = prompt.permanent;
        let asked = prompt.paths.clone();
        // Also if this comes to nothing and Enter plans the delete again.
        if choice == WriteProtectedChoice::Skip {
            let folders = plan.folders_that_stay_with(&asked);
            self.skip(&asked, &folders);
        }
        let answer = if choice == WriteProtectedChoice::Skip {
            WriteProtectedAnswer::Skip(asked)
        } else {
            WriteProtectedAnswer::DeleteToo(asked)
        };
        let handover = Handover::new().of_panel(self.panel);
        let request = self.request(permanent);
        let rx = spawn_answer(
            &self.tokio_handle,
            self.queue.clone(),
            request,
            plan,
            state_dir,
            handover.clone(),
            answer,
        );
        self.await_request(rx, handover, window, cx);
    }
}

/// The title once everything was skipped.
const NOTHING_GOES: &str = "Nothing is left to delete";

/// In place of the hint while a request takes its time.
const PREPARING: &str = "Preparing the delete\u{2026} (Esc cancels)";

/// Hands a planned delete to the queue. Opens the job's journal: call it
/// on the core runtime.
fn enqueue_delete(
    queue: &QueueManager,
    permanent: bool,
    plan: Plan,
    state_dir: PathBuf,
    checked: &Checked,
) -> JobId {
    tracing::debug!(target: "duet_ui::delete", targets = ?checked, "delete queued");
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
    queue.enqueue(
        JobKind::Delete { permanent },
        plan,
        0,
        fs,
        state_dir,
        JOB_CONCURRENCY,
        // No resolver, deliberately -- see the module doc comment's
        // "No `ConflictResolver`" section.
        None,
    )
}

/// The blocking half of every delete request: checks for write-protected
/// files (permanent mode only), applies `answer` if the user already gave
/// one, and enqueues -- or stops to ask, or stops because `cancel` was
/// set. Blocking: run it in `spawn_blocking`. See the module doc comment
/// for what each answer does when the files changed in the meantime.
pub(crate) fn check_and_enqueue(
    queue: &Arc<QueueManager>,
    permanent: bool,
    plan: Plan,
    state_dir: PathBuf,
    handover: &Handover,
    answer: Option<WriteProtectedAnswer>,
    checked: &Checked,
) -> Result<DeleteStart, String> {
    let plan = if permanent {
        let current = match write_protected_targets(&plan, handover.token()) {
            Ok(current) => current,
            Err(PlannerError::Cancelled) => return Ok(DeleteStart::Cancelled),
            Err(err) => return Err(describe_planner_error(&err)),
        };
        let ask = |plan, paths| {
            Ok(DeleteStart::WriteProtected {
                plan: Box::new(plan),
                paths,
                permanent,
            })
        };
        match answer {
            None if current.is_empty() => plan,
            None => return ask(plan, current),
            Some(WriteProtectedAnswer::Skip(mut asked)) => {
                asked.extend(current);
                skip_write_protected(plan, &asked)
            }
            Some(WriteProtectedAnswer::DeleteToo(asked)) => {
                let asked: std::collections::HashSet<&VPath> = asked.iter().collect();
                if current.iter().any(|path| !asked.contains(path)) {
                    return ask(plan, current);
                }
                plan
            }
        }
    } else {
        plan
    };
    if !handover.hand_over() {
        return Ok(DeleteStart::Cancelled);
    }
    let job = handover.queue(queue, || {
        enqueue_delete(queue, permanent, plan, state_dir, checked)
    });
    Ok(DeleteStart::Enqueued(job))
}

/// Acts on an answer to the write-protected prompt on the core runtime:
/// [`check_and_enqueue`] in `spawn_blocking`.
fn spawn_answer(
    tokio_handle: &tokio::runtime::Handle,
    queue: Arc<QueueManager>,
    request: DeleteRequest,
    plan: Plan,
    state_dir: PathBuf,
    handover: Handover,
    answer: WriteProtectedAnswer,
) -> tokio::sync::oneshot::Receiver<Result<DeleteStart, String>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    #[cfg(test)]
    let gate = handover.pass_gate();
    tokio_handle.spawn(async move {
        #[cfg(test)]
        gate.await;
        let checked = match not_as_asked(&request, handover.token()).await {
            Ok(checked) => checked,
            Err(answer) => {
                let _ = tx.send(answer);
                return;
            }
        };
        let _ = tokio::task::spawn_blocking(move || {
            let _ = tx.send(check_and_enqueue(
                &queue,
                request.permanent,
                plan,
                state_dir,
                &handover,
                Some(answer),
                &checked,
            ));
        })
        .await;
    });
    rx
}

/// What a delete is asked to do.
pub(crate) struct DeleteRequest {
    pub(crate) targets: Vec<VPath>,
    pub(crate) permanent: bool,
    /// T-6.1.13: the flat listing the targets come from, if any.
    pub(crate) flat: Option<FlatSource>,
    /// What the user chose, and was told about it.
    pub(crate) known: Known,
    /// Files that the user said stay, no `targets` any more: for the job's
    /// report.
    pub(crate) skipped: Vec<VPath>,
    /// Folders that stay because one of them is in it; the same.
    pub(crate) kept_folders: Vec<VPath>,
}

/// What the user knows about the targets of a delete. What goes is exactly
/// that: it is compared with the disk right before the job is queued
/// ([`not_as_asked`]).
#[derive(Clone, Default)]
pub(crate) struct Known {
    /// What the panel showed, by path: what the user pointed at.
    pub(crate) listed: Arc<HashMap<VPath, Listed>>,
    /// What they were when the question was asked, if one was.
    pub(crate) seen: Option<Seen>,
    /// Targets the user was then asked about again, as they were.
    pub(crate) accepted: HashMap<VPath, Accepted>,
    /// The folders they were told have something in them; `None` if that is
    /// nothing to ask about (`confirm_delete = "never"`).
    pub(crate) said_full: Option<HashSet<VPath>>,
}

/// What the user said may go when asked about it once more.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Accepted {
    pub(crate) file: FileIdentity,
    /// Not for the first time.
    pub(crate) again: bool,
}

/// What a panel showed of a target.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Listed {
    /// Which file it was, if the listing says ([`FileIdentity::key`]).
    pub(crate) id: Option<FileKey>,
    pub(crate) kind: EntryKind,
}

impl Listed {
    pub(crate) fn of(file: &TargetFile) -> Self {
        Self {
            id: file.id,
            kind: file.kind,
        }
    }

    /// Whether that was `now`, as far as it can be told.
    pub(crate) fn is(&self, now: &FileIdentity) -> bool {
        self.id.is_none_or(|id| id.is_same_file(now.key()))
            && (self.kind.is_dir() || !now.kind.is_dir())
    }
}

/// Which file `path` leads to. Blocking.
pub(crate) fn identity_of(path: &VPath, numbers: &mut FileNumbers) -> Option<FileIdentity> {
    let path = duet_vfs::local::local_path(path).ok()?;
    let meta = std::fs::symlink_metadata(&path).ok()?;
    numbers.metadata(&path, &meta).identity()
}

/// What the targets of a question were, once known; one that was not there is
/// left out.
pub(crate) type Seen = watch::Receiver<Option<Arc<HashMap<VPath, FileIdentity>>>>;

/// Looks at `targets` on the core runtime.
fn look_at(tokio_handle: &tokio::runtime::Handle, targets: Vec<VPath>) -> Seen {
    let (tx, rx) = watch::channel(None);
    tokio_handle.spawn_blocking(move || {
        let mut numbers = FileNumbers::default();
        let mut seen = HashMap::with_capacity(targets.len());
        for path in targets {
            // The dialog is closed.
            if tx.is_closed() {
                return;
            }
            if let Some(file) = identity_of(&path, &mut numbers) {
                seen.insert(path, file);
            }
        }
        let _ = tx.send(Some(Arc::new(seen)));
    });
    rx
}

/// The targets as they are, right before the job is queued, and which file
/// each is: what the user chose and was asked about. The job itself does not
/// compare yet (its `Remove` steps take paths), so a file replaced while it
/// waits is not noticed; this is what it needs for that.
pub(crate) type Checked = Vec<(VPath, FileIdentity)>;

/// The targets, or those that are not what the user knows of them. One that
/// is gone is left for the plan to report.
///
/// Not knowing is an error: the question was about certain files. `None`:
/// `cancel` was set meanwhile.
async fn check_targets(
    request: &DeleteRequest,
    cancel: &CancelToken,
) -> Result<Option<Result<Checked, Vec<ReplacedTarget>>>, String> {
    // Everything was skipped.
    if request.targets.is_empty() {
        return Ok((!cancel.is_cancelled()).then(|| Ok(Checked::new())));
    }
    let known = request.known.clone();
    let before = match known.seen {
        None => None,
        Some(mut seen) => {
            let seen = seen.wait_for(Option::is_some).await;
            let Some(before) = seen.ok().and_then(|seen| seen.clone()) else {
                return Err(NOT_CHECKED.to_string());
            };
            Some(before)
        }
    };
    let (listed, accepted) = (known.listed, known.accepted);
    let targets = request.targets.clone();
    // With whether it is the file it was, and whether that was a folder.
    let stop = cancel.clone();
    let look = move || -> Vec<(VPath, FileIdentity, bool, bool)> {
        let mut numbers = FileNumbers::default();
        let look = |path: VPath| {
            let now = identity_of(&path, &mut numbers)?;
            let accepted = accepted.get(&path);
            let then = match accepted {
                Some(accepted) => Some(accepted.file),
                None => before
                    .as_ref()
                    .and_then(|before| before.get(&path).copied()),
            };
            let listed = listed.get(&path).filter(|_| accepted.is_none());
            let same = match (accepted, then) {
                (Some(Accepted { file, again }), _) => file.is_what_was_accepted(&now, *again),
                (None, Some(then)) => then.is_same_file(&now),
                // One that was not there when the question was asked is not it.
                (None, None) => before.is_none(),
            } && listed.is_none_or(|listed| listed.is(&now));
            let was_folder = listed.map_or_else(
                || then.is_some_and(|then| then.kind.is_dir()),
                |listed| listed.kind.is_dir(),
            );
            Some((path, now, same, was_folder))
        };
        targets
            .into_iter()
            .take_while(|_| !stop.is_cancelled())
            .filter_map(look)
            .collect()
    };
    let found = tokio::task::spawn_blocking(look)
        .await
        .map_err(|_| NOT_CHECKED.to_string())?;
    let mut checked = Vec::with_capacity(found.len());
    let mut replaced = Vec::new();
    for (path, now, same, was_folder) in found {
        if cancel.is_cancelled() {
            break;
        }
        let folder = now.kind.is_dir();
        let unsaid = known
            .said_full
            .as_ref()
            .is_some_and(|said| !said.contains(&path));
        // Another one is said to be full in any case.
        let non_empty =
            folder && (unsaid || !same) && directory_is_non_empty(&LocalFs, &path).await;
        if same && !non_empty {
            checked.push((path, now));
            continue;
        }
        replaced.push(ReplacedTarget {
            path,
            now,
            now_folder: folder && !was_folder,
            non_empty,
            same,
        });
    }
    // Then not all were looked at.
    if cancel.is_cancelled() {
        return Ok(None);
    }
    Ok(Some(if replaced.is_empty() {
        Ok(checked)
    } else {
        Err(replaced)
    }))
}

/// [`check_targets`]; an error is why the delete does not go ahead now.
async fn not_as_asked(
    request: &DeleteRequest,
    cancel: &CancelToken,
) -> Result<Checked, Result<DeleteStart, String>> {
    match check_targets(request, cancel).await {
        Ok(None) => Err(Ok(DeleteStart::Cancelled)),
        Ok(Some(Ok(checked))) => Ok(checked),
        Ok(Some(Err(replaced))) => Err(Ok(DeleteStart::Replaced(replaced))),
        Err(message) => Err(Err(message)),
    }
}

/// See [`check_targets`].
const NOT_CHECKED: &str = "Couldn't check whether these are still the same files; nothing was \
                           deleted. Press Esc, then delete again.";

/// What the dialog says about targets that are not what the user knew.
fn replaced_line(replaced: &[ReplacedTarget]) -> Option<String> {
    match replaced {
        [] => None,
        [only] => {
            let name = name_for_title(only.path.inner().file_name().unwrap_or_default()).0;
            Some(if only.same {
                format!(
                    "\u{201c}{name}\u{201d} is no longer empty. Press Enter to delete it with \
                     everything in it, Esc to keep it."
                )
            } else if only.now_folder {
                format!(
                    "\u{201c}{name}\u{201d} is now a folder. Deleting it removes everything in \
                     it. Press Enter to delete it, Esc to keep it."
                )
            } else if only.now.created.is_none() {
                // The drive does not say which.
                format!(
                    "\u{201c}{name}\u{201d} was replaced or changed in the meantime. Press Enter \
                     to delete it as it is now, Esc to keep it."
                )
            } else {
                format!(
                    "\u{201c}{name}\u{201d} was replaced in the meantime. Press Enter to delete \
                     the new one, Esc to keep it."
                )
            })
        }
        many if many.iter().all(|target| target.same) => Some(format!(
            "{} of the folders are no longer empty. Press Enter to delete them with everything \
             in them, Esc to keep them.",
            many.len()
        )),
        many => Some(format!(
            "{} of the items were replaced or filled in the meantime. Press Enter to delete them \
             as they are now, Esc to keep them.",
            many.len()
        )),
    }
}

impl Focusable for DeleteDialogState {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// The dialog's headline: names the target if there is one, else counts
/// them. A free function so it's unit-testable without a GPUI harness, same
/// reasoning as `conflict_dialog::hash_line`.
fn delete_title(name: Option<&str>, count: usize, permanent: bool) -> String {
    if let Some(name) = name {
        let (name, _) = name_for_title(name);
        return if permanent {
            format!("Delete \u{201c}{name}\u{201d} permanently?")
        } else {
            format!("Move \u{201c}{name}\u{201d} to trash?")
        };
    }
    let plural = if count == 1 { "" } else { "s" };
    if permanent {
        format!("Delete {count} item{plural} permanently?")
    } else {
        format!("Move {count} item{plural} to trash?")
    }
}

/// T-5.2.6's "non-empty directory warning" line, or `None` when there is
/// nothing to warn about. Names the directory when there's exactly one
/// (the overwhelmingly common case); counts them otherwise and names the
/// first few, so that a large selection cannot overflow the card.
fn non_empty_warning(names: &[String]) -> Option<String> {
    match names {
        [] => None,
        [only] => Some(format!(
            "Warning: \u{201c}{}\u{201d} is not empty \u{2014} its whole contents go too.",
            escape_to_tell_apart(only)
        )),
        many => Some(format!(
            "Warning: {} of the selected folders are not empty ({}) \u{2014} their whole \
             contents go too.",
            many.len(),
            first_few(
                many.iter()
                    .map(|name| escape_to_tell_apart(name).into_owned())
            ),
        )),
    }
}

/// The first five of `names`, then "and N more".
fn first_few(names: impl ExactSizeIterator<Item = String>) -> String {
    const LISTED: usize = 5;
    let more = names.len().saturating_sub(LISTED);
    let mut listed: Vec<String> = names.take(LISTED).collect();
    if more > 0 {
        listed.push(format!("and {more} more"));
    }
    listed.join(", ")
}

/// The write-protected prompt's question: which files, then whether to
/// delete them. Names a single file; for several, lists the first few and
/// counts the rest, so a large selection cannot overflow the card.
fn write_protected_question(paths: &[VPath]) -> (String, String) {
    let name = |p: &VPath| {
        let name = p.inner().as_str().rsplit('/').next().unwrap_or_default();
        escape_to_tell_apart(name).into_owned()
    };
    match paths {
        [only] => (
            format!("\u{201c}{}\u{201d} is write-protected.", name(only)),
            "Delete it anyway?".to_string(),
        ),
        many => (
            format!(
                "{} of the selected files are write-protected: {}.",
                many.len(),
                first_few(many.iter().map(name)),
            ),
            "Delete them anyway?".to_string(),
        ),
    }
}

/// The prompt's mode line: this is a permanent delete, and what happens to
/// the rest of the selection. One whole sentence per case, as for the
/// labels below.
fn write_protected_mode_line(others: usize) -> String {
    match others {
        0 => "Permanent delete.".to_string(),
        1 => "Permanent delete \u{2014} the other selected item is deleted either way.".to_string(),
        n => format!(
            "Permanent delete \u{2014} the other {n} selected items are deleted either way."
        ),
    }
}

/// "Skip" keeps more than the files, if they are in folders of the selection.
fn write_protected_folders_line(folders: &[VPath]) -> Option<String> {
    match folders {
        [] => None,
        [only] => Some(format!(
            "If you skip, the folder \u{201c}{}\u{201d} stays too: a write-protected file is in \
             it.",
            name_for_title(only.inner().file_name().unwrap_or_default()).0
        )),
        many => Some(format!(
            "If you skip, {} selected folders stay too: write-protected files are in them.",
            many.len()
        )),
    }
}

/// The three answers' labels, with their keys: whole sentences per case
/// (no assembled fragments), so each can be translated as written. "too"
/// only when the delete also removes something else, so a lone
/// write-protected file is not offered to be deleted "too".
fn write_protected_labels(protected: usize, others: usize) -> [&'static str; 3] {
    let (delete, skip) = match (protected == 1, others > 0) {
        (true, false) => ("Delete it (Alt+D)", "Skip it (Alt+S)"),
        (true, true) => ("Delete it too (Alt+D)", "Skip it (Alt+S)"),
        (false, false) => ("Delete them (Alt+D)", "Skip them (Alt+S)"),
        (false, true) => ("Delete them too (Alt+D)", "Skip them (Alt+S)"),
    };
    [delete, skip, "Cancel (Esc)"]
}

impl Render for DeleteDialogState {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        Pause::drawn(self, |this| &mut this.pause, cx);
        crate::dialog_job::drawn(self, cx);
        let tokens = TokenPalette::current(cx);
        if let Some(prompt) = &self.write_protected {
            let (question, ask) = write_protected_question(&prompt.paths);
            let labels = write_protected_labels(prompt.paths.len(), prompt.others);
            let go = prompt.others.saturating_sub(prompt.folders.len());
            let mode_line = write_protected_mode_line(go);
            let folders_line = write_protected_folders_line(&prompt.folders);
            let focused = prompt.focused;
            let mut choices = div().flex().flex_wrap().gap_2();
            for (i, (choice, label)) in WriteProtectedChoice::ORDER
                .into_iter()
                .zip(labels)
                .enumerate()
            {
                let is_focused = choice == focused;
                choices = choices.child(
                    div()
                        .id(("delete-write-protected-choice", i))
                        .cursor_pointer()
                        .px_2()
                        .py_1()
                        .border_1()
                        .border_color(if is_focused {
                            tokens.color.border_focus
                        } else {
                            tokens.color.border_default
                        })
                        // Bold as well as coloured: colour is never the
                        // only sign of which answer Enter takes.
                        .when(is_focused, |this| {
                            this.bg(tokens.color.cursor_bg)
                                .text_color(tokens.color.cursor_fg)
                                .font_weight(FontWeight::BOLD)
                        })
                        .child(label)
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.answer_write_protected(choice, window, cx);
                        })),
                );
            }
            return div()
                .id("delete-dialog")
                .debug_selector(|| "delete-dialog".into())
                .key_context("DeleteDialog")
                .track_focus(&self.focus_handle)
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .child(div().font_weight(FontWeight::BOLD).child(question))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(tokens.color.statusbar_fg)
                        .child(mode_line),
                )
                .children(folders_line.map(|line| {
                    div()
                        .text_size(px(11.))
                        .min_w(px(0.))
                        .text_color(tokens.color.warning_fg)
                        .child(line)
                }))
                .child(div().child(ask))
                .child(choices)
                .child(hint_or_preparing(
                    div()
                        .text_size(px(11.))
                        .text_color(tokens.color.statusbar_fg)
                        .child(
                            "Skipped files stay where they are and are listed in the job's \
                             report. Tab or arrows to choose, Enter to confirm.",
                        ),
                    &self.planning,
                    PREPARING,
                    tokens,
                ))
                .children(
                    self.ignored
                        .is_some()
                        .then(|| hint_line(self.hint(), true, tokens)),
                )
                .on_action(
                    cx.listener(|this, _: &ConfirmDelete, window, cx| this.confirm(window, cx)),
                )
                .on_action(
                    cx.listener(|this, _: &CancelDelete, window, cx| this.cancel(window, cx)),
                )
                .on_action(
                    cx.listener(|this, _: &DeleteWriteProtectedToo, window, cx| {
                        this.answer_write_protected(WriteProtectedChoice::DeleteToo, window, cx)
                    }),
                )
                .on_action(cx.listener(|this, _: &SkipWriteProtected, window, cx| {
                    this.answer_write_protected(WriteProtectedChoice::Skip, window, cx)
                }))
                .on_action(cx.listener(|this, _: &DeleteDialogFocusNext, _window, cx| {
                    this.move_write_protected_focus(true, cx)
                }))
                .on_action(cx.listener(|this, _: &DeleteDialogFocusPrev, _window, cx| {
                    this.move_write_protected_focus(false, cx)
                }));
        }
        let title = self.headline();
        let scope = self.scope_lines();
        let mode_line = if self.permanent_forced {
            "Permanent delete (Shift+Del) \u{2014} the trash is bypassed.".to_string()
        } else {
            let current = if self.permanent { "Permanent" } else { "Trash" };
            format!("Mode: {current} \u{2014} Trash / Permanent (Ctrl+T)")
        };
        let whole_name = self.whole_name();
        let warnings = [
            replaced_line(&self.replaced),
            non_empty_warning(&self.non_empty_dir_names),
            self.skipped_line(),
            self.kept_folders_line(),
        ];

        div()
            .id("delete-dialog")
            .debug_selector(|| "delete-dialog".into())
            .key_context("DeleteDialog")
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(title_line(title).font_weight(FontWeight::BOLD))
            .children(self.why.iter().cloned().map(|why| why_line(why, tokens)))
            .children(whole_name.map(whole_name_line))
            .children(scope.into_iter().map(|line| {
                // "Still listing" is a warning, as in the F5/F6 dialog.
                let color = if line == STILL_LISTING {
                    tokens.color.warning_fg
                } else {
                    tokens.color.statusbar_fg
                };
                div()
                    .text_size(px(11.))
                    .min_w(px(0.))
                    .text_color(color)
                    .child(line)
            }))
            .children((!self.nothing_goes()).then(|| {
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child(mode_line)
            }))
            .children(warnings.into_iter().flatten().map(|warning| {
                div()
                    .text_size(px(11.))
                    // `min_w(0)` for the same reason
                    // `conflict_dialog.rs`'s metadata columns carry it:
                    // a long, unbroken directory name would otherwise
                    // widen this flex child past the card instead of
                    // wrapping inside it.
                    .min_w(px(0.))
                    .text_color(tokens.color.error)
                    .child(warning)
            }))
            .child(hint_or_preparing(
                hint_line(self.hint(), self.ignored.is_some(), tokens),
                &self.planning,
                PREPARING,
                tokens,
            ))
            .on_action(cx.listener(|this, _: &ToggleTrashPermanent, _window, cx| {
                this.toggle_trash_permanent(cx);
            }))
            // Nothing to go to; not the panel's Tab either, which would take
            // the keyboard away from the dialog.
            .on_action(|_: &DeleteDialogFocusNext, _, _| {})
            .on_action(|_: &DeleteDialogFocusPrev, _, _| {})
            .on_action(cx.listener(|this, _: &ConfirmDelete, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|this, _: &CancelDelete, window, cx| this.cancel(window, cx)))
    }
}

/// What Enter and Esc do. `ignored`: an Enter was not taken, which must not
/// be missed.
pub(crate) fn hint_line(
    hint: &'static str,
    ignored: bool,
    tokens: &TokenPalette,
) -> impl IntoElement + use<> {
    div()
        .text_size(px(11.))
        .min_w(px(0.))
        .text_color(if ignored {
            tokens.color.warning_fg
        } else {
            tokens.color.statusbar_fg
        })
        .child(hint)
}

/// Right below the title: why the dialog is about a file the user did not
/// choose.
pub(crate) fn why_line(why: String, tokens: &TokenPalette) -> impl IntoElement + use<> {
    div()
        .text_size(px(11.))
        .min_w(px(0.))
        .text_color(tokens.color.warning_fg)
        .child(why)
}

/// The whole of a name the title has shortened, below it. A path can be
/// very long: it scrolls rather than push the rest off the dialog.
pub(crate) fn whole_name_line(name: String) -> impl IntoElement {
    div()
        .id("whole-name")
        .text_size(px(11.))
        .min_w(px(0.))
        .max_h(px(120.))
        .overflow_y_scroll()
        .child(name)
}

/// The plan-and-enqueue half of a delete, off the UI thread -- shared by
/// [`DeleteDialogState::confirm`] and `Workspace::start_delete_job` (the
/// `confirm_delete = "never"` path and the "`non_empty_dirs` found nothing
/// to warn about" path, which construct a dialog only to ask about
/// write-protected files). Returns
/// the `oneshot` receiver each caller bridges back onto GPUI with its own
/// `cx.spawn`, since what they do with the result differs (close a dialog
/// versus nothing at all) even though how they compute it does not.
///
/// A permanent delete that would remove write-protected files is planned
/// but not enqueued: the plan comes back as [`DeleteStart::WriteProtected`]
/// for the caller to ask about.
///
/// `enqueue` runs inside the spawned task, not on the caller's thread, for
/// the same reason `CopyMoveDialogState::confirm` does it there: it
/// synchronously opens the job's journal file, and design.md §8.2's "main
/// thread does no I/O, ever" covers that just as much as the planning walk
/// itself.
pub(crate) fn spawn_delete_job(
    tokio_handle: &tokio::runtime::Handle,
    request: DeleteRequest,
    queue: Arc<QueueManager>,
    state_dir: PathBuf,
    handover: Handover,
) -> tokio::sync::oneshot::Receiver<Result<DeleteStart, String>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    #[cfg(test)]
    let gate = handover.pass_gate();
    tokio_handle.spawn(async move {
        #[cfg(test)]
        gate.await;
        let cancel = handover.token().clone();
        if let Err(answer) = not_as_asked(&request, &cancel).await {
            let _ = tx.send(answer);
            return;
        }
        let (targets, permanent) = (request.targets.clone(), request.permanent);
        let flat = request.flat.clone();
        // T-6.1.13: a flat listing's folders are checked first.
        if let Err(message) = check_flat(flat.clone(), &targets).await {
            let _ = tx.send(Err(message));
            return;
        }
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let outcome = match resolve_delete_mode(permanent).await {
            Ok(mode) => {
                match plan_delete(fs.as_ref(), &targets, mode, PlanOptions::default(), &cancel)
                    .await
                {
                    Ok(mut plan) => {
                        crate::flat_source::confine_plan(flat.as_ref(), &mut plan, fs.as_ref())
                            .await;
                        // "Skipped files are listed in the job's report."
                        // Also after a change to the trash.
                        for (stays, reason) in [
                            (&request.skipped, WRITE_PROTECTED_SKIP_REASON),
                            (&request.kept_folders, FOLDER_OF_SKIPPED_REASON),
                        ] {
                            plan.steps.extend(stays.iter().map(|path| Step::Skip {
                                path: path.clone(),
                                reason: reason.to_string(),
                            }));
                        }
                        // Planning a large folder takes a while.
                        let checked = match not_as_asked(&request, &cancel).await {
                            Ok(checked) => checked,
                            Err(answer) => {
                                let _ = tx.send(answer);
                                return;
                            }
                        };
                        tokio::task::spawn_blocking(move || {
                            check_and_enqueue(
                                &queue, permanent, plan, state_dir, &handover, None, &checked,
                            )
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("the delete task failed: {e}")))
                    }
                    Err(PlannerError::Cancelled) => Ok(DeleteStart::Cancelled),
                    Err(err) => Err(describe_planner_error(&err)),
                }
            }
            Err(message) => Err(message),
        };
        let _ = tx.send(outcome);
    });
    rx
}

/// Turns the dialog's `permanent` choice into the [`DeleteMode`]
/// `plan_delete` takes. For trash mode this is now just `$XDG_DATA_HOME`
/// itself (`duet_config::paths::xdg_data_home()`) -- no directory creation
/// and no per-target routing decision here at all; `plan_delete` calls into
/// `duet_platform::trash` once per target to resolve (and create, as
/// needed) each one's actual trash destination, since different targets in
/// one job may live on different filesystems. Any failure here becomes the
/// same "couldn't plan the operation" a planner error
/// would.
async fn resolve_delete_mode(permanent: bool) -> Result<DeleteMode, String> {
    if permanent {
        return Ok(DeleteMode::Permanent);
    }
    let dir = duet_config::paths::xdg_data_home().map_err(|e| e.to_string())?;
    let data_home = crate::file_table::local_vpath(&dir)?;
    Ok(DeleteMode::Trash { data_home })
}

/// Which of `dirs` (name plus already-resolved path) actually have at
/// least one entry in them -- `operations.confirm_delete = "non_empty_dirs"`'s
/// whole decision, and the warning line's content under every policy that
/// checks. Streams through `FileSystem::read_dir` with
/// `ListOpts::names_only()` (no `stat` per entry) and stops at the first
/// non-empty chunk, so the cost is one `getdents64` per directory, not a
/// full listing.
///
/// A directory that can't be read at all (permission denied, or it vanished
/// between listing and this call) is treated as *not* warned about: the
/// delete itself will surface the real error through the job's own error
/// report (T-5.2.4), and inventing a "this might not be empty" warning from
/// an unrelated failure would be misleading. A free, `FileSystem`-generic
/// async function so it's directly testable against a real `LocalFs` and
/// real tempdirs with no GPUI involved.
pub(crate) async fn non_empty_directory_names(
    fs: &dyn FileSystem,
    dirs: &[(String, VPath)],
) -> Vec<String> {
    let mut found = Vec::new();
    for (name, path) in dirs {
        if directory_is_non_empty(fs, path).await {
            found.push(name.clone());
        }
    }
    found
}

async fn directory_is_non_empty(fs: &dyn FileSystem, path: &VPath) -> bool {
    let mut stream = fs.read_dir(path, ListOpts::names_only());
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(entries) if !entries.is_empty() => return true,
            // An empty chunk is legal (a backend may yield one before
            // ending) -- keep reading rather than concluding "empty" early.
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- delete_title -----------------------------------------------------

    #[test]
    fn delete_title_names_a_single_target() {
        let title = |name: &str, permanent| delete_title(Some(name), 1, permanent);
        assert_eq!(
            title("a.txt", false),
            "Move \u{201c}a.txt\u{201d} to trash?"
        );
        assert_eq!(
            title("a.txt", true),
            "Delete \u{201c}a.txt\u{201d} permanently?"
        );
        // A name cannot break the line or show as another.
        assert_eq!(
            title("a\n\u{202e}txt.exe", false),
            "Move \u{201c}a[U+000A][U+202E]txt.exe\u{201d} to trash?"
        );
    }

    #[test]
    fn delete_title_keeps_both_ends_of_a_long_name() {
        let name = format!("report-{}-final.tar.gz", "x".repeat(200));
        let title = delete_title(Some(&name), 1, true);
        assert!(title.starts_with("Delete \u{201c}report-"), "{title}");
        assert!(title.contains('\u{2026}'), "{title}");
        assert!(
            title.ends_with("-final.tar.gz\u{201d} permanently?"),
            "{title}"
        );
        assert!(title.chars().count() < 90, "{title}");
        // Characters, not bytes.
        let title = delete_title(Some(&"\u{65e5}".repeat(200)), 1, false);
        assert!(title.chars().count() < 90, "{title}");
    }

    /// A log that grows is the file it was; another one of its name is not,
    /// even if it got the old one's inode number.
    #[test]
    fn a_file_written_to_is_the_same_and_one_made_anew_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let at = crate::file_table::local_vpath(&path).unwrap();
        std::fs::write(&path, "a").unwrap();
        let first = identity_of(&at, &mut FileNumbers::default()).unwrap();
        std::fs::write(&path, "a and more").unwrap();
        let grown = identity_of(&at, &mut FileNumbers::default()).unwrap();
        if first.created.is_some() {
            assert!(first.is_same_file(&grown));
        }
        std::fs::remove_file(&path).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&path, "a").unwrap();
        assert!(!first.is_same_file(&identity_of(&at, &mut FileNumbers::default()).unwrap()));

        // Without a time of birth, what was written tells them apart.
        let unborn = |of: FileIdentity, size| FileIdentity {
            created: None,
            size,
            ..of
        };
        assert!(unborn(first, 1).is_same_file(&unborn(first, 1)));
        assert!(!unborn(first, 1).is_same_file(&unborn(first, 2)));
    }

    /// rclone numbers a file by its path and keeps no time of creation: what
    /// the panel listed is told from its successor by time and size.
    #[test]
    fn a_listing_knows_its_file_without_a_time_of_creation() {
        let rclone = |modified, size| {
            let mut meta = duet_types::Metadata::minimal(duet_types::EntryKind::File);
            (meta.dev, meta.ino, meta.size) = (Some(1), Some(7), size);
            meta.modified = Some(duet_types::Timestamp::new(modified, 0));
            meta.number_changes = true;
            meta.identity().unwrap()
        };
        let listed = Listed {
            id: Some(rclone(100, 5).key()),
            kind: EntryKind::File,
        };
        assert!(listed.is(&rclone(100, 5)));
        assert!(!listed.is(&rclone(101, 5)));
        assert!(!listed.is(&rclone(100, 6)));
    }

    /// Two long names with the same title are told apart below it.
    #[test]
    fn a_shortened_name_is_shown_whole_as_well() {
        let name = |middle: &str| format!("{}{middle}{}", "a".repeat(60), "z".repeat(60));
        let (one, two) = (name("1"), name("2"));
        let title = |name: &str| delete_title(Some(name), 1, true);
        assert_eq!(title(&one), title(&two));
        assert_eq!(name_for_title(&one).1, Some(one));
        assert_eq!(name_for_title(&two).1, Some(two));
        assert_eq!(name_for_title("short"), ("short".to_string(), None));
    }

    #[test]
    fn delete_title_counts_several() {
        assert_eq!(delete_title(None, 3, false), "Move 3 items to trash?");
        assert_eq!(delete_title(None, 3, true), "Delete 3 items permanently?");
    }

    // -- non_empty_warning --------------------------------------------------

    #[test]
    fn non_empty_warning_is_absent_with_nothing_to_warn_about() {
        assert_eq!(non_empty_warning(&[]), None);
    }

    #[test]
    fn non_empty_warning_names_a_single_directory() {
        let warning = non_empty_warning(&["photos".to_string()]).unwrap();
        assert!(warning.contains("photos"), "{warning}");
        assert!(warning.starts_with("Warning:"), "{warning}");
    }

    #[test]
    fn non_empty_warning_counts_and_lists_several_directories() {
        let warning =
            non_empty_warning(&["photos".to_string(), "docs".to_string(), "src".to_string()])
                .unwrap();
        assert!(warning.contains('3'), "{warning}");
        assert!(warning.contains("photos"), "{warning}");
        assert!(warning.contains("src"), "{warning}");
    }

    // -- the write-protected prompt -----------------------------------------

    fn vp(path: &str) -> VPath {
        VPath::local(duet_types::UnixPathBuf::new(path).unwrap())
    }

    #[test]
    fn write_protected_question_names_a_single_file() {
        let (question, ask) = write_protected_question(&[vp("/d/ro.txt")]);
        assert_eq!(question, "\u{201c}ro.txt\u{201d} is write-protected.");
        assert_eq!(ask, "Delete it anyway?");
    }

    #[test]
    fn write_protected_question_lists_a_few_and_counts_the_rest() {
        let paths: Vec<VPath> = (0..7).map(|i| vp(&format!("/d/f{i}"))).collect();
        let (question, ask) = write_protected_question(&paths);
        assert!(
            question.starts_with("7 of the selected files"),
            "{question}"
        );
        assert!(
            question.contains("f0, f1, f2, f3, f4, and 2 more"),
            "{question}"
        );
        assert!(!question.contains("f5"), "{question}");
        assert_eq!(ask, "Delete them anyway?");
    }

    #[test]
    fn write_protected_labels_say_too_only_when_something_else_goes() {
        assert_eq!(write_protected_labels(1, 0)[0], "Delete it (Alt+D)");
        assert_eq!(write_protected_labels(1, 2)[0], "Delete it too (Alt+D)");
        assert_eq!(write_protected_labels(2, 1)[0], "Delete them too (Alt+D)");
        assert_eq!(write_protected_labels(2, 1)[1], "Skip them (Alt+S)");
        assert_eq!(write_protected_labels(2, 0)[2], "Cancel (Esc)");
    }

    #[test]
    fn write_protected_mode_line_counts_the_other_items() {
        assert_eq!(write_protected_mode_line(0), "Permanent delete.");
        assert!(write_protected_mode_line(1).contains("the other selected item is"));
        assert!(write_protected_mode_line(4).contains("the other 4 selected items are"));
    }

    fn test_queue() -> Arc<QueueManager> {
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        Arc::new(QueueManager::new(1, events))
    }

    fn file_plan(paths: &[&std::path::Path]) -> Plan {
        Plan::new(
            paths
                .iter()
                .map(|p| duet_ops::Step::Remove {
                    target: crate::file_table::local_vpath(p).unwrap(),
                    mode: duet_ops::RemoveMode::File,
                    depends_on: None,
                })
                .collect(),
            PlanOptions::default(),
        )
    }

    fn read_only_file(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join(name);
        std::fs::write(&path, b"x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(
            std::fs::OpenOptions::new().write(true).open(&path).is_err(),
            "this process can write a mode-0444 file (root?): run the tests as an ordinary user"
        );
        path
    }

    /// Not knowing whether the files are still those asked about does not
    /// count as "they are".
    #[tokio::test]
    async fn a_check_that_never_answers_deletes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        std::fs::write(&file, "").unwrap();
        // The look at the files ended without an answer.
        let (_, seen) = watch::channel(None);
        let queue = test_queue();
        let started = spawn_delete_job(
            &tokio::runtime::Handle::current(),
            DeleteRequest {
                targets: vec![crate::file_table::local_vpath(&file).unwrap()],
                permanent: true,
                flat: None,
                known: Known {
                    seen: Some(seen),
                    ..Known::default()
                },
                skipped: Vec::new(),
                kept_folders: Vec::new(),
            },
            queue.clone(),
            dir.path().join("state"),
            Handover::new(),
        );
        assert_eq!(started.await.unwrap().err().as_deref(), Some(NOT_CHECKED));
        assert!(queue.snapshot().is_empty());
        assert!(file.exists());
    }

    /// Planned once more, the delete knows nothing of what was skipped: its
    /// report names that all the same, and the folders that stay with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_plan_reports_what_was_skipped_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| crate::file_table::local_vpath(&dir.path().join(name)).unwrap();
        std::fs::write(dir.path().join("goes"), "").unwrap();
        let queue = test_queue();
        let started = spawn_delete_job(
            &tokio::runtime::Handle::current(),
            DeleteRequest {
                targets: vec![path("goes")],
                permanent: true,
                flat: None,
                known: Known::default(),
                skipped: vec![path("folder/kept")],
                kept_folders: vec![path("folder")],
            },
            queue.clone(),
            dir.path().join("state"),
            Handover::new(),
        );
        assert!(matches!(
            started.await.unwrap(),
            Ok(DeleteStart::Enqueued(_))
        ));
        let job = queue.snapshot().pop().unwrap();
        let skips: Vec<_> = job
            .plan
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::Skip { path, reason } => Some((path.clone(), reason.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            skips,
            [
                (path("folder/kept"), WRITE_PROTECTED_SKIP_REASON),
                (path("folder"), FOLDER_OF_SKIPPED_REASON),
            ]
        );
    }

    /// Esc stops the look at the files: it asks nothing about those it has
    /// not come to.
    #[tokio::test]
    async fn a_cancelled_check_asks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        std::fs::write(&file, "").unwrap();
        let path = crate::file_table::local_vpath(&file).unwrap();
        let other = crate::file_table::local_vpath(dir.path()).unwrap();
        let listed = Listed {
            id: identity_of(&other, &mut FileNumbers::default()).map(|other| other.key()),
            kind: EntryKind::File,
        };
        let request = DeleteRequest {
            targets: vec![path.clone()],
            permanent: true,
            flat: None,
            known: Known {
                listed: Arc::new(HashMap::from([(path, listed)])),
                ..Known::default()
            },
            skipped: Vec::new(),
            kept_folders: Vec::new(),
        };
        let cancel = CancelToken::new();
        let asked = check_targets(&request, &cancel).await.unwrap();
        assert!(matches!(asked, Some(Err(_))), "another file");
        cancel.cancel();
        assert!(check_targets(&request, &cancel).await.unwrap().is_none());
    }

    /// Esc while a request is running: whatever stage it has reached, a
    /// cancelled token enqueues nothing.
    #[tokio::test]
    async fn a_cancelled_request_enqueues_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        let queue = test_queue();
        let handover = Handover::new();
        handover.give_up();
        for permanent in [true, false] {
            let outcome = check_and_enqueue(
                &queue,
                permanent,
                file_plan(&[&file]),
                state.path().to_path_buf(),
                &handover,
                None,
                &Vec::new(),
            );
            assert!(matches!(outcome, Ok(DeleteStart::Cancelled)));
        }
        assert!(queue.snapshot().is_empty());
        assert!(file.exists());
    }

    /// "Delete them too" given about one file, when another became
    /// write-protected while the prompt was open: back to the question,
    /// about both, and nothing enqueued.
    #[tokio::test]
    async fn delete_too_asks_again_about_a_newly_write_protected_file() {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let first = read_only_file(dir.path(), "first");
        let second = read_only_file(dir.path(), "second");
        let queue = test_queue();
        let asked = vec![crate::file_table::local_vpath(&first).unwrap()];
        let outcome = check_and_enqueue(
            &queue,
            true,
            file_plan(&[&first, &second]),
            state.path().to_path_buf(),
            &Handover::new(),
            Some(WriteProtectedAnswer::DeleteToo(asked)),
            &Vec::new(),
        );
        match outcome {
            Ok(DeleteStart::WriteProtected { paths, .. }) => assert_eq!(paths.len(), 2),
            _ => panic!("expected the question again"),
        }
        assert!(queue.snapshot().is_empty());
    }

    /// "Skip them" skips what was asked about even if it is no longer
    /// write-protected, and anything that became write-protected since.
    #[tokio::test]
    async fn skip_skips_the_union_of_asked_and_current() {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let was_ro = dir.path().join("was-ro");
        std::fs::write(&was_ro, b"x").unwrap();
        let now_ro = read_only_file(dir.path(), "now-ro");
        let queue = test_queue();
        let asked = vec![crate::file_table::local_vpath(&was_ro).unwrap()];
        let outcome = check_and_enqueue(
            &queue,
            true,
            file_plan(&[&was_ro, &now_ro]),
            state.path().to_path_buf(),
            &Handover::new(),
            Some(WriteProtectedAnswer::Skip(asked)),
            &Vec::new(),
        );
        let Ok(DeleteStart::Enqueued(_)) = outcome else {
            panic!("expected the job to be enqueued");
        };
        let job = &queue.snapshot()[0];
        assert_eq!(job.kind, JobKind::Delete { permanent: true });
        let skips = job
            .plan
            .steps
            .iter()
            .filter(|s| matches!(s, duet_ops::Step::Skip { .. }))
            .count();
        assert_eq!(skips, 2);
    }

    #[test]
    fn write_protected_focus_cycles_both_ways() {
        use WriteProtectedChoice::*;
        assert_eq!(Skip.step(true), Cancel);
        assert_eq!(Cancel.step(true), DeleteToo);
        assert_eq!(DeleteToo.step(false), Cancel);
        assert_eq!(Skip.step(false), DeleteToo);
    }

    // -- non_empty_directory_names --------------------------------------------

    #[tokio::test]
    async fn non_empty_directory_names_finds_only_the_directories_with_entries() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        let full = dir.path().join("full");
        std::fs::create_dir(&empty).unwrap();
        std::fs::create_dir(&full).unwrap();
        std::fs::write(full.join("a.txt"), b"x").unwrap();

        let fs = LocalFs;
        let dirs = vec![
            (
                "empty".to_string(),
                crate::file_table::local_vpath(&empty).unwrap(),
            ),
            (
                "full".to_string(),
                crate::file_table::local_vpath(&full).unwrap(),
            ),
        ];
        assert_eq!(
            non_empty_directory_names(&fs, &dirs).await,
            vec!["full".to_string()]
        );
    }

    /// A directory holding only a *hidden* entry is still non-empty --
    /// `ListOpts::names_only()` doesn't filter dotfiles, and a delete would
    /// take that entry with it, so the warning must fire.
    #[tokio::test]
    async fn a_directory_holding_only_a_dotfile_counts_as_non_empty() {
        let dir = tempfile::tempdir().unwrap();
        let hidden = dir.path().join("hidden");
        std::fs::create_dir(&hidden).unwrap();
        std::fs::write(hidden.join(".config"), b"x").unwrap();

        let fs = LocalFs;
        let dirs = vec![(
            "hidden".to_string(),
            crate::file_table::local_vpath(&hidden).unwrap(),
        )];
        assert_eq!(
            non_empty_directory_names(&fs, &dirs).await,
            vec!["hidden".to_string()]
        );
    }

    #[tokio::test]
    async fn an_unreadable_directory_is_not_warned_about() {
        let dir = tempfile::tempdir().unwrap();
        let fs = LocalFs;
        let dirs = vec![(
            "missing".to_string(),
            crate::file_table::local_vpath(&dir.path().join("missing")).unwrap(),
        )];
        assert!(non_empty_directory_names(&fs, &dirs).await.is_empty());
    }

    // -- resolve_delete_mode -------------------------------------------------

    #[tokio::test]
    async fn resolve_delete_mode_is_permanent_without_touching_the_filesystem() {
        assert!(matches!(
            resolve_delete_mode(true).await,
            Ok(DeleteMode::Permanent)
        ));
    }
}
