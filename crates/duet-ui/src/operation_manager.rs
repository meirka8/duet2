// SPDX-License-Identifier: MIT
//! T-5.2.2's expandable operation manager overlay (FR-OPS-02/03,
//! design.md §9.3: "a tray ... showing aggregate progress,
//! expanding to a full manager with per-job pause/resume/cancel/reorder/
//! priority" -- this module is the "expanding to a full manager" half;
//! `CommandLineState::tray`, at the end of the command line's row, is the
//! compact half, and [`tray_summary`] below is the one aggregation function both the
//! tray and (indirectly, via each row) this manager draw from, so the two
//! views can never disagree about what the queue is doing.
//!
//! # Overlay architecture
//!
//! Mirrors `crate::copy_move_dialog`'s `CopyMoveDialogState`/
//! `Workspace::copy_move_dialog` shape almost exactly (see that module's
//! own doc comment for the full reasoning) -- another small, hand-rolled
//! `Render`-implementing view rather than a `duet_widgets::list::List`
//! wrapper: the manager's rows carry per-row *controls* (Pause/Resume/
//! Cancel, conditional on job state), not just a selectable label, which
//! has no ready-made upstream shape to slot into any more than the copy/
//! move dialog's own destination-field-plus-options body did.
//! `Workspace` owns `Option<Entity<OperationManagerState>>` plus
//! `operation_manager_previous_focus: Option<FocusHandle>`, open/close
//! methods mirror `open_hotlist_for_panel`/`close_hotlist` exactly (no-op
//! if already open, restore focus on close), and the overlay is rendered
//! at the tail of `Workspace::render` via the same `.when_some(...)`
//! chain the hotlist/palette/copy-move-dialog overlays already use.
//! `workspace::operation_manager_overlay` builds the backdrop/card chrome
//! -- `.occlude()` on both layers, `.on_mouse_down_out` on the card --
//! identical to every other overlay in this crate; see
//! `workspace::hotlist_overlay`'s own doc comment for the real regression
//! that pattern exists to avoid (a click falling through to the panel
//! underneath while the overlay stayed rendered but no longer the thing
//! anything was actually talking to).
//!
//! Unlike the copy/move dialog, this view never mutates the queue engine
//! itself: [`OperationManagerState`] holds an `Arc<QueueManager>` (handed
//! in at open time, same convention `CopyMoveDialogState` already
//! established) purely to call its already-synchronous, already-`&self`
//! `pause`/`resume`/`cancel` -- no off-thread dispatch needed, unlike the
//! copy/move dialog's own `plan_copy`/`enqueue` calls, which do real I/O.
//! The one thing this view cannot get from `QueueManager` itself --
//! byte-level [`duet_ops::ProgressSnapshot`] samples, which live only in
//! `Workspace::job_progress` (the UI-side cache T-5.2.2 adds; see that
//! field's own doc comment for why it exists at all) -- is reached
//! through a `WeakEntity<Workspace>` and a small `pub(crate)` accessor
//! (`Workspace::job_progress_snapshot`), the same "workspace owns UI-only
//! state, the overlay reaches it through a weak handle" shape
//! `CopyMoveDialogState::try_complete_destination`/`completion_candidate`
//! already established for the destination-completion feature.
//!
//! # Keyboard navigation within the list
//!
//! FR-OPS-02/03 and this codebase's own TC-faithful, keyboard-first
//! design mean per-job Pause/Resume/Cancel need a real, keyboard-only way
//! to say *which* row they apply to -- there is no mouse-only escape
//! hatch anywhere else in this app's overlays. The scheme: a single
//! `cursor: usize` index into the manager's own, deterministically
//! sorted job list ([`sorted_jobs`] -- `QueueManager::snapshot`'s own
//! `Vec<Job>` comes back in undefined `HashMap`-iteration order, so
//! *something* has to impose a stable order before "row 2" means anything
//! from one render to the next). Plain `Up`/`Down` move the cursor (no
//! modifier -- this overlay has no text field anywhere in it to compete
//! with, the same reasoning `docs/keymap-tc.csv`'s survey already gives
//! for `duet_widgets::list::List`'s own bare-arrow-key `SelectUp`/
//! `SelectDown` bindings), and bare `P`/`R`/`C` act on whatever job is
//! currently at the cursor's row.
//!
//! The cursor is on a job, not on a row: a job that ends or is cancelled
//! moves down to the finished ones, and the cursor goes with it, so a second
//! `C` cancels no other job. Only if the job is gone from the list is another
//! one under the cursor, and then no key acts on that before the user has had
//! the time to see it ([`crate::pause::Pause`]).
//!
//! # Performance (FR-OPS-02/03's AC: "redraws do not cost more than 0.5
//! ms/frame")
//!
//! No literal frame-time measurement was performed for this task -- this
//! codebase has no reusable GPUI element-render profiling harness yet
//! (`documentation/spikes/S-1.md` is the closest precedent, and it is a
//! one-off spike script, not something this task can invoke as a test).
//! Disclosing that honestly rather than fabricating a benchmark, mirroring
//! `duet_ops::executor`'s own "Scope: what this module deliberately does
//! not do" convention. What *is* done, concretely, to make the AC
//! plausible by construction rather than by measurement:
//!
//! - **No per-render heap allocation beyond trivial formatting.** Every
//!   row's text is built with `format!`/`String` (unavoidable -- GPUI
//!   elements are text, not pre-shaped strings) but nothing here retains,
//!   caches, or re-parses anything; the job list itself
//!   (`QueueManager::snapshot`) is `O(job count)` -- each `Job` shares its
//!   plan through an `Arc` (`Job::plan`), so a snapshot copies no step
//!   lists however large the jobs are -- and this
//!   module never duplicates or re-derives it into a second, parallel
//!   structure -- see the module doc comment's "this view never mutates
//!   the queue engine" section.
//! - **No `O(job count²)` work.** [`sorted_jobs`] is one `O(n log n)`
//!   sort of whatever `snapshot()` returned, run once per render; there
//!   is no per-row lookup that itself scans the whole list again (the
//!   per-row progress lookup, `Workspace::job_progress_snapshot`, is a
//!   single `HashMap::get`).
//! - **Nothing here re-derives, at render time, anything the 100 ms
//!   `Progress` sampler already computed.** `ProgressSnapshot`'s own
//!   fields (`bytes_done`, `throughput_bytes_per_sec`, `eta_secs`, ...)
//!   are read as-is and only ever formatted for display, never
//!   recomputed -- the whole point of `Workspace::job_progress` existing
//!   as a cache is that this module (and the tray) can be O(job count)
//!   per render instead of O(job count × sample history).
//! - **The current-file line (FR-OPS-03) adds two `String`s per live
//!   row.** [`current_file_line`] writes the label (the name, borrowed
//!   from the job's plan by index, `O(1)`, sanitised and elided) and the
//!   figures into two preallocated buffers -- two, so the name can shrink
//!   and the figures cannot; the bars are plain `div`s sized by a fraction
//!   and allocate nothing. The row's text work measured at about 1 µs per
//!   row in a release build before the label and figures were split
//!   (`docs/perf-baseline.md`, T-5.2.2); layout and paint are not in that
//!   figure.
//!
//! With realistically small job counts (a handful of concurrent
//! operations, matching `COPY_MOVE_QUEUE_MAX_CONCURRENT`'s own
//! magnitude), this is comfortably cheap; the honest caveat is that
//! "comfortably cheap by construction" is not the same claim as "measured
//! at 0.5 ms," and this module does not pretend otherwise.
//!
//! # What this overlay deliberately does not do
//!
//! Mirroring `crate::copy_move_dialog`'s own disclosed-scope-cuts
//! section:
//!
//! - **No live per-conflict prompt** (T-5.2.3) -- `JobEvent::
//!   ConflictDetected` is only logged (`Workspace::new`'s event-consumer
//!   loop), never surfaced as an interactive prompt here.
//! - **No itemized error/skip list with "re-run failed" *in this
//!   overlay*.** T-5.2.4 has since landed, but as its own separate
//!   overlay (`crate::job_report_dialog`): a `Failed`/
//!   `CompletedWithSkips` row here still shows only the terminal summary
//!   count (`report.errors.len()`/`report.skipped.len()`) via
//!   [`progress_line`], with Enter on the row drilling into the full list.
//!   The row itself stays a one-line summary by design -- an inline,
//!   expandable fifty-row list is exactly the "manager becomes a
//!   dashboard" shape this overlay's own performance section argues
//!   against.
//! - **No interrupted-operation-recovery-at-startup UI** (T-5.2.5).
//!
//! # Reordering and the out-of-space pause (FR-OPS-02)
//!
//! `Ctrl+Up`/`Ctrl+Down` (`ops.queue.reorder_up`/`reorder_down`) move the
//! cursor's job one place earlier or later among the jobs still waiting,
//! through `QueueManager::move_queued`: the job and its neighbour swap
//! their places in the scheduler's `(priority, submission order)` line in
//! one atomic step, so no other job moves and the F5/F6 dialog's "run
//! now" (priority 0) and "queue" (priority 10) choices keep their meaning
//! for every job not moved. A job that has started or finished is refused
//! and the manager shows a hint instead. TC's own transfer queue has no
//! reorder keys, so these are Duet's (design.md Appendix A, A.4); the
//! palette runs them too while the manager is open.
//!
//! While the queue is paused because a disk is full, a banner at the top
//! names the filesystem (`Workspace::space_pause_banner`, see
//! `crate::space_pause`) and `Shift+R` (`ops.queue.resume_all`) resumes
//! the queue once space has been freed.

use std::sync::Arc;

use std::fmt::Write as _;

use duet_ops::{
    Job, JobId, JobKind, JobOutcome, JobState, ProgressSnapshot, QueueError, QueueManager,
    QueueMove, Step,
};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _,
    WeakEntity, Window, actions, div, px,
};

use crate::file_table::write_byte_count;
use crate::follow_cursor::{FollowCursor, least_height};
use crate::pause::Pause;
use crate::workspace::Workspace;

// T-5.2.2's own actions (FR-OPS-02/03). `CloseOperationManager` mirrors
// every other overlay's Escape convention; the cursor/control actions are
// this module's own reasonable, unclaimed-elsewhere bindings (no text
// field lives inside this overlay for a bare letter key to compete with
// -- see the module doc comment's "Keyboard navigation" section).
// `Workspace::OpenOperationManager` (`Ctrl+O`), which opens this overlay
// in the first place, is declared in `workspace.rs` alongside every other
// workspace-level open-an-overlay action (`OpenHotlist`,
// `OpenCommandPalette`, ...), not here -- this module only owns the
// actions that make sense *once the overlay is already open*, the same
// split `copy_move_dialog.rs`'s own actions (all overlay-internal) versus
// `workspace.rs`'s `CopyDialog`/`MoveDialog` (open-the-overlay) already
// establishes.
actions!(
    duet_operation_manager,
    [
        CloseOperationManager,
        OperationManagerCursorUp,
        OperationManagerCursorDown,
        OperationManagerPauseSelected,
        OperationManagerResumeSelected,
        OperationManagerCancelSelected,
        OperationManagerOpenReport,
        OperationManagerMoveEarlier,
        OperationManagerMoveLater,
        OperationManagerResumeQueue,
    ]
);

/// Registers this overlay's own keybindings, scoped to
/// `"OperationManager"` (set on [`OperationManagerState::render`]'s own
/// root `div`). Called once from `workspace::run` (and from the test
/// module's own `with_workspace` harness), alongside every other
/// `bind_*_keys` function.
pub(crate) fn bind_operation_manager_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", CloseOperationManager, Some("OperationManager")),
        KeyBinding::new("up", OperationManagerCursorUp, Some("OperationManager")),
        KeyBinding::new("down", OperationManagerCursorDown, Some("OperationManager")),
        KeyBinding::new("p", OperationManagerPauseSelected, Some("OperationManager")),
        KeyBinding::new(
            "r",
            OperationManagerResumeSelected,
            Some("OperationManager"),
        ),
        KeyBinding::new(
            "c",
            OperationManagerCancelSelected,
            Some("OperationManager"),
        ),
        // T-5.2.4 (`ops.queue.show_errors`): Enter on the cursor row opens
        // that job's error/skip report -- "view details on the selected
        // row" is a near-universal list convention, and this crate's own
        // `FileTable` already binds Enter to exactly that shape of
        // "act on the cursor row". Bare `O` ("open") is a second,
        // mnemonic chord for the same action, in the spirit of the two
        // bindings TC itself gives most commands; both were confirmed
        // unclaimed against every other `KeyBinding::new` call site in
        // this crate, and neither collides with `P`/`R`/`C` above. See
        // `crate::job_report_dialog`'s module doc comment for the full
        // disclosed-default reasoning.
        KeyBinding::new(
            "enter",
            OperationManagerOpenReport,
            Some("OperationManager"),
        ),
        KeyBinding::new("o", OperationManagerOpenReport, Some("OperationManager")),
        // FR-OPS-02: `ops.queue.reorder_up`/`reorder_down` and
        // `ops.queue.resume_all`. TC's transfer queue has no equivalent
        // keys; recorded in design.md Appendix A, A.4.
        KeyBinding::new(
            "ctrl-up",
            OperationManagerMoveEarlier,
            Some("OperationManager"),
        ),
        KeyBinding::new(
            "ctrl-down",
            OperationManagerMoveLater,
            Some("OperationManager"),
        ),
        KeyBinding::new(
            "shift-r",
            OperationManagerResumeQueue,
            Some("OperationManager"),
        ),
    ]);
}

/// T-5.2.2's operation manager: a live list of every job the queue knows
/// about, with per-row Pause/Resume/Cancel. See the module doc comment
/// for the full architecture and the keyboard-cursor design rationale.
pub(crate) struct OperationManagerState {
    workspace: WeakEntity<Workspace>,
    /// The same `Arc<QueueManager>` `Workspace` itself owns -- handed in
    /// once, at open time, by `Workspace::open_operation_manager`, same
    /// convention `CopyMoveDialogState::queue` already established. Used
    /// directly for `snapshot`/`pause`/`resume`/`cancel`; only the live
    /// `ProgressSnapshot` numbers (not in `Job`/`JobState` at all) need
    /// the separate `workspace` handle above -- see the module doc
    /// comment's "this view never mutates the queue engine" section for
    /// why these two data sources are kept deliberately separate.
    queue: Arc<QueueManager>,
    /// The job under the cursor, and the row in [`sorted_jobs`]'s output it
    /// had when last looked at ([`Self::find_the_cursor`]).
    selected: Option<JobId>,
    cursor: usize,
    /// Another job is under the cursor than the user chose.
    pause: Pause,
    follow_cursor: FollowCursor,
    /// A one-line explanation of why the last key did nothing (a move on
    /// a job that has already started), cleared by the next key.
    hint: Option<&'static str>,
    focus_handle: FocusHandle,
}

/// The hint a refused move shows on the manager.
const NOT_QUEUED_HINT: &str = "Only a waiting job can be moved.";

impl OperationManagerState {
    pub(crate) fn new(
        workspace: WeakEntity<Workspace>,
        queue: Arc<QueueManager>,
        cx: &mut Context<Self>,
    ) -> Self {
        let selected = sorted_jobs(queue.snapshot()).first().map(|job| job.id);
        Self {
            workspace,
            queue,
            selected,
            cursor: 0,
            pause: Pause::default(),
            follow_cursor: FollowCursor::default(),
            hint: None,
            focus_handle: cx.focus_handle(),
        }
    }

    /// The manager's own display order -- see [`sorted_jobs`].
    fn jobs(&self) -> Vec<Job> {
        sorted_jobs(self.queue.snapshot())
    }

    /// The jobs, with [`Self::cursor`] on the row its job has now.
    fn find_the_cursor(&mut self) -> Vec<Job> {
        let jobs = self.jobs();
        let row = |id| jobs.iter().position(|job| job.id == id);
        if let Some(row) = self.selected.and_then(row) {
            if row != self.cursor {
                self.follow_cursor.row_is_now(row);
                self.cursor = row;
            }
        } else {
            self.cursor = self.cursor.min(jobs.len().saturating_sub(1));
            self.selected = jobs.get(self.cursor).map(|job| job.id);
            self.pause = Pause::begun();
        }
        jobs
    }

    fn move_cursor_to(&mut self, row: usize, jobs: &[Job]) {
        if let Some(job) = jobs.get(row) {
            self.cursor = row;
            self.selected = Some(job.id);
        }
    }

    /// A given job's latest progress sample, if any has landed yet --
    /// reached through `workspace` since `job_progress` lives on
    /// `Workspace`, not `QueueManager` (see the module doc comment).
    /// `None` if the workspace entity is somehow already gone (the
    /// overlay is about to be torn down) or no sample has landed for this
    /// job yet.
    fn progress_for(&self, id: JobId, cx: &App) -> Option<ProgressSnapshot> {
        self.workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).job_progress_snapshot(id))
    }

    fn cursor_up(&mut self, cx: &mut Context<Self>) {
        self.hint = None;
        let jobs = self.find_the_cursor();
        self.move_cursor_to(self.cursor.saturating_sub(1), &jobs);
        cx.notify();
    }

    fn cursor_down(&mut self, cx: &mut Context<Self>) {
        self.hint = None;
        let jobs = self.find_the_cursor();
        self.move_cursor_to(self.cursor + 1, &jobs);
        cx.notify();
    }

    /// The shared shape of Pause/Resume/Cancel: look up whichever job is
    /// currently at `cursor`'s row and call `op` on it, ignoring the
    /// `Result` -- `QueueManager::pause`/`resume`/`cancel` are all
    /// already documented to treat "this job isn't in the expected state
    /// any more" as a harmless no-op (a race against the job's own
    /// concurrent progress, not a caller error), so there is nothing
    /// meaningful for this UI to do with an `Err` beyond not crashing on
    /// it. `cx.notify()` unconditionally afterward -- even a no-op action
    /// might still be worth a redraw (e.g. the cursor row's controls hint
    /// depends on state that could have changed concurrently).
    fn act_on_selected(
        &mut self,
        op: fn(&QueueManager, JobId) -> Result<(), QueueError>,
        cx: &mut Context<Self>,
    ) {
        self.hint = None;
        let jobs = self.find_the_cursor();
        // One press, one job.
        if !self.pause.takes_a_press(cx) {
            cx.notify();
            return;
        }
        if let Some(job) = jobs.get(self.cursor) {
            let _ = op(&self.queue, job.id);
        }
        cx.notify();
    }

    /// `Ctrl+Up`/`Ctrl+Down` (`ops.queue.reorder_up`/`reorder_down`):
    /// moves the cursor's job one place among the waiting jobs and keeps
    /// the cursor on it. A job that has started is refused with a hint; a
    /// job already at the edge stays put silently.
    pub(crate) fn move_selected(&mut self, direction: QueueMove, cx: &mut Context<Self>) {
        self.hint = None;
        let jobs = self.find_the_cursor();
        if !self.pause.is_over(cx) {
            cx.notify();
            return;
        }
        let Some(id) = jobs.get(self.cursor).map(|job| job.id) else {
            return;
        };
        match self.queue.move_queued(id, direction) {
            Ok(true) => {
                if let Some(row) = self.jobs().iter().position(|job| job.id == id) {
                    self.cursor = row;
                }
            }
            // Already first or last.
            Ok(false) => {}
            Err(QueueError::NotQueued(_)) => self.hint = Some(NOT_QUEUED_HINT),
            // The job is gone from the queue: nothing to move.
            Err(_) => {}
        }
        cx.notify();
    }

    /// `Shift+R` (`ops.queue.resume_all`): releases the queue after an
    /// out-of-space pause -- see `Workspace::resume_queue_after_space`.
    fn resume_queue(&mut self, cx: &mut Context<Self>) {
        self.hint = None;
        let _ = self.workspace.update(cx, |workspace, cx| {
            workspace.resume_queue_after_space(cx);
        });
        cx.notify();
    }

    fn pause_selected(&mut self, cx: &mut Context<Self>) {
        self.act_on_selected(QueueManager::pause, cx);
    }

    fn resume_selected(&mut self, cx: &mut Context<Self>) {
        self.act_on_selected(QueueManager::resume, cx);
    }

    fn cancel_selected(&mut self, cx: &mut Context<Self>) {
        self.act_on_selected(QueueManager::cancel, cx);
    }

    /// Enter/`O` (T-5.2.4, `ops.queue.show_errors`): opens the error/skip
    /// report for whichever job is at `cursor`'s row -- the same "look up
    /// whichever job is at this row" shape [`Self::act_on_selected`] uses,
    /// but routed into a different overlay (`Workspace::
    /// open_job_report_dialog`) rather than a `QueueManager` call, so it
    /// can't share that helper's `fn(&QueueManager, JobId)` signature.
    ///
    /// A deliberate no-op when there is nothing to show: the row is still
    /// running (no report exists yet, by construction -- only
    /// `JobState::Terminal` carries one), or it finished cleanly with
    /// neither errors nor skips. That matches `act_on_selected`'s own "no
    /// matching job/state is a harmless no-op, not an error" tolerance,
    /// and `docs/commands.md`'s own `job.has_errors` context predicate for
    /// this command -- a command whose predicate is false simply doesn't
    /// fire.
    fn open_report_for_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let jobs = self.find_the_cursor();
        let Some(job) = jobs.get(self.cursor) else {
            return;
        };
        let JobState::Terminal { report, .. } = &job.state else {
            return;
        };
        if !crate::job_report_dialog::has_anything_to_report(report) {
            return;
        }
        let job = job.clone();
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.open_job_report_dialog(job, window, cx);
        });
    }

    /// Escape: close without acting on anything, mirroring
    /// `CopyMoveDialogState::cancel`/`HotlistDelegate::cancel` exactly.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_operation_manager(window, cx);
        });
    }

    /// Test-only: exposes the manager's own display-ordered job list and
    /// cursor without reaching into otherwise-private fields -- same
    /// reasoning as `CopyMoveDialogState`'s own `#[cfg(test)]` accessors.
    #[cfg(test)]
    pub(crate) fn jobs_for_test(&self) -> Vec<Job> {
        self.jobs()
    }

    #[cfg(test)]
    pub(crate) fn cursor_for_test(&self) -> usize {
        self.cursor
    }

    #[cfg(test)]
    pub(crate) fn hint_for_test(&self) -> Option<&'static str> {
        self.hint
    }

    #[cfg(test)]
    pub(crate) fn banner_for_test(&self, cx: &App) -> Option<String> {
        self.banner(cx)
    }

    /// The out-of-space banner, read from the workspace.
    fn banner(&self, cx: &App) -> Option<String> {
        self.workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).space_pause_banner())
    }
}

impl Focusable for OperationManagerState {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for OperationManagerState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let jobs = self.find_the_cursor();
        Pause::drawn(self, |this| &mut this.pause, cx);

        // A running job's row has more lines than another's.
        let is_going =
            |job: &&Job| !matches!(job.state, JobState::Queued | JobState::Terminal { .. });
        let shape = jobs.len() * (jobs.len() + 1) + jobs.iter().filter(is_going).count();
        let scroll = self
            .follow_cursor
            .follow(self.cursor, shape, window, cx)
            .clone();

        let tokens = TokenPalette::current(cx);
        let motion = Motion::from_reduce(
            self.workspace
                .upgrade()
                .is_none_or(|workspace| workspace.read(cx).reduce_motion()),
        );
        let rows: Vec<_> = jobs
            .iter()
            .enumerate()
            .map(|(ix, job)| {
                let progress = self.progress_for(job.id, cx);
                render_job_row(job, progress, ix == self.cursor, motion, tokens)
            })
            .collect();

        let banner = self.banner(cx);
        let space_paused = banner.is_some();
        let hint = self.hint;

        div()
            .id("operation-manager")
            .key_context("OperationManager")
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .max_h(crate::workspace::dialog_height(window))
            .child(div().font_weight(FontWeight::BOLD).child("Operations"))
            .when_some(banner, |this, banner| {
                this.child(
                    div()
                        .id("operation-manager-space-banner")
                        .px_2()
                        .py_1()
                        // The warning colour marks the frame only: as text
                        // on the light theme's dialog background it is
                        // below WCAG AA (#df8e1d on #eff1f5, about 2.3:1).
                        .border_2()
                        .border_color(tokens.color.warning)
                        .rounded_sm()
                        .text_size(px(12.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(tokens.color.dialog_fg)
                        .child(banner),
                )
            })
            .child(
                div()
                    .id("operation-manager-list")
                    .debug_selector(|| "operation-manager-list".into())
                    .flex()
                    .flex_col()
                    .gap_1()
                    .min_h(least_height(jobs.len()))
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .when(jobs.is_empty(), |this| {
                        this.child(
                            div()
                                .text_size(px(12.))
                                .text_color(tokens.color.statusbar_fg)
                                .child("No operations yet."),
                        )
                    })
                    .children(rows),
            )
            .when_some(hint, |this, hint| {
                // Set apart from the footer's key list: a warning-coloured
                // rule on the left and bold text (the warning colour itself
                // is too pale for text on the light theme, see the banner).
                this.child(
                    div()
                        .id("operation-manager-hint")
                        .pl_2()
                        .border_l_2()
                        .border_color(tokens.color.warning)
                        .text_size(px(12.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(tokens.color.dialog_fg)
                        .child(hint),
                )
            })
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child(if space_paused {
                        "Up/Down select \u{2022} Ctrl+Up/Down move \u{2022} P pause \u{2022} \
                         R resume \u{2022} C cancel \u{2022} Shift+R resume after disk full \
                         \u{2022} Enter report \u{2022} Esc close"
                    } else {
                        "Up/Down select \u{2022} Ctrl+Up/Down move \u{2022} P pause \u{2022} \
                         R resume \u{2022} C cancel \u{2022} Enter report \u{2022} Esc close"
                    }),
            )
            .on_action(cx.listener(|this, _: &CloseOperationManager, window, cx| {
                this.close(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &OperationManagerCursorUp, _window, cx| {
                    this.cursor_up(cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &OperationManagerCursorDown, _window, cx| {
                    this.cursor_down(cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &OperationManagerPauseSelected, _window, cx| {
                    this.pause_selected(cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &OperationManagerResumeSelected, _window, cx| {
                    this.resume_selected(cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &OperationManagerCancelSelected, _window, cx| {
                    this.cancel_selected(cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &OperationManagerOpenReport, window, cx| {
                    this.open_report_for_selected(window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &OperationManagerMoveEarlier, _window, cx| {
                    this.move_selected(QueueMove::Earlier, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &OperationManagerMoveLater, _window, cx| {
                    this.move_selected(QueueMove::Later, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &OperationManagerResumeQueue, _window, cx| {
                    this.resume_queue(cx);
                }),
            )
    }
}

/// Orders `QueueManager::snapshot`'s jobs for display. `snapshot` itself
/// comes back in undefined `HashMap`-iteration order (see that method's
/// own implementation), so *something* has to impose a stable,
/// meaningful order before a row index means anything from one render to
/// the next -- see the module doc comment's "Keyboard navigation"
/// section. Three groups, in this order:
///
/// 1. jobs that have started and not finished (`Planning`, `Running`,
///    `Paused`), most recently enqueued first (`JobId` is allocated in
///    strictly increasing order by `QueueManager::enqueue`, so a larger id
///    is always younger);
/// 2. waiting (`Queued`) jobs in the order the queue will start them --
///    the order `QueueManager::snapshot` already returns them in, which
///    this stable sort keeps -- so the list is the line `Ctrl+Up`/
///    `Ctrl+Down` reorder;
/// 3. finished (`Terminal`) jobs, most recent first.
///
/// A free function, not a method, so it is directly unit-testable against
/// hand-built `Job` values with no `QueueManager`/GPUI needed.
pub(crate) fn sorted_jobs(mut jobs: Vec<Job>) -> Vec<Job> {
    fn group(state: &JobState) -> u8 {
        match state {
            JobState::Planning | JobState::Running { .. } | JobState::Paused { .. } => 0,
            JobState::Queued => 1,
            JobState::Terminal { .. } => 2,
        }
    }
    jobs.sort_by(|a, b| {
        group(&a.state).cmp(&group(&b.state)).then_with(|| {
            if matches!(a.state, JobState::Queued) {
                std::cmp::Ordering::Equal
            } else {
                b.id.0.cmp(&a.id.0)
            }
        })
    });
    jobs
}

/// The operation tray's own aggregate line (`Workspace::
/// operations_tray_text`, FR-OPS-02's "tray... showing aggregate
/// progress"). `None` whenever nothing is active
/// (`JobState::is_active`) -- the AC's own word is "unobtrusive," and the
/// least obtrusive tray is one that renders nothing at all rather than a
/// "0 operations" placeholder. When active: the active job count, plus --
/// only once at least one `Running` job has a live `Progress` sample
/// (`job_progress`'s own doc comment: there is a real window between
/// `Started` and the first 100 ms sample) -- the summed throughput across
/// every sampled `Running` job and the *largest* known ETA (the job
/// furthest from done). Deliberately the simplest aggregate that is
/// still honest, matching this task's own "glanceable, not a dashboard"
/// framing: the count alone already tells the user "more than one," so
/// the one ETA worth showing is the one that keeps a promise it can
/// actually keep, not an average that overpromises on the slower job.
/// " · finishing" is added while any running job is in its finishing stage
/// (`ProgressSnapshot::finishing_ms`), which has no ETA of its own. Without
/// `with_speed` the throughput is left out, for a narrow window.
pub(crate) fn tray_summary(
    jobs: &[Job],
    progress: &std::collections::HashMap<JobId, ProgressSnapshot>,
    with_speed: bool,
) -> Option<String> {
    let active = jobs.iter().filter(|job| job.state.is_active()).count();
    if active == 0 {
        return None;
    }

    let mut throughput_total: u64 = 0;
    let mut max_eta: Option<u64> = None;
    let mut finishing = false;
    for job in jobs {
        if !matches!(job.state, JobState::Running { .. }) {
            continue;
        }
        if let Some(snapshot) = progress.get(&job.id) {
            throughput_total = throughput_total.saturating_add(snapshot.throughput_bytes_per_sec);
            if let Some(eta) = snapshot.eta_secs {
                max_eta = Some(max_eta.map_or(eta, |current| current.max(eta)));
            }
            finishing |= snapshot.finishing_ms.is_some();
        }
    }

    let mut text = format!("{active} operation{}", if active == 1 { "" } else { "s" });
    if with_speed && throughput_total > 0 {
        let mut bytes = String::new();
        write_byte_count(&mut bytes, throughput_total);
        text.push_str(&format!(" \u{b7} {bytes}/s"));
    }
    if let Some(eta) = max_eta {
        text.push_str(&format!(" \u{b7} ETA {}", format_eta_secs(eta)));
    }
    // A job writing its last data to disk has no ETA; without this the
    // tray would look idle (or show only the other jobs' ETA) through it.
    if finishing {
        text.push_str(" \u{b7} finishing");
    }
    Some(text)
}

/// `JobKind`'s own human-readable label -- covers every variant
/// explicitly (no wildcard arm) so a future `JobKind` addition fails to
/// compile here rather than silently falling back to a placeholder.
///
/// `pub(crate)` since T-5.2.4: `crate::job_report_dialog`'s own title line
/// names the same job kind, and two independently-worded labels for one
/// `JobKind` would be a way for the manager row and the report opened
/// straight off it to disagree in front of the user.
pub(crate) fn describe_kind(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Copy => "Copy",
        JobKind::Move => "Move",
        JobKind::Delete { permanent: true } => "Delete (permanent)",
        JobKind::Delete { permanent: false } => "Delete (trash)",
        JobKind::CreateDir => "Create directory",
        JobKind::CreateSymlink => "Create symlink",
        JobKind::CreateHardlink => "Create hardlink",
        JobKind::ChangeAttributes => "Change attributes",
        // T-5.3.2 phase 1: plain descriptive strings only -- the actual
        // trash browser dialog (phase 2) owns any richer UI-facing
        // presentation of these job kinds.
        JobKind::RestoreFromTrash => "Restore from trash",
        JobKind::PurgeTrash => "Delete from trash",
    }
}

/// `JobState`'s own human-readable label, ignoring the `Terminal`
/// variant's attached report (that's [`progress_line`]'s job).
fn describe_state(state: &JobState) -> &'static str {
    match state {
        JobState::Queued => "Queued",
        JobState::Planning => "Planning",
        JobState::Running { .. } => "Running",
        JobState::Paused { .. } => "Paused",
        JobState::Terminal { outcome, .. } => match outcome {
            JobOutcome::Completed => "Completed",
            JobOutcome::CompletedWithSkips => "Completed (with skips)",
            JobOutcome::Cancelled => "Cancelled",
            JobOutcome::Failed => "Failed",
        },
    }
}

/// Which of Pause/Resume/Cancel are meaningful for `state` -- the row's
/// own reminder of what `P`/`R`/`C` will do to it if it's the cursor row,
/// matching `QueueManager::pause`/`resume`/`cancel`'s own documented
/// state requirements exactly (`Running`-only pause, `Paused`-only
/// resume, cancel for anything not yet `Terminal`).
///
/// A `Terminal` row offers nothing at all *unless* its report has
/// something in it, in which case the one thing it does offer is T-5.2.4's
/// Enter -- matching [`OperationManagerState::open_report_for_selected`]'s
/// own gate exactly, so the hint never promises a keystroke that would
/// no-op.
fn controls_hint(state: &JobState) -> &'static str {
    match state {
        JobState::Running { .. } => "P pause \u{2022} C cancel",
        JobState::Paused { .. } => "R resume \u{2022} C cancel",
        JobState::Queued => "Ctrl+Up/Down move \u{2022} C cancel",
        JobState::Planning => "C cancel",
        JobState::Terminal { report, .. } => {
            if crate::job_report_dialog::has_anything_to_report(report) {
                "Enter report"
            } else {
                ""
            }
        }
    }
}

/// How many finished copies may have stayed closed to others (`duet_ops::is_left_closed`).
pub(crate) fn left_closed(report: &duet_ops::JobReport) -> usize {
    let errors = report.errors.iter();
    errors.filter(|e| duet_ops::is_left_closed(e)).count()
}

/// What is said of a cancelled job that left `closed` finished copies so.
pub(crate) fn cancelled_with(closed: usize) -> String {
    cancelled_and("", closed)
}

/// The same, with `more` after "Cancelled" (", 3 to check").
fn cancelled_and(more: &str, closed: usize) -> String {
    let items = if closed == 1 { "item" } else { "items" };
    format!("Cancelled{more}. Only you may be able to read {closed} {items}.")
}

/// The row's second line: live progress for `Running`/`Paused`, a short
/// status line for `Queued`/`Planning`, or the terminal summary for a
/// finished job -- the "3 errors"/"N skipped" counts T-5.2.4's own
/// itemized view will later expand on, not attempted here (see the
/// module doc comment's "What this overlay deliberately does not do").
fn progress_line(job: &Job, progress: Option<ProgressSnapshot>) -> String {
    match &job.state {
        JobState::Running { .. } | JobState::Paused { .. } => match progress {
            Some(sample) => live_progress_line(LineTotals::of(job), &sample),
            // The real window between `JobEvent::Started` and this job's
            // first 100 ms `Progress` sample -- see the module doc
            // comment. Nothing to synthesize for a sample that hasn't
            // happened yet.
            None => "No progress data yet.".to_string(),
        },
        JobState::Queued => "Waiting in queue.".to_string(),
        JobState::Planning => "Scanning source...".to_string(),
        JobState::Terminal { outcome, report } => {
            let in_question = crate::job_report_dialog::in_question_count(report);
            let said = match outcome {
                JobOutcome::Completed => {
                    let mut bytes = String::new();
                    write_byte_count(&mut bytes, report.bytes_completed);
                    format!("{} file(s), {bytes}{in_question}.", report.files_completed)
                }
                JobOutcome::CompletedWithSkips => format!(
                    "{} file(s) completed, {} skipped{in_question}.",
                    report.files_completed,
                    report.skipped.len()
                ),
                JobOutcome::Cancelled => match left_closed(report) {
                    0 => format!("Cancelled{in_question}."),
                    n => format!("{} Enter for the report.", cancelled_and(&in_question, n)),
                },
                JobOutcome::Failed => format!(
                    "Failed \u{2014} {} error(s){in_question}.",
                    report.errors.len()
                ),
            };
            match crate::job_report_dialog::fewer_people(report) {
                Some(noted) => format!("{said} {noted}."),
                None => said,
            }
        }
    }
}

/// A live job's summary line, from its latest sample:
///
/// - copying: "3/17 files • 1.2 GB of 2.1 GB • 98.0 MB/s • ETA 0:21";
///   before anything has been reported, "… • waiting…";
/// - no progress (a copy in flight, nothing reported for a while after
///   something was): the speed is "—" and the ETA is hidden, "… • — • no
///   progress for 12 s";
/// - finishing (every copy handed over, the job still running): "17/17
///   copied • Saving to disk… • 0:12 elapsed" while copies wait for the
///   disk, "… • Finishing… • …" when only metadata steps are left -- no
///   ETA, since the flush reports no progress to estimate from, and
///   "0:00" would be a promise it does not keep.
///
/// - finishing with an on-disk figure (option B, `bytes_on_disk`): "17/17
///   copied • 1.4 GB of 2.1 GB written • 98.0 MB/s • 0:07 left", the speed
///   and time left those of the flush; "17/17 copied • 5 files on disk •
///   …" once some files are confirmed ([`copied_and_on_disk`]); "… •
///   Confirming… • 0:12 elapsed" once everything is written back and only
///   the `fdatasync`s that vouch for it are left.
///
/// Files are counted once, as completed, while copying: "2 on disk"
/// beside "5 copied" read as data at risk (UX review).
fn live_progress_line(totals: LineTotals, sample: &ProgressSnapshot) -> String {
    let (head, tail) = live_progress_parts(totals, sample);
    format!("{head} \u{2022} {tail}")
}

/// What [`live_progress_line`] needs of the job besides the sample.
#[derive(Debug, Clone, Copy)]
struct LineTotals {
    files: u64,
    bytes: u64,
}

impl LineTotals {
    fn of(job: &Job) -> Self {
        LineTotals {
            files: job.plan.totals.files,
            bytes: job.plan.totals.bytes,
        }
    }
}

/// Seconds as "12 s" below a minute, "1:05" from one, for "no progress
/// for …".
fn format_quiet_secs(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} s")
    } else {
        format_eta_secs(secs)
    }
}

/// "5/17 files", "1/1 file": the count of completed files, each count a
/// whole message with its own plural.
fn files_done_text(done: u64, total: u64) -> String {
    match total {
        1 => format!("{done}/1 file"),
        _ => format!("{done}/{total} files"),
    }
}

/// The two-count form, "17/17 copied • 5 files on disk", shown while
/// finishing once some files are confirmed durable; each count a whole
/// message with its own plural.
fn copied_and_on_disk(copied: u64, on_disk: u64, total: u64) -> String {
    match on_disk {
        1 => format!("{copied}/{total} copied \u{2022} 1 file on disk"),
        _ => format!("{copied}/{total} copied \u{2022} {on_disk} files on disk"),
    }
}

/// [`live_progress_line`] in two parts, the counts ("3/17 files • 1.2 GB
/// of 2.1 GB") and the stage ("98.0 MB/s • ETA 0:21", "Saving to disk… •
/// 0:12 elapsed"), so a narrow manager can shorten the counts and never
/// the stage, nor wrap the row onto a second line. Each part is one whole
/// format string per case, not pieces pasted together, so each maps onto
/// one Fluent message later (T-9.1.14).
fn live_progress_parts(totals: LineTotals, sample: &ProgressSnapshot) -> (String, String) {
    let copied = sample.files_copied.max(sample.files_done);
    let files_total = totals.files;
    if let Some(ms) = sample.finishing_ms {
        let waiting_for_disk = copied > sample.files_done || sample.files_awaiting_sync > 0;
        // Once some files are confirmed, both counts (option B); before
        // that "0 on disk" would read as data at risk (UX review of A).
        let head = if waiting_for_disk && sample.files_done > 0 {
            copied_and_on_disk(copied, sample.files_done, files_total)
        } else {
            format!("{copied}/{files_total} copied")
        };
        let elapsed = format_eta_secs(ms / 1000);
        let tail = match sample.bytes_on_disk.filter(|_| waiting_for_disk) {
            // Everything written back, the `fdatasync`s not yet answered.
            Some(on_disk) if on_disk >= sample.bytes_done => {
                format!("Confirming\u{2026} \u{2022} {elapsed} elapsed")
            }
            Some(on_disk) => {
                let mut written = String::new();
                write_byte_count(&mut written, on_disk);
                let mut handed = String::new();
                write_byte_count(&mut handed, sample.bytes_done);
                let mut speed = String::new();
                write_byte_count(&mut speed, sample.throughput_bytes_per_sec);
                match (sample.throughput_bytes_per_sec > 0, sample.eta_secs) {
                    (true, Some(eta)) => format!(
                        "{written} of {handed} written \u{2022} {speed}/s \u{2022} {} left",
                        format_eta_secs(eta)
                    ),
                    (true, None) => format!("{written} of {handed} written \u{2022} {speed}/s"),
                    (false, _) => {
                        format!("{written} of {handed} written \u{2022} {elapsed} elapsed")
                    }
                }
            }
            None if waiting_for_disk => {
                format!("Saving to disk\u{2026} \u{2022} {elapsed} elapsed")
            }
            None => format!("Finishing\u{2026} \u{2022} {elapsed} elapsed"),
        };
        return (head, tail);
    }

    let mut done_bytes = String::new();
    write_byte_count(&mut done_bytes, sample.bytes_done);
    let mut total_bytes = String::new();
    write_byte_count(&mut total_bytes, totals.bytes);
    let head = format!(
        "{} \u{2022} {done_bytes} of {total_bytes}",
        files_done_text(sample.files_done, files_total)
    );

    let mut speed = String::new();
    write_byte_count(&mut speed, sample.throughput_bytes_per_sec);
    let nothing_reported = sample.bytes_done == 0 && copied == 0;
    let tail = match (sample.stalled_ms, sample.eta_secs) {
        (Some(ms), _) => format!(
            "\u{2014} \u{2022} no progress for {}",
            format_quiet_secs(ms / 1000)
        ),
        (None, None) if nothing_reported && sample.throughput_bytes_per_sec == 0 => {
            "waiting\u{2026}".to_string()
        }
        (None, Some(eta)) if sample.throughput_bytes_per_sec > 0 => {
            format!("{speed}/s \u{2022} ETA {}", format_eta_secs(eta))
        }
        (None, Some(eta)) => format!("\u{2014} \u{2022} ETA {}", format_eta_secs(eta)),
        (None, None) if sample.throughput_bytes_per_sec > 0 => {
            format!("{speed}/s \u{2022} ETA --")
        }
        (None, None) => "\u{2014} \u{2022} ETA --".to_string(),
    };
    (head, tail)
}

/// What a live job's current-file line says (FR-OPS-03's "current file"
/// half), split in two so the name can shrink and the figures cannot:
/// `label` is "Copying report.pdf" (the name bidi-isolated, see
/// [`push_isolated_name`]; "Verifying …" for a BLAKE3 verify
/// step), `figures` is "1.0 MB of 4.0 MB (25%)", then " • +2 copying
/// alongside" when other copies run beside it and " • writing 1 to disk"
/// when copies wait for a batched durability flush. With no current file,
/// `label` is empty and `figures` is either "Writing N files to disk…" or
/// empty: the line is still drawn (see [`render_job_row`]), so a row never
/// changes height at the sampler's 10 Hz. While the job finishes, the
/// summary line already says "Saving to disk…", so `figures` stays empty
/// (the stage is said in one place) and the bar is striped rather than
/// empty (`stripes`): the G3 test day's empty bar under "Writing 17 files
/// to disk…" for half a minute read as nothing happening.
///
/// The executor reports the *oldest-started* copy in flight as current, so
/// the name holds steady while small files come and go next to a large one
/// (`duet_ops::executor`'s "Current-file progress" section).
///
/// Only the source's name is shown, not "source → target directory" as
/// TC's copy dialog has on a second line: a job's target directory is the
/// same for every file and the row has one line for this, which the name
/// and figures already fill in a narrow manager.
#[derive(Debug, Clone, PartialEq, Default)]
struct CurrentFileLine {
    label: String,
    figures: String,
    /// The current file's bar fill, `0.0..=1.0`; `0.0` with no current
    /// file.
    fraction: f32,
    /// With no current file while the job finishes, the bar is
    /// indeterminate instead of empty: striped, the stripes shifted by
    /// this many pixels. Still (`0`) under [`Motion::Still`], the default
    /// (`appearance.reduce_motion`); otherwise the shift follows the
    /// sample's `finishing_ms`, so the stripes move only as `Progress`
    /// events arrive (no timer of their own, nothing after the job stops).
    /// Not drawn while other files still copy: an ordinary bar is then
    /// what is moving.
    stripes: Option<f32>,
}

/// Whether indicators may move: `appearance.reduce_motion` (default on)
/// keeps them still.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Motion {
    Still,
    Moving,
}

impl Motion {
    fn from_reduce(reduce_motion: bool) -> Self {
        if reduce_motion {
            Motion::Still
        } else {
            Motion::Moving
        }
    }
}

/// Width of one stripe of the indeterminate bar; a light and a dark one
/// make a period.
const STRIPE_WIDTH: f32 = 8.;
/// How far the stripes move per 100 ms of `finishing_ms` -- one sampler
/// tick, so 40 px/s -- wrapping after one period.
const STRIPE_STEP: f32 = 4.;

/// The stripes' shift for a sample `finishing_ms` into the finishing
/// stage; always `0` when still.
fn stripe_offset(finishing_ms: u64, motion: Motion) -> f32 {
    if motion == Motion::Still {
        return 0.;
    }
    let steps_per_period = (2. * STRIPE_WIDTH / STRIPE_STEP) as u64;
    ((finishing_ms / 100) % steps_per_period) as f32 * STRIPE_STEP
}

/// Characters of a file name shown before the middle is elided -- rough,
/// like `crate::path_bar::elide_segments`' budget; the label's own
/// `truncate()` handles whatever this misjudges.
const CURRENT_FILE_NAME_BUDGET: usize = 40;

/// The live job's current-file line, or `None` for a job that is not
/// `Running`/`Paused` (no line at all). A live job always gets `Some`, if
/// only an empty one -- see [`CurrentFileLine`]. Two `String`s per live
/// row per frame, written in place.
fn current_file_line(
    job: &Job,
    progress: Option<ProgressSnapshot>,
    motion: Motion,
) -> Option<CurrentFileLine> {
    if !matches!(
        job.state,
        JobState::Running { .. } | JobState::Paused { .. }
    ) {
        return None;
    }
    let Some(sample) = progress else {
        return Some(CurrentFileLine::default());
    };
    let syncing = sample.files_awaiting_sync;
    let Some(step) = sample.current_file_step else {
        return Some(match sample.finishing_ms {
            // With an on-disk figure the job's bar shows real progress;
            // stripes only while there is none, or while confirming.
            Some(ms)
                if sample
                    .bytes_on_disk
                    .is_none_or(|on_disk| on_disk >= sample.bytes_done) =>
            {
                CurrentFileLine {
                    stripes: Some(stripe_offset(ms, motion)),
                    ..CurrentFileLine::default()
                }
            }
            Some(_) => CurrentFileLine::default(),
            None => CurrentFileLine {
                figures: if syncing > 0 {
                    writing_files_to_disk(syncing)
                } else {
                    String::new()
                },
                ..CurrentFileLine::default()
            },
        });
    };

    let step_ref = usize::try_from(step)
        .ok()
        .and_then(|index| job.plan.steps.get(index));
    let (verb, name) = match step_ref {
        Some(Step::CopyFile { source, .. } | Step::Reflink { source, .. }) => {
            ("Copying", source.inner().file_name())
        }
        Some(Step::Verify { source, .. }) => ("Verifying", source.inner().file_name()),
        // Neither should happen: an index the plan does not have, or a step
        // that takes no slot.
        _ => ("Copying", None),
    };
    let mut label = String::with_capacity(CURRENT_FILE_NAME_BUDGET + 16);
    label.push_str(verb);
    label.push(' ');
    match name {
        Some(name) => push_isolated_name(&mut label, name, CURRENT_FILE_NAME_BUDGET),
        None => label.push_str("current file"),
    }

    let done = sample.current_file_bytes_done;
    let total = sample.current_file_bytes_total;
    let mut figures = String::with_capacity(64);
    write_byte_count(&mut figures, done);
    figures.push_str(" of ");
    write_byte_count(&mut figures, total);
    let _ = write!(figures, " ({}%)", percent(done, total));
    if sample.files_in_flight > 1 {
        let _ = write!(
            figures,
            " \u{2022} +{} copying alongside",
            sample.files_in_flight - 1
        );
    }
    if syncing > 0 {
        let _ = write!(figures, " \u{2022} writing {syncing} to disk");
    }
    Some(CurrentFileLine {
        label,
        figures,
        fraction: fraction(done, total),
        stripes: None,
    })
}

/// "Writing N files to disk…" as whole-sentence variants per count, not a
/// pasted-on plural suffix, so each maps onto one Fluent message
/// (T-9.1.14).
fn writing_files_to_disk(count: u32) -> String {
    match count {
        1 => "Writing 1 file to disk\u{2026}".to_string(),
        count => format!("Writing {count} files to disk\u{2026}"),
    }
}

/// Appends `name` for display inside running text: control characters
/// and bidi formatting characters removed (a name may hold anything but
/// `/` and NUL, and an override in it could reorder the figures that
/// follow), the middle elided past `budget` characters with the extension
/// kept, and the result wrapped in FIRST STRONG ISOLATE / POP DIRECTIONAL
/// ISOLATE so a right-to-left name cannot pull the surrounding words into
/// its direction.
fn push_isolated_name(out: &mut String, name: &str, budget: usize) {
    fn shown(c: char) -> bool {
        !c.is_control()
            && !matches!(
                c,
                '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
    }
    let len = name.chars().filter(|&c| shown(c)).count();
    out.push('\u{2068}');
    if len <= budget || budget < 8 {
        out.extend(name.chars().filter(|&c| shown(c)));
    } else {
        // Keep the extension (a short final `.xyz`, not a leading dot)
        // and at least a third of the budget at the end; the rest from
        // the start, one character given to the ellipsis.
        let ext_len = name
            .rfind('.')
            .filter(|&dot| dot > 0)
            .map(|dot| name[dot..].chars().filter(|&c| shown(c)).count())
            .filter(|&n| n <= 10)
            .unwrap_or(0);
        let keep = budget - 1;
        let tail = ext_len.max(keep / 3).min(keep - 1);
        let head = keep - tail;
        out.extend(name.chars().filter(|&c| shown(c)).take(head));
        out.push('\u{2026}');
        out.extend(name.chars().filter(|&c| shown(c)).skip(len - tail));
    }
    out.push('\u{2069}');
}

/// `done` as a whole percentage of `total`, rounded down; a file with no
/// bytes is complete.
fn percent(done: u64, total: u64) -> u64 {
    if total == 0 {
        100
    } else {
        // u128: `done * 100` must not overflow for any file size.
        (u128::from(done.min(total)) * 100 / u128::from(total)) as u64
    }
}

/// `done / total` as a bar width in `0.0..=1.0`; an empty total is full
/// (there is nothing left to do), never a division by zero.
fn fraction(done: u64, total: u64) -> f32 {
    if total == 0 {
        1.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0) as f32
    }
}

/// How far a live job is overall: by bytes, or by files for a plan with
/// no bytes to move (empty files, a delete); `0.0` before the first
/// sample.
fn overall_fraction(job: &Job, sample: Option<&ProgressSnapshot>) -> f32 {
    let Some(sample) = sample else {
        return 0.0;
    };
    let totals = &job.plan.totals;
    if totals.bytes > 0 {
        fraction(sample.bytes_done, totals.bytes)
    } else {
        fraction(sample.files_done, totals.files)
    }
}

/// The job's percentage beside its bar, "57%"; empty before the first
/// sample (the fraction is not known yet).
fn overall_percent_text(job: &Job, sample: Option<&ProgressSnapshot>) -> String {
    let Some(sample) = sample else {
        return String::new();
    };
    let totals = &job.plan.totals;
    let value = if totals.bytes > 0 {
        // While finishing with an on-disk figure the bar's solid part is
        // what counts: the share written, not the 100% handed over.
        let done = match (sample.finishing_ms, sample.bytes_on_disk) {
            (Some(_), Some(on_disk)) => on_disk,
            _ => sample.bytes_done,
        };
        percent(done, totals.bytes)
    } else {
        percent(sample.files_done, totals.files)
    };
    format!("{value}%")
}

/// Room for "100%" at 11 px.
const PERCENT_LABEL_WIDTH: f32 = 32.;

/// Height of a progress bar, its 1 px frame included.
const PROGRESS_BAR_HEIGHT: f32 = 6.;

/// Of the job's planned bytes, the share the kernel has written to disk
/// (`ProgressSnapshot::bytes_on_disk`, option B); `None` without that
/// figure or without bytes to measure against.
fn on_disk_fraction(job: &Job, sample: Option<&ProgressSnapshot>) -> Option<f32> {
    let on_disk = sample?.bytes_on_disk?;
    let total = job.plan.totals.bytes;
    (total > 0).then(|| fraction(on_disk, total))
}

/// The job's bar in two tones: handed over but still in memory (the fill
/// colour, faded) up to `in_memory`, written to disk (the fill colour)
/// up to `on_disk`. Same frame as [`progress_bar`]; three `div`s.
fn two_tone_bar(
    row_id: u64,
    in_memory: f32,
    on_disk: f32,
    tokens: &TokenPalette,
) -> impl IntoElement {
    let on_disk = on_disk.min(in_memory);
    div()
        .debug_selector(move || format!("operation-manager-on-disk-bar-{row_id}"))
        .relative()
        .flex_none()
        .w_full()
        .h(px(PROGRESS_BAR_HEIGHT))
        .border_1()
        .border_color(tokens.color.statusbar_fg)
        .bg(tokens.color.progress_track)
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .h_full()
                .w(gpui::relative(in_memory))
                .bg(tokens.color.progress_bar.opacity(IN_MEMORY_OPACITY)),
        )
        .child(
            div()
                .debug_selector(move || format!("operation-manager-on-disk-fill-{row_id}"))
                .absolute()
                .top_0()
                .left_0()
                .h_full()
                .w(gpui::relative(on_disk))
                .bg(tokens.color.progress_bar),
        )
}

/// How strongly the in-memory part of [`two_tone_bar`] is drawn against
/// the on-disk part: distinct, still clearly "filled" against the track.
const IN_MEMORY_OPACITY: f32 = 0.45;

/// A thin horizontal bar filled to `fraction`, in the theme's progress
/// colours, inside a 1 px frame in the row's text colour. The frame is
/// what keeps the bar visible on a selected row: the track and fill alone
/// come within 1.2:1 and 2.7:1 of `selection_bg` in the light theme, the
/// text colour reaches at least 3:1 against both the dialog and the
/// selection background (`duet_widgets::theme`'s
/// `progress_bar_stands_out_on_a_row_and_a_selected_row`). Two `div`s and
/// no text: nothing here allocates.
fn progress_bar(fraction: f32, tokens: &TokenPalette) -> impl IntoElement {
    div()
        .flex_none()
        .w_full()
        .h(px(PROGRESS_BAR_HEIGHT))
        .border_1()
        .border_color(tokens.color.statusbar_fg)
        .bg(tokens.color.progress_track)
        .child(
            div()
                .h_full()
                .w(gpui::relative(fraction))
                .bg(tokens.color.progress_bar),
        )
}

/// An indeterminate bar in the same frame as [`progress_bar`]: alternating
/// stripes of the fill and track colours, shifted left by `offset` px.
/// One frame `div` and one `canvas` that paints the fill-coloured stripes
/// as quads clipped to its bounds -- no element per stripe. Drawn only for
/// a row that is finishing with no current file.
fn striped_bar(row_id: u64, offset: f32, tokens: &TokenPalette) -> impl IntoElement {
    let stripe = tokens.color.progress_bar;
    div()
        .debug_selector(move || format!("operation-manager-stripes-{row_id}"))
        .flex_none()
        .w_full()
        .h(px(PROGRESS_BAR_HEIGHT))
        .border_1()
        .border_color(tokens.color.statusbar_fg)
        .bg(tokens.color.progress_track)
        .child(
            gpui::canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    let width = px(STRIPE_WIDTH);
                    let right = bounds.origin.x + bounds.size.width;
                    let mut x = bounds.origin.x - px(offset);
                    while x < right {
                        let left = x.max(bounds.origin.x);
                        let end = (x + width).min(right);
                        if end > left {
                            window.paint_quad(gpui::fill(
                                gpui::Bounds::new(
                                    gpui::point(left, bounds.origin.y),
                                    gpui::size(end - left, bounds.size.height),
                                ),
                                stripe,
                            ));
                        }
                        x += width * 2.;
                    }
                },
            )
            .size_full(),
        )
}

/// `mm:ss`, or `h:mm:ss` once an hour is reached -- a plain, dependency-
/// free formatter; no existing formatter in this crate covers a duration
/// in seconds (`file_table::write_byte_count` is bytes, not time).
fn format_eta_secs(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// One job's row: kind + state, the controls hint for whichever of
/// Pause/Resume/Cancel apply, and the live-or-terminal progress line.
/// Highlighted when it's the cursor row. A free function (not a method)
/// -- it only ever reads already-gathered data (`job`, `progress`,
/// `selected`, the current theme), the same "no reason for this to be a
/// method" shape `crate::hotlist::HotlistRow` already establishes for its
/// own per-row rendering.
///
/// A live job (`Running`/`Paused`) gets FR-OPS-03's two levels: a bar for
/// the whole job under the summary line, then the current file's line and
/// its own bar ([`CurrentFileLine`]). Both are drawn whether or not there
/// is a sample or a current file, at a fixed height, so the row keeps its
/// height while samples come and go. The job's bar has its percentage
/// beside it once a sample gives one, as TC's does.
fn render_job_row(
    job: &Job,
    progress: Option<ProgressSnapshot>,
    selected: bool,
    motion: Motion,
    tokens: &TokenPalette,
) -> impl IntoElement {
    let id = job.id.0;
    let current_line = current_file_line(job, progress, motion);
    let overall = current_line.is_some().then(|| {
        (
            overall_fraction(job, progress.as_ref()),
            overall_percent_text(job, progress.as_ref()),
        )
    });
    let on_disk_fraction = on_disk_fraction(job, progress.as_ref());
    let small_fg = match selected {
        true => tokens.color.selection_fg,
        false => tokens.color.statusbar_fg,
    };
    div()
        .id(("operation-manager-row", id as usize))
        .debug_selector(move || format!("operation-manager-row-{id}"))
        .flex()
        .flex_col()
        .gap_px()
        .px_2()
        .py_1()
        .when(selected, |this| {
            this.bg(tokens.color.selection_bg)
                .text_color(tokens.color.selection_fg)
        })
        .when(selected, |this| {
            // The row has a selector of its own already.
            let mark = div().debug_selector(|| "operation-manager-cursor".into());
            this.relative()
                .child(mark.absolute().top_0().left_0().size_full())
        })
        .child(
            div()
                .flex()
                .justify_between()
                .text_size(px(12.))
                .child(format!(
                    "{} \u{2014} {}",
                    describe_kind(job.kind),
                    describe_state(&job.state)
                ))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(small_fg)
                        .child(controls_hint(&job.state)),
                ),
        )
        .child(summary_line(job, progress, small_fg))
        .when_some(overall, |this, (overall, percent)| {
            this.child(
                div()
                    .flex()
                    .flex_none()
                    .w_full()
                    .h(px(CURRENT_FILE_LINE_HEIGHT))
                    .items_center()
                    .gap_1()
                    .child(div().flex_1().min_w_0().map(|this| match on_disk_fraction {
                        Some(disk) => this.child(two_tone_bar(id, overall, disk, tokens)),
                        None => this.child(progress_bar(overall, tokens)),
                    }))
                    .child(
                        div()
                            .debug_selector(move || format!("operation-manager-percent-{id}"))
                            .flex_none()
                            .w(px(PERCENT_LABEL_WIDTH))
                            .text_right()
                            .text_size(px(11.))
                            .text_color(small_fg)
                            .child(percent),
                    ),
            )
        })
        .when_some(current_line, |this, line| {
            let stripes = line.stripes;
            let fill = line.fraction;
            this.child(
                div()
                    .flex()
                    .flex_none()
                    .w_full()
                    .min_w_0()
                    .h(px(CURRENT_FILE_LINE_HEIGHT))
                    .gap_1()
                    .text_size(px(11.))
                    .text_color(small_fg)
                    .child(
                        div()
                            .debug_selector(move || format!("operation-manager-file-{id}"))
                            .min_w_0()
                            .truncate()
                            .child(line.label),
                    )
                    .child(
                        div()
                            .debug_selector(move || format!("operation-manager-figures-{id}"))
                            .flex_none()
                            .whitespace_nowrap()
                            .child(line.figures),
                    ),
            )
            .map(|this| match stripes {
                Some(offset) => this.child(striped_bar(id, offset, tokens)),
                None => this.child(progress_bar(fill, tokens)),
            })
        })
}

/// The row's summary line ([`progress_line`]). A live job's is one line
/// (never wrapped) in two parts, like the current-file line: the counts
/// shrink (elided at the end), the stage after them never does.
fn summary_line(
    job: &Job,
    progress: Option<ProgressSnapshot>,
    small_fg: gpui::Hsla,
) -> impl IntoElement {
    let id = job.id.0;
    let line = div().text_size(px(11.)).text_color(small_fg);
    let live = matches!(
        job.state,
        JobState::Running { .. } | JobState::Paused { .. }
    );
    match progress.filter(|_| live) {
        Some(sample) => {
            let (head, tail) = live_progress_parts(LineTotals::of(job), &sample);
            line.flex()
                .flex_none()
                .w_full()
                .min_w_0()
                .gap_1()
                .child(duet_widgets::compat::cut_with_ellipsis(div().min_w_0()).child(head))
                .child(
                    div()
                        .debug_selector(move || format!("operation-manager-stage-{id}"))
                        .flex_none()
                        .whitespace_nowrap()
                        .child(format!("\u{2022} {tail}")),
                )
        }
        None => line.child(progress_line(job, progress)),
    }
}

/// The current-file line's fixed height: one 11 px line of text.
const CURRENT_FILE_LINE_HEIGHT: f32 = 16.;

#[cfg(test)]
mod tests {
    use duet_ops::{Plan, PlanOptions, PlanTotals, SkipEntry, StepFailure};
    use duet_types::{ErrorKind, VPath};

    use super::*;

    fn plan_with_totals(files: u64, bytes: u64) -> Plan {
        let mut plan = Plan::new(Vec::new(), PlanOptions::default());
        plan.totals = PlanTotals {
            dirs: 0,
            files,
            bytes,
            hardlinks_preserved: 0,
        };
        plan
    }

    fn job(id: u64, kind: JobKind, state: JobState) -> Job {
        Job {
            id: JobId(id),
            kind,
            plan: Arc::new(plan_with_totals(10, 1024)),
            state,
            priority: 0,
        }
    }

    fn running(step: u32) -> JobState {
        JobState::Running { current_step: step }
    }

    fn completed() -> JobState {
        JobState::Terminal {
            outcome: JobOutcome::Completed,
            report: duet_ops::JobReport::default(),
        }
    }

    fn snapshot(
        files_done: u64,
        bytes_done: u64,
        throughput: u64,
        eta: Option<u64>,
    ) -> ProgressSnapshot {
        ProgressSnapshot {
            files_done,
            bytes_done,
            throughput_bytes_per_sec: throughput,
            eta_secs: eta,
            ..ProgressSnapshot::default()
        }
    }

    // -- sorted_jobs -------------------------------------------------------

    #[test]
    fn sorted_jobs_puts_active_jobs_before_terminal_ones() {
        let jobs = vec![
            job(1, JobKind::Copy, completed()),
            job(2, JobKind::Move, running(0)),
        ];
        let sorted = sorted_jobs(jobs);
        assert_eq!(sorted[0].id, JobId(2), "the active job must sort first");
        assert_eq!(sorted[1].id, JobId(1));
    }

    #[test]
    fn sorted_jobs_orders_same_group_by_most_recently_enqueued_first() {
        let jobs = vec![
            job(1, JobKind::Copy, running(0)),
            job(3, JobKind::Copy, running(0)),
            job(2, JobKind::Copy, running(0)),
        ];
        let sorted = sorted_jobs(jobs);
        let ids: Vec<u64> = sorted.iter().map(|j| j.id.0).collect();
        assert_eq!(ids, vec![3, 2, 1]);
    }

    fn queued(id: u64, priority: i32) -> Job {
        Job {
            priority,
            ..job(id, JobKind::Copy, JobState::Queued)
        }
    }

    fn ids(jobs: &[Job]) -> Vec<u64> {
        jobs.iter().map(|j| j.id.0).collect()
    }

    /// `QueueManager::snapshot` returns waiting jobs in start order; the
    /// manager keeps that order (whatever the ids) and only groups.
    #[test]
    fn sorted_jobs_keeps_waiting_jobs_in_the_order_the_queue_gave_them() {
        let jobs = vec![
            queued(6, -1),
            queued(3, 0),
            job(1, JobKind::Copy, completed()),
            queued(5, 0),
            job(4, JobKind::Copy, running(0)),
            queued(2, 10),
        ];
        assert_eq!(ids(&sorted_jobs(jobs)), vec![4, 6, 3, 5, 2, 1]);
    }

    // -- tray_summary --------------------------------------------------------

    #[test]
    fn tray_summary_is_none_when_no_job_is_active() {
        let jobs = vec![job(1, JobKind::Copy, completed())];
        assert_eq!(
            tray_summary(&jobs, &std::collections::HashMap::new(), true),
            None
        );
    }

    #[test]
    fn tray_summary_is_none_for_an_empty_queue() {
        assert_eq!(
            tray_summary(&[], &std::collections::HashMap::new(), true),
            None
        );
    }

    #[test]
    fn tray_summary_shows_the_count_alone_before_any_progress_sample_lands() {
        let jobs = vec![job(1, JobKind::Copy, running(0))];
        let text = tray_summary(&jobs, &std::collections::HashMap::new(), true).unwrap();
        assert_eq!(text, "1 operation");
    }

    #[test]
    fn tray_summary_aggregates_throughput_and_takes_the_largest_eta() {
        let jobs = vec![
            job(1, JobKind::Copy, running(0)),
            job(2, JobKind::Move, running(0)),
        ];
        let mut progress = std::collections::HashMap::new();
        progress.insert(JobId(1), snapshot(1, 1024, 1024, Some(10)));
        progress.insert(JobId(2), snapshot(1, 1024, 2048, Some(90)));
        let text = tray_summary(&jobs, &progress, true).unwrap();
        assert!(text.starts_with("2 operations"));
        assert!(text.contains("3.0 KB/s"), "text was: {text}");
        assert!(text.contains("ETA 1:30"), "text was: {text}");
        let narrow = tray_summary(&jobs, &progress, false).unwrap();
        assert_eq!(narrow, "2 operations \u{b7} ETA 1:30");
    }

    #[test]
    fn tray_summary_pluralizes_correctly_for_exactly_one_operation() {
        let jobs = vec![job(1, JobKind::Copy, JobState::Queued)];
        let text = tray_summary(&jobs, &std::collections::HashMap::new(), true).unwrap();
        assert_eq!(text, "1 operation");
    }

    // -- describe_kind / describe_state / controls_hint ---------------------

    #[test]
    fn describe_kind_covers_delete_permanent_and_trash_distinctly() {
        assert_eq!(
            describe_kind(JobKind::Delete { permanent: true }),
            "Delete (permanent)"
        );
        assert_eq!(
            describe_kind(JobKind::Delete { permanent: false }),
            "Delete (trash)"
        );
    }

    #[test]
    fn controls_hint_offers_only_whats_valid_for_the_state() {
        assert_eq!(controls_hint(&running(0)), "P pause \u{2022} C cancel");
        assert_eq!(
            controls_hint(&JobState::Paused { current_step: 0 }),
            "R resume \u{2022} C cancel"
        );
        assert_eq!(
            controls_hint(&JobState::Queued),
            "Ctrl+Up/Down move \u{2022} C cancel"
        );
        assert_eq!(controls_hint(&completed()), "");
    }

    /// A report with nothing but files to check is opened, and they are counted.
    #[test]
    fn files_to_check_are_counted_and_offer_the_report() {
        let at = VPath::local(duet_types::UnixPathBuf::new("/m/a").unwrap());
        let entry = duet_ops::InQuestion {
            step_index: 0,
            path: at,
            source: None,
            reason: 0,
        };
        let report = duet_ops::JobReport {
            files_completed: 2,
            in_question: vec![entry.clone(), entry],
            in_question_reasons: vec!["why".to_string()],
            ..duet_ops::JobReport::default()
        };
        for (outcome, line) in [
            (JobOutcome::Completed, "2 file(s), 0 B, 2 to check."),
            (JobOutcome::Cancelled, "Cancelled, 2 to check."),
        ] {
            let state = JobState::Terminal {
                outcome,
                report: report.clone(),
            };
            assert_eq!(controls_hint(&state), "Enter report");
            assert_eq!(progress_line(&job(1, JobKind::Copy, state), None), line);
        }
    }

    // -- progress_line -------------------------------------------------------

    #[test]
    fn progress_line_reports_no_data_yet_before_the_first_sample() {
        let j = job(1, JobKind::Copy, running(0));
        assert_eq!(progress_line(&j, None), "No progress data yet.");
    }

    #[test]
    fn progress_line_formats_a_live_sample() {
        let j = job(1, JobKind::Copy, running(0));
        let line = progress_line(&j, Some(snapshot(3, 512, 256, Some(5))));
        assert!(line.starts_with("3/10 files"), "line was: {line}");
        assert!(line.contains("ETA 0:05"), "line was: {line}");
    }

    /// The four shapes of the live line, on the G3 test-day job (17
    /// files, 2.1 GB).
    #[test]
    fn progress_line_copying_waiting_stalled_and_finishing() {
        // `write_byte_count` counts in 1024s.
        const TOTAL: u64 = 2_254_857_830; // 2.1 "GB"
        const HALF: u64 = 1_288_490_189; // 1.2 "GB"
        let sample = |files_done, files_copied, bytes_done| ProgressSnapshot {
            files_done,
            files_copied,
            bytes_done,
            throughput_bytes_per_sec: 98 * 1024 * 1024,
            eta_secs: Some(21),
            ..ProgressSnapshot::default()
        };
        let totals = LineTotals {
            files: 17,
            bytes: TOTAL,
        };
        let copying = live_progress_line(totals, &sample(3, 3, HALF));
        assert_eq!(
            copying,
            "3/17 files \u{2022} 1.2 GB of 2.1 GB \u{2022} 98.0 MB/s \u{2022} ETA 0:21"
        );

        // Batched copies waiting for the disk while others copy: still
        // counted once, as completed -- no "2 on disk" (UX review).
        assert_eq!(
            live_progress_line(
                totals,
                &ProgressSnapshot {
                    files_awaiting_sync: 3,
                    ..sample(2, 5, HALF)
                }
            ),
            "2/17 files \u{2022} 1.2 GB of 2.1 GB \u{2022} 98.0 MB/s \u{2022} ETA 0:21"
        );

        let quiet = live_progress_line(
            totals,
            &ProgressSnapshot {
                stalled_ms: Some(12_300),
                throughput_bytes_per_sec: 0,
                ..sample(3, 3, HALF)
            },
        );
        assert_eq!(
            quiet,
            "3/17 files \u{2022} 1.2 GB of 2.1 GB \u{2022} \u{2014} \u{2022} no progress for 12 s"
        );
        assert!(!quiet.contains("ETA"), "the ETA is hidden: {quiet}");

        let finishing = live_progress_line(
            totals,
            &ProgressSnapshot {
                finishing_ms: Some(12_400),
                eta_secs: None,
                throughput_bytes_per_sec: 0,
                files_awaiting_sync: 17,
                ..sample(0, 17, TOTAL)
            },
        );
        assert_eq!(
            finishing,
            "17/17 copied \u{2022} Saving to disk\u{2026} \u{2022} 0:12 elapsed"
        );
        // Only metadata steps left (nothing waits for the disk).
        assert_eq!(
            live_progress_line(
                totals,
                &ProgressSnapshot {
                    finishing_ms: Some(3_000),
                    eta_secs: None,
                    ..sample(17, 17, TOTAL)
                }
            ),
            "17/17 copied \u{2022} Finishing\u{2026} \u{2022} 0:03 elapsed"
        );
    }

    /// No speed to show is "—", never "0 B/s"; nothing reported yet is
    /// "waiting…"; a sample from a sender without the new fields reads as
    /// the plain copying line; a one-file job says "file".
    #[test]
    fn progress_line_without_a_speed_waiting_and_plurals() {
        let totals = LineTotals {
            files: 10,
            bytes: 1024,
        };
        assert_eq!(
            live_progress_line(totals, &snapshot(3, 512, 0, None)),
            "3/10 files \u{2022} 512 B of 1.0 KB \u{2022} \u{2014} \u{2022} ETA --"
        );
        assert_eq!(
            live_progress_line(totals, &snapshot(0, 0, 0, None)),
            "0/10 files \u{2022} 0 B of 1.0 KB \u{2022} waiting\u{2026}"
        );
        let one = LineTotals {
            files: 1,
            bytes: 1024,
        };
        assert_eq!(
            live_progress_line(one, &snapshot(0, 512, 2048, Some(3))),
            "0/1 file \u{2022} 512 B of 1.0 KB \u{2022} 2.0 KB/s \u{2022} ETA 0:03"
        );
        assert_eq!(
            live_progress_line(
                one,
                &ProgressSnapshot {
                    stalled_ms: Some(65_000),
                    ..snapshot(0, 512, 0, Some(3))
                }
            ),
            "0/1 file \u{2022} 512 B of 1.0 KB \u{2022} \u{2014} \u{2022} no progress for 1:05"
        );
    }

    /// The two-count form kept for option B.
    #[test]
    fn the_two_count_form_is_kept_for_option_b() {
        assert_eq!(
            copied_and_on_disk(5, 2, 17),
            "5/17 copied \u{2022} 2 files on disk"
        );
        assert_eq!(
            copied_and_on_disk(5, 1, 17),
            "5/17 copied \u{2022} 1 file on disk"
        );
    }

    /// Option B's finishing line: on-disk bytes with the flush's speed and
    /// time left; both counts once some files are confirmed; "confirming…"
    /// once everything is written back; option A's line without a figure.
    #[test]
    fn progress_line_while_finishing_with_bytes_on_disk() {
        const TOTAL: u64 = 2_254_857_830; // 2.1 "GB"
        const WRITTEN: u64 = 1_503_238_554; // 1.4 "GB"
        let totals = LineTotals {
            files: 17,
            bytes: TOTAL,
        };
        let finishing = ProgressSnapshot {
            files_copied: 17,
            bytes_done: TOTAL,
            files_awaiting_sync: 17,
            finishing_ms: Some(12_000),
            throughput_bytes_per_sec: 98 * 1024 * 1024,
            eta_secs: Some(7),
            bytes_on_disk: Some(WRITTEN),
            ..ProgressSnapshot::default()
        };
        assert_eq!(
            live_progress_line(totals, &finishing),
            "17/17 copied \u{2022} 1.4 GB of 2.1 GB written \u{2022} 98.0 MB/s \u{2022} 0:07 left"
        );
        assert_eq!(
            live_progress_line(
                totals,
                &ProgressSnapshot {
                    files_done: 5,
                    ..finishing
                }
            ),
            "17/17 copied \u{2022} 5 files on disk \u{2022} 1.4 GB of 2.1 GB written \u{2022} \
             98.0 MB/s \u{2022} 0:07 left"
        );
        assert_eq!(
            live_progress_line(
                totals,
                &ProgressSnapshot {
                    bytes_on_disk: Some(TOTAL),
                    eta_secs: None,
                    throughput_bytes_per_sec: 0,
                    ..finishing
                }
            ),
            "17/17 copied \u{2022} Confirming\u{2026} \u{2022} 0:12 elapsed"
        );
        assert_eq!(
            live_progress_line(
                totals,
                &ProgressSnapshot {
                    bytes_on_disk: None,
                    ..finishing
                }
            ),
            "17/17 copied \u{2022} Saving to disk\u{2026} \u{2022} 0:12 elapsed"
        );
    }

    #[test]
    fn tray_summary_says_a_job_is_finishing() {
        let jobs = vec![job(1, JobKind::Copy, running(0))];
        let mut progress = std::collections::HashMap::new();
        progress.insert(
            JobId(1),
            ProgressSnapshot {
                finishing_ms: Some(3_000),
                ..snapshot(0, 1024, 0, None)
            },
        );
        let text = tray_summary(&jobs, &progress, true).unwrap();
        assert_eq!(text, "1 operation \u{b7} finishing");
    }

    // -- current_file_line -----------------------------------------------------

    fn local(path: &str) -> VPath {
        VPath::local(duet_types::UnixPathBuf::new(path).unwrap())
    }

    /// A copy job whose step 1 copies `/src/{name}` and whose step 2
    /// verifies it.
    fn copy_job_named(id: u64, name: &str, state: JobState) -> Job {
        let mut plan = plan_with_totals(10, 1024);
        plan.steps = vec![
            Step::CreateDir {
                dest: local("/dst"),
                mode: None,
            },
            Step::CopyFile {
                source: local(&format!("/src/{name}")),
                dest: local(&format!("/dst/{name}")),
                size: 4 * 1024 * 1024,
                conflict: None,
            },
            Step::Verify {
                source: local(&format!("/src/{name}")),
                dest: local(&format!("/dst/{name}")),
                algorithm: duet_ops::VerifyAlgorithm::Blake3,
                depends_on: Some(1),
            },
        ];
        Job {
            id: JobId(id),
            plan: Arc::new(plan),
            ..job(id, JobKind::Copy, state)
        }
    }

    fn copy_job(state: JobState) -> Job {
        copy_job_named(1, "report.pdf", state)
    }

    fn current(step: u32, done: u64, total: u64, in_flight: u32) -> ProgressSnapshot {
        ProgressSnapshot {
            current_file_step: Some(step),
            current_file_bytes_done: done,
            current_file_bytes_total: total,
            files_in_flight: in_flight,
            ..snapshot(0, done, 0, None)
        }
    }

    fn line(job: &Job, sample: Option<ProgressSnapshot>) -> CurrentFileLine {
        line_with(job, sample, Motion::Still)
    }

    fn line_with(job: &Job, sample: Option<ProgressSnapshot>, motion: Motion) -> CurrentFileLine {
        current_file_line(job, sample, motion).expect("a live job always has a line")
    }

    #[test]
    fn current_file_line_names_the_file_and_its_progress() {
        let j = copy_job(running(1));
        let l = line(&j, Some(current(1, 1024 * 1024, 4 * 1024 * 1024, 1)));
        assert_eq!(l.label, "Copying \u{2068}report.pdf\u{2069}");
        assert_eq!(l.figures, "1.0 MB of 4.0 MB (25%)");
        assert_eq!(l.fraction, 0.25);
    }

    #[test]
    fn a_verify_step_reads_as_verifying() {
        let j = copy_job(running(2));
        let l = line(&j, Some(current(2, 0, 10, 1)));
        assert_eq!(l.label, "Verifying \u{2068}report.pdf\u{2069}");
    }

    #[test]
    fn current_file_line_counts_the_other_copies_in_flight() {
        let j = copy_job(running(1));
        let l = line(&j, Some(current(1, 0, 4 * 1024 * 1024, 3)));
        assert!(
            l.figures.ends_with(" \u{2022} +2 copying alongside"),
            "{l:?}"
        );
    }

    #[test]
    fn current_file_line_reports_files_waiting_for_their_flush() {
        let j = copy_job(running(1));
        for (count, sentence) in [
            (1, "Writing 1 file to disk\u{2026}"),
            (5, "Writing 5 files to disk\u{2026}"),
        ] {
            let syncing_only = ProgressSnapshot {
                files_awaiting_sync: count,
                ..snapshot(0, 0, 0, None)
            };
            let l = line(&j, Some(syncing_only));
            assert_eq!((l.label.as_str(), l.figures.as_str()), ("", sentence));
            assert_eq!(l.fraction, 0.0);
        }
        let both = ProgressSnapshot {
            files_awaiting_sync: 1,
            ..current(1, 10, 100, 1)
        };
        let l = line(&j, Some(both));
        assert!(l.figures.ends_with(" \u{2022} writing 1 to disk"), "{l:?}");
    }

    /// No current file while the job finishes: an indeterminate bar, its
    /// stripes still by default (`appearance.reduce_motion`) and, with
    /// motion allowed, moving with `finishing_ms` (one step per 100 ms
    /// sample, wrapping each period). The stage is said once, in the
    /// summary: no "Writing N files to disk…" figures beside it. Copies
    /// waiting for the disk while the job is not finishing: no stripes. A
    /// current file: its own bar.
    #[test]
    fn the_bar_is_striped_while_finishing_and_still_by_default() {
        let j = copy_job(running(1));
        let finishing = |ms| ProgressSnapshot {
            finishing_ms: Some(ms),
            files_awaiting_sync: 2,
            ..snapshot(0, 0, 0, None)
        };
        let offsets = |motion| -> Vec<Option<f32>> {
            [0, 100, 200, 300, 400, 450]
                .into_iter()
                .map(|ms| line_with(&j, Some(finishing(ms)), motion).stripes)
                .collect()
        };
        assert_eq!(offsets(Motion::Still), vec![Some(0.); 6]);
        assert_eq!(
            offsets(Motion::Moving),
            vec![Some(0.), Some(4.), Some(8.), Some(12.), Some(0.), Some(0.)]
        );
        assert_eq!(line(&j, Some(finishing(1_000))).figures, "");
        let waiting = ProgressSnapshot {
            files_awaiting_sync: 2,
            ..snapshot(0, 0, 0, None)
        };
        assert_eq!(line(&j, Some(waiting)).stripes, None);
        assert_eq!(line(&j, Some(snapshot(0, 0, 0, None))).stripes, None);
        assert_eq!(
            line(
                &j,
                Some(ProgressSnapshot {
                    finishing_ms: Some(300),
                    ..current(1, 10, 100, 1)
                })
            )
            .stripes,
            None,
            "a current file keeps its own bar"
        );
    }

    #[test]
    fn a_live_job_always_has_a_line_and_a_finished_one_never() {
        // Paused, between steps, nothing syncing: an empty line, still drawn.
        let j = copy_job(JobState::Paused { current_step: 1 });
        assert_eq!(
            current_file_line(&j, Some(snapshot(0, 0, 0, None)), Motion::Still),
            Some(CurrentFileLine::default())
        );
        // No sample yet.
        assert_eq!(
            current_file_line(&j, None, Motion::Still),
            Some(CurrentFileLine::default())
        );
        // A finished job never shows one, whatever the last sample said.
        let done = copy_job(completed());
        assert_eq!(
            current_file_line(&done, Some(current(1, 1, 2, 1)), Motion::Still),
            None
        );
    }

    #[test]
    fn current_file_line_falls_back_when_the_step_takes_no_slot() {
        let j = copy_job(running(0));
        assert_eq!(
            line(&j, Some(current(0, 0, 10, 1))).label,
            "Copying current file"
        );
        assert_eq!(
            line(&j, Some(current(99, 0, 10, 1))).label,
            "Copying current file"
        );
    }

    #[test]
    fn an_empty_file_is_complete_not_empty() {
        let j = copy_job(running(1));
        let l = line(&j, Some(current(1, 0, 0, 1)));
        assert_eq!(l.figures, "0 B of 0 B (100%)");
        assert_eq!(l.fraction, 1.0);
    }

    #[test]
    fn bar_fractions_are_clamped_and_never_divide_by_zero() {
        assert_eq!(fraction(0, 0), 1.0);
        assert_eq!(fraction(5, 10), 0.5);
        assert_eq!(fraction(20, 10), 1.0);
        assert_eq!(percent(1, 3), 33);
        assert_eq!(percent(u64::MAX, u64::MAX), 100);
        // A plan with no bytes (empty files) moves the bar by files.
        let mut plan = plan_with_totals(10, 0);
        plan.steps.clear();
        let j = Job {
            plan: Arc::new(plan),
            ..job(1, JobKind::Copy, running(0))
        };
        assert_eq!(overall_fraction(&j, Some(&snapshot(5, 0, 0, None))), 0.5);
        assert_eq!(overall_fraction(&j, None), 0.0);
    }

    // -- file names in running text -------------------------------------------

    fn shown_name(name: &str, budget: usize) -> String {
        let mut out = String::new();
        push_isolated_name(&mut out, name, budget);
        out
    }

    #[test]
    fn a_long_name_is_elided_in_the_middle_and_keeps_its_extension() {
        let name = "a_very_long_holiday_video_from_the_summer_of_2026_final_cut.mkv";
        let shown = shown_name(name, 24);
        let inner = shown
            .trim_start_matches('\u{2068}')
            .trim_end_matches('\u{2069}');
        assert_eq!(inner.chars().count(), 24, "{shown}");
        assert!(inner.starts_with("a_very_long"), "{shown}");
        assert!(inner.contains('\u{2026}'), "{shown}");
        assert!(inner.ends_with("cut.mkv"), "{shown}");
        // A name within the budget is left alone.
        assert_eq!(shown_name("short.txt", 24), "\u{2068}short.txt\u{2069}");
    }

    #[test]
    fn a_name_is_isolated_and_cannot_carry_controls_or_overrides() {
        // An RLO, an LRI/PDI pair, a newline and a tab in the name: all
        // removed; the name sits inside one FSI ... PDI pair.
        let shown = shown_name("evil\u{202E}fdp.exe\u{2066}x\u{2069}\n\t.txt", 40);
        assert_eq!(shown, "\u{2068}evilfdp.exex.txt\u{2069}");
        assert_eq!(shown.matches('\u{2068}').count(), 1);
        assert_eq!(shown.matches('\u{2069}').count(), 1);
        // A right-to-left name is kept as is, isolated.
        assert_eq!(
            shown_name("\u{05E9}\u{05DC}\u{05D5}\u{05DD}.txt", 40),
            "\u{2068}\u{05E9}\u{05DC}\u{05D5}\u{05DD}.txt\u{2069}"
        );
    }

    // -- row layout -------------------------------------------------------------

    /// A window holding job rows at a fixed width, for measuring them.
    struct Rows {
        width: f32,
        rows: Vec<(Job, Option<ProgressSnapshot>, bool)>,
    }

    impl Render for Rows {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let tokens = TokenPalette::built_in(duet_widgets::theme::ThemeMode::Dark);
            div()
                .w(px(self.width))
                .flex()
                .flex_col()
                .children(self.rows.iter().map(|(job, sample, selected)| {
                    render_job_row(job, *sample, *selected, Motion::Still, &tokens)
                }))
        }
    }

    fn draw_rows(
        cx: &mut gpui::TestAppContext,
        width: f32,
        rows: Vec<(Job, Option<ProgressSnapshot>, bool)>,
    ) -> &mut gpui::VisualTestContext {
        let (_view, vcx) = cx.add_window_view(|_, _| Rows { width, rows });
        let _ = vcx.update(|window, cx| window.draw(cx));
        vcx
    }

    /// A name far longer than the row gives way; the figures after it are
    /// drawn whole and inside the row.
    #[gpui::test]
    fn a_long_name_never_pushes_the_figures_out_of_the_row(cx: &mut gpui::TestAppContext) {
        let long = "x".repeat(400) + ".iso";
        let sample = current(1, 1024 * 1024, 4 * 1024 * 1024, 3);
        let vcx = draw_rows(
            cx,
            360.,
            vec![
                (copy_job_named(1, "a.iso", running(1)), Some(sample), false),
                (copy_job_named(2, &long, running(1)), Some(sample), false),
            ],
        );
        let short_figures = vcx.debug_bounds("operation-manager-figures-1").unwrap();
        let long_figures = vcx.debug_bounds("operation-manager-figures-2").unwrap();
        let long_row = vcx.debug_bounds("operation-manager-row-2").unwrap();
        let long_name = vcx.debug_bounds("operation-manager-file-2").unwrap();
        assert_eq!(
            long_figures.size.width, short_figures.size.width,
            "the figures were squeezed"
        );
        assert!(
            long_figures.right() <= long_row.right(),
            "figures {long_figures:?} outside the row {long_row:?}"
        );
        assert!(long_name.right() <= long_figures.left(), "{long_name:?}");
    }

    /// A live row is as tall with no sample, with no current file, with
    /// one, and with one waiting for the disk; selected or not.
    #[gpui::test]
    fn a_live_row_keeps_its_height_whatever_the_sample_says(cx: &mut gpui::TestAppContext) {
        let samples = [
            None,
            Some(snapshot(0, 0, 0, None)),
            Some(current(1, 10, 100, 2)),
            Some(ProgressSnapshot {
                files_awaiting_sync: 3,
                ..snapshot(1, 10, 0, None)
            }),
            Some(ProgressSnapshot {
                files_awaiting_sync: 3,
                files_copied: 3,
                finishing_ms: Some(1_700),
                ..snapshot(0, 10, 0, None)
            }),
        ];
        // Each case in its own window, so every row starts at the same y
        // and pixel snapping cannot tell them apart.
        let mut heights = Vec::new();
        for sample in samples {
            for selected in [false, true] {
                let vcx = draw_rows(
                    cx,
                    480.,
                    vec![(copy_job_named(1, "f.bin", running(1)), sample, selected)],
                );
                let row = vcx.debug_bounds("operation-manager-row-1").unwrap();
                heights.push(row.size.height);
            }
        }
        assert!(
            heights.windows(2).all(|pair| pair[0] == pair[1]),
            "row heights differ: {heights:?}"
        );
    }

    /// The finishing row as drawn: the indeterminate bar takes the current
    /// file's bar's place, inside the row and as wide as the job's bar,
    /// and the summary says it is finishing, not "ETA 0:00".
    #[gpui::test]
    fn a_finishing_row_draws_an_indeterminate_bar(cx: &mut gpui::TestAppContext) {
        let job = copy_job_named(1, "f.bin", running(1));
        let sample = ProgressSnapshot {
            files_awaiting_sync: 1,
            files_copied: 1,
            finishing_ms: Some(12_000),
            ..snapshot(0, 1024, 0, None)
        };
        let text = progress_line(&job, Some(sample));
        assert!(
            text.ends_with("Saving to disk\u{2026} \u{2022} 0:12 elapsed"),
            "{text}"
        );
        assert!(!text.contains("ETA"), "{text}");
        assert!(!text.contains("on disk"), "{text}");
        let vcx = draw_rows(cx, 480., vec![(job, Some(sample), false)]);
        let row = vcx.debug_bounds("operation-manager-row-1").unwrap();
        let stripes = vcx
            .debug_bounds("operation-manager-stripes-1")
            .expect("no indeterminate bar drawn");
        assert!(
            stripes.left() >= row.left() && stripes.right() <= row.right(),
            "stripes {stripes:?} outside the row {row:?}"
        );
        assert!(stripes.size.width > px(400.), "{stripes:?}");
        assert_eq!(stripes.size.height, px(PROGRESS_BAR_HEIGHT));
        // "Saving to disk… • 0:12 elapsed" is drawn whole.
        let stage = vcx.debug_bounds("operation-manager-stage-1").unwrap();
        assert!(
            stage.right() <= row.right() && stage.left() > row.left(),
            "stage {stage:?} outside the row {row:?}"
        );
        // The job's percentage beside its bar, inside the row.
        let percent = vcx.debug_bounds("operation-manager-percent-1").unwrap();
        assert!(percent.right() <= row.right(), "{percent:?}");
    }

    /// Option B as drawn: while finishing with an on-disk figure the job's
    /// bar is two-toned -- its on-disk part as wide as that share of the
    /// bar -- no stripes are drawn, and the stage "on disk … • … left" is
    /// drawn whole inside the row.
    #[gpui::test]
    fn a_finishing_row_with_bytes_on_disk_draws_a_two_tone_bar(cx: &mut gpui::TestAppContext) {
        let job = job(1, JobKind::Copy, running(0)); // 10 files, 1 KB
        let sample = ProgressSnapshot {
            files_awaiting_sync: 10,
            files_copied: 10,
            finishing_ms: Some(3_000),
            throughput_bytes_per_sec: 256,
            eta_secs: Some(3),
            bytes_on_disk: Some(256),
            ..snapshot(0, 1024, 0, None)
        };
        let text = progress_line(&job, Some(sample));
        assert_eq!(
            text,
            "10/10 copied \u{2022} 256 B of 1.0 KB written \u{2022} 256 B/s \u{2022} 0:03 left"
        );
        // The percentage is the share written, not the 100% handed over.
        assert_eq!(overall_percent_text(&job, Some(&sample)), "25%");
        let vcx = draw_rows(cx, 480., vec![(job, Some(sample), false)]);
        let row = vcx.debug_bounds("operation-manager-row-1").unwrap();
        assert!(
            vcx.debug_bounds("operation-manager-stripes-1").is_none(),
            "the bar shows real progress: no stripes"
        );
        let bar = vcx
            .debug_bounds("operation-manager-on-disk-bar-1")
            .expect("a two-tone bar");
        let fill = vcx
            .debug_bounds("operation-manager-on-disk-fill-1")
            .expect("its on-disk part");
        let share = fill.size.width / bar.size.width;
        assert!(
            (0.2..0.3).contains(&share),
            "on-disk part {share} of the bar"
        );
        let stage = vcx.debug_bounds("operation-manager-stage-1").unwrap();
        assert!(
            stage.right() <= row.right(),
            "stage {stage:?} outside {row:?}"
        );
    }

    #[test]
    fn the_percentage_is_known_only_with_a_sample() {
        let j = job(1, JobKind::Copy, running(0)); // 10 files, 1 KB
        assert_eq!(overall_percent_text(&j, None), "");
        assert_eq!(
            overall_percent_text(&j, Some(&snapshot(1, 512, 0, None))),
            "50%"
        );
    }

    #[test]
    fn progress_line_summarizes_a_failed_terminal_job() {
        let report = duet_ops::JobReport {
            errors: vec![StepFailure {
                step_index: 0,
                path: Some(VPath::local(
                    duet_types::UnixPathBuf::new("/tmp/x").unwrap(),
                )),
                kind: ErrorKind::Permission,
                message: "denied".to_string(),
            }],
            ..Default::default()
        };
        let j = job(
            1,
            JobKind::Copy,
            JobState::Terminal {
                outcome: JobOutcome::Failed,
                report,
            },
        );
        assert_eq!(progress_line(&j, None), "Failed \u{2014} 1 error(s).");
    }

    #[test]
    fn progress_line_and_hint_tell_of_copies_open_to_fewer_people() {
        let report = duet_ops::JobReport {
            files_completed: 4,
            noted: vec![SkipEntry {
                step_index: 0,
                path: VPath::local(duet_types::UnixPathBuf::new("/tmp/y").unwrap()),
                reason: String::new(),
            }],
            ..Default::default()
        };
        let outcome = JobOutcome::Completed;
        let state = JobState::Terminal { outcome, report };
        assert_eq!(controls_hint(&state), "Enter report");
        let line = progress_line(&job(1, JobKind::Copy, state), None);
        assert!(line.ends_with(". 1 readable by fewer people."), "{line}");
    }

    #[test]
    fn progress_line_tells_what_a_cancelled_job_left_closed() {
        let failure = |message: String| StepFailure {
            step_index: 0,
            path: None,
            kind: ErrorKind::Fatal,
            message,
        };
        let closed = || failure(format!("{}why", duet_ops::PERMISSIONS_NOT_SET));
        for (errors, text) in [
            (vec![], "Cancelled."),
            (vec![failure("other".into())], "Cancelled."),
            (
                vec![closed(), closed()],
                "Cancelled. Only you may be able to read 2 items. Enter for the report.",
            ),
        ] {
            let report = duet_ops::JobReport {
                errors,
                ..Default::default()
            };
            let outcome = JobOutcome::Cancelled;
            let state = JobState::Terminal { outcome, report };
            assert_eq!(progress_line(&job(1, JobKind::Copy, state), None), text);
        }
    }

    #[test]
    fn progress_line_summarizes_a_completed_with_skips_terminal_job() {
        let report = duet_ops::JobReport {
            files_completed: 4,
            skipped: vec![SkipEntry {
                step_index: 0,
                path: VPath::local(duet_types::UnixPathBuf::new("/tmp/y").unwrap()),
                reason: "already exists".to_string(),
            }],
            ..Default::default()
        };
        let j = job(
            1,
            JobKind::Copy,
            JobState::Terminal {
                outcome: JobOutcome::CompletedWithSkips,
                report,
            },
        );
        assert_eq!(progress_line(&j, None), "4 file(s) completed, 1 skipped.");
    }

    // -- format_eta_secs -------------------------------------------------------

    #[test]
    fn format_eta_secs_formats_minutes_and_seconds() {
        assert_eq!(format_eta_secs(5), "0:05");
        assert_eq!(format_eta_secs(90), "1:30");
    }

    #[test]
    fn format_eta_secs_formats_hours_once_an_hour_is_reached() {
        assert_eq!(format_eta_secs(3661), "1:01:01");
    }
}
