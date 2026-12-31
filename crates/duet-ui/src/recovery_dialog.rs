// SPDX-License-Identifier: MIT
//! T-5.2.5's startup interrupted-operation recovery dialog (FR-OPS-07,
//! design.md §9.3: "On next launch, incomplete journals surface as 'N
//! interrupted operations — review'. The user can resume ..., discard
//! partials, or inspect.").
//!
//! # Two-phase task: this is phase 2
//!
//! Phase 1 (already merged, `duet-ops`) built everything this module needs
//! and nothing this module re-derives: `duet_ops::JournalReader::scan`
//! replays every job journal under `state_dir` into a
//! [`duet_ops::RecoveryReport`]; `duet_ops::plan_from_recovery` rebuilds a
//! resumable [`duet_ops::Plan`] from a report's `incomplete_steps`;
//! `duet_ops::orphaned_partial_path` re-derives an orphaned partial's real
//! on-disk path; and `duet_ops::Journal::resolve` durably retires a
//! report's dangling intents so it stops resurfacing. This module is only
//! the view and the two actions (resume/discard) on top, plus
//! `Workspace`'s startup wiring in `workspace.rs`.
//!
//! # The one thing this whole module exists to get right
//!
//! `duet_ops::journal`'s own module doc comment states it plainly:
//! `JournalReader::scan` recomputes `incomplete_steps`/`orphaned_partials`
//! *purely* from a journal's own `Intent`/`Completion` records. Deleting an
//! orphaned partial file, or handing its remaining steps to a brand-new
//! job, changes nothing about those records by itself. **If [`Self::
//! resume_selected`] or [`Self::discard_selected`] ever let a report drop
//! out of `self.reports` without a corresponding `Journal::resolve` call
//! having actually landed on disk, that exact report reappears on every
//! future launch, forever.** Both actions are therefore built as the same
//! two-phase shape: do the real work (enqueue a resume job / delete the
//! partials), *then* resolve the original job's journal. A discarded report
//! leaves this dialog's own list ([`Self::retire`]) once `resolve` itself has
//! succeeded. A resumed one leaves it when its job is in the queue, which
//! resolves the journal the moment that job has one of its own, and not
//! before: until then only the original journal knows of the work, and an
//! early `resolve` would lose it with the process.
//!
//! # Overlay architecture: mirrors `crate::operation_manager`, not
//! `crate::job_report_dialog`
//!
//! Every report needs its own keyboard-selectable target for Enter/`D`/
//! `Space` to act on — the same "a single `cursor: usize` index into a
//! deterministically ordered list, re-clamped every render" shape
//! `crate::operation_manager::OperationManagerState` already established
//! for exactly the same reason (bare `Up`/`Down`/`P`/`R`/`C`, no text field
//! anywhere in this overlay to compete with). `crate::job_report_dialog`'s
//! list is the wrong template here: it has no cursor at all, because
//! nothing in it needs one (Enter/`R` there act on the *whole* report, not
//! a selected row).
//!
//! Plain `div` rows inside an `.overflow_y_scroll()` container, not a
//! `duet_widgets::list::List`/`ListDelegate` — same reasoning
//! `job_report_dialog.rs`'s own module doc comment gives: a startup review
//! list of, realistically, a handful of interrupted jobs has no fuzzy
//! search or filtering need the `ListDelegate` machinery exists for.
//!
//! `Workspace` owns `Option<Entity<RecoveryDialogState>>` plus
//! `recovery_dialog_previous_focus: Option<FocusHandle>`, the same pair
//! every sibling dialog has — but see [`Self::finish_action`]'s doc comment
//! for why this dialog, uniquely, never calls a `_deferred` close variant.
//!
//! # Keybindings: no `InputState` anywhere, so bare letters are safe
//!
//! Unlike the attributes/mkdir/rename dialogs (which hold a live text
//! field, so a bare letter key would just get typed into it), nothing in
//! this dialog is a text field — the same situation `delete_dialog.rs`/
//! `job_report_dialog.rs`/`operation_manager.rs` are already in, which is
//! why they too bind plain, unmodified letters (`T`, `R`, `P`/`R`/`C`/`O`)
//! in their own key contexts. `D` for discard follows the same pattern.
//!
//! None of them acts in the first 300 ms (`takes_no_key`), nor in the first
//! 300 ms with the next job under the cursor, or after a dialog that lay over
//! the list is gone ([`RecoveryDialogState::came_back`]): the dialog comes by itself, while
//! the user may be typing for something else, and Enter can go on deleting.
//! Enter and `D` held down since before never do.
//!
//! # Escape: closes without resolving anything, deliberately
//!
//! Escape here does *not* call `Journal::resolve` on anything still in
//! `self.reports`. This is a disclosed scope decision, not a gap: a report
//! still incomplete/carrying orphaned partials when the dialog closes this
//! way simply reappears on the *next* launch, completely unmutated —
//! which is exactly the crash-safety guarantee FR-OPS-07 promises in the
//! first place ("an interrupted operation leaves ... never a silently
//! truncated destination"). Nothing is lost by closing without acting;
//! it is deferred, precisely the way `duet_ops::journal`'s own module doc
//! comment frames the whole mechanism. Mirrors T-5.2.7's rename dialog,
//! whose own module doc comment discloses its stem/extension split as a
//! deliberate substitution rather than the literal spec — a judgment call
//! stated plainly rather than left implicit.
//!
//! # Discard needs no confirmation step, deliberately
//!
//! `crate::delete_dialog` is this codebase's "confirm before destroying
//! user data" pattern, and it deliberately does not apply here: every file
//! [`Self::discard_selected`] ever deletes is a `.duet-partial-<rand>`
//! staging file (`duet_ops::journal`'s own module doc comment: "Destination
//! files are written to `.duet-partial-<rand>` and renamed into place only
//! when complete"), never a real source or destination file the user asked
//! to keep — disposable scratch by construction, not user content. A bare
//! `D` with no second confirmation is therefore consistent with how the
//! rest of this app already treats actions that touch nothing but its own
//! staging artifacts, not an inconsistency with `delete_dialog.rs`.
//!
//! # Inspect is an inline toggle, not a third overlay layer
//!
//! `Space` flips [`RecoveryDialogState::inspecting`] for the cursor row and
//! [`Self::render`] expands that one row in place — no second dialog, no
//! extra `Entity`. Shows the job's kind, "`N` of `M` steps remaining", and
//! one short line per still-dangling step ([`describe_incomplete_step`]).
//!
//! # A refusal is shown here, not in a notice
//!
//! What keeps a job in the list ([`Refusal`]) is long: how the drive has to be
//! checked, with commands. It is shown above the list while its job is under
//! the cursor, scrolls (PgUp and PgDn), and `C` copies the commands.
//!
//! # Resume/discard's off-thread shape, and why there is no `_deferred`
//! close variant here
//!
//! Both actions run their real work — `queue.enqueue`/`fs.remove` plus the
//! `Interrupted::resolve` call that makes it durable — inside one
//! `tokio_handle.spawn`'d task on `duet-ui`'s real multi-threaded Tokio
//! runtime, with no `spawn_blocking` wrapper around the blocking journal/FS
//! calls (but for `Interrupted::take`, which reads every journal). That is
//! not an oversight: `duet_ops::executor`'s own `execute()`
//! doc comment (its "Operational requirement: needs a genuinely
//! multi-threaded runtime" section) documents this codebase's actual
//! convention — blocking local-FS/journal calls run inline on a runtime
//! that already has enough worker threads to tolerate it, because the real
//! off-thread dispatch is the shell layer running the *whole task* off the
//! GPUI thread in the first place, not per-syscall isolation. Every sibling
//! dialog's `spawn_delete_job`/`start_job` already does exactly
//! this for `Journal::open`'s own synchronous file creation.
//!
//! The GPUI-side continuation, though, is `window.spawn` (an
//! `AsyncWindowContext`), not `cx.spawn` (a plain `AsyncApp`) — unlike
//! every sibling dialog's `confirm`/`rerun`, which use `cx.spawn` and
//! therefore have no live `Window` at the point they want to close,
//! forcing them through `Workspace::close_*_dialog_deferred` and its
//! `pending_focus_restore` one-render-later dance.
//! `WeakEntity::update_in` against an `AsyncWindowContext` *does* hand the
//! continuation a live `&mut Window`, so [`Self::retire`] calls
//! `Workspace::close_recovery_dialog` — the immediate variant — directly.
//! This module therefore defines no `close_recovery_dialog_deferred` at
//! all in `workspace.rs`: there is no "no live `Window`" gap here for one
//! to bridge.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use duet_ops::{
    AnchorRole, ConflictResolver, Discarded, DriveCheck, Interrupted, Job, JobId, JobKind,
    JobState, NotTaken, Plan, QueueManager, RecoveryReport, ResumeError, Step,
};
use duet_types::VPath;
use duet_vfs::{FileSystem, LocalFs};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, ScrollHandle, StatefulInteractiveElement as _,
    Styled as _, WeakEntity, Window, actions, div, px,
};

use crate::copy_move_dialog::JOB_CONCURRENCY;
use crate::follow_cursor::{FollowCursor, least_height};
use crate::operation_manager::describe_kind;
use crate::pause::Pause;
use crate::workspace::{NoticeLevel, Workspace};

// This dialog's own actions. `CloseRecoveryDialog` mirrors every sibling
// overlay's Escape convention (see the module doc comment for why this one
// deliberately resolves nothing on the way out); the rest are this
// dialog's own reasonable, unclaimed-elsewhere bindings -- there is no TC
// precedent to match (Total Commander has no comparable startup recovery
// UI), the same disclosed-default situation `job_report_dialog.rs`'s own
// `R`/Enter chords are already in.
actions!(
    duet_recovery_dialog,
    [
        CloseRecoveryDialog,
        RecoveryDialogCursorUp,
        RecoveryDialogCursorDown,
        RecoveryDialogToggleInspect,
        RecoveryDialogResume,
        RecoveryDialogDiscard,
        RecoveryDialogCopyCommands,
        RecoveryDialogScrollUp,
        RecoveryDialogScrollDown,
    ]
);

/// Registers this dialog's own keybindings, scoped to `"RecoveryDialog"`
/// (set on [`RecoveryDialogState::render`]'s own root `div`). Called once
/// from `workspace::run` (and from that module's own test harness),
/// alongside every other `bind_*_keys` function.
pub(crate) fn bind_recovery_dialog_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", CloseRecoveryDialog, Some("RecoveryDialog")),
        KeyBinding::new("up", RecoveryDialogCursorUp, Some("RecoveryDialog")),
        KeyBinding::new("down", RecoveryDialogCursorDown, Some("RecoveryDialog")),
        KeyBinding::new("space", RecoveryDialogToggleInspect, Some("RecoveryDialog")),
        KeyBinding::new("enter", RecoveryDialogResume, Some("RecoveryDialog")),
        KeyBinding::new("d", RecoveryDialogDiscard, Some("RecoveryDialog")),
        KeyBinding::new("c", RecoveryDialogCopyCommands, Some("RecoveryDialog")),
        KeyBinding::new("pageup", RecoveryDialogScrollUp, Some("RecoveryDialog")),
        KeyBinding::new("pagedown", RecoveryDialogScrollDown, Some("RecoveryDialog")),
    ]);
}

/// Why nothing was done with a job, and what to do about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Refusal {
    before: String,
    /// To type in a terminal, one line each.
    commands: Vec<String>,
    after: String,
    /// The job is still there at the next start.
    is_offered_again: bool,
}

/// How [`how_to_finish`] begins.
const THEN_DISCARD: &str = "Then press D";

/// How a refusal says to try once more, in the dialog.
const ENTER_AGAIN: &str = "press Enter on the job again";

/// Once in a refusal with commands.
const IN_THE_TERMINAL: &str =
    "The terminal asks for your password and shows nothing as you type. Paste with Ctrl+Shift+V.";

/// The steps of `check` for a drive that can be away, numbered; the last one, after
/// its commands, apart.
fn numbered(check: &DriveCheck) -> (String, String) {
    let mut steps: Vec<String> = (1..)
        .zip(check.steps())
        .map(|(number, step)| match step.starts_with("Unmount") {
            true => format!("{number}. Plug the drive in if it isn't. {step}"),
            false => format!("{number}. {step}"),
        })
        .collect();
    let last = steps.pop().unwrap_or_default();
    (steps.join("\n"), last)
}

impl Refusal {
    /// Of a job nothing was done with.
    fn of_one_kept(before: String) -> Refusal {
        Refusal {
            is_offered_again: true,
            ..before.into()
        }
    }

    /// For when the dialog that would show it was closed.
    fn without_the_dialog(&self) -> Notice {
        let mut text = self.before.clone();
        if !self.after.is_empty() {
            // Its `D` is not here.
            let there = "Then start Duet again, and in its list of interrupted operations press D";
            let after = self.after.replacen(THEN_DISCARD, there, 1);
            let again = "start Duet again and press Enter on the job in its list of interrupted \
                         operations";
            let after = after.replacen(ENTER_AGAIN, again, 1);
            text = format!("{text}\n{after}");
        }
        if self.is_offered_again {
            text = format!("The job is offered again the next time Duet starts.\n\n{text}");
        }
        Notice {
            level: NoticeLevel::Error,
            text,
            commands: self.commands.clone(),
        }
    }
}

impl From<String> for Refusal {
    fn from(before: String) -> Refusal {
        Refusal {
            before,
            ..Refusal::default()
        }
    }
}

/// What the user is told about a job that has left the list.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Notice {
    level: NoticeLevel,
    text: String,
    commands: Vec<String>,
}

/// T-5.2.5's startup recovery view. See the module doc comment for the
/// full architecture; `Workspace::new` is the only constructor call site,
/// reached only when a startup journal scan found at least one report that
/// `!incomplete_steps.is_empty() || !orphaned_partials.is_empty()` (that
/// filter itself lives in `workspace.rs`, not here -- this module trusts
/// whatever list it is handed).
pub(crate) struct RecoveryDialogState {
    /// Shrinks as reports are resumed/discarded ([`Self::retire`]) -- never
    /// re-scanned from disk after construction, matching
    /// `JobReportDialogState`'s own "a snapshot, not a live handle"
    /// precedent (this dialog only ever opens once, at startup, against a
    /// job set that cannot itself change out from under it before the user
    /// acts).
    reports: Vec<RecoveryReport>,
    /// The selected row, as an index into `reports` -- see the module doc
    /// comment's "mirrors `crate::operation_manager`" section.
    cursor: usize,
    follow_cursor: FollowCursor,
    /// Whether the cursor row's detail is expanded -- see the module doc
    /// comment's "Inspect is an inline toggle" section.
    inspecting: bool,
    /// `true` while a resume/discard is in flight for the cursor row --
    /// guards against a double-Enter/double-`D` re-entering
    /// [`Self::resume_selected`]/[`Self::discard_selected`] while a
    /// previous one is still running, same reasoning as every sibling
    /// dialog's own `planning` guard.
    busy: bool,
    /// Of the last action, and the job it is about.
    refused: Option<(JobId, Refusal)>,
    /// Its commands were copied.
    copied: bool,
    refused_scroll: ScrollHandle,
    focus_handle: FocusHandle,
    workspace: WeakEntity<Workspace>,
    tokio_handle: tokio::runtime::Handle,
    queue: Arc<QueueManager>,
    /// The same `state_dir` `Workspace::new`'s own startup scan already
    /// resolved -- passed in whole, not re-derived, since a `RecoveryReport`
    /// carries no path of its own back to the journal file it came from
    /// (`duet_ops::journal::jobs_dir`'s naming convention is private to
    /// that module).
    state_dir: PathBuf,
    conflict_resolver: Arc<dyn ConflictResolver>,
    /// See [`Self::takes_no_key`].
    pause: Pause,
    /// While the user waits for what is left of a delete: the job that was
    /// interrupted, and who opens the report of the one that lists it.
    wants_the_list: Option<(JobId, tokio::sync::oneshot::Sender<Job>)>,
}

impl RecoveryDialogState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        reports: Vec<RecoveryReport>,
        workspace: WeakEntity<Workspace>,
        tokio_handle: tokio::runtime::Handle,
        queue: Arc<QueueManager>,
        state_dir: PathBuf,
        conflict_resolver: Arc<dyn ConflictResolver>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        // `Workspace::new` always has a live `Window` at its own
        // construction call site (it is one of `new`'s own parameters),
        // same as every sibling dialog's `new` -- so focus is taken
        // immediately rather than deferred to the next render.
        window.focus(&focus_handle);
        Self {
            reports,
            cursor: 0,
            follow_cursor: FollowCursor::default(),
            inspecting: false,
            busy: false,
            refused: None,
            copied: false,
            refused_scroll: ScrollHandle::new(),
            focus_handle,
            workspace,
            tokio_handle,
            queue,
            state_dir,
            conflict_resolver,
            pause: Pause::begun(),
            wants_the_list: None,
        }
    }

    /// Whether the report of `job`, which has ended, is shown from here.
    pub(crate) fn takes_the_list(&mut self, job: Job) -> bool {
        let is_it = |(of, _): &mut (JobId, _)| job.plan.goes_on_with() == Some(*of);
        let wanted = self.wants_the_list.take_if(is_it);
        wanted.is_some_and(|(_, shows)| shows.send(job).is_ok())
    }

    /// Whether the user has had [`crate::pause::ENTER_HELD`] to see the job under the cursor,
    /// as in `ConflictDialogState`.
    fn was_seen(&self, cx: &App) -> bool {
        self.pause.is_over(cx)
    }

    /// No key and no click is for this dialog before it was seen, nor once
    /// more after the job under the cursor left the list. Of the keys held
    /// down only Enter, `D` and `C` go nowhere ([`Self::is_an_answer`]); the arrows
    /// may repeat.
    pub(crate) fn takes_no_key(&self, cx: &App) -> bool {
        !self.was_seen(cx)
    }

    /// Something lay over the list and is gone: as if it had just come.
    pub(crate) fn came_back(&mut self, cx: &mut Context<Self>) {
        self.pause = Pause::begun();
        cx.notify();
    }

    /// Whether an Enter, `D` or `C` is one for the job under the cursor.
    fn is_an_answer(&self, cx: &App) -> bool {
        self.pause.takes_a_press(cx)
    }

    /// Test-only accessors -- same reasoning as every sibling dialog's own
    /// `#[cfg(test)]` block: `workspace.rs`'s end-to-end tests need to read
    /// this otherwise-private state without a public API surface
    /// production code would never use.
    #[cfg(test)]
    pub(crate) fn reports(&self) -> &[RecoveryReport] {
        &self.reports
    }

    #[cfg(test)]
    pub(crate) fn cursor(&self) -> usize {
        self.cursor
    }

    #[cfg(test)]
    pub(crate) fn inspecting(&self) -> bool {
        self.inspecting
    }

    /// Clamps, doesn't wrap -- same convention `crate::file_table::
    /// move_cursor_by`/`crate::operation_manager::cursor_up` already
    /// establish for a plain row cursor.
    fn cursor_up(&mut self, cx: &mut Context<Self>) {
        self.cursor = self.cursor.saturating_sub(1);
        cx.notify();
    }

    fn cursor_down(&mut self, cx: &mut Context<Self>) {
        let len = self.reports.len();
        if len > 0 {
            self.cursor = (self.cursor + 1).min(len - 1);
        }
        cx.notify();
    }

    /// How far down the refusal is (0 or less).
    #[cfg(test)]
    pub(crate) fn scrolled(&self) -> gpui::Pixels {
        self.refused_scroll.offset().y
    }

    #[cfg(test)]
    pub(crate) fn busy(&self) -> bool {
        self.busy
    }

    /// What is shown above the list: about the job under the cursor.
    pub(crate) fn refusal(&self) -> Option<&Refusal> {
        let (job_id, refusal) = self.refused.as_ref()?;
        let selected = self.reports.get(self.cursor)?;
        (selected.job_id == *job_id).then_some(refusal)
    }

    /// `C`.
    fn copy_commands(&mut self, cx: &mut Context<Self>) {
        let Some(refusal) = self.refusal().filter(|shown| !shown.commands.is_empty()) else {
            return;
        };
        let commands = refusal.commands.join("\n");
        crate::clipboard::write_text(cx, commands);
        self.copied = true;
        cx.notify();
    }

    /// PgUp (`by` is -1) and PgDn (1).
    fn scroll_refusal(&mut self, by: f32, cx: &mut Context<Self>) {
        crate::follow_cursor::scroll_by_pages(&self.refused_scroll, by);
        cx.notify();
    }

    fn toggle_inspect(&mut self, cx: &mut Context<Self>) {
        self.inspecting = !self.inspecting;
        cx.notify();
    }

    /// Escape: closes without resolving anything -- see the module doc
    /// comment's own section on why that is a deliberate, disclosed
    /// choice, not a gap.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_recovery_dialog(window, cx);
        });
    }

    /// Enter: hands the cursor report's still-dangling steps to a fresh job
    /// (`Interrupted::prepare_resume` -> `QueueManager::enqueue_resumed`). The
    /// queue durably resolves the *original* job's journal, so that it stops
    /// being reported by a future scan, once the fresh job has a journal of its
    /// own: if that one is cancelled while it waits, or Duet is closed, the
    /// original is offered again at the next start. See the module doc
    /// comment's "the one thing this whole module exists to get right" section.
    fn resume_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some((job_id, kind)) = self.reports.get(self.cursor).map(|r| (r.job_id, r.kind)) else {
            return;
        };
        self.busy = true;
        self.refused = None;
        let list = kind.deletes_for_good().then(|| {
            let (shows, list) = tokio::sync::oneshot::channel();
            self.wants_the_list = Some((job_id, shows));
            list
        });
        cx.notify();

        let state_dir = self.state_dir.clone();
        let queue = self.queue.clone();
        let resolver = self.conflict_resolver.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (later_tx, later) = tokio::sync::oneshot::channel();
        self.tokio_handle.spawn(async move {
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            // `prepare_resume` (T-10.2.1), not a bare `plan_from_recovery`:
            // it removes the interrupted attempt's orphaned partials (the
            // resumed copies stage through fresh names, so nothing else
            // ever would), leaves out the steps whose effect already made
            // it to disk before the crash, and re-gates anything that
            // depended on a step the journal recorded as failed. A folder
            // of the job that is away, or a partial that cannot be removed,
            // aborts before anything is enqueued or resolved: the job stays
            // in the list.
            let interrupted = match take(job_id, &state_dir).await {
                Ok(interrupted) => interrupted,
                Err(e) => {
                    let taken = not_taken(&e).map(Settled::with);
                    let _ = tx.send(taken.map_err(Refusal::of_one_kept));
                    return;
                }
            };
            let resume = match interrupted.prepare_resume(&*fs).await {
                Ok(resume) => resume,
                Err(e) => {
                    let refused = not_resumed(interrupted.report(), &e, DriveCheck::of);
                    // Given back first: "Discard" can be what comes next.
                    drop(interrupted);
                    let _ = tx.send(Err(refused));
                    return;
                }
            };
            if resume.plan.steps.is_empty() {
                // Every dangling step had in fact finished; only its
                // `Completion` record was lost with the process.
                let reason =
                    "nothing left to resume: every interrupted step had already taken effect";
                let resolved = interrupted
                    .resolve(reason)
                    .map(|()| Settled::default())
                    .map_err(|e| not_resolved(&e).into());
                let _ = tx.send(resolved);
                return;
            }
            let (_, closed) = queue.enqueue_resumed(
                interrupted,
                resume.plan,
                0,
                fs,
                state_dir,
                JOB_CONCURRENCY,
                Some(resolver),
            );
            // It can wait behind others for long: this dialog does not. (What
            // was left behind the resumed job reports itself.)
            let _ = tx.send(Ok(Settled {
                notice: None,
                goes_on: true,
            }));
            if let Ok(Err(e)) = closed.await {
                let _ = later_tx.send(not_resolved(&e));
            }
        });

        self.finish_action(job_id, rx, Some(later), list, window, cx);
    }

    /// `D`: deletes every orphaned `.duet-partial-*` file the cursor
    /// report names and, only once every one of them is actually gone
    /// (or was already gone -- see below), durably resolves the original
    /// job's journal. Same two-phase shape as [`Self::resume_selected`],
    /// with "delete the partials" standing in for "enqueue a resume job".
    ///
    /// A real removal failure (permission denied, say -- anything but
    /// `ErrorKind::NotFound`, which this treats as success, matching
    /// `duet_ops::deleter`/`executor`'s own "already gone is fine"
    /// convention throughout) aborts *before* calling `Journal::resolve`:
    /// a partial still sitting on disk, unaccounted for, must never be
    /// reported as durably resolved, or `discard` would have silently
    /// abandoned it. See the module doc comment's "Discard needs no
    /// confirmation" section for why this action has no confirm step at
    /// all -- deleted files are always disposable scratch, never user data.
    fn discard_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(job_id) = self.reports.get(self.cursor).map(|report| report.job_id) else {
            return;
        };
        self.busy = true;
        self.refused = None;
        cx.notify();

        let state_dir = self.state_dir.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tokio_handle.spawn(async move {
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            let interrupted = match take(job_id, &state_dir).await {
                Ok(interrupted) => interrupted,
                Err(e) => {
                    let taken = not_taken(&e).map(Settled::with);
                    let _ = tx.send(taken.map_err(Refusal::of_one_kept));
                    return;
                }
            };
            let discarded = match interrupted.discard_orphaned_partials(&*fs).await {
                Ok(discarded) => discarded,
                Err(e) => {
                    drop(interrupted);
                    let _ = tx.send(Err(not_resolved(&e).into()));
                    return;
                }
            };
            let resolved = interrupted
                .resolve("discarded at startup recovery")
                .map(|()| Settled::with(left_behind(&discarded, DriveCheck::of)))
                .map_err(|e| not_resolved(&e).into());
            let _ = tx.send(resolved);
        });

        self.finish_action(job_id, rx, None, None, window, cx);
    }

    /// The shared "await the tokio task, then reconcile GPUI state" half of
    /// both [`Self::resume_selected`] and [`Self::discard_selected`] --
    /// they differ only in what runs *before* this (enqueue-then-resolve
    /// versus delete-partials-then-resolve), never in how the outcome is
    /// folded back. `later`: a problem that shows only after the report has
    /// left the dialog. `list`: see [`Self::wants_the_list`]; the dialog waits for it
    /// a moment ([`WAITS_FOR_THE_LIST`]), and what comes later is a notice.
    ///
    /// Uses `window.spawn`, not `cx.spawn` -- see the module doc comment's
    /// own section on why that gives [`Self::retire`] a live `&mut Window`
    /// to call `Workspace::close_recovery_dialog` (the immediate variant)
    /// directly, with no `_deferred` sibling needed anywhere in this
    /// dialog.
    fn finish_action(
        &mut self,
        job_id: JobId,
        rx: tokio::sync::oneshot::Receiver<Result<Settled, Refusal>>,
        later: Option<tokio::sync::oneshot::Receiver<String>>,
        list: Option<tokio::sync::oneshot::Receiver<Job>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        let weak = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let outcome = rx.await.unwrap_or_else(|_| {
                    let dropped = "The recovery task was dropped before completing.";
                    Err(dropped.to_string().into())
                });
                // Also if the dialog was closed meanwhile: a refusal, which it would
                // show, too.
                let _ = workspace.update(cx, |workspace, cx| {
                    let is_open = workspace.shows_recovery_dialog(weak.entity_id());
                    let notice = match &outcome {
                        Ok(settled) => match &settled.notice {
                            Some(notice) => notice.clone(),
                            None => return,
                        },
                        Err(refusal) if !is_open => refusal.without_the_dialog(),
                        Err(_) => return,
                    };
                    let Notice {
                        level,
                        text,
                        commands,
                    } = notice;
                    workspace.push_notice_with_commands(level, text, commands, cx);
                });
                let mut listed = None;
                if let (Ok(Settled { goes_on: true, .. }), Some(list)) = (&outcome, list) {
                    let waited = cx.background_executor().timer(WAITS_FOR_THE_LIST);
                    listed = tokio::select! {
                        biased;
                        job = list => job.ok(),
                        () = waited => None,
                    };
                }
                let left = listed.as_ref().map(items_left);
                let shown = weak.update_in(cx, |this, window, cx| {
                    this.busy = false;
                    this.wants_the_list = None;
                    match outcome {
                        Ok(_) => {
                            this.retire(job_id, window, cx);
                            if let Some(job) = listed {
                                let _ = workspace.update(cx, |workspace, cx| {
                                    workspace.show_what_is_left(job, window, cx);
                                });
                            }
                        }
                        Err(refusal) => {
                            this.refused = Some((job_id, refusal));
                            this.copied = false;
                            this.refused_scroll = ScrollHandle::new();
                            // It is new, and moves the list: the second Enter of a
                            // double one is not for it.
                            this.came_back(cx);
                        }
                    }
                });
                // Closed with the list on its way.
                if let (Err(_), Some(left)) = (shown, left) {
                    let _ = workspace.update(cx, |workspace, cx| {
                        workspace.push_what_is_left(left, cx);
                    });
                }
                if let Some(later) = later
                    && let Ok(problem) = later.await
                {
                    let _ = workspace.update(cx, |workspace, cx| {
                        workspace.push_pending_notice(NoticeLevel::Error, problem, cx);
                    });
                }
            })
            .detach();
    }

    /// Removes `job_id`'s report -- called only once its journal has
    /// actually been marked resolved, or the queue has the job that will do so
    /// (see the module doc comment). Looks the report up by `job_id` rather than assuming it
    /// is still at `self.cursor`: the async gap between firing the action
    /// and this landing means the cursor may have moved on to a different
    /// report in the meantime, which then stays under it. Otherwise clamps
    /// the cursor into the shrunk list, and closes the dialog once nothing is left to review.
    fn retire(&mut self, job_id: JobId, window: &mut Window, cx: &mut Context<Self>) {
        let at_cursor = self.reports.get(self.cursor).map(|r| r.job_id);
        self.reports.retain(|r| r.job_id != job_id);
        if self.reports.is_empty() {
            let workspace = self.workspace.clone();
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.close_recovery_dialog(window, cx);
            });
            return;
        }
        // The user may have gone on to another one meanwhile.
        let same = self
            .reports
            .iter()
            .position(|r| Some(r.job_id) == at_cursor);
        self.cursor = same.unwrap_or(self.cursor.min(self.reports.len() - 1));
        // Another job is under the cursor, or at least the rows have moved.
        self.came_back(cx);
    }
}

impl Focusable for RecoveryDialogState {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// How long "Working…" is shown for the list of what a delete left. It is there at
/// once, unless its job has to wait for others.
const WAITS_FOR_THE_LIST: Duration = Duration::from_secs(2);

/// What became of the job at the cursor, which leaves the list.
#[derive(Default)]
struct Settled {
    notice: Option<Notice>,
    /// Another job is queued, which goes on with it.
    goes_on: bool,
}

impl Settled {
    fn with(notice: Option<Notice>) -> Self {
        let goes_on = false;
        Self { notice, goes_on }
    }
}

pub(crate) fn items_left(job: &Job) -> usize {
    match &job.state {
        JobState::Terminal { report, .. } => report.skipped.len(),
        _ => 0,
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// What the keys do for the report at the cursor.
fn hint(deletes_for_good: bool) -> &'static str {
    if deletes_for_good {
        "Up/Down select \u{2022} Enter show what is left (deletes nothing) \u{2022} D discard \
         without a list \u{2022} Space inspect \u{2022} Esc later"
    } else {
        "Up/Down select \u{2022} Enter resume \u{2022} D discard \u{2022} Space inspect \u{2022} \
         Esc close (reappears next launch)"
    }
}

/// One report's collapsed summary line: kind, job id (so a repeated kind
/// across several reports is still distinguishable), and what needs
/// attention. A free function so it's unit-testable without a GPUI
/// harness, same reasoning as `job_report_dialog::report_title`.
fn report_summary(report: &RecoveryReport) -> String {
    if report.kind.deletes_for_good() {
        let what = match report.kind {
            JobKind::PurgeTrash => "Emptying the trash",
            _ => "Permanent delete",
        };
        return format!(
            "{what} (job #{}): stopped before it finished. Duet will not delete anything more.",
            report.job_id.0
        );
    }
    let steps = report.incomplete_steps.len();
    let partials = report.orphaned_partials.len();
    // What the job had not finished when it died, beyond the steps caught
    // mid-flight (T-10.2.1): the ones it never reached, and the ones that
    // had failed or been skipped -- whose report died with the process. A
    // resume does all of them.
    let outstanding = report.remaining_steps().len().saturating_sub(steps);
    let mut parts = Vec::new();
    if steps > 0 {
        parts.push(format!("{steps} step{} interrupted", plural(steps)));
    }
    if outstanding > 0 {
        parts.push(format!(
            "{outstanding} step{} still to do",
            plural(outstanding)
        ));
    }
    if partials > 0 {
        parts.push(format!("{partials} orphaned partial{}", plural(partials)));
    }
    let detail = if parts.is_empty() {
        // Unreachable through the UI (`Workspace::new`'s own startup scan
        // filters a report out unless one of the two counts above is
        // non-zero), but this still has to say something honest rather
        // than an empty string, same reasoning `job_report_dialog::
        // report_title`'s own "nothing to report" fallback documents.
        "nothing outstanding".to_string()
    } else {
        parts.join(", ")
    };
    format!(
        "{} (job #{}) \u{2014} {detail}",
        describe_kind(report.kind),
        report.job_id.0
    )
}

/// A short, human-readable line for one still-dangling step -- shown only
/// inside the inline "inspect" expansion. Every [`Step`] variant is matched
/// explicitly (no wildcard arm), same "a future variant fails to compile
/// here rather than silently getting a placeholder" convention `Step::
/// kind`/`Step::depends_on` themselves already establish.
fn describe_incomplete_step(step: &Step, deletes_for_good: bool) -> String {
    match step {
        Step::Remove { target, .. } if deletes_for_good => {
            format!("Was being deleted: {}", path_str(target))
        }
        Step::CreateDir { dest, .. } => format!("Create directory {}", path_str(dest)),
        Step::CopyFile { dest, .. } => format!("Copy to {}", path_str(dest)),
        Step::Reflink { dest, .. } => format!("Reflink to {}", path_str(dest)),
        Step::Rename { dest, .. } => format!("Rename to {}", path_str(dest)),
        Step::Link { dest, .. } => format!("Hardlink to {}", path_str(dest)),
        Step::Symlink { link_path, .. } => format!("Create symlink {}", path_str(link_path)),
        Step::SetMeta { target, .. } => format!("Set attributes on {}", path_str(target)),
        Step::Remove { target, .. } => format!("Remove {}", path_str(target)),
        Step::Verify { dest, .. } => format!("Verify {}", path_str(dest)),
        Step::WriteTrashInfo { info_path, .. } => {
            format!("Write trash metadata {}", path_str(info_path))
        }
        Step::Skip { path, .. } => format!("Report {} as left out", path_str(path)),
    }
}

/// The plain absolute path, not `VPath`'s `file:///...` `Display` form --
/// same choice `job_report_dialog::error_path`/`crate::link_dialog` already
/// make for a line a user is scanning for a filename.
pub(crate) fn path_str(p: &VPath) -> &str {
    p.inner().as_str()
}

impl Render for RecoveryDialogState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        Pause::drawn(self, |this| &mut this.pause, cx);
        // The row that is looked into, the cursor's, is higher.
        let count = self.reports.len();
        let shape = match self.inspecting {
            true => (self.cursor + 1) * (count + 1) + count,
            false => count,
        };
        let has_refusal = self.refusal().is_some();
        // (The list is lower then.)
        let shape = shape * 2 + usize::from(has_refusal);
        let scroll = self
            .follow_cursor
            .follow(self.cursor, shape, window, cx)
            .clone();
        let tokens = TokenPalette::current(cx);
        let refusal = self.refusal();
        let has_commands = refusal.is_some_and(|refusal| !refusal.commands.is_empty());
        let refusal = refusal.map(|refusal| render_refusal(refusal, &self.refused_scroll, tokens));
        let title = format!(
            "{} interrupted operation{} \u{2014} review",
            self.reports.len(),
            plural(self.reports.len())
        );

        let rows: Vec<_> = self
            .reports
            .iter()
            .enumerate()
            .map(|(ix, report)| {
                render_report_row(
                    report,
                    ix == self.cursor,
                    ix == self.cursor && self.inspecting,
                    tokens,
                )
            })
            .collect();

        let hint = if self.busy {
            "Working\u{2026}".to_string()
        } else {
            let at_cursor = self.reports.get(self.cursor);
            hint(at_cursor.is_some_and(|report| report.kind.deletes_for_good())).to_string()
        };
        let hint = match (has_commands, self.copied) {
            (false, _) => hint,
            (true, false) => {
                format!("C copy the commands \u{2022} PgUp/PgDn scroll \u{2022} {hint}")
            }
            (true, true) => format!("Commands copied \u{2022} PgUp/PgDn scroll \u{2022} {hint}"),
        };

        div()
            .id("recovery-dialog")
            .key_context("RecoveryDialog")
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .max_h(crate::workspace::dialog_height(window))
            .child(div().flex_none().font_weight(FontWeight::BOLD).child(title))
            .children(refusal)
            .child(
                div()
                    .id("recovery-dialog-list")
                    .debug_selector(|| "recovery-dialog-list".into())
                    .flex()
                    .flex_col()
                    .gap_1()
                    .map(|this| match has_refusal {
                        // The refusal is what has to be read, and gives way: it
                        // scrolls.
                        true => this.flex_none().max_h(px(60.)),
                        false => this.min_h(least_height(self.reports.len())).max_h(px(320.)),
                    })
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .children(rows),
            )
            .child(
                div()
                    .debug_selector(|| "recovery-hint".to_string())
                    .flex_none()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child(hint),
            )
            .on_action(cx.listener(|this, _: &CloseRecoveryDialog, window, cx| {
                this.close(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &RecoveryDialogCursorUp, _window, cx| {
                    this.cursor_up(cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &RecoveryDialogCursorDown, _window, cx| {
                    this.cursor_down(cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &RecoveryDialogToggleInspect, _window, cx| {
                    this.toggle_inspect(cx);
                }),
            )
            .on_action(cx.listener(|this, _: &RecoveryDialogResume, window, cx| {
                if this.is_an_answer(cx) {
                    this.resume_selected(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RecoveryDialogDiscard, window, cx| {
                if this.is_an_answer(cx) {
                    this.discard_selected(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RecoveryDialogCopyCommands, _, cx| {
                if this.is_an_answer(cx) {
                    this.copy_commands(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RecoveryDialogScrollUp, _, cx| {
                this.scroll_refusal(-1., cx);
            }))
            .on_action(cx.listener(|this, _: &RecoveryDialogScrollDown, _, cx| {
                this.scroll_refusal(1., cx);
            }))
    }
}

/// Why the job under the cursor is still in the list ([`Refusal`]).
fn render_refusal(
    refusal: &Refusal,
    scroll: &ScrollHandle,
    tokens: &TokenPalette,
) -> impl IntoElement {
    let commands = (!refusal.commands.is_empty()).then(|| {
        div()
            .id("recovery-dialog-commands")
            .font_family("monospace")
            .px_2()
            .py_1()
            .bg(tokens.color.panel_bg_inactive)
            .children(refusal.commands.iter().cloned())
    });
    div()
        .id("recovery-dialog-refusal")
        .debug_selector(|| "recovery-refusal".to_string())
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .min_h(px(0.))
        .border_1()
        .border_color(tokens.color.error)
        .overflow_y_scroll()
        .track_scroll(scroll)
        .text_size(px(12.))
        .child(div().flex_none().child(refusal.before.clone()))
        .children(commands)
        .when(!refusal.after.is_empty(), |this| {
            this.child(div().flex_none().child(refusal.after.clone()))
        })
}

/// One report's row: the collapsed summary, plus (only for the cursor row,
/// only while [`RecoveryDialogState::inspecting`]) the expanded detail. A
/// free function, not a method -- it only ever reads already-gathered data,
/// the same "no reason for this to be a method" shape `crate::
/// operation_manager::render_job_row` already establishes for its own
/// per-row rendering.
fn render_report_row(
    report: &RecoveryReport,
    selected: bool,
    inspecting: bool,
    tokens: &TokenPalette,
) -> impl IntoElement {
    div()
        .id(("recovery-dialog-row", report.job_id.0 as usize))
        .flex()
        .flex_col()
        .gap_px()
        .px_2()
        .py_1()
        .when(selected, |this| {
            this.debug_selector(|| "recovery-dialog-cursor".into())
                .bg(tokens.color.selection_bg)
                .text_color(tokens.color.selection_fg)
        })
        .child(
            div()
                .text_size(px(12.))
                .min_w(px(0.))
                .child(report_summary(report)),
        )
        .when(inspecting, |this| this.child(render_inspect_detail(report)))
}

/// The cursor row's expanded detail: "`N` of `M` steps remaining", plus one
/// line per still-dangling step. In the colour of the row's text.
fn render_inspect_detail(report: &RecoveryReport) -> impl IntoElement {
    let step_lines: Vec<_> = report
        .incomplete_steps
        .iter()
        .filter_map(|&ix| report.plan.steps.get(ix as usize).map(|step| (ix, step)))
        .map(|(ix, step)| {
            div().text_size(px(11.)).min_w(px(0.)).child(format!(
                "step {ix}: {}",
                describe_incomplete_step(step, report.kind.deletes_for_good())
            ))
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap_px()
        .pl_2()
        .child(div().text_size(px(11.)).child(format!(
            "{} of {} steps remaining",
            report.remaining_steps().len(),
            report.plan.steps.len()
        )))
        .children(step_lines)
}

/// What the user is told about files a discard did not remove, and how
/// loudly: that something may be left on a drive stays until it is read. Not to
/// delete it: on a drive that was cut off, that can destroy a finished file
/// ([`DriveCheck`]; `check` finds that of a path). The originals are needed after
/// the check too: `fsck.vfat` empties one of two files on the same blocks, and
/// that can be the finished one.
fn left_behind(discarded: &Discarded, check: impl Fn(&VPath) -> DriveCheck) -> Option<Notice> {
    // One by its path; of several the first, and every folder they are in.
    let named = |files: &[VPath]| {
        let first = path_str(files.first()?);
        if files.len() == 1 {
            return Some(first.to_owned());
        }
        let folders: BTreeSet<String> = files
            .iter()
            .filter_map(|file| Some(path_str(&file.parent()?).to_owned()))
            .collect();
        let folders = Vec::from_iter(folders).join(", ");
        Some(format!("{first} and {} more in {folders}", files.len() - 1))
    };
    // Of files on several drives, what holds for any.
    let check_of = |files: &[&VPath]| match files {
        [] => DriveCheck::UNKNOWN,
        [first, rest @ ..] => {
            let first = check(first);
            match rest.iter().all(|file| check(file) == first) {
                true => first,
                false => DriveCheck::UNKNOWN,
            }
        }
    };
    let check_left = check_of(&Vec::from_iter(&discarded.left));
    let left = named(&discarded.left).map(|files| {
        if discarded.left.len() == 1 {
            let check = check_left
                .asked_for("If its drive was unplugged or lost power, check that for errors first");
            format!(
                "The interrupted job left {files}. It can be what another program saved while a \
                 file was being renamed, so it wasn't removed. {check} Then look at the file, and \
                 rename or delete it."
            )
        } else {
            let check = check_left.asked_for(
                "If their drive was unplugged or lost power, check that for errors first",
            );
            format!(
                "The interrupted job left {files}. They can be what another program saved while \
                 files were being renamed, so they weren't removed. {check} Then look at the \
                 files, and rename or delete them."
            )
        }
    });
    let partials = named(&discarded.partials).map(|files| {
        if discarded.partials.len() == 1 {
            format!("An unfinished file may be left: {files}.")
        } else {
            format!("Unfinished files may be left: {files}.")
        }
    });
    let unseen = (!discarded.unseen.is_empty()).then(|| {
        let folders: Vec<&str> = discarded.unseen.iter().map(path_str).collect();
        let folders = folders.join(", ");
        format!(
            "Duet couldn't look into {folders}. Files whose names start with “.duet-partial-” \
             may be left there."
        )
    });
    let not_cleared = !(discarded.partials.is_empty() && discarded.unseen.is_empty());
    // What is in its place says nothing of the drive, not even its kind.
    let check_unclear = DriveCheck::UNKNOWN;
    let before = not_cleared.then(|| {
        let one = discarded.partials.len() == 1 && discarded.unseen.is_empty();
        let it = if one { "it" } else { "them" };
        let (steps, last) = numbered(&check_unclear);
        let steps = [steps, last].into_iter().filter(|step| !step.is_empty());
        let otherwise = check_unclear.otherwise();
        let otherwise = otherwise
            .map(|told| format!("\n{told}"))
            .unwrap_or_default();
        format!(
            "Don't delete {it} or copy to that drive yet. Check it first:\n{}\nKeep your \
             originals: \
             the check can empty a finished copy.{otherwise}",
            Vec::from_iter(steps).join("\n")
        )
    });
    let mut commands = match not_cleared {
        true => check_unclear.commands(),
        false => Vec::new(),
    };
    if left.is_some() {
        for command in check_left.commands() {
            if !commands.contains(&command) {
                commands.push(command);
            }
        }
    }
    let level = if not_cleared {
        NoticeLevel::Error
    } else {
        NoticeLevel::WarningThatStays
    };
    let done = not_cleared.then(|| "Job discarded.".to_string());
    let first = Vec::from_iter([done, partials, unseen, before].into_iter().flatten());
    let told = [first.join(" "), left.unwrap_or_default()];
    let told = Vec::from_iter(told.into_iter().filter(|part| !part.is_empty()));
    (!told.is_empty()).then(|| Notice {
        level,
        text: told.join("\n\n"),
        commands,
    })
}

fn folder_in(role: AnchorRole) -> &'static str {
    match role {
        AnchorRole::Destination => "The destination folder",
        AnchorRole::Source => "The folder the files come from",
    }
}

/// Takes a job that was offered when Duet started, so that no other Duet goes
/// on with it too. Blocking I/O.
async fn take(job_id: JobId, state_dir: &Path) -> Result<Interrupted, NotTaken> {
    let state_dir = state_dir.to_path_buf();
    tokio::task::spawn_blocking(move || Interrupted::take(job_id, &state_dir))
        .await
        .expect("a look at the journals does not panic")
}

/// How an action on a job ends that is not this Duet's (any more). One that
/// another Duet has done leaves the list, as if it had been done here; one that
/// is being worked on stays: it may be there again later.
fn not_taken(why: &NotTaken) -> Result<Option<Notice>, String> {
    match why {
        NotTaken::Closed => Ok(Some(Notice {
            level: NoticeLevel::Warning,
            text: "Another Duet has already resumed or discarded this operation. Nothing was \
                   changed here."
                .to_string(),
            commands: Vec::new(),
        })),
        NotTaken::InUse => Err(
            "This operation is still being worked on, perhaps by another Duet. Nothing was \
             changed. Try again later; if it is finished there, it leaves this list."
                .to_string(),
        ),
        NotTaken::Journal(error) => Err(format!(
            "The record of this operation can't be used ({error}). Nothing was changed; you can \
             try again later."
        )),
        NotTaken::Unclear(path, error) => Err(format!(
            "Another operation may already be continuing this one, but its record \"{}\" can't be \
             read ({error}). Nothing was changed. If a newer Duet wrote it, resume the operation \
             there. If no other Duet is in use, move that file to another folder and try again.",
            path.display()
        )),
    }
}

/// Whether the job was told to replace whatever is there. (One that asked may
/// have been told so; its answers are not in the journal.)
fn overwrote(plan: &Plan) -> bool {
    use duet_ops::ConflictPolicy::Overwrite;
    let answered = |step: &Step| match step {
        Step::CopyFile { conflict, .. }
        | Step::Reflink { conflict, .. }
        | Step::Rename { conflict, .. } => conflict.is_none_or(|policy| policy == Overwrite),
        _ => true,
    };
    plan.options.default_conflict == Overwrite && plan.steps.iter().all(answered)
}

/// How to finish the job of `report`, which can never be resumed.
///
/// If it overwrote: "Overwrite", not "Overwrite if different size": a file that is on the drive
/// with its full size can be the older one the job was to replace, or, where
/// the job did not flush its copies (`copy_durability` is `none`), one whose
/// content never got there. If it did not, "Overwrite" would replace the files
/// it had left alone, and a move would then remove their sources.
///
/// The files to compare with, and that they are needed after the check too: see
/// [`left_behind`].
fn how_to_finish(report: &RecoveryReport) -> &'static str {
    match (report.kind, overwrote(&report.plan)) {
        (JobKind::Copy, true) => {
            "Then press D, and F5 again with “Overwrite”. Keep your originals until you have \
             compared the copies, even after the check: the check itself can empty a finished copy."
        }
        (JobKind::Copy, false) => {
            "Then press D, and F5 again. “Overwrite” also replaces files that were already there \
             before: skip those, and overwrite only what this job left unfinished. Keep your \
             originals until you have compared the copies, even after the check: the check itself \
             can empty a finished copy."
        }
        (JobKind::Move, true) => {
            "Then press D, select what is still in the source folder, and press F6 with \
             “Overwrite”. Look at the files that were already moved, even after the check: the \
             check itself can empty a finished copy."
        }
        (JobKind::Move, false) => {
            "Then press D, select what is still in the source folder, and press F6. “Overwrite” \
             also replaces files that were already there before: skip those, and overwrite only \
             what this job left unfinished. Look at the files that were already moved, even after \
             the check: the check itself can empty a finished copy."
        }
        _ => "Then press D, look at the folder, and start the operation again.",
    }
}

/// What the user is told when a resume of the job of `job` was refused and
/// nothing was run. `check`: how to check the drive a path is on. Each of these
/// can come after a cut, and what they say to do next writes to the drive.
///
/// No device is ever named: the drive was not recognised, or is away, and the
/// one that has its name now can be another.
fn not_resumed(
    job: &RecoveryReport,
    error: &ResumeError,
    check: impl Fn(&VPath) -> DriveCheck,
) -> Refusal {
    // Why, then the check, then the one thing to do: that writes to the drive, and
    // a discard removes files there. `done`: what was changed.
    let checked_after = |why: String, done: &str, action: &str, check: DriveCheck| {
        let check = check.of_one_not_seen();
        let commands = check.commands();
        let (mut steps, last) = numbered(&check);
        let asked =
            "If the drive was unplugged or lost power, check it for errors before you go on:";
        let then = format!("Then {action}");
        let (steps, after) = match steps.is_empty() {
            true => (last, then),
            false => {
                if let Some(otherwise) = check.otherwise() {
                    steps = format!("{steps} {otherwise}");
                }
                if !commands.is_empty() {
                    steps = format!("{steps} {IN_THE_TERMINAL}");
                }
                (steps, format!("{last}\n\n{then}"))
            }
        };
        Refusal {
            before: format!("{why} {done}\n\n{asked}\n{steps}"),
            commands,
            after,
            is_offered_again: true,
        }
    };
    let checked = |why: String, action: &str, check: DriveCheck| {
        checked_after(why, "Nothing was changed.", action, check)
    };
    // (`clear_up` has removed the partial files it could before these.)
    let cleared = "Duet only removed partial files it had left.";
    let there = |at: Option<&VPath>| at.map_or(DriveCheck::UNKNOWN, &check);
    let mut roots = job.plan.roots.iter();
    let destination = roots.find(|root| root.role == AnchorRole::Destination);
    let destination = destination.map(|root| &root.path);
    match error {
        ResumeError::NeverAgain { role, error } => {
            let at = error.path().map(path_str).unwrap_or_default();
            let (steps, last) = numbered(&DriveCheck::FAT_OR_EXFAT);
            Refusal {
                before: format!(
                    "Can't resume: Duet can't recognise the FAT or exFAT drive of {} ({at}) \
                     again. Nothing was changed.\n\nCheck the drive before you copy to it or \
                     delete from it. After a power cut or unplugging, two files can share the \
                     same space, and deleting one damages the other.\n\n{steps} \
                     {IN_THE_TERMINAL}",
                    folder_in(*role).to_lowercase(),
                ),
                commands: DriveCheck::FAT_OR_EXFAT.commands(),
                after: format!("{last}\n\n{}", how_to_finish(job)),
                is_offered_again: true,
            }
        }
        ResumeError::UnknownDrive {
            error,
            of_an_older_duet,
            ..
        } => {
            let at = error.path().map(path_str).unwrap_or_default();
            let why = match of_an_older_duet {
                true => format!(
                    "Can't resume: an older version of Duet saved this job without noting which \
                     drive {at} was on."
                ),
                false => {
                    format!(
                        "Can't resume: Duet can't tell whether {at} is still on the same drive."
                    )
                }
            };
            let action = "press D to discard this job, and choose the files again.";
            checked(why, action, there(error.path()))
        }
        ResumeError::Away { role, error } => {
            let folder = folder_in(*role);
            // (The list of what is left says how to check the drive.)
            if job.kind.deletes_for_good() {
                return Refusal::of_one_kept(format!(
                    "{folder} isn't there or isn't the same one ({error}). Is the drive \
                     connected? Nothing more was deleted. Once it is back, Enter shows what is \
                     left. Or press D to discard this job without that list."
                ));
            }
            let why = format!("{folder} isn't there or isn't the same one ({error}).");
            let action = format!("connect the drive and {ENTER_AGAIN}, or press D to discard it.");
            // (Whatever is there now is not it.)
            checked(why, &action, DriveCheck::UNKNOWN)
        }
        ResumeError::Archive { archive, gone } => {
            let archive = path_str(archive);
            let (why, action) = match gone {
                true => (
                    format!("Can't resume: {archive} isn't there."),
                    format!("connect its drive or put the file back, and {ENTER_AGAIN}."),
                ),
                false => (
                    format!("Can't resume: {archive} has changed since the job began."),
                    "press D to discard this job (copied files stay), and copy again with F5."
                        .to_string(),
                ),
            };
            checked(why, &action, there(destination))
        }
        ResumeError::Unopened { archive, error } => checked(
            format!("Duet couldn't open {} ({error}).", path_str(archive)),
            &format!("{ENTER_AGAIN}."),
            there(destination),
        ),
        ResumeError::Partial(error) => checked_after(
            format!(
                "The job wasn't resumed: a partial file it left couldn't be removed ({error})."
            ),
            cleared,
            &format!("{ENTER_AGAIN}."),
            there(error.path()),
        ),
        ResumeError::Unseen { folder, error } => checked_after(
            format!(
                "The job wasn't resumed: Duet couldn't look into {} for files that an unfinished \
                 rename may have left there ({error}).",
                path_str(folder)
            ),
            cleared,
            &format!("{ENTER_AGAIN}."),
            there(Some(folder)),
        ),
    }
}

fn not_resolved(error: &duet_types::VfsError) -> String {
    format!(
        "The operation ran, but its journal couldn't be marked resolved ({error}) \u{2014} it \
         may reappear at the next launch."
    )
}

#[cfg(test)]
mod tests {
    use duet_ops::{JobId, PlanOptions};
    use duet_types::{MountId, UnixPathBuf, VPath};

    use super::*;

    fn vpath(p: &str) -> VPath {
        VPath::new(MountId::local(), UnixPathBuf::new(p).unwrap())
    }

    fn away(_: &VPath) -> DriveCheck {
        DriveCheck::UNKNOWN
    }

    /// All of it, as it is read.
    fn whole(refusal: &Refusal) -> String {
        let commands = refusal.commands.join("\n");
        format!("{}\n{commands}\n{}", refusal.before, refusal.after)
    }

    /// What another Duet has done leaves the list; what it is busy with stays.
    #[test]
    fn a_job_of_another_duet_leaves_the_list_only_when_it_is_done() {
        let done = not_taken(&NotTaken::Closed).unwrap().unwrap().text;
        let busy = not_taken(&NotTaken::InUse).unwrap_err();
        let unclear = NotTaken::Unclear("/state/jobs/7.journal".into(), "new".to_string());
        let unclear = not_taken(&unclear).unwrap_err();
        assert!(unclear.contains("/state/jobs/7.journal"), "{unclear}");
        assert!(unclear.contains("move that file"), "{unclear}");
        assert!(done.contains("Another Duet"), "{done}");
        // It can be this one.
        assert!(busy.contains("perhaps by another Duet"), "{busy}");
        for said in [done, busy, unclear] {
            assert!(said.contains("Nothing was changed"), "{said}");
        }
        let error = duet_types::VfsError::new(duet_types::ErrorKind::Permission, "no access");
        let unread = not_taken(&NotTaken::Journal(Box::new(error))).unwrap_err();
        assert!(unread.contains("no access"), "{unread}");
    }

    #[test]
    fn a_refused_resume_names_the_folder_and_says_nothing_was_changed() {
        for (role, folder) in [
            (
                AnchorRole::Destination,
                "The destination folder isn't there",
            ),
            (
                AnchorRole::Source,
                "The folder the files come from isn't there",
            ),
        ] {
            let error = duet_types::VfsError::new(duet_types::ErrorKind::NotFound, "/mnt/stick: x");
            let error = ResumeError::Away {
                role,
                error: Box::new(error),
            };
            let ends = [
                (
                    JobKind::Copy,
                    "Nothing was changed.\n\nIf the drive was unplugged or lost power, check it \
                     for errors before you go on:\n1. Plug the drive in if it isn't. Unmount the \
                     drive everywhere",
                ),
                (
                    JobKind::Delete { permanent: true },
                    "Nothing more was deleted. Once it is back, Enter shows what is left. Or \
                     press D to discard this job without that list.",
                ),
            ];
            for (kind, end) in ends {
                let refusal = not_resumed(&report(kind, vec![], vec![]), &error, away);
                let text = whole(&refusal);
                // What is left is listed first, with how to check its drive.
                assert!(text.starts_with(folder), "{text}");
                assert!(text.contains("/mnt/stick"), "{text}");
                assert_eq!(refusal.commands.is_empty(), kind.deletes_for_good());
                assert!(text.contains(end), "{text}");
                if !kind.deletes_for_good() {
                    let then = "Mount it again.\n\nThen connect the drive and press Enter on the \
                                job again, or press D to discard it.";
                    assert!(refusal.after.ends_with(then), "{text}");
                }
            }
        }
    }

    #[test]
    fn a_job_whose_drive_is_unknown_is_not_put_off_either() {
        let error = |of_an_older_duet| {
            let error = duet_types::VfsError::new(duet_types::ErrorKind::Fatal, "refused: why")
                .with_path(vpath("/mnt/stick/a"));
            ResumeError::UnknownDrive {
                role: AnchorRole::Source,
                error: Box::new(error),
                of_an_older_duet,
            }
        };
        let job = report(JobKind::Delete { permanent: false }, vec![], vec![]);
        let said = |older| not_resumed(&job, &error(older), away);
        let check = " Nothing was changed.\n\nIf the drive was unplugged or lost power, check it \
                     for errors before you go on:\n1. ";
        for (older, why) in [
            (
                true,
                "Can't resume: an older version of Duet saved this job without noting which drive \
                 /mnt/stick/a was on.",
            ),
            (
                false,
                "Can't resume: Duet can't tell whether /mnt/stick/a is still on the same drive.",
            ),
        ] {
            let said = said(older);
            assert!(
                said.before.starts_with(&format!("{why}{check}")),
                "{said:?}"
            );
            let then = "\n\nThen press D to discard this job, and choose the files again.";
            assert!(said.after.ends_with(then), "{said:?}");
        }
    }

    /// Every refusal that asks for a check: why, that nothing was changed, the check as
    /// numbered steps, and only then the one thing to do, which writes to the drive.
    #[test]
    fn a_refusal_says_why_then_the_check_then_what_to_do() {
        let error = || {
            let error = duet_types::VfsError::new(duet_types::ErrorKind::Fatal, "why");
            Box::new(error.with_path(vpath("/mnt/stick/a")))
        };
        let role = AnchorRole::Destination;
        let archive = || vpath("/mnt/stick/a.zip");
        let enter = "Then press Enter on the job again.";
        let older = |of_an_older_duet| ResumeError::UnknownDrive {
            role,
            error: error(),
            of_an_older_duet,
        };
        for (refused, why, then) in [
            (
                older(true),
                "Can't resume: an older version of Duet saved this job without noting which \
                 drive /mnt/stick/a was on.",
                "Then press D to discard this job, and choose the files again.",
            ),
            (
                older(false),
                "Can't resume: Duet can't tell whether /mnt/stick/a is still on the same drive.",
                "Then press D to discard this job, and choose the files again.",
            ),
            (
                ResumeError::Archive {
                    archive: archive(),
                    gone: false,
                },
                "Can't resume: /mnt/stick/a.zip has changed since the job began.",
                "Then press D to discard this job (copied files stay), and copy again with F5.",
            ),
            (
                ResumeError::Archive {
                    archive: archive(),
                    gone: true,
                },
                "Can't resume: /mnt/stick/a.zip isn't there.",
                "Then connect its drive or put the file back, and press Enter on the job again.",
            ),
            (
                ResumeError::Unopened {
                    archive: archive(),
                    error: error(),
                },
                "Duet couldn't open /mnt/stick/a.zip (",
                enter,
            ),
            (
                ResumeError::Away {
                    role,
                    error: error(),
                },
                "The destination folder isn't there or isn't the same one (",
                "Then connect the drive and press Enter on the job again, or press D to discard \
                 it.",
            ),
            (
                ResumeError::Partial(error()),
                "The job wasn't resumed: a partial file it left couldn't be removed (",
                enter,
            ),
            (
                ResumeError::Unseen {
                    folder: vpath("/mnt/stick"),
                    error: error(),
                },
                "The job wasn't resumed: Duet couldn't look into /mnt/stick for files",
                enter,
            ),
        ] {
            let job = report(JobKind::Copy, vec![], vec![]);
            let refusal = not_resumed(&job, &refused, away);
            let before = &refusal.before;
            assert!(before.starts_with(why), "{before}");
            let (said, check) = before.split_once("\n\n").unwrap();
            // Partial files were removed before these.
            let done = match refused {
                ResumeError::Partial(_) | ResumeError::Unseen { .. } => {
                    " Duet only removed partial files it had left."
                }
                _ => " Nothing was changed.",
            };
            assert!(said.ends_with(done), "{said}");
            let asked = "If the drive was unplugged or lost power, check it for errors before you \
                         go on:\n1. Plug the drive in if it isn't. Unmount the drive everywhere";
            assert!(check.starts_with(asked), "{check}");
            assert!(check.contains("\n2. In a terminal"), "{check}");
            assert!(check.ends_with(IN_THE_TERMINAL), "{check}");
            assert!(
                !check.contains("press D") && !check.contains("Enter"),
                "{check}"
            );
            assert_eq!(refusal.commands, DriveCheck::UNKNOWN.commands());
            assert_eq!(refusal.after, format!("3. Mount it again.\n\n{then}"));
            assert!(refusal.is_offered_again);
            // Without the dialog its keys are said where they are.
            let text = refusal.without_the_dialog().text;
            assert!(!text.contains(ENTER_AGAIN), "{text}");
            assert!(!text.contains(THEN_DISCARD), "{text}");
        }
    }

    #[test]
    fn a_job_that_can_never_be_resumed_is_not_put_off() {
        let job = |kind| {
            let mut report = report(kind, vec![], vec![]);
            report.plan.options.default_conflict = duet_ops::ConflictPolicy::Overwrite;
            report
        };
        let told = |role, kind| {
            let error = duet_types::VfsError::new(duet_types::ErrorKind::Fatal, "refused: why")
                .with_path(vpath("/mnt/stick/dst"));
            let error = Box::new(error);
            whole(&not_resumed(
                &job(kind),
                &ResumeError::NeverAgain { role, error },
                away,
            ))
        };
        let copy = told(AnchorRole::Destination, JobKind::Copy);
        assert_eq!(
            copy,
            "Can't resume: Duet can't recognise the FAT or exFAT drive of the destination folder \
             (/mnt/stick/dst) again. Nothing was changed.\n\nCheck the drive before you copy to it \
             or delete from it. After a power cut or unplugging, two files can share the same \
             space, and deleting one damages the other.\n\n1. Plug the drive in if it isn't. \
             Unmount the drive everywhere (don't eject it).\n2. In a terminal, run “lsblk -o \
             PATH,SIZE,FSTYPE,LABEL,MOUNTPOINTS”. Find your drive's line by its label, or by \
             its size if it has none, but not a line with others below it. It shows vfat or exfat \
             and a path like \
             /dev/sdb1, and its MOUNTPOINTS column must be empty. If you \
             aren't sure which line it is, don't run the check. Run \
             the first line below for vfat, the second for exfat, with that path in place of all \
             of \
             “/dev/…”. If it says “Still mounted”, unmount the drive and run the \
             line again. If it says “This is not …”, that's another \
             drive: look again. If it reports errors, run it again until it reports no more. The \
             terminal asks for your password and shows nothing as you type. Paste \
             with Ctrl+Shift+V.\nsudo sh -c 't=$(blkid -p -o value -s TYPE \"$1\"); set -- \"$1\" \
             $(lsblk -no PATH \"$1\"); \
             m=$(lsblk -no MOUNTPOINT \"$1\") && case $t:$#:$m in *:*:*[![:space:]]*) echo \
             Still mounted: unmount it first;; vfat:2:*) fsck.vfat -a -w \"$1\";; vfat:*) echo \
             This is not it: lsblk shows others below it;; *) echo This is \
             not a vfat drive;; esac' sh /dev/…\nsudo sh -c 't=$(blkid -p -o value -s TYPE \
             \"$1\"); set -- \"$1\" $(lsblk -no PATH \"$1\"); \
             m=$(lsblk -no MOUNTPOINT \"$1\") && case $t:$#:$m in *:*:*[![:space:]]*) echo \
             Still mounted: unmount it first;; exfat:2:*) fsck.exfat -y \"$1\";; exfat:*) echo \
             This is not it: lsblk shows others below it;; *) echo This is \
             not an exfat drive;; esac' sh /dev/…\n3. Mount it again.\n\nThen press D, and F5 \
             again with “Overwrite”. Keep \
             your originals until you have compared the copies, even after the check: the check \
             itself can empty a finished copy."
        );
        let moved = told(AnchorRole::Source, JobKind::Move);
        assert!(moved.contains("drive of the folder the files come from (/mnt/stick/dst) again"));
        assert!(!moved.contains("originals"), "{moved}");
        assert!(
            moved.contains("still in the source folder, and press F6 with “Overwrite”."),
            "{moved}"
        );
        let delete = told(AnchorRole::Source, JobKind::Delete { permanent: true });
        assert!(!delete.contains("F5") && !delete.contains("F6"), "{delete}");
        for text in [copy, moved, delete] {
            // Before anything it says to do.
            let check = text.find("Check the drive before").unwrap();
            assert!(check < text.find("ress D").unwrap(), "{text}");
            assert!(
                text.contains("3. Mount it again.\n\nThen press D"),
                "{text}"
            );
            assert!(!text.contains("NTFS"), "{text}");
            assert!(!text.contains("later") && !text.contains("connected?"));
        }
    }

    /// Files the job itself left alone are not to be replaced on Duet's
    /// advice.
    #[test]
    fn a_job_that_did_not_overwrite_is_not_finished_by_overwriting() {
        use duet_ops::ConflictPolicy;
        for (kind, key) in [
            (JobKind::Copy, "press D, and F5 again."),
            (JobKind::Move, "press F6."),
        ] {
            let mut job = report(kind, vec![], vec![]);
            for policy in [
                ConflictPolicy::Skip,
                ConflictPolicy::OverwriteIfOlder,
                ConflictPolicy::OverwriteIfDifferentSize,
                ConflictPolicy::AutoRename,
            ] {
                job.plan.options.default_conflict = policy;
                let text = how_to_finish(&job);
                assert!(text.contains(key), "{text}");
                assert!(text.contains("already there before: skip those"), "{text}");
            }
            job.plan.options.default_conflict = ConflictPolicy::Overwrite;
            assert!(how_to_finish(&job).contains("with “Overwrite”."));
            let mut one = copy_file("x");
            if let Step::CopyFile { conflict, .. } = &mut one {
                *conflict = Some(ConflictPolicy::Skip);
            }
            job.plan.steps.push(one);
            assert!(how_to_finish(&job).contains("skip those"));
        }
    }

    #[test]
    fn a_partial_file_that_may_be_left_is_named_until_it_is_read() {
        let partial = || vpath("/mnt/stick/.duet-partial-1-a");
        let mut discarded = Discarded {
            partials: vec![partial()],
            ..Discarded::default()
        };
        let one = left_behind(&discarded, away).unwrap();
        assert_eq!(one.level, NoticeLevel::Error);
        assert_eq!(
            one.text,
            "Job discarded. An unfinished file may be left: /mnt/stick/.duet-partial-1-a. Don't \
             delete it or copy to that drive yet. Check it first:\n1. Plug the drive in if it \
             isn't. Unmount the drive everywhere (don't eject it).\n2. In a terminal, run “lsblk \
             -o PATH,SIZE,FSTYPE,LABEL,MOUNTPOINTS”. Find your drive's line by its label, or by \
             its size if it has none, but not a line with others below it. It shows vfat or exfat \
             and a path like \
             /dev/sdb1, and its MOUNTPOINTS column must be empty. If you \
             aren't sure which line it is, don't run the check. Run \
             the first line below for vfat, the second for exfat, with that path in place of all \
             of \
             “/dev/…”. If it says “Still mounted”, unmount the drive \
             and run the line again. If it says “This is not …”, that's another \
             drive: look again. If it reports errors, run it again until it reports no more.\n3. \
             Mount it again.\nKeep your originals: the check can \
             empty a finished copy.\nNTFS: run “chkdsk X: /f” in Windows instead. Other kinds: \
             their own fsck."
        );
        assert_eq!(one.commands, DriveCheck::UNKNOWN.commands());
        discarded.unseen = vec![vpath("/mnt/stick"), vpath("/mnt/other")];
        discarded
            .partials
            .push(vpath("/mnt/other/.duet-partial-1-b"));
        let Notice { level, text, .. } = left_behind(&discarded, away).unwrap();
        assert_eq!(level, NoticeLevel::Error);
        assert!(
            text.contains("-1-a and 1 more in /mnt/other, /mnt/stick."),
            "{text}"
        );
        assert_eq!(text.matches("discarded").count(), 1, "{text}");
        assert_eq!(text.matches("Check it first").count(), 1, "{text}");
        assert!(
            text.contains("Duet couldn't look into /mnt/stick, /mnt/other."),
            "{text}"
        );
        discarded.partials.clear();
        let Notice { level, text, .. } = left_behind(&discarded, away).unwrap();
        assert_eq!(level, NoticeLevel::Error);
        assert!(text.starts_with("Job discarded. Duet couldn't"), "{text}");
        assert!(text.contains("Don't delete them or copy to that"), "{text}");
        discarded.unseen.clear();
        discarded.left = vec![vpath("/a/x"), vpath("/a/y")];
        let Notice { level, text, .. } = left_behind(&discarded, away).unwrap();
        assert_eq!(level, NoticeLevel::WarningThatStays);
        assert!(
            text.ends_with("mount it again. Then look at the files, and rename or delete them."),
            "{text}"
        );
        discarded.left.pop();
        let text = left_behind(&discarded, away).unwrap().text;
        assert!(
            text.ends_with("mount it again. Then look at the file, and rename or delete it."),
            "{text}"
        );
        assert!(left_behind(&Discarded::default(), away).is_none());
    }

    /// `mounted` here: what the path is on now, which need not be the drive of the
    /// job. Its device in a command is that of a stranger's drive.
    #[test]
    fn no_refusal_names_a_device() {
        let table = std::cell::Cell::new(0);
        let mounted = |_: &VPath| {
            table.set(table.get() + 1);
            DriveCheck::for_tests("/dev/sdz9")
        };
        let named = mounted(&vpath("/x")).commands();
        assert!(named[0].ends_with(" sh /dev/sdz9"), "{named:?}");
        let error = || {
            let error = duet_types::VfsError::new(duet_types::ErrorKind::Fatal, "why");
            Box::new(error.with_path(vpath("/mnt/stick/a")))
        };
        let role = AnchorRole::Destination;
        for refused in [
            ResumeError::NeverAgain {
                role,
                error: error(),
            },
            ResumeError::Away {
                role,
                error: error(),
            },
            ResumeError::Partial(error()),
            ResumeError::Unseen {
                folder: vpath("/mnt/stick"),
                error: error(),
            },
        ] {
            let refusal = not_resumed(&report(JobKind::Copy, vec![], vec![]), &refused, mounted);
            let text = whole(&refusal);
            assert!(!text.contains("sdz9"), "{text}");
            assert!(refusal.commands[0].ends_with(" sh /dev/…"), "{text}");
            assert!(text.contains("ount it again"), "{text}");
        }
        assert_eq!(table.get(), 3, "one of each of the last two, and the first");
        let discarded = Discarded {
            partials: vec![vpath("/mnt/stick/.duet-partial-1-a")],
            ..Discarded::default()
        };
        let notice = left_behind(&discarded, mounted).unwrap();
        assert!(!notice.commands.concat().contains("sdz9"), "{notice:?}");
    }

    /// The drive a file may be left on is away: another one in its place (NTFS, say,
    /// with no command at all) is not asked what it is.
    #[test]
    fn a_drive_in_the_place_of_the_jobs_own_does_not_say_how_to_check_that() {
        let discarded = Discarded {
            partials: vec![vpath("/mnt/stick/.duet-partial-1-a")],
            unseen: vec![vpath("/mnt/stick/b")],
            ..Discarded::default()
        };
        let notice = left_behind(&discarded, |_| panic!("asked")).unwrap();
        assert_eq!(notice.commands, DriveCheck::UNKNOWN.commands());
        assert!(notice.commands[0].contains("fsck.vfat"), "{notice:?}");
    }

    /// What was left there is there: its drive is the one of the path.
    #[test]
    fn files_seen_on_different_drives_are_not_checked_on_the_first_ones() {
        let check = |at: &VPath| match path_str(at).starts_with("/a/") {
            true => DriveCheck::for_tests("/dev/sdy1"),
            false => DriveCheck::for_tests("/dev/sdz1"),
        };
        let mut discarded = Discarded {
            left: vec![vpath("/a/x"), vpath("/a/y")],
            ..Discarded::default()
        };
        let notice = left_behind(&discarded, check).unwrap();
        assert!(notice.commands[0].ends_with(" sh /dev/sdy1"), "{notice:?}");
        discarded.left.push(vpath("/b/x"));
        let notice = left_behind(&discarded, check).unwrap();
        assert_eq!(notice.commands, DriveCheck::UNKNOWN.commands());
    }

    /// The check can empty the finished file and leave the unfinished one.
    #[test]
    fn the_originals_are_kept_beyond_the_check() {
        let discarded = Discarded {
            unseen: vec![vpath("/mnt/stick")],
            ..Discarded::default()
        };
        let text = left_behind(&discarded, away).unwrap().text;
        assert!(text.contains("Keep your originals: the check can empty a"));
        let needed = "until you have compared the copies, even after the check";
        let mut job = report(JobKind::Copy, vec![], vec![]);
        for policy in [
            duet_ops::ConflictPolicy::Skip,
            duet_ops::ConflictPolicy::Overwrite,
        ] {
            job.plan.options.default_conflict = policy;
            assert!(how_to_finish(&job).contains(needed));
        }
    }

    /// Its keys are the dialog's. Said first, and also where the check has no command
    /// (a network drive).
    #[test]
    fn a_refusal_without_its_dialog_says_where_the_job_is() {
        let offered = "The job is offered again the next time Duet starts.\n\n";
        let error = duet_types::VfsError::new(duet_types::ErrorKind::Fatal, "why");
        let never = ResumeError::NeverAgain {
            role: AnchorRole::Destination,
            error: Box::new(error.with_path(vpath("/mnt/stick/a"))),
        };
        let job = report(JobKind::Copy, vec![], vec![]);
        let refusal = not_resumed(&job, &never, away);
        assert!(refusal.after.contains(THEN_DISCARD), "{refusal:?}");
        let Notice { text, commands, .. } = refusal.without_the_dialog();
        assert!(text.starts_with(offered), "{text}");
        assert!(!text.contains(THEN_DISCARD), "{text}");
        assert!(
            text.contains("again.\n\nThen start Duet again, and in its list of interrupted"),
            "{text}"
        );
        assert_eq!(commands, refusal.commands);
        let busy = Refusal::of_one_kept(not_taken(&NotTaken::InUse).unwrap_err());
        let Notice { text, commands, .. } = busy.without_the_dialog();
        assert!(text.starts_with(offered) && commands.is_empty(), "{text}");
        let done = Refusal::from("The operation ran".to_string());
        assert_eq!(done.without_the_dialog().text, "The operation ran");
    }

    fn create_dir(path: &str) -> Step {
        Step::CreateDir {
            dest: vpath(path),
            mode: None,
        }
    }

    fn copy_file(name: &str) -> Step {
        Step::CopyFile {
            source: vpath(&format!("/src/{name}")),
            dest: vpath(&format!("/dst/{name}")),
            size: 10,
            conflict: None,
        }
    }

    fn report(kind: JobKind, incomplete: Vec<u32>, partials: Vec<(u32, String)>) -> RecoveryReport {
        RecoveryReport {
            job_id: JobId(1),
            kind,
            plan: Plan::new(
                vec![create_dir("/dst"), copy_file("a.txt")],
                PlanOptions::default(),
            ),
            incomplete_steps: incomplete,
            orphaned_partials: partials,
            withdrawn: Vec::new(),
            unsuccessful_steps: Vec::new(),
            not_started_steps: Vec::new(),
            last_outcome: None,
        }
    }

    // -- report_summary ------------------------------------------------------

    #[test]
    fn report_summary_names_the_kind_job_id_and_both_counts() {
        let r = report(
            JobKind::Copy,
            vec![1],
            vec![(1, ".duet-partial-x".to_string())],
        );
        assert_eq!(
            report_summary(&r),
            "Copy (job #1) \u{2014} 1 step interrupted, 1 orphaned partial"
        );
    }

    #[test]
    fn report_summary_pluralises_beyond_one() {
        let r = report(
            JobKind::Move,
            vec![0, 1],
            vec![
                (0, ".duet-partial-a".to_string()),
                (1, ".duet-partial-b".to_string()),
            ],
        );
        let text = report_summary(&r);
        assert!(text.starts_with("Move (job #1)"), "{text}");
        assert!(text.contains("2 steps interrupted"), "{text}");
        assert!(text.contains("2 orphaned partials"), "{text}");
    }

    #[test]
    fn report_summary_omits_the_partials_half_when_there_are_none() {
        let r = report(JobKind::CreateDir, vec![0], Vec::new());
        assert_eq!(
            report_summary(&r),
            "Create directory (job #1) \u{2014} 1 step interrupted"
        );
    }

    #[test]
    fn report_summary_says_that_a_delete_goes_no_further() {
        for (kind, goes_no_further) in [
            (JobKind::Delete { permanent: true }, true),
            (JobKind::PurgeTrash, true),
            (JobKind::Delete { permanent: false }, false),
            (JobKind::Move, false),
        ] {
            let text = report_summary(&report(kind, vec![0], Vec::new()));
            let said = text.ends_with("Duet will not delete anything more.");
            assert_eq!(said, goes_no_further, "{text}");
            assert_eq!(kind.deletes_for_good(), goes_no_further, "{text}");
        }
        let text = report_summary(&report(JobKind::PurgeTrash, vec![0], Vec::new()));
        assert!(text.starts_with("Emptying the trash (job #"), "{text}");
        assert!(hint(true).contains("Enter show what is left (deletes nothing)"));
        assert!(hint(false).contains("Enter resume"));
    }

    // -- describe_incomplete_step ---------------------------------------------

    #[test]
    fn describe_incomplete_step_names_the_destination_for_a_copy() {
        let step = copy_file("a.txt");
        assert_eq!(describe_incomplete_step(&step, false), "Copy to /dst/a.txt");
    }

    #[test]
    fn describe_incomplete_step_names_the_target_for_a_create_dir() {
        let step = create_dir("/dst");
        assert_eq!(
            describe_incomplete_step(&step, false),
            "Create directory /dst"
        );
    }

    #[test]
    fn describe_incomplete_step_does_not_announce_a_removal_that_will_not_come() {
        let step = Step::Remove {
            target: vpath("/a b/c"),
            mode: duet_ops::RemoveMode::File,
            depends_on: None,
        };
        let said = |for_good| describe_incomplete_step(&step, for_good);
        assert_eq!(said(true), "Was being deleted: /a b/c");
        // That of a move, which goes on.
        assert_eq!(said(false), "Remove /a b/c");
    }

    // -- plural ----------------------------------------------------------------

    #[test]
    fn plural_is_empty_only_for_exactly_one() {
        assert_eq!(plural(1), "");
        assert_eq!(plural(0), "s");
        assert_eq!(plural(2), "s");
    }
}
