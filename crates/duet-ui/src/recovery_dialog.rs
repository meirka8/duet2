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
//! # Resuming takes a while: Esc gives it up
//!
//! Enter can have to open an archive, or to ask for its password
//! ([`crate::resume_job`]). Until the new job is in the queue Esc gives it up and
//! leaves the list open, with the job in it; a click beside the list, or quitting,
//! gives it up too. A discard cannot be given up: Esc closes the list, and what it
//! has to say is then a notice.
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
    AnchorRole, ConflictResolver, Discarded, Interrupted, Job, JobId, JobKind, JobState, NotTaken,
    Plan, QueueManager, RecoveryReport, ResumeError, Step,
};
use duet_types::{ErrorKind, VPath};
use duet_vfs::{FileSystem, LocalFs};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _,
    Subscription, WeakEntity, Window, actions, div, px,
};

use crate::archives::{Archives, OpenTicket};
use crate::dialog_job::Handover;
use crate::follow_cursor::{FollowCursor, least_height};
use crate::operation_manager::describe_kind;
use crate::password_dialog::Question;
use crate::pause::Pause;
use crate::resume_job::{Go, Locked, Resume, Stays, Tell, is_local};
use crate::workspace::{Asking, NoticeLevel, Workspace};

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
        RecoveryDialogPassword,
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
        KeyBinding::new("alt-p", RecoveryDialogPassword, Some("RecoveryDialog")),
    ]);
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
    /// From Enter until the job is in the queue, or stays.
    resuming: Option<Resuming>,
    /// Counts what was begun and given up, so that nothing old is heard.
    attempt: u64,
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
            focus_handle,
            workspace,
            tokio_handle,
            queue,
            state_dir,
            conflict_resolver,
            pause: Pause::begun(),
            wants_the_list: None,
            resuming: None,
            attempt: 0,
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
    /// down only Enter and `D` go nowhere ([`Self::is_an_answer`]); the arrows
    /// may repeat.
    pub(crate) fn takes_no_key(&self, cx: &App) -> bool {
        !self.was_seen(cx)
    }

    /// Something lay over the list and is gone: as if it had just come.
    pub(crate) fn came_back(&mut self, cx: &mut Context<Self>) {
        self.pause = Pause::begun();
        cx.notify();
    }

    /// Whether an Enter or `D` is one for the job under the cursor.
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
        if self.locked().is_some() {
            return;
        }
        self.cursor = self.cursor.saturating_sub(1);
        cx.notify();
    }

    fn cursor_down(&mut self, cx: &mut Context<Self>) {
        // (Enter is about the job the question is about.)
        if self.locked().is_some() {
            return;
        }
        let len = self.reports.len();
        if len > 0 {
            self.cursor = (self.cursor + 1).min(len - 1);
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn busy(&self) -> bool {
        self.busy
    }

    fn toggle_inspect(&mut self, cx: &mut Context<Self>) {
        self.inspecting = !self.inspecting;
        cx.notify();
    }

    /// Escape: closes without resolving anything -- see the module doc
    /// comment's own section on why that is a deliberate, disclosed
    /// choice, not a gap.
    ///
    /// While a job is being prepared to go on it gives that up instead, and the
    /// job is in the list as before.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.give_up() {
            cx.notify();
            return;
        }
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_recovery_dialog(window, cx);
        });
    }

    /// Enter: hands the cursor report's still-dangling steps to a fresh job
    /// ([`Resume::run`]). The queue durably resolves the *original* job's journal, so
    /// that it stops being reported by a future scan, once the fresh job has a journal
    /// of its own: if that one is cancelled while it waits, or Duet is closed, the
    /// original is offered again at the next start. See the module doc
    /// comment's "the one thing this whole module exists to get right" section.
    ///
    /// While the dialog says that files are locked, it goes on without them, or asks for
    /// the password if there are no others.
    fn resume_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            self.answer(Go::WithoutThem, cx);
            return;
        }
        let Some((job_id, kind)) = self.reports.get(self.cursor).map(|r| (r.job_id, r.kind)) else {
            return;
        };
        self.busy = true;
        let list = kind.deletes_for_good().then(|| {
            let (shows, list) = tokio::sync::oneshot::channel();
            self.wants_the_list = Some((job_id, shows));
            list
        });
        cx.notify();

        let handover = Handover::new();
        let (wanted, given_up) = tokio::sync::oneshot::channel();
        let (tell, tells) = tokio::sync::mpsc::unbounded_channel();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (later_tx, later) = tokio::sync::oneshot::channel();
        self.attempt += 1;
        self.resuming = Some(Resuming {
            _quit: handover.given_up_at_quit(cx),
            handover: handover.clone(),
            _wanted: wanted,
            opening: None,
            locked: None,
            asking: None,
        });
        let resume = Resume {
            job: job_id,
            archives: Archives::current(&self.tokio_handle, cx),
            queue: self.queue.clone(),
            state_dir: self.state_dir.clone(),
            resolver: self.conflict_resolver.clone(),
            handover,
            given_up,
            tell,
        };
        self.tokio_handle.spawn(resume.run(tx, later_tx));
        self.listen(tells, window, cx);
        self.finish_action(job_id, rx, Some(later), list, window, cx);
    }

    /// What the dialog is doing: one whole message per case.
    fn doing(&self) -> Option<String> {
        let resuming = self.resuming.as_ref();
        let Some(resuming) = resuming.filter(|r| !r.handover.is_handed_over()) else {
            return self.busy.then(|| "Working\u{2026}".to_string());
        };
        Some(match &resuming.opening {
            None => "Working\u{2026} (Esc cancels)".to_string(),
            Some(opening) => match opening.percent() {
                Some(percent) => {
                    format!("Opening the archive\u{2026} {percent}% (Esc cancels)")
                }
                None => "Opening the archive\u{2026} (Esc cancels)".to_string(),
            },
        })
    }

    /// Gives up the resume that is being prepared, if there is one and it is not in
    /// the queue yet. Whether it did.
    pub(crate) fn give_up(&mut self) -> bool {
        let resuming = self.resuming.as_ref();
        if !resuming.is_some_and(|resuming| resuming.handover.give_up()) {
            return false;
        }
        self.attempt += 1;
        self.resuming = None;
        self.wants_the_list = None;
        self.busy = false;
        true
    }

    /// Hears what the preparation of a resume has to say.
    fn listen(
        &self,
        mut tells: tokio::sync::mpsc::UnboundedReceiver<Tell>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (workspace, attempt) = (self.workspace.clone(), self.attempt);
        cx.spawn_in(window, async move |this, cx| {
            while let Some(tell) = tells.recv().await {
                let question = this.update(cx, |this, cx| {
                    (this.attempt == attempt).then(|| this.hear(tell, cx))
                });
                match question {
                    Ok(Some(None)) => {}
                    Ok(Some(Some(question))) => {
                        let _ = workspace.update_in(cx, |workspace, window, cx| {
                            let who = Asking::RecoveryDialog;
                            if !workspace.ask_password(question, who, window, cx) {
                                let why = NOT_ASKED.to_string();
                                workspace.push_pending_notice(NoticeLevel::Error, why, cx);
                            }
                        });
                    }
                    // Given up, or closed.
                    Ok(None) | Err(_) => return,
                }
            }
        })
        .detach();
    }

    /// Answers with the question for a password, if that is what it is.
    fn hear(&mut self, tell: Tell, cx: &mut Context<Self>) -> Option<Question> {
        let resuming = self.resuming.as_mut()?;
        resuming.opening = None;
        cx.notify();
        match tell {
            Tell::Preparing => {}
            Tell::Opening(ticket) => {
                resuming.opening = Some(ticket);
                self.follow_the_opening(cx);
            }
            Tell::Locked(locked, says) => {
                resuming.locked = Some((locked, says));
                // It came by itself.
                self.pause = Pause::begun();
            }
            Tell::Password { need, what, answer } => {
                let (asking, wanted) = tokio::sync::watch::channel(());
                resuming.asking = Some(asking);
                return Some(Question {
                    need,
                    what,
                    answer,
                    wanted,
                });
            }
        }
        None
    }

    fn follow_the_opening(&self, cx: &mut Context<Self>) {
        let attempt = self.attempt;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PROGRESS_EVERY).await;
                let goes_on = this.update(cx, |this, cx| {
                    cx.notify();
                    let opening = this.resuming.as_ref().and_then(|r| r.opening.as_ref());
                    this.attempt == attempt && opening.is_some()
                });
                if !goes_on.unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
    }

    /// What the user says about the files that are locked, if he was told of any.
    fn answer(&mut self, go: Go, cx: &mut Context<Self>) {
        let Some(resuming) = &mut self.resuming else {
            return;
        };
        if let Some((locked, says)) = resuming.locked.take() {
            // The job would be over, and nothing copied.
            let go = match locked.nothing_else {
                true => Go::ToThePassword,
                false => go,
            };
            let _ = says.send(go);
            cx.notify();
        }
    }

    /// What is said of the job at the cursor besides, and what the keys do then.
    fn locked(&self) -> Option<(String, &'static str)> {
        let (locked, _) = self.resuming.as_ref()?.locked.as_ref()?;
        Some(locked_text(*locked))
    }

    #[cfg(test)]
    pub(crate) fn says(&self) -> Option<String> {
        self.locked().map(|(said, keys)| format!("{said} {keys}"))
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
        cx.notify();

        self.attempt += 1;
        let state_dir = self.state_dir.clone();
        let archives = Archives::current(&self.tokio_handle, cx);
        #[cfg(test)]
        let gate = Handover::new().pass_gate();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tokio_handle.spawn(async move {
            #[cfg(test)]
            gate.await;
            let interrupted = match take(job_id, &state_dir).await {
                Ok(interrupted) => interrupted,
                Err(e) => {
                    let _ = tx.send(not_taken(&e).map(Settled::with).map_err(Some));
                    return;
                }
            };
            // An archive it read from is not opened for this, and may be gone.
            let fs: Arc<dyn FileSystem> = match is_local(&interrupted.report().plan) {
                true => Arc::new(LocalFs),
                false => Arc::new(archives.vfs().clone()),
            };
            let discarded = match interrupted.discard_orphaned_partials(&*fs).await {
                Ok(discarded) => discarded,
                Err(e) => {
                    drop(interrupted);
                    let _ = tx.send(Err(Some(not_discarded(&e))));
                    return;
                }
            };
            let resolved = interrupted
                .resolve("discarded at startup recovery")
                .map(|()| Settled::with(left_behind(&discarded)))
                .map_err(|e| Some(not_resolved(&e)));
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
        rx: tokio::sync::oneshot::Receiver<Result<Settled, Stays>>,
        later: Option<tokio::sync::oneshot::Receiver<String>>,
        list: Option<tokio::sync::oneshot::Receiver<Job>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        let weak = cx.entity().downgrade();
        let attempt = self.attempt;
        window
            .spawn(cx, async move |cx| {
                let outcome = rx.await;
                let mut listed = None;
                if let (Ok(Ok(Settled { goes_on: true, .. })), Some(list)) = (&outcome, list) {
                    let waited = cx.background_executor().timer(WAITS_FOR_THE_LIST);
                    listed = tokio::select! {
                        biased;
                        job = list => job.ok(),
                        () = waited => None,
                    };
                }
                let left = listed.as_ref().map(items_left);
                let mut outcome = Some(outcome);
                let shown = weak.update_in(cx, |this, window, cx| {
                    let outcome = outcome.take();
                    let Some(outcome) = outcome.filter(|_| this.attempt == attempt) else {
                        // Given up, and the user may have begun something else.
                        return;
                    };
                    this.busy = false;
                    this.resuming = None;
                    this.wants_the_list = None;
                    match outcome {
                        Ok(Ok(Settled { notice, .. })) => {
                            this.retire(job_id, window, cx);
                            if let Some(job) = listed {
                                let _ = workspace.update(cx, |workspace, cx| {
                                    workspace.show_what_is_left(job, window, cx);
                                });
                            }
                            if let Some((level, notice)) = notice {
                                let _ = workspace.update(cx, |workspace, cx| {
                                    workspace.push_pending_notice(level, notice, cx);
                                });
                            }
                        }
                        Ok(Err(problem)) => {
                            cx.notify();
                            let Some(problem) = problem else {
                                return;
                            };
                            let _ = workspace.update(cx, |workspace, cx| {
                                workspace.push_pending_notice(NoticeLevel::Error, problem, cx);
                            });
                        }
                        Err(_) => {
                            cx.notify();
                            let _ = workspace.update(cx, |workspace, cx| {
                                workspace.push_pending_notice(
                                    NoticeLevel::Error,
                                    "The recovery task was dropped before completing.".to_string(),
                                    cx,
                                );
                            });
                        }
                    }
                });
                // Closed meanwhile: what the user has to know is said all the same.
                let to_be_said = match outcome.and_then(Result::ok) {
                    Some(Ok(Settled { notice, .. })) => notice,
                    Some(Err(problem)) => problem.map(|problem| (NoticeLevel::Error, problem)),
                    None => None,
                };
                if let Some((level, notice)) = to_be_said {
                    let _ = workspace.update(cx, |workspace, cx| {
                        workspace.push_pending_notice(level, notice, cx);
                    });
                }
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

/// How often the progress shown follows.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);

/// Something else has the keyboard, a job's question, say.
const NOT_ASKED: &str = "The password for the archive of the interrupted job couldn\u{2019}t be \
                         asked for, as another question is open. Answer that, then press Enter on \
                         the job again.";

/// The resume that is being prepared. Dropping this gives it up, unless the job is in
/// the queue.
struct Resuming {
    handover: Handover,
    /// The work stops once this is gone, if it is waiting for something.
    _wanted: tokio::sync::oneshot::Sender<()>,
    _quit: Subscription,
    /// The archive that is being opened.
    opening: Option<OpenTicket>,
    /// What the user is told, and to whom his answer goes.
    locked: Option<(Locked, tokio::sync::oneshot::Sender<Go>)>,
    /// While a password is asked for: dropped, the question goes too.
    asking: Option<tokio::sync::watch::Sender<()>>,
}

impl Drop for Resuming {
    fn drop(&mut self) {
        self.handover.give_up();
    }
}

/// What is said of files that are left out for want of a password, and what the keys
/// do. Whole messages (T-9.1.14).
fn locked_text(locked: Locked) -> (String, &'static str) {
    if locked.nothing_else {
        let said = match locked.files {
            1 => "The file this job still has to copy is password-protected.".to_string(),
            n => format!("All {n} files this job still has to copy are password-protected."),
        };
        return (said, "Press Enter to enter the password, Esc to go back.");
    }
    let said = match locked.files {
        1 => "1 file of this job is password-protected and won\u{2019}t be copied.".to_string(),
        n => format!("{n} files of this job are password-protected and won\u{2019}t be copied."),
    };
    let keys = "Press Enter to resume without them, Alt+P to enter the password, Esc to go back.";
    (said, keys)
}

/// What became of the job at the cursor, which leaves the list.
#[derive(Default)]
pub(crate) struct Settled {
    pub(crate) notice: Option<(NoticeLevel, String)>,
    /// Another job is queued, which goes on with it.
    pub(crate) goes_on: bool,
}

impl Settled {
    pub(crate) fn with(notice: Option<(NoticeLevel, String)>) -> Self {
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
fn describe_incomplete_step(step: &Step) -> String {
    match step {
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
fn path_str(p: &VPath) -> String {
    crate::location::shown_path(p)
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
        let scroll = self
            .follow_cursor
            .follow(self.cursor, shape, window, cx)
            .clone();
        let tokens = TokenPalette::current(cx);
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

        let locked = self.locked();
        let hint = if let Some((_, keys)) = &locked {
            keys.to_string()
        } else if let Some(doing) = self.doing() {
            doing
        } else {
            let at_cursor = self.reports.get(self.cursor);
            hint(at_cursor.is_some_and(|report| report.kind.deletes_for_good())).to_string()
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
            .child(div().font_weight(FontWeight::BOLD).child(title))
            .child(
                div()
                    .id("recovery-dialog-list")
                    .debug_selector(|| "recovery-dialog-list".into())
                    .flex()
                    .flex_col()
                    .gap_1()
                    .min_h(least_height(self.reports.len()))
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .children(rows),
            )
            .children(locked.map(|(said, _)| {
                div()
                    .debug_selector(|| "recovery-dialog-locked".into())
                    .text_size(px(11.))
                    .min_w(px(0.))
                    .text_color(tokens.color.warning_fg)
                    .child(said)
            }))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child(hint),
            )
            .on_action(
                cx.listener(|this, _: &RecoveryDialogPassword, _window, cx| {
                    if this.is_an_answer(cx) {
                        this.answer(Go::ToThePassword, cx);
                    }
                }),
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
    }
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
            div()
                .text_size(px(11.))
                .min_w(px(0.))
                .child(format!("step {ix}: {}", describe_incomplete_step(step)))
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
/// loudly: that something may be left on a drive stays until it is read.
fn left_behind(discarded: &Discarded) -> Option<(NoticeLevel, String)> {
    // One by its path; of several the first, and every folder they are in.
    let named = |files: &[VPath]| {
        let first = path_str(files.first()?);
        if files.len() == 1 {
            return Some(first.to_owned());
        }
        let folders: BTreeSet<String> = files
            .iter()
            .filter_map(|file| Some(path_str(&file.parent()?)))
            .collect();
        let folders = Vec::from_iter(folders).join(", ");
        Some(format!("{first} and {} more in {folders}", files.len() - 1))
    };
    let left = named(&discarded.left).map(|files| {
        if discarded.left.len() == 1 {
            format!(
                "The interrupted job left {files}. It can be what another program saved while a \
                 file was being renamed, so it wasn't removed. Look at it, then rename or \
                 delete it."
            )
        } else {
            format!(
                "The interrupted job left {files}. They can be what another program saved while \
                 files were being renamed, so they weren't removed. Look at them, then rename \
                 or delete them."
            )
        }
    });
    let partials = named(&discarded.partials).map(|files| {
        if discarded.partials.len() == 1 {
            format!(
                "An unfinished file may be left: {files}. Duet didn't remove it because its \
                 folder is missing or can't be recognised. If you find the file on the same \
                 drive, you can delete it."
            )
        } else {
            format!(
                "Unfinished files may be left: {files}. Duet didn't remove them because their \
                 folder is missing or can't be recognised. If you find them on the \
                 same drive, you can delete them."
            )
        }
    });
    let unseen = (!discarded.unseen.is_empty()).then(|| {
        let folders: Vec<String> = discarded.unseen.iter().map(path_str).collect();
        let folders = folders.join(", ");
        format!(
            "Duet couldn't look into {folders}. Files whose names start with “.duet-partial-” \
             may be left there."
        )
    });
    let not_cleared = partials.is_some() || unseen.is_some();
    let level = if not_cleared {
        NoticeLevel::Error
    } else {
        NoticeLevel::Warning
    };
    let done = not_cleared.then(|| "Job discarded.".to_string());
    let told: Vec<String> = [done, partials, unseen, left]
        .into_iter()
        .flatten()
        .collect();
    (!told.is_empty()).then(|| (level, told.join(" ")))
}

fn folder_in(role: AnchorRole) -> &'static str {
    match role {
        AnchorRole::Destination => "The destination folder",
        AnchorRole::Source => "The folder the files come from",
    }
}

/// Takes a job that was offered when Duet started, so that no other Duet goes
/// on with it too. Blocking I/O.
pub(crate) async fn take(job_id: JobId, state_dir: &Path) -> Result<Interrupted, NotTaken> {
    let state_dir = state_dir.to_path_buf();
    tokio::task::spawn_blocking(move || Interrupted::take(job_id, &state_dir))
        .await
        .expect("a look at the journals does not panic")
}

/// How an action on a job ends that is not this Duet's (any more). One that
/// another Duet has done leaves the list, as if it had been done here; one that
/// is being worked on stays: it may be there again later.
pub(crate) fn not_taken(why: &NotTaken) -> Result<Option<(NoticeLevel, String)>, String> {
    match why {
        NotTaken::Closed => Ok(Some((
            NoticeLevel::Warning,
            "Another Duet has already resumed or discarded this operation. Nothing was changed \
             here."
                .to_string(),
        ))),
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
fn how_to_finish(report: &RecoveryReport) -> &'static str {
    match (report.kind, overwrote(&report.plan)) {
        (JobKind::Copy, true) => {
            "Your originals are untouched. To finish: press D to discard this job, plug the \
             drive in if it isn't, then press F5 again and choose “Overwrite”."
        }
        (JobKind::Copy, false) => {
            "Your originals are untouched. To finish: press D to discard this job, plug the \
             drive in if it isn't, then press F5 again. Files that were already there before \
             would be replaced by “Overwrite”: skip those, and overwrite only what this job left \
             unfinished."
        }
        (JobKind::Move, true) => {
            "Files not yet moved are still in the source folder. To finish: press D to discard \
             this job, plug the drive in if it isn't, then select what is still to be moved, \
             press F6 and choose “Overwrite”."
        }
        (JobKind::Move, false) => {
            "Files not yet moved are still in the source folder. To finish: press D to discard \
             this job, plug the drive in if it isn't, then select what is still to be moved and \
             press F6. Files that were already there before would be replaced by “Overwrite”: \
             skip those, and overwrite only what this job left unfinished."
        }
        _ => "Press D to discard this job, check the folder, then start the operation again.",
    }
}

/// What the user is told when a resume of the job of `job` was refused and
/// nothing was run.
pub(crate) fn not_resumed(job: &RecoveryReport, error: &ResumeError) -> String {
    match error {
        ResumeError::NeverAgain { role, error } => {
            let at = error.path().map(path_str).unwrap_or_default();
            format!(
                "Can't resume: {} ({at}) was on a FAT or exFAT drive, and Duet can't recognise \
                 such a drive again once it has been unmounted or unplugged, or the computer \
                 restarted. Nothing was changed. {}",
                folder_in(*role).to_lowercase(),
                how_to_finish(job),
            )
        }
        ResumeError::Away { role, error } => {
            let folder = folder_in(*role);
            format!(
                "{folder} isn't there or isn't the same one ({error}). Is the drive connected? \
                 Nothing was changed; you can resume later."
            )
        }
        ResumeError::Archive { archive, gone } => {
            let archive = path_str(archive);
            let why = match gone {
                true => format!(
                    "{archive} isn't there. If it's on a drive that isn't connected, connect it \
                     and resume again"
                ),
                false => format!(
                    "{archive} has changed since the job began, so its files could come from two \
                     different versions"
                ),
            };
            format!(
                "Can't resume: {why}. Nothing was changed. You can also discard the job: files \
                 that were already copied stay."
            )
        }
        ResumeError::Unopened { archive, error } => {
            let archive = path_str(archive);
            match error.kind() {
                ErrorKind::NeedsPassword | ErrorKind::BadPassword => format!(
                    "The job wasn't resumed: {archive} is password-protected. Nothing was \
                     changed. Press Enter on the job again to type the password."
                ),
                _ => format!(
                    "The job wasn't resumed: Duet couldn't open {archive}. {}. Nothing was \
                     changed; you can resume later.",
                    crate::plain_errors::why_not_begun(error)
                ),
            }
        }
        ResumeError::Partial(error) => format!(
            "The job wasn't resumed: a partial file it left couldn't be removed ({error}). You \
             can try again later."
        ),
        ResumeError::Unseen { folder, error } => format!(
            "The job wasn't resumed: Duet couldn't look into {} for files that an unfinished \
             rename may have left there ({error}). You can try again later.",
            path_str(folder)
        ),
    }
}

/// Of a discard that could not remove all.
fn not_discarded(error: &duet_types::VfsError) -> String {
    format!(
        "The job wasn't discarded: a partial file it left couldn't be removed ({error}). It \
         stays in the list; you can try again later."
    )
}

pub(crate) fn not_resolved(error: &duet_types::VfsError) -> String {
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

    /// What another Duet has done leaves the list; what it is busy with stays.
    #[test]
    fn a_job_of_another_duet_leaves_the_list_only_when_it_is_done() {
        let (_, done) = not_taken(&NotTaken::Closed).unwrap().unwrap();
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
            let text = not_resumed(&report(JobKind::Copy, vec![], vec![]), &error);
            assert!(text.starts_with(folder), "{text}");
            assert!(text.contains("/mnt/stick"), "{text}");
            assert!(
                text.ends_with("Nothing was changed; you can resume later."),
                "{text}"
            );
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
            not_resumed(&job(kind), &ResumeError::NeverAgain { role, error })
        };
        let copy = told(AnchorRole::Destination, JobKind::Copy);
        assert_eq!(
            copy,
            "Can't resume: the destination folder (/mnt/stick/dst) was on a FAT or exFAT drive, \
             and Duet can't recognise such a drive again once it has been unmounted or \
             unplugged, or the computer restarted. Nothing was changed. Your originals are \
             untouched. To finish: press D to discard this job, plug the drive in if it isn't, \
             then press F5 again and choose “Overwrite”."
        );
        let moved = told(AnchorRole::Source, JobKind::Move);
        assert!(moved.contains(": the folder the files come from (/mnt/stick/dst) was on"));
        assert!(!moved.contains("originals are untouched"), "{moved}");
        assert!(
            moved.ends_with(
                "then select what is still to be moved, press F6 and choose “Overwrite”."
            )
        );
        let delete = told(AnchorRole::Source, JobKind::Delete { permanent: true });
        assert!(!delete.contains("F5") && !delete.contains("F6"), "{delete}");
        for text in [copy, moved, delete] {
            assert!(
                text.contains("press D") || text.contains("Press D"),
                "{text}"
            );
            assert!(!text.contains("later") && !text.contains("connected?"));
        }
    }

    /// Files the job itself left alone are not to be replaced on Duet's
    /// advice.
    #[test]
    fn a_job_that_did_not_overwrite_is_not_finished_by_overwriting() {
        use duet_ops::ConflictPolicy;
        for (kind, key) in [
            (JobKind::Copy, "press F5 again."),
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
                assert!(text.contains("“Overwrite”: skip those"), "{text}");
            }
            job.plan.options.default_conflict = ConflictPolicy::Overwrite;
            assert!(how_to_finish(&job).ends_with("choose “Overwrite”."));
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
        let one = left_behind(&discarded).unwrap();
        assert_eq!(
            one,
            (
                NoticeLevel::Error,
                "Job discarded. An unfinished file may be left: /mnt/stick/.duet-partial-1-a. \
                 Duet didn't remove it because its folder is missing or can't be recognised. If \
                 you find the file on the same drive, you can delete it."
                    .to_string()
            )
        );
        discarded.unseen = vec![vpath("/mnt/stick"), vpath("/mnt/other")];
        discarded
            .partials
            .push(vpath("/mnt/other/.duet-partial-1-b"));
        let (level, text) = left_behind(&discarded).unwrap();
        assert_eq!(level, NoticeLevel::Error);
        assert!(
            text.contains("-1-a and 1 more in /mnt/other, /mnt/stick."),
            "{text}"
        );
        assert_eq!(text.matches("discarded").count(), 1, "{text}");
        assert!(
            text.contains("Duet couldn't look into /mnt/stick, /mnt/other."),
            "{text}"
        );
        discarded.partials.clear();
        let (level, text) = left_behind(&discarded).unwrap();
        assert_eq!(level, NoticeLevel::Error);
        assert!(text.starts_with("Job discarded. Duet couldn't"), "{text}");
        discarded.unseen.clear();
        discarded.left = vec![vpath("/a/x"), vpath("/a/y")];
        let (level, text) = left_behind(&discarded).unwrap();
        assert_eq!(level, NoticeLevel::Warning);
        assert!(
            text.ends_with("Look at them, then rename or delete them."),
            "{text}"
        );
        discarded.left.pop();
        let (_, text) = left_behind(&discarded).unwrap();
        assert!(
            text.ends_with("Look at it, then rename or delete it."),
            "{text}"
        );
        assert!(left_behind(&Discarded::default()).is_none());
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
        assert_eq!(describe_incomplete_step(&step), "Copy to /dst/a.txt");
    }

    #[test]
    fn describe_incomplete_step_names_the_target_for_a_create_dir() {
        let step = create_dir("/dst");
        assert_eq!(describe_incomplete_step(&step), "Create directory /dst");
    }

    // -- plural ----------------------------------------------------------------

    #[test]
    fn plural_is_empty_only_for_exactly_one() {
        assert_eq!(plural(1), "");
        assert_eq!(plural(0), "s");
        assert_eq!(plural(2), "s");
    }
}
