// SPDX-License-Identifier: MIT
//! T-5.2.4's error/skip report (`docs/commands.md`'s
//! `ops.queue.show_errors` and `ops.queue.retry_failed`): the one
//! actionable list a finished job's [`duet_ops::JobReport`] becomes,
//! instead of the fifty modal dialogs this task's own AC exists to
//! prevent -- "a job with 50 permission errors ends with an actionable
//! list, not 50 dialogs."
//!
//! # What this module owns, and what it deliberately doesn't
//!
//! The *producing* half has been real and tested since T-5.1.3:
//! `duet_ops::JobReport` already carries every `StepFailure` and
//! `SkipEntry` a job accumulated, and `JobState::Terminal` makes carrying
//! one a type-level fact rather than a convention. The *re-planning* half
//! is `duet_ops::run_again` (T-5.2.4's `duet-ops` side). This
//! module is only the view on top: a read-only list, and one key that
//! re-enqueues the rebuilt plan.
//!
//! # Keybindings: this codebase's own defaults, not verified TC chords
//!
//! `docs/commands.md` catalogues both commands, but neither has a
//! keybinding anywhere in this repo -- `docs/keymap-tc.csv` (the TC
//! survey, and the only source of "known" bindings here) has no row for
//! either, and Total Commander's own transfer manager has no comparable
//! itemized report to have bound a chord for. So these are disclosed
//! defaults, the same pattern `crate::link_dialog`'s `Ctrl+Shift+S`/
//! `Ctrl+Shift+H` already establishes:
//!
//! - **Enter** (and **O**, for "open") on a row in the operation manager
//!   opens that job's report -- Enter because "view details on the
//!   selected row" is a near-universal list convention, and this crate's
//!   own `FileTable` already binds Enter to exactly that shape of "act on
//!   the cursor row." Declared in `crate::operation_manager` (the
//!   overlay the action fires *from*), not here.
//! - **R** re-runs the failed and skipped items, in this dialog's own
//!   `"JobReport"` key context -- so it never competes with the operation
//!   manager's own bare `R` (resume), which lives in the
//!   `"OperationManager"` context and is not in this dialog's dispatch
//!   path. **Enter** does the same, matching every other
//!   dialog in this crate where Enter means "do the thing" -- unless a
//!   reason says to check the drive first: then only `R` does.
//! - **C** copies the commands with which the reasons say to check a drive, as
//!   in `crate::recovery_dialog`: nothing else, since they are pasted into a
//!   terminal.
//! - **L** copies the whole list of files to check, which is shown only in part
//!   beyond a few hundred: each file on a line of its own, with its source, under
//!   what to do about it. Never together with the commands: a name can be
//!   anything, and the files are on a drive that failed.
//! - **PgUp** and **PgDn** scroll, as there.
//! - **Escape** closes, like every sibling overlay.
//!
//! All were confirmed unclaimed against every other
//! `KeyBinding::new` call site in this crate.
//!
//! # A snapshot, not a live handle
//!
//! [`JobReportDialogState`] takes the job's `kind`, `plan` (a shared
//! `Arc`), and `report` out of the `Job` at open time rather than holding a `JobId` and
//! re-reading `QueueManager::job` each render. That is safe here in a way
//! it would not be for an in-progress job: this dialog only ever opens on
//! a `JobState::Terminal` job, and a terminal state never changes again
//! (`QueueManager` has no transition out of `Terminal`). The snapshot buys
//! a render path that touches no lock and a re-run that cannot race
//! against the queue mutating the plan underneath it.
//!
//! # Overlay architecture
//!
//! Mirrors `crate::delete_dialog::DeleteDialogState`, not
//! `CopyMoveDialogState`: nothing here is user-typed, so this view owns
//! its own `FocusHandle` and `.track_focus`es its render root rather than
//! parking focus in a `duet_widgets::input::InputState` delegate. With no
//! `InputState` in the tree, Enter/Escape need plain `KeyBinding`s in this
//! dialog's own key context ([`bind_job_report_dialog_keys`]) rather than
//! the bubbled-action catching the `InputState`-holding dialogs rely on.
//!
//! The list itself is plain `div` rows inside an `.overflow_y_scroll()`
//! container, deliberately *not* a `duet_widgets::list::List`/
//! `ListDelegate`: this report has no per-row interaction at all -- no
//! selection, no navigation target, nothing to confirm on a row -- so the
//! `ListDelegate` machinery `crate::hotlist`/`crate::command_palette` use
//! for a genuinely interactive list would be pure complexity here. The
//! bounded-height, scrolling rows follow `crate::operation_manager`'s own
//! job-list container, the closest precedent in this crate for "a list of
//! rows inside an overlay card."
//!
//! # Disclosed judgment call: opening the report *replaces* the manager
//!
//! `Workspace::open_job_report_dialog` closes the operation manager as it
//! opens this dialog -- a "drill down, replacing the view" feel rather
//! than a stacked one. Either is defensible and this task's AC doesn't
//! specify; two concrete things decided it. First, every overlay in this
//! crate paints its own full-window `hsla(0, 0, 0, 0.5)` backdrop, so two
//! at once would darken the workspace to 75% -- a visible artifact, not a
//! neutral stack. Second, the operation manager's card carries
//! `.on_mouse_down_out`, which is a window-wide capture-phase check rather
//! than a bounds test: a click anywhere on *this* dialog would close the
//! manager underneath it anyway, leaving this dialog's saved
//! previous-focus handle pointing at an element that no longer exists --
//! exactly the "overlay still rendered but no longer the thing anything
//! is talking to" failure `workspace::command_palette_overlay`'s own doc
//! comment records from UAT. Closing the manager deliberately, up front,
//! makes that unrepresentable; Escape here restores focus to the panel
//! Ctrl+O was pressed in, and Ctrl+O reopens the list.
//!
//! Over the list of interrupted jobs it *is* stacked: the others there still want an
//! answer. That list's own check for a click outside asks whether anything lies over it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use duet_ops::{
    ConflictResolver, DriveCheck, IN_QUESTION_WHY, InQuestion, JobId, JobKind, JobReport, NotAgain,
    NotTaken, Plan, QueueManager, ResumeError, SkipEntry, StepFailure, can_run_again, run_again,
};
use duet_vfs::{FileSystem, LocalFs};
use duet_widgets::input::Escape;
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, ScrollHandle, StatefulInteractiveElement as _,
    Styled as _, WeakEntity, Window, actions, div, px,
};

use crate::dialog_job::{
    Handover, JobStart, NotPrepared, Planning, Plans, Prepared, hint_or_preparing, planning_cover,
    start_job,
};
use crate::operation_manager::describe_kind;
use crate::pause::Pause;
use crate::workspace::Workspace;

// This dialog's own two actions. See the module doc comment for why both
// chords are this codebase's own disclosed defaults rather than verified
// TC bindings, and why bare `R` here can never collide with the operation
// manager's own bare `R` (resume).
actions!(
    duet_job_report_dialog,
    [
        RerunFailedItems,
        RerunOnEnter,
        CopyCheckCommands,
        CopyFilesToCheck,
        ScrollReportUp,
        ScrollReportDown,
        CloseJobReport
    ]
);

/// Registers this dialog's own keybindings, scoped to `"JobReport"` (set
/// on [`JobReportDialogState::render`]'s own root `div`). Called once from
/// `workspace::run` (and from that module's own `with_workspace` test
/// harness), alongside every other `bind_*_keys` function.
pub(crate) fn bind_job_report_dialog_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("r", RerunFailedItems, Some("JobReport")),
        KeyBinding::new("enter", RerunOnEnter, Some("JobReport")),
        KeyBinding::new("c", CopyCheckCommands, Some("JobReport")),
        KeyBinding::new("l", CopyFilesToCheck, Some("JobReport")),
        KeyBinding::new("pageup", ScrollReportUp, Some("JobReport")),
        KeyBinding::new("pagedown", ScrollReportDown, Some("JobReport")),
        KeyBinding::new("escape", CloseJobReport, Some("JobReport")),
    ]);
}

/// T-5.2.4's error/skip report view. See the module doc comment for the
/// full architecture; `Workspace::open_job_report_dialog` is the only
/// constructor call site, and it has already established that the job is
/// terminal and that its report has something worth showing.
pub(crate) struct JobReportDialogState {
    /// The finished job.
    job: JobId,
    /// The finished job's own kind, so the re-run enqueues the same kind
    /// of job the user originally asked for (a retried copy is still a
    /// copy) and the title can name it.
    kind: JobKind,
    /// The finished job's whole plan -- the step list
    /// `duet_ops::run_again` clones the redo set out of. See the
    /// module doc comment on why this is a snapshot. Shared with the
    /// queue's `Job`, never copied.
    plan: Arc<Plan>,
    report: JobReport,
    /// Whether anything in it can be run again.
    can_rerun: bool,
    /// [`rows`] of it.
    rows: [Vec<Row>; 3],
    /// [`asks_for_a_check`] of it.
    to_check: bool,
    /// [`commands_of`] it, one on each line: what `C` copies.
    commands: String,
    /// What was copied last.
    copied: Option<Copied>,
    scroll: ScrollHandle,
    focus_handle: FocusHandle,
    /// The Enter that opened this can come twice, and the list of jobs may
    /// have had another one: neither runs the job again, nor is a `C` for it.
    pause: Pause,
    /// Whether the job is being prepared.
    planning: Planning,
    workspace: WeakEntity<Workspace>,
    tokio_handle: tokio::runtime::Handle,
    queue: Arc<QueueManager>,
    /// `duet_config::paths::duet_state_dir()`'s result, captured at open
    /// time -- `None` under the same rare XDG-resolution failure every
    /// sibling dialog already tolerates. [`Self::rerun`] refuses to
    /// enqueue (and the dialog says why) rather than guessing a
    /// location for the retry job's crash-safety journal.
    state_dir: Option<PathBuf>,
    /// The live, interactive resolver (T-5.2.3) -- passed to the retry
    /// job, deliberately, rather than `None`. A skipped step being retried
    /// very plausibly hits the identical conflict again, and the
    /// interactive resolver is exactly what lets the user make a different
    /// call this time instead of silently re-skipping through
    /// `PlanOptions::default_conflict`.
    conflict_resolver: Arc<dyn ConflictResolver>,
}

impl Plans for JobReportDialogState {
    fn planning(&mut self) -> &mut Planning {
        &mut self.planning
    }
}

impl JobReportDialogState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        job: JobId,
        kind: JobKind,
        plan: Arc<Plan>,
        report: JobReport,
        workspace: WeakEntity<Workspace>,
        tokio_handle: tokio::runtime::Handle,
        queue: Arc<QueueManager>,
        state_dir: Option<PathBuf>,
        conflict_resolver: Arc<dyn ConflictResolver>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        // Same as `DeleteDialogState::new`: every path that opens this
        // dialog ends with a live `Window`, so focus is taken immediately
        // rather than deferred to the next render.
        window.focus(&focus_handle);
        // (Nothing an interrupted delete left, nor a file to check, is done again.)
        let can_rerun = has_anything_to_run_again(&report)
            && !report.lists_what_is_left()
            && can_run_again(&plan, &report);
        Self {
            can_rerun,
            job,
            kind,
            plan,
            rows: rows(&report),
            to_check: asks_for_a_check(&report),
            commands: commands_of(&report).join("\n"),
            copied: None,
            scroll: ScrollHandle::new(),
            report,
            focus_handle,
            pause: Pause::begun(),
            planning: Planning::default(),
            workspace,
            tokio_handle,
            queue,
            state_dir,
            conflict_resolver,
        }
    }

    /// Test-only accessors -- same reasoning as `DeleteDialogState`'s own
    /// `#[cfg(test)]` block: `workspace.rs`'s end-to-end tests need to read
    /// this otherwise-private state without a public API surface
    /// production code would never use.
    #[cfg(test)]
    pub(crate) fn title_text(&self) -> String {
        report_title(self.kind, &self.report)
    }

    #[cfg(test)]
    pub(crate) fn error_lines(&self) -> Vec<String> {
        let [errors, _, _] = &self.rows;
        errors
            .iter()
            .map(|(at, why)| format!("{at} {why}"))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn skip_lines(&self) -> Vec<String> {
        let [_, skipped, _] = &self.rows;
        skipped
            .iter()
            .map(|(at, why)| format!("{at} {why}"))
            .collect()
    }

    /// How far down the list is, and how far that can be.
    #[cfg(test)]
    pub(crate) fn scrolled(&self) -> [gpui::Pixels; 2] {
        [-self.scroll.offset().y, self.scroll.max_offset().height]
    }

    #[cfg(test)]
    pub(crate) fn failure(&self) -> Option<&str> {
        self.planning.failure()
    }

    #[cfg(test)]
    pub(crate) fn kind(&self) -> JobKind {
        self.kind
    }

    /// Escape: close without re-running anything, mirroring
    /// `DeleteDialogState::cancel`.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.planning.end();
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_job_report_dialog(window, cx);
        });
    }

    /// Whether a key is one for this report ([`Pause`]).
    fn is_an_answer(&self, cx: &App) -> bool {
        self.pause.takes_a_press(cx)
    }

    /// `C`.
    fn copy_commands(&mut self, cx: &mut Context<Self>) {
        if self.is_an_answer(cx) && !self.commands.is_empty() {
            crate::clipboard::write_text(cx, self.commands.clone());
            self.copied = Some(Copied::Commands);
            cx.notify();
        }
    }

    /// `L`. The list is made only now: it can have a line for every file of a
    /// drive.
    fn copy_files_to_check(&mut self, cx: &mut Context<Self>) {
        if self.is_an_answer(cx) && !self.report.in_question.is_empty() {
            crate::clipboard::write_text(cx, to_check_list(&self.report));
            self.copied = Some(Copied::List);
            cx.notify();
        }
    }

    fn scroll_by_pages(&mut self, by: f32, cx: &mut Context<Self>) {
        crate::follow_cursor::scroll_by_pages(&self.scroll, by);
        cx.notify();
    }

    /// `R`/Enter: enqueues what is left of this job (`duet_ops::run_again`: its
    /// failed and skipped items, or, if it was left open, what its journal says)
    /// as a fresh job of the same kind, prepared off the UI thread.
    ///
    /// On success the dialog closes immediately without waiting for the
    /// retry job itself (this app's own "dialog closes, operation proceeds
    /// in background" convention); on failure it stays open and says why.
    fn rerun(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_for_it = self.is_an_answer(cx) && self.planning.takes_enter(cx);
        if !is_for_it || !self.can_rerun {
            return;
        }
        let Some(state_dir) = self.state_dir.clone() else {
            self.planning.refuse(crate::dialog_job::NO_STATE_DIR);
            cx.notify();
            return;
        };

        let (kind, plan, report) = (self.kind, Arc::clone(&self.plan), self.report.clone());
        let resolver = self.conflict_resolver.clone();
        let work = async move {
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            let again = run_again(&*fs, &plan, &report, &state_dir).await;
            let again = again.map_err(|why| NotPrepared::new(not_again(kind, &why)))?;
            Ok::<_, NotPrepared>(Prepared {
                kind,
                plan: again.plan,
                priority: 0,
                fs,
                state_dir,
                resolver: Some(resolver),
                goes_on_with: again.goes_on_with,
            })
        };
        let start = JobStart {
            tokio_handle: self.tokio_handle.clone(),
            queue: self.queue.clone(),
            workspace: self.workspace.clone(),
            handover: Handover::new().rerun_of(self.job),
        };
        let started = |workspace: &mut Workspace, _, cx: &mut Context<Workspace>| {
            workspace.close_job_report_dialog_deferred(cx)
        };
        start_job(self, start, work, started, window, cx);
    }
}

impl Focusable for JobReportDialogState {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Why nothing was run again.
fn not_again(kind: JobKind, why: &NotAgain) -> String {
    let later = match kind.deletes_for_good() {
        true => {
            "Nothing was re-run. Duet offers the list of what is left the next time it starts, and \
             deletes nothing more."
        }
        false => "Nothing was re-run. Duet offers to go on with this job the next time it starts.",
    };
    match why {
        NotAgain::NotTaken(NotTaken::Closed) => {
            "This job was already continued or discarded, so nothing was re-run.".to_string()
        }
        NotAgain::NotTaken(why) => format!("This job can't be continued now: {why}. {later}"),
        // (The next start can't do it either.)
        NotAgain::NotResumed(ResumeError::UnknownDrive { error, .. }) => {
            let at = error.path().map(crate::recovery_dialog::path_str);
            format!(
                "This job can't be continued: Duet can't tell whether {} is still on the same \
                 drive. Nothing was re-run. Choose the files again.",
                at.unwrap_or("its folder")
            )
        }
        NotAgain::NotResumed(why) => {
            let why = crate::plain_errors::in_plain_words(&why.to_string(), None);
            format!("This job can't be continued now: {why}. {later}")
        }
        NotAgain::NeverBegan => "This job never began: nothing was changed, and there is nothing \
                                 to continue. Close this and start it again."
            .to_string(),
        NotAgain::AllDone => {
            "Everything this job still had to do turned out to be done. Nothing was re-run."
                .to_string()
        }
        NotAgain::Cancelled => {
            "You had cancelled this job, and nothing in it failed that could be \
                                tried again. Nothing was re-run."
                .to_string()
        }
        NotAgain::Nothing => {
            "There is nothing in this job to run again. Nothing was re-run.".to_string()
        }
    }
}

/// Whether `report` has anything this view exists to show -- the same
/// condition `docs/commands.md` spells as the `job.has_errors` context
/// predicate for both `ops.queue.show_errors` and
/// `ops.queue.retry_failed`. Skips count: `docs/commands.md`'s own title
/// for the retry command is "re-run the failed/**skipped** items."
///
/// So do the files to check (`JobReport::in_question`): each was done, and has to
/// be looked at. So do copies that let in fewer people than their source
/// (`JobReport::noted`), and folders to look at (`JobReport::remarks`).
pub(crate) fn has_anything_to_report(report: &JobReport) -> bool {
    has_anything_to_run_again(report)
        || !report.in_question.is_empty()
        || !report.noted.is_empty()
        || !report.remarks.is_empty()
}

/// "3 readable by fewer people", if there are any (`JobReport::noted`).
pub(crate) fn fewer_people(report: &JobReport) -> Option<String> {
    let count = report.noted.len();
    (count > 0).then(|| format!("{count} readable by fewer people"))
}

/// Whether `R` has anything to do: the files to check are not done again
/// (`JobReport::in_question`), the user checks them; nor are those of
/// `JobReport::noted` and `JobReport::remarks`.
fn has_anything_to_run_again(report: &JobReport) -> bool {
    !report.errors.is_empty() || !report.skipped.is_empty()
}

/// ", 3 to check", for a line that counts what a report has; empty without files
/// to check.
pub(crate) fn in_question_count(report: &JobReport) -> String {
    match report.in_question.len() {
        0 => String::new(),
        n => format!(", {n} to check"),
    }
}

/// So many files to check are listed; a drive can have thousands, all for the same
/// check, and a row is drawn for each in every frame.
const TO_CHECK_SHOWN: usize = 200;

/// The dialog's headline: what kind of job this was, and how much went
/// wrong. Pluralised the same way `delete_dialog::delete_title` does its
/// own counts. A free function so it's unit-testable without a GPUI
/// harness.
fn report_title(kind: JobKind, report: &JobReport) -> String {
    let errors = report.errors.len();
    let skipped = report.skipped.len();
    if report.lists_what_is_left() {
        let what = match kind {
            JobKind::PurgeTrash => "Emptying the trash",
            _ => "Permanent delete",
        };
        return format!("{what} stopped: {skipped} item{} left", plural(skipped));
    }
    let in_question = report.in_question.len();
    let mut counts = Vec::new();
    if errors > 0 {
        counts.push(format!("{errors} error{}", plural(errors)));
    }
    if skipped > 0 {
        counts.push(format!("{skipped} skipped"));
    }
    if in_question > 0 {
        counts.push(format!("{in_question} to check"));
    }
    counts.extend(fewer_people(report));
    if counts.is_empty() && !report.remarks.is_empty() {
        counts.push("others may need access".to_string());
    }
    let counts = match counts.is_empty() {
        true => "nothing to report".to_string(),
        false => counts.join(", "),
    };
    format!("{} \u{2014} {counts}", describe_kind(kind))
}

/// Above the list of what an interrupted delete left. (What to do about each item,
/// and whether its drive is to be checked first, is said with it and in the hint.)
const WHAT_IS_LEFT: &str = "Duet stopped before this delete finished and will not delete anything \
                            more by itself.";

fn skips_heading(report: &JobReport) -> &'static str {
    match report.lists_what_is_left() {
        true => "Left",
        false => "Skipped",
    }
}

/// The line under the list: the keys of `report`, which `can_rerun` or not, whose
/// reasons ask `to_check` a drive or not, with `commands` or not, `copied` already
/// or not.
fn hint_for(
    report: &JobReport,
    can_rerun: bool,
    to_check: bool,
    commands: bool,
    copied: Option<Copied>,
) -> String {
    let lists_what_is_left = report.lists_what_is_left();
    let files_to_check = !report.in_question.is_empty();
    if !has_anything_to_run_again(report) {
        return match files_to_check {
            true => only_in_question_hint(commands, copied),
            // (Only what lets in fewer people, or folders to look at.)
            false => "Esc to close".to_string(),
        };
    }
    // (One that lists what a delete left says that R runs none of it.)
    if !can_rerun && !lists_what_is_left {
        if files_to_check {
            return only_in_question_hint(commands, copied);
        }
        let hint = "Nothing here can be re-run. This list is gone when you close Duet. \
                    PgUp/PgDn scroll, Esc closes.";
        return with_copy(hint, commands, false, copied);
    }
    hint_of(
        to_check,
        lists_what_is_left,
        files_to_check,
        commands,
        copied,
    )
}

fn reasons(report: &JobReport) -> impl Iterator<Item = &str> {
    let errors = report.errors.iter().map(|failure| &*failure.message);
    let skipped = report.skipped.iter().map(|entry| &*entry.reason);
    let in_question = report.in_question_reasons.iter().map(String::as_str);
    errors.chain(skipped).chain(in_question)
}

/// Whether a reason in `report` asks for a check of the drive before anything
/// is written there or deleted.
fn asks_for_a_check(report: &JobReport) -> bool {
    reasons(report).any(DriveCheck::is_asked_for_in)
}

/// The commands for that, each once.
fn commands_of(report: &JobReport) -> Vec<&str> {
    let mut all = Vec::new();
    for command in reasons(report).flat_map(DriveCheck::commands_in) {
        if !all.contains(&command) {
            all.push(command);
        }
    }
    all
}

/// The two lines of a [`report_row`].
type Row = (String, String);

/// The rows of the errors, of what was skipped and of the files to check. How to
/// check a drive is long, and a drive that fails can refuse thousands of files for
/// the same reason: the first of them says it, the others name that one. Of the
/// files to check the first [`TO_CHECK_SHOWN`] are listed, and how many more there
/// are.
fn rows(report: &JobReport) -> [Vec<Row>; 3] {
    let mut said: HashMap<String, String> = HashMap::new();
    let mut row = |at: String, why: String| {
        // (Up to and with the "for errors" it is asked for with.)
        let Some(asked) = DriveCheck::asked_for_until(&why) else {
            return (at, why);
        };
        if let Some(first) = said.get(&why) {
            let why = format!("{}, as it says for {first}.", &why[..asked]);
            return (at, why);
        }
        said.insert(why.clone(), at.clone());
        (at, why)
    };
    let errors = report.errors.iter();
    let errors =
        Vec::from_iter(errors.map(|failure| row(error_path(failure), error_detail(failure))));
    let skipped = report.skipped.iter();
    let skipped = Vec::from_iter(skipped.map(|entry| row(skip_path(entry), entry.reason.clone())));
    let to_check = to_check_in_order(report);
    let listed = to_check.iter().take(TO_CHECK_SHOWN);
    let listed = listed.map(|entry| row(in_question_path(entry), report.reason_of(entry).into()));
    let mut in_question = Vec::from_iter(listed);
    // The others by folder, in the order they come.
    let mut folders: Vec<(String, usize)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for entry in to_check.iter().skip(TO_CHECK_SHOWN) {
        let folder = entry.path.parent();
        let folder = folder
            .as_ref()
            .map_or("/", crate::recovery_dialog::path_str);
        match at.get(folder) {
            Some(&n) => folders[n].1 += 1,
            None => {
                at.insert(folder.to_string(), folders.len());
                folders.push((folder.to_string(), 1));
            }
        }
    }
    for (folder, files) in folders.iter().take(FOLDERS_SHOWN) {
        let more = match files {
            1 => "1 more file to check here".to_string(),
            n => format!("{n} more files to check here"),
        };
        in_question.push((folder.clone(), more));
    }
    match folders.len().saturating_sub(FOLDERS_SHOWN) {
        0 => {}
        1 => in_question.push((
            "\u{2026}".into(),
            "and 1 more folder with files to check".into(),
        )),
        n => in_question.push((
            "\u{2026}".into(),
            format!("and {n} more folders with files to check"),
        )),
    }
    [errors, skipped, in_question]
}

/// So many folders are listed with the number of their files to check that are
/// not listed themselves.
const FOLDERS_SHOWN: usize = 50;

/// The files to check, those that are the only copy, or have nothing to be
/// compared with, first: they are listed even when there are too many.
fn to_check_in_order(report: &JobReport) -> Vec<&InQuestion> {
    let mut in_order = Vec::from_iter(&report.in_question);
    in_order.sort_by_key(|entry| entry.source.is_some());
    in_order
}

/// The whole list of files to check, by what to do about them, each of those
/// once, without the commands that come with it: for `L`, as nothing else shows
/// all of them. Each file is on a line of its own, whatever its name.
fn to_check_list(report: &JobReport) -> String {
    let mut by_reason: Vec<(u32, Vec<String>)> = Vec::new();
    for entry in to_check_in_order(report) {
        let line = format!("  {}", listed_path(entry));
        match (by_reason.iter_mut()).find(|(reason, _)| *reason == entry.reason) {
            Some((_, lines)) => lines.push(line),
            None => by_reason.push((entry.reason, vec![line])),
        }
    }
    let reasons = &report.in_question_reasons;
    let groups = by_reason.into_iter().map(|(reason, lines)| {
        let why = reasons.get(reason as usize).map_or("", String::as_str);
        // (The commands of the check are on the lines after it.)
        let why = why.lines().next().unwrap_or_default().trim_end();
        format!("{why}\n{}", lines.join("\n"))
    });
    let groups = Vec::from_iter(groups).join("\n\n");
    format!("Files to check:\n\n{groups}\n")
}

/// [`in_question_path`], written out so that it is one line, whatever is in the
/// names.
fn listed_path(entry: &InQuestion) -> String {
    let shown = |p| crate::location::escape_for_display(crate::recovery_dialog::path_str(p));
    match &entry.source {
        Some(source) => format!("{} (from {})", shown(&entry.path), shown(source)),
        None => shown(&entry.path).into_owned(),
    }
}

/// What was copied last.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Copied {
    Commands,
    List,
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// An error row's first line: the plain absolute path the failure happened
/// at, or `"(no path)"` for the failures that genuinely have none (a
/// journal write failure, for instance, isn't *about* any one path).
///
/// `VPath::inner().as_str()`, not `VPath`'s `Display` -- the latter renders
/// the `file:///...` URI form, which is right for error messages and wrong
/// for a list a user is scanning for filenames. Same choice
/// `crate::link_dialog` already documents for its own detail line.
fn error_path(failure: &StepFailure) -> String {
    match &failure.path {
        Some(path) => path.inner().as_str().to_string(),
        None => "(no path)".to_string(),
    }
}

/// An error row's second line: the classified [`duet_types::ErrorKind`]
/// (its `thiserror` `Display`, e.g. "permission denied") plus the
/// executor's own message. Both, not one or the other: the kind is what
/// makes fifty rows scannable as *one* problem, the message is what makes
/// any single row actionable. What the system said is put in plain words,
/// which say both.
fn error_detail(failure: &StepFailure) -> String {
    if duet_ops::is_left_closed(failure) {
        let begin = duet_ops::PERMISSIONS_NOT_SET;
        let why = failure.message.strip_prefix(begin).unwrap_or_default();
        return format!("{begin}{}", crate::plain_errors::in_plain_words(why, None));
    }
    let why = crate::plain_errors::why_it_failed(failure);
    let says_it_all = failure.kind == duet_types::ErrorKind::CrossMount;
    if says_it_all || why != failure.message {
        return why;
    }
    format!("{} \u{2014} {why}", failure.kind)
}

/// A skip row's first line -- a `SkipEntry`'s path is non-optional, unlike
/// a `StepFailure`'s.
fn skip_path(entry: &SkipEntry) -> String {
    entry.path.inner().as_str().to_string()
}

/// How many rows [`by_reason`] has at most.
const MOST_ROWS: usize = 200;

/// `entries` with each reason once, before the paths it is for, and how many are left
/// out of that.
fn by_reason(entries: &[SkipEntry]) -> (Vec<(&str, Vec<String>)>, usize) {
    let mut all: Vec<(&str, Vec<String>)> = Vec::new();
    for entry in entries.iter().take(MOST_ROWS) {
        let reason = entry.reason.as_str();
        match all.iter_mut().find(|(known, _)| *known == reason) {
            Some((_, paths)) => paths.push(skip_path(entry)),
            None => all.push((reason, vec![skip_path(entry)])),
        }
    }
    (all, entries.len().saturating_sub(MOST_ROWS))
}

/// The first line of a file to check: and what to compare it with, which is not
/// in its reason (that is the same for all of a drive).
fn in_question_path(entry: &InQuestion) -> String {
    let at = crate::recovery_dialog::path_str(&entry.path);
    match &entry.source {
        Some(source) => format!("{at} (from {})", crate::recovery_dialog::path_str(source)),
        None => at.to_string(),
    }
}

impl Render for JobReportDialogState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        Pause::drawn(self, |this| &mut this.pause, cx);
        crate::dialog_job::drawn(self, cx);
        let tokens = TokenPalette::current(cx);
        let title = report_title(self.kind, &self.report);
        let only_lists = self.report.lists_what_is_left();
        let hint = hint_for(
            &self.report,
            self.can_rerun,
            self.to_check,
            !self.commands.is_empty(),
            self.copied,
        );

        let shown = |rows: &[Row], color| -> Vec<_> {
            let one = |(at, why): &Row| {
                report_row(at.clone(), why.clone(), color, tokens.color.statusbar_fg)
            };
            rows.iter().map(one).collect()
        };
        let [errors, skipped, in_question] = &self.rows;
        let error_rows = shown(errors, tokens.color.error);
        // (`warning` itself is too light on the light theme for text.)
        let skip_rows = shown(skipped, tokens.color.warning_fg);
        let in_question_rows = shown(in_question, tokens.color.warning_fg);
        let grouped = |heading, intro, entries| {
            section_by_reason(
                heading,
                intro,
                entries,
                tokens.color.warning_fg,
                tokens.color.statusbar_fg,
            )
        };
        let noted = grouped(
            "Fewer people can read these",
            Some(
                "Nothing is missing, and nobody new can read them. If others need them, give \
                 them access again.",
            ),
            &self.report.noted,
        );
        let remarks = grouped("Others may need access", None, &self.report.remarks);

        div()
            .id("job-report-dialog")
            .relative()
            .key_context("JobReport")
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(div().font_weight(FontWeight::BOLD).child(title))
            .when(only_lists, |this| {
                let what = div().text_size(px(12.)).min_w(px(0.));
                this.child(what.child(WHAT_IS_LEFT))
            })
            .child(
                div()
                    .id("job-report-list")
                    .debug_selector(|| "job-report-list".to_string())
                    .track_scroll(&self.scroll)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .max_h(crate::workspace::list_height(
                        window,
                        320.,
                        if only_lists { 150. } else { 110. },
                    ))
                    // The AC's whole point: fifty failures are fifty rows
                    // in one scrollable list, never fifty dialogs. The
                    // bound plus scrolling is what keeps the card a fixed
                    // size no matter how badly the job went.
                    .overflow_y_scroll()
                    .when(!error_rows.is_empty(), |this| {
                        this.child(section_heading("Errors", tokens.color.statusbar_fg))
                    })
                    .children(error_rows)
                    .when(!in_question_rows.is_empty(), |this| {
                        this.child(section_heading("Files to check", tokens.color.statusbar_fg))
                            .child(
                                div()
                                    .px_2()
                                    .text_size(px(11.))
                                    .min_w(px(0.))
                                    .text_color(tokens.color.statusbar_fg)
                                    .child(IN_QUESTION_WHY),
                            )
                    })
                    .children(in_question_rows)
                    .when(!skip_rows.is_empty(), |this| {
                        this.child(section_heading(
                            skips_heading(&self.report),
                            tokens.color.statusbar_fg,
                        ))
                    })
                    .children(skip_rows)
                    .children(noted)
                    .children(remarks),
            )
            .child(hint_or_preparing(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .debug_selector(|| "job-report-hint".to_string())
                    .child(hint),
                &self.planning,
                "Preparing the new job\u{2026} (Esc cancels)",
                tokens,
            ))
            .children(planning_cover(&self.planning))
            // Esc, as `planning_cover` has it.
            .on_action(cx.listener(|this, _: &Escape, window, cx| this.cancel(window, cx)))
            .on_action(cx.listener(|this, _: &RerunFailedItems, window, cx| this.rerun(window, cx)))
            .on_action(cx.listener(|this, _: &RerunOnEnter, window, cx| {
                if !this.to_check {
                    this.rerun(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CopyCheckCommands, _, cx| this.copy_commands(cx)))
            .on_action(
                cx.listener(|this, _: &CopyFilesToCheck, _, cx| this.copy_files_to_check(cx)),
            )
            .on_action(cx.listener(|this, _: &ScrollReportUp, _, cx| this.scroll_by_pages(-1., cx)))
            .on_action(
                cx.listener(|this, _: &ScrollReportDown, _, cx| this.scroll_by_pages(1., cx)),
            )
            .on_action(cx.listener(|this, _: &CloseJobReport, window, cx| this.cancel(window, cx)))
    }
}

/// A section of the report where many rows have the same reason: each once, over its
/// paths ([`by_reason`]). `None` without `entries`.
fn section_by_reason(
    heading: &'static str,
    intro: Option<&'static str>,
    entries: &[SkipEntry],
    path_color: gpui::Hsla,
    text_color: gpui::Hsla,
) -> Option<impl IntoElement> {
    if entries.is_empty() {
        return None;
    }
    let line = |text: String, color| {
        div()
            .px_2()
            .text_size(px(11.))
            .min_w(px(0.))
            .text_color(color)
            .child(text)
    };
    let (groups, more) = by_reason(entries);
    let mut section = div()
        .flex()
        .flex_col()
        .gap_1()
        .child(section_heading(heading, text_color))
        .children(intro.map(|intro| line(intro.to_string(), text_color)));
    for (reason, paths) in groups {
        let paths = paths.into_iter().map(|path| line(path, path_color));
        section = section
            .child(line(reason.to_string(), text_color))
            .children(paths);
    }
    let more = (more > 0).then(|| line(format!("and {more} more"), text_color));
    Some(section.children(more))
}

/// The keys of a report that `to_check`s a drive or not, that only `lists_what_is_left`
/// by an interrupted delete or not (R runs none of that again: the user deletes it),
/// with `files_to_check` or not, with commands or not, `copied` already or not.
fn hint_of(
    to_check: bool,
    lists_what_is_left: bool,
    files_to_check: bool,
    commands: bool,
    copied: Option<Copied>,
) -> String {
    let hint = match (to_check, lists_what_is_left) {
        // (They ask for a check of the drive.)
        (_, false) if files_to_check => {
            "After checking the drive, check the listed files as each one says, then press R to \
             re-run the failed and skipped items (R does not redo the files to check). PgUp/PgDn \
             scroll, Esc closes."
        }
        (true, true) => {
            "After checking the drive, delete these yourself. This list is gone when you close \
             Duet. PgUp/PgDn scroll, Esc closes."
        }
        (false, true) => {
            "Delete these yourself. This list is gone when you close Duet. PgUp/PgDn scroll, \
             Esc closes."
        }
        (true, false) => {
            "After checking the drive, press R to re-run the failed and skipped items. \
             PgUp/PgDn scroll, Esc closes."
        }
        (false, false) => {
            "Enter/R to re-run the failed and skipped items, PgUp/PgDn to scroll, Esc to close"
        }
    };
    with_copy(hint, commands, files_to_check, copied)
}

/// `hint` with what `C` copies (the `commands`) and `L` (the `list` of files to
/// check), and what was `copied`; the other key stays in sight.
fn with_copy(hint: &str, commands: bool, list: bool, copied: Option<Copied>) -> String {
    let keys = match (commands, list, copied) {
        (false, false, _) => return hint.to_string(),
        (true, true, None) => "C copies the commands, L the list of files to check.",
        (true, false, None) => "C copies the commands.",
        (false, true, None) => "L copies the list of files to check.",
        (true, true, Some(Copied::Commands)) => {
            "Commands copied. L copies the list of files to check."
        }
        (true, true, Some(Copied::List)) => "List copied. C copies the commands.",
        (_, _, Some(Copied::Commands)) => "Commands copied.",
        (_, _, Some(Copied::List)) => "List copied.",
    };
    format!("{keys} {hint}")
}

/// The keys of a report that has nothing but files to check: R would do nothing.
fn only_in_question_hint(commands: bool, copied: Option<Copied>) -> String {
    let hint = "After checking the drive, check the listed files as each one says. PgUp/PgDn \
                scroll, Esc closes.";
    with_copy(hint, commands, true, copied)
}

fn section_heading(text: &'static str, color: gpui::Hsla) -> impl IntoElement {
    div()
        .text_size(px(11.))
        .font_weight(FontWeight::BOLD)
        .text_color(color)
        .child(text)
}

/// One report row: the path on top, the reason underneath. A free function
/// (not a method) for the same reason `operation_manager::render_job_row`
/// is one -- it only ever reads already-gathered data.
///
/// `min_w(0)` on both lines for the same reason `delete_dialog.rs`'s
/// warning line carries it: a long, unbroken path would otherwise widen
/// this flex child past the card instead of wrapping inside it.
fn report_row(
    path: String,
    detail: String,
    path_color: gpui::Hsla,
    detail_color: gpui::Hsla,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_px()
        .px_2()
        .py_1()
        .child(
            div()
                .text_size(px(12.))
                .min_w(px(0.))
                .text_color(path_color)
                .child(path),
        )
        .child(
            div()
                .text_size(px(11.))
                .min_w(px(0.))
                .text_color(detail_color)
                .child(detail),
        )
}

#[cfg(test)]
mod tests {
    use duet_ops::{JobReport, SkipEntry, StepFailure};
    use duet_types::{ErrorKind, UnixPathBuf, VPath};

    use super::*;

    #[test]
    fn a_delete_that_cannot_be_gone_on_with_is_not_promised_to_be() {
        for (kind, lists) in [
            (JobKind::Delete { permanent: true }, true),
            (JobKind::PurgeTrash, true),
            (JobKind::Delete { permanent: false }, false),
            (JobKind::Move, false),
        ] {
            let said = not_again(kind, &NotAgain::NotTaken(NotTaken::InUse));
            assert_eq!(said.contains("the list of what is left"), lists, "{said}");
            assert_eq!(said.contains("go on with this job"), !lists, "{said}");
        }
    }

    #[test]
    fn a_job_whose_drive_is_unknown_is_not_offered_for_later() {
        let error = duet_types::VfsError::new(ErrorKind::Fatal, "refused: why");
        let why = NotAgain::NotResumed(ResumeError::UnknownDrive {
            role: duet_ops::AnchorRole::Source,
            error: Box::new(error.with_path(vpath("/mnt/stick/a"))),
            of_an_older_duet: false,
        });
        assert_eq!(
            not_again(JobKind::Delete { permanent: false }, &why),
            "This job can't be continued: Duet can't tell whether /mnt/stick/a is still on the \
             same drive. Nothing was re-run. Choose the files again."
        );
    }

    /// R runs nothing an interrupted delete left again: the report doesn't offer it.
    #[test]
    fn the_report_of_an_interrupted_delete_offers_no_r() {
        assert_eq!(
            hint_of(true, true, false, true, None),
            "C copies the commands. After checking the drive, delete these yourself. This list \
             is gone when you close Duet. PgUp/PgDn scroll, Esc closes."
        );
        assert_eq!(
            hint_of(false, true, false, false, None),
            "Delete these yourself. This list is gone when you close Duet. PgUp/PgDn scroll, \
             Esc closes."
        );
        let commands_copied = Some(Copied::Commands);
        for (to_check, commands, copied) in [(true, true, commands_copied), (true, false, None)] {
            let hint = hint_of(to_check, true, false, commands, copied);
            assert!(!hint.contains('R') && !hint.contains("Enter"), "{hint}");
        }
        for to_check in [true, false] {
            assert!(hint_of(to_check, false, false, false, None).contains("R to re-run"));
        }
        assert!(
            hint_of(true, false, false, true, Some(Copied::Commands))
                .starts_with("Commands copied. After checking")
        );
    }

    fn vpath(p: &str) -> VPath {
        VPath::local(UnixPathBuf::new(p).unwrap())
    }

    fn failure(path: Option<&str>, kind: ErrorKind, message: &str) -> StepFailure {
        StepFailure {
            step_index: 0,
            path: path.map(vpath),
            kind,
            message: message.to_string(),
        }
    }

    fn skip(path: &str, reason: &str) -> SkipEntry {
        SkipEntry {
            step_index: 0,
            path: vpath(path),
            reason: reason.to_string(),
        }
    }

    // -- report_title ---------------------------------------------------------

    #[test]
    fn report_title_names_the_kind_and_both_counts() {
        let report = JobReport {
            errors: vec![
                failure(Some("/a"), ErrorKind::Permission, "denied"),
                failure(Some("/b"), ErrorKind::Permission, "denied"),
            ],
            skipped: vec![skip("/c", "already there")],
            ..Default::default()
        };
        assert_eq!(
            report_title(JobKind::Copy, &report),
            "Copy \u{2014} 2 errors, 1 skipped"
        );
    }

    #[test]
    fn report_title_singularises_exactly_one_error() {
        let report = JobReport {
            errors: vec![failure(Some("/a"), ErrorKind::Permission, "denied")],
            ..Default::default()
        };
        assert_eq!(
            report_title(JobKind::Delete { permanent: true }, &report),
            "Delete (permanent) \u{2014} 1 error"
        );
    }

    #[test]
    fn report_title_omits_the_error_half_when_there_are_only_skips() {
        let report = JobReport {
            skipped: vec![skip("/c", "already there"), skip("/d", "already there")],
            ..Default::default()
        };
        assert_eq!(
            report_title(JobKind::Move, &report),
            "Move \u{2014} 2 skipped"
        );
    }

    #[test]
    fn a_report_of_what_a_delete_left_offers_no_re_run() {
        let permanent = JobKind::Delete { permanent: true };
        let mut report = JobReport {
            skipped: vec![skip("/a", "Still there. Duet doesn't go on deleting")],
            ..Default::default()
        };
        let title = |kind, report: &JobReport| report_title(kind, report);
        assert_eq!(
            title(permanent, &report),
            "Permanent delete stopped: 1 item left"
        );
        // One the user had kept from the start is among them.
        report
            .skipped
            .push(skip("/b", "write-protected, left alone"));
        let cannot_tell = "Duet can't tell whether this is still there (no answer).";
        report.skipped.push(skip("/c", cannot_tell));
        assert_eq!(
            title(permanent, &report),
            "Permanent delete stopped: 3 items left"
        );
        assert_eq!(
            title(JobKind::PurgeTrash, &report),
            "Emptying the trash stopped: 3 items left"
        );
        assert_eq!(skips_heading(&report), "Left");
        for can_rerun in [true, false] {
            let hint = hint_for(&report, can_rerun, false, false, None);
            assert!(!hint.contains("re-run") && !hint.contains('R'), "{hint}");
        }

        let other = JobReport {
            skipped: vec![skip("/a", "already there")],
            ..Default::default()
        };
        assert_eq!(
            title(permanent, &other),
            "Delete (permanent) \u{2014} 1 skipped"
        );
        assert_eq!(skips_heading(&other), "Skipped");
        let hint = |can_rerun| hint_for(&other, can_rerun, false, false, None);
        assert!(hint(true).contains("Enter/R to re-run"));
        assert!(hint(false).contains("Nothing here can be re-run"));
    }

    /// Unreachable through the UI (the operation manager refuses to open a
    /// report with nothing in it), but the title function still has to say
    /// something honest rather than "0 errors, 0 skipped".
    #[test]
    fn report_title_degrades_gracefully_for_an_empty_report() {
        assert_eq!(
            report_title(JobKind::Copy, &JobReport::default()),
            "Copy \u{2014} nothing to report"
        );
    }

    #[test]
    fn a_reason_is_said_once_and_not_all_of_a_long_list_is_shown() {
        let of = |i: usize| ["one", "other"][i % 2];
        let all: Vec<_> = (0..203).map(|i| skip(&format!("/{i}"), of(i))).collect();
        let (groups, more) = by_reason(&all);
        let sizes: Vec<_> = groups.iter().map(|(why, of)| (*why, of.len())).collect();
        assert_eq!((sizes, more), (vec![("one", 100), ("other", 100)], 3));
        assert_eq!(groups[1].1[0], "/1");
    }

    #[test]
    fn permissions_left_unset_are_told_without_the_kind_of_error() {
        let said = |why: &str| {
            let message = format!("{}{why}", duet_ops::PERMISSIONS_NOT_SET);
            error_detail(&failure(Some("/a"), ErrorKind::Fatal, &message))
        };
        assert_eq!(
            said("you cancelled again."),
            "Permissions may not be set, so perhaps only you can read this: you cancelled again."
        );
    }

    #[test]
    fn a_folder_to_look_at_is_reported_and_nothing_to_run_again() {
        let report = JobReport {
            remarks: vec![skip("/c", "Copies don't get it.")],
            ..Default::default()
        };
        assert!(has_anything_to_report(&report) && !has_anything_to_run_again(&report));
        let title = report_title(JobKind::Copy, &report);
        assert_eq!(title, "Copy \u{2014} others may need access");
    }

    #[test]
    fn copies_open_to_fewer_people_are_named_and_not_run_again() {
        let mut report = JobReport {
            noted: vec![skip("/c", "Its group (number 5) couldn't be set.")],
            ..Default::default()
        };
        assert_eq!(
            report_title(JobKind::Copy, &report),
            "Copy \u{2014} 1 readable by fewer people"
        );
        assert!(has_anything_to_report(&report) && !has_anything_to_run_again(&report));
        report.skipped.push(skip("/d", "already there"));
        assert_eq!(
            report_title(JobKind::Copy, &report),
            "Copy \u{2014} 1 skipped, 1 readable by fewer people"
        );
        assert!(has_anything_to_run_again(&report));
    }

    // -- has_anything_to_report -------------------------------------------------

    #[test]
    fn has_anything_to_report_is_false_only_for_a_genuinely_empty_report() {
        assert!(!has_anything_to_report(&JobReport::default()));
        assert!(has_anything_to_report(&JobReport {
            errors: vec![failure(None, ErrorKind::Fatal, "boom")],
            ..Default::default()
        }));
        assert!(has_anything_to_report(&JobReport {
            skipped: vec![skip("/c", "already there")],
            ..Default::default()
        }));
    }

    #[test]
    fn a_reason_that_asks_for_a_check_is_seen_in_either_list() {
        let says = "check it for errors first: unmount it";
        assert!(asks_for_a_check(&JobReport {
            errors: vec![failure(None, ErrorKind::Space, says)],
            ..Default::default()
        }));
        let mut report = JobReport {
            skipped: vec![skip("/c", "already there")],
            ..Default::default()
        };
        assert!(!asks_for_a_check(&report));
        report.skipped.push(skip("/d", says));
        assert!(asks_for_a_check(&report));
    }

    /// The steps and the commands once, and that they come first with every file.
    /// Another drive, or another reason, says its own.
    #[test]
    fn the_steps_of_a_check_are_said_once_for_the_same_reason() {
        let says = |device: &str| {
            let check = DriveCheck::for_tests(device);
            let how = check.how();
            format!(
                "not replaced. Before that, check it for errors: {how}. Then try again.{}",
                check.below()
            )
        };
        let of = |at, device| failure(Some(at), ErrorKind::Fatal, &says(device));
        let report = JobReport {
            errors: vec![
                of("/a", "/dev/sdb1"),
                failure(Some("/x"), ErrorKind::Permission, "denied"),
                of("/b", "/dev/sdb1"),
                of("/c", "/dev/sdc1"),
                failure(Some("/y"), ErrorKind::Permission, "denied"),
            ],
            skipped: vec![skip("/d", &says("/dev/sdb1"))],
            ..Default::default()
        };
        let [errors, skipped, _] = rows(&report);
        let why = |n: usize| &*errors[n].1;
        assert_eq!(
            errors.iter().map(|row| &*row.0).collect::<String>(),
            "/a/x/b/c/y"
        );
        assert_eq!(why(0), error_detail(&report.errors[0]));
        assert_eq!(
            why(2),
            "fatal error \u{2014} not replaced. Before that, check it for errors, as it says for /a."
        );
        assert_eq!(why(3), error_detail(&report.errors[3]));
        assert!(why(1).ends_with("denied") && why(1) == why(4));
        // (Without the kind of an error before it that is another text.)
        assert_eq!(skipped[0].1, says("/dev/sdb1"));
        let commands = ["/dev/sdb1", "/dev/sdc1"];
        let commands = commands.map(|device| DriveCheck::for_tests(device).commands().concat());
        assert_eq!(commands_of(&report), commands);
        assert!(commands_of(&JobReport::default()).is_empty());
    }

    /// Files a job finished on a drive that failed: shown, counted, the only copies
    /// first, with what to compare them with, the check said once, by the words Duet
    /// gives them; and not run again.
    #[test]
    fn files_to_check_are_listed_and_not_run_again() {
        let texts = duet_ops::in_question_texts_for_tests(&DriveCheck::for_tests("/dev/sdb1"));
        let [copied, same_drive, maybe_same, moved, link, unknown] = &texts;
        assert!(copied.starts_with("Compare with its source once you have checked the drive"));
        assert!(same_drive.starts_with("Its source is on the same drive"));
        assert!(maybe_same.starts_with("Duet could not tell whether its source is on the same"));
        assert!(moved.starts_with("Moved here: this is the only copy."));
        assert!(link.starts_with("Check that it is there once"));
        assert!(unknown.starts_with("A write failed on a drive Duet could not tell apart"));
        let mut report = JobReport {
            in_question: vec![
                to_check("/m/a", Some("/s/a"), 0),
                to_check("/m/b", Some("/s/b"), 0),
                to_check("/m/c", None, 1),
            ],
            in_question_reasons: vec![copied.clone(), moved.clone()],
            ..Default::default()
        };
        assert!(has_anything_to_report(&report));
        assert!(!has_anything_to_run_again(&report));
        assert_eq!(
            report_title(JobKind::Copy, &report),
            "Copy \u{2014} 3 to check"
        );
        assert!(asks_for_a_check(&report));
        assert_eq!(commands_of(&report).len(), 1);
        let [errors, skipped, in_question] = rows(&report);
        assert!(errors.is_empty() && skipped.is_empty());
        // The only copy first.
        assert_eq!((&*in_question[0].0, &*in_question[0].1), ("/m/c", &**moved));
        assert_eq!(in_question[1].0, "/m/a (from /s/a)");
        assert_eq!(in_question[1].1, *copied);
        assert_eq!(in_question[2].0, "/m/b (from /s/b)");
        let until = DriveCheck::asked_for_until(copied).unwrap();
        let again = format!("{}, as it says for /m/a (from /s/a).", &copied[..until]);
        assert_eq!(in_question[2].1, again);
        report
            .errors
            .push(failure(Some("/m/d"), ErrorKind::Fatal, "boom"));
        assert_eq!(
            report_title(JobKind::Copy, &report),
            "Copy \u{2014} 1 error, 3 to check"
        );
        assert!(has_anything_to_run_again(&report));
        assert_eq!(
            hint_of(true, false, true, false, None),
            "L copies the list of files to check. After checking the drive, check the listed \
             files as each one says, then press R to re-run the failed and skipped items (R does \
             not redo the files to check). PgUp/PgDn scroll, Esc closes."
        );
        let starts = |copied, start: &str| {
            let hint = hint_of(true, false, true, true, copied);
            assert!(hint.starts_with(start), "{hint}");
        };
        starts(
            None,
            "C copies the commands, L the list of files to check. After",
        );
        starts(
            Some(Copied::Commands),
            "Commands copied. L copies the list of files to check.",
        );
        starts(
            Some(Copied::List),
            "List copied. C copies the commands. After",
        );
        let only = only_in_question_hint(false, Some(Copied::List));
        assert!(only.starts_with("List copied. After checking"), "{only}");
        assert!(only_in_question_hint(false, None).starts_with("L copies the list of files"));
    }

    fn to_check(path: &str, source: Option<&str>, reason: u32) -> duet_ops::InQuestion {
        duet_ops::InQuestion {
            step_index: 0,
            path: vpath(path),
            source: source.map(vpath),
            reason,
        }
    }

    /// Beyond what is listed, each folder of the others is, with how many there
    /// are; and beyond those how many folders. The only copies are listed first,
    /// and `L` copies all of them; `C` only the commands.
    #[test]
    fn files_to_check_beyond_the_list_are_counted_by_folder() {
        let mut in_question = Vec::new();
        // Copies first in the report: they are listed after the only copies.
        for i in 0..TO_CHECK_SHOWN {
            in_question.push(to_check(&format!("/m/a/{i}"), Some("/s/x"), 0));
        }
        in_question.push(to_check("/m/b/1", Some("/s/x"), 0));
        in_question.push(to_check("/m/b/2", Some("/s/x"), 0));
        for i in 0..FOLDERS_SHOWN + 2 {
            in_question.push(to_check(&format!("/m/f{i}/x"), Some("/s/x"), 0));
        }
        in_question.push(to_check("/m/only/1", None, 1));
        in_question.push(to_check("/m/only/2", None, 1));
        let check = DriveCheck::for_tests("/dev/sdb1");
        let [copied, _, _, moved, ..] = duet_ops::in_question_texts_for_tests(&check);
        let report = JobReport {
            in_question,
            in_question_reasons: vec![copied.clone(), moved.clone()],
            ..Default::default()
        };
        let [_, _, rows] = rows(&report);
        assert_eq!((&*rows[0].0, &*rows[1].0), ("/m/only/1", "/m/only/2"));
        // Listed: the two only copies and 198 of /m/a. Then /m/a's other two.
        assert_eq!(
            rows[TO_CHECK_SHOWN - 1].0,
            format!("/m/a/{} (from /s/x)", TO_CHECK_SHOWN - 3)
        );
        assert_eq!(
            (&*rows[TO_CHECK_SHOWN].0, &*rows[TO_CHECK_SHOWN].1),
            ("/m/a", "2 more files to check here")
        );
        assert_eq!(rows[TO_CHECK_SHOWN + 1].0, "/m/b");
        assert_eq!(rows[TO_CHECK_SHOWN + 2].1, "1 more file to check here");
        assert_eq!(rows.len(), TO_CHECK_SHOWN + FOLDERS_SHOWN + 1);
        assert_eq!(
            rows.last().unwrap().1,
            "and 4 more folders with files to check"
        );
        // The commands only.
        assert_eq!(commands_of(&report), [check.commands().concat()]);
        assert!(!commands_of(&report)[0].contains("/m/"));
        let all = to_check_list(&report);
        let first = |text: &str| text.lines().next().unwrap().to_string();
        let start = format!(
            "Files to check:\n\n{}\n  /m/only/1\n  /m/only/2\n\n{}\n",
            first(&moved),
            first(&copied)
        );
        assert!(all.starts_with(&start), "{all}");
        // Not the commands of the check.
        for command in check.commands() {
            assert!(!all.contains(command.as_str()), "{all}");
        }
        assert_eq!(
            all.lines().filter(|line| line.starts_with("  /m/")).count(),
            report.in_question.len()
        );
        assert!(all.contains("  /m/f51/x (from /s/x)"), "{all}");
    }

    /// A name can be anything: in the list each file is one line all the same.
    #[test]
    fn a_name_with_a_line_break_stays_on_its_line_in_the_list() {
        let report = JobReport {
            in_question: vec![
                to_check("/m/a\nrm -rf ~; b", Some("/s/x\ny"), 0),
                to_check("/m/c", None, 0),
            ],
            in_question_reasons: vec!["Check that it is there".to_string()],
            ..Default::default()
        };
        let all = to_check_list(&report);
        let lines: Vec<&str> = all.lines().filter(|line| line.starts_with("  ")).collect();
        assert_eq!(lines.len(), 2, "{all}");
        assert!(lines.iter().all(|line| !line.contains("\nrm")));
        assert!(
            lines.iter().any(|line| line.contains("rm -rf ~; b")),
            "{all}"
        );
    }

    // -- row text ----------------------------------------------------------------

    #[test]
    fn error_path_renders_a_plain_absolute_path_not_a_file_uri() {
        let f = failure(Some("/tmp/locked/a.txt"), ErrorKind::Permission, "EACCES");
        assert_eq!(error_path(&f), "/tmp/locked/a.txt");
    }

    #[test]
    fn error_path_falls_back_for_a_failure_with_no_path_at_all() {
        let f = failure(None, ErrorKind::Fatal, "couldn't write the job's record");
        assert_eq!(error_path(&f), "(no path)");
    }

    #[test]
    fn error_detail_carries_both_the_classification_and_the_message() {
        let f = failure(Some("/a"), ErrorKind::Permission, "EACCES on unlinkat");
        assert_eq!(
            error_detail(&f),
            "permission denied \u{2014} EACCES on unlinkat"
        );
    }

    #[test]
    fn a_folder_kept_for_a_mounted_drive_says_so_once() {
        let mut f = failure(Some("/a b"), ErrorKind::CrossMount, "");
        let why =
            "\u{201c}x\u{201d} is a mounted drive inside this folder. Nothing on it was deleted";
        let e = duet_types::VfsError::new(ErrorKind::CrossMount, why);
        f.message = e.with_path(f.path.clone().unwrap()).to_string();
        assert!(f.message.contains("file:///"), "{}", f.message);
        assert_eq!(error_detail(&f), why);
        // The notice that the job failed says the same.
        assert_eq!(crate::plain_errors::why_it_failed(&f), why);
        f.message = why.to_string();
        assert_eq!(error_detail(&f), why);
    }

    #[test]
    fn skip_path_renders_the_plain_path() {
        assert_eq!(skip_path(&skip("/dst/a.txt", "exists")), "/dst/a.txt");
    }
}
