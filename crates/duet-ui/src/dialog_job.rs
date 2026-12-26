// SPDX-License-Identifier: MIT
//! The off-UI-thread "plan it, then enqueue it" half every operation
//! dialog in this crate shares, plus the half that bridges the result back
//! onto GPUI.
//!
//! # Why this exists as its own module (T-5.2.7)
//!
//! T-5.2.1 (`crate::copy_move_dialog`) and T-5.2.6
//! (`crate::delete_dialog`) each grew their own copy of the same fifteen
//! lines: spawn onto `tokio_handle`, build a `Plan`, hand it to
//! `QueueManager::enqueue` *inside the same spawned task* (design.md
//! §8.2's "main thread does no I/O, ever" covers `Journal::open`'s
//! synchronous file creation just as much as the planning walk itself),
//! and send the outcome back through a `oneshot`. T-5.2.7 adds four more
//! dialogs (F7 mkdir, Shift+F6 rename, and the two link dialogs), which
//! would have made six copies. [`start_job`] is that block, once, with what a
//! dialog is like while the job is prepared: it says so, takes no input but
//! Esc, which gives the job up, and is itself again if that fails.
//! [`prepare`] is the work itself, parameterised on the part that
//! differs between callers: which planner to call and with what.
//!
//! Why there is no job is in the dialog too ([`Planning::failure`], drawn by
//! [`hint_or_preparing`]) and goes with it: a notice that says "press Enter"
//! would stay, and Enter would be the panel's.
//!
//! `crate::copy_move_dialog::CopyMoveDialogState::confirm` has work of its
//! own: it is the one caller that needs a non-default `priority` (its Ctrl+J
//! "queued" toggle) and non-default `PlanOptions` (its conflict/verify
//! toggles). The delete dialog, which has questions to ask before the job is
//! queued, uses [`begin_planning`] only.
//!
//! [`focus_at_end`] is unrelated to the plan/enqueue half above but lives
//! here anyway rather than starting a third shared-dialog-helpers module:
//! `InputState::default_value` (used by every `InputState` these dialogs
//! construct) sets the field's *text* but never touches its cursor, which
//! stays at whatever `InputState::new` itself defaults to -- position
//! zero, i.e. the very start of a pre-filled string. That is the wrong
//! place for every one of this crate's own pre-filled fields (F7's
//! destination, both link dialogs' link path): each one
//! is pre-filled with something the user is expected to *extend*
//! (`.../newdir` -> type the new segment; the source's basename -> tweak
//! it), not retype from scratch, so the cursor belongs at the end, ready
//! to keep typing or backspace. UAT (T-5.2.7, post-merge): F7 shipped with
//! the cursor sitting at the very start of the pre-filled directory path,
//! forcing an End keypress (or a mouse click) before typing the new
//! folder name would land in the right place at all.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use duet_ops::{
    CancelToken, ConflictResolver, Interrupted, JobId, JobKind, JobOutcome, JobState, OtherDrive,
    Plan, PlannerError, QueueManager, ShownFolder,
};
use duet_types::VPath;
use duet_vfs::{FileSystem, LocalFs};
use duet_widgets::input::{IndentInline, InputState, OutdentInline, Position};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AsyncApp, Context, EntityId, FocusHandle, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Task, WeakEntity, Window, div, px,
};
use tokio::sync::oneshot;

use crate::as_shown::{AsShown, Replaced};
use crate::copy_move_dialog::{JOB_CONCURRENCY, describe_planner_error};
use crate::copy_out::Found;
use crate::flat_source::{FlatSource, check_flat};
use crate::own_removals;
use crate::pause::Pause;
use crate::workspace::{NoticeLevel, Workspace};

/// There is nowhere to keep an operation's journal, without which none runs.
pub(crate) const NO_STATE_DIR: &str = "The operation can\u{2019}t start: Duet has nowhere to keep \
                                       its record. Check that you can write to ~/.local/state.";

/// Preparing the operation ended without an answer (its task died).
pub(crate) const NOT_STARTED: &str = "The operation couldn\u{2019}t be started. Try again.";

/// Moves `state`'s cursor to the end of its current text and focuses it --
/// see the module doc comment for why every pre-filled `InputState` in
/// this crate's dialogs wants this instead of `InputState::focus` alone.
///
/// `character: u32::MAX` rather than the text's own length: `RopeExt::
/// position_to_offset`'s implementation (`gpui-component-0.5.1/src/input/
/// rope_ext.rs`) computes the offset via `line.chars().take(pos.character
/// as usize)...sum()`, which harmlessly clamps to "every character on the
/// line" once `character` exceeds the line's own length -- so this always
/// lands at the true end of a single-line field's text without this crate
/// needing to count characters itself (and UTF-8 multi-byte names, where
/// "byte length" and "character count" differ, make counting worth
/// avoiding). `set_cursor_position` already calls `InputState::focus`
/// itself, so this replaces that call rather than following it.
pub(crate) fn focus_at_end(
    state: &mut InputState,
    window: &mut Window,
    cx: &mut Context<InputState>,
) {
    state.set_cursor_position(Position::new(0, u32::MAX), window, cx);
}

/// How long preparing a job takes before a dialog says so: in the usual case
/// it is over sooner, and nothing flashes.
pub(crate) const SAID_AFTER: Duration = Duration::from_millis(150);

/// Who comes first: the worker that puts a prepared job into the queue, or the
/// user who gives it up. Planning can sit in a system call for a long time,
/// where nothing stops it; so this is asked right before the job goes into
/// the queue. Cloning shares it.
#[derive(Clone)]
pub(crate) struct Handover {
    state: Arc<AtomicU8>,
    /// For the planners that look at one on their way.
    token: CancelToken,
    /// The panel whose files the job takes away.
    panel: Option<EntityId>,
    /// The job it does again what is left of.
    rerun_of: Option<JobId>,
    #[cfg(test)]
    gate: Option<Arc<planning_gate::Gate>>,
}

const PLANNING: u8 = 0;
const HANDED_OVER: u8 = 1;
const GIVEN_UP: u8 = 2;

impl Handover {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(PLANNING)),
            token: CancelToken::new(),
            panel: None,
            rerun_of: None,
            #[cfg(test)]
            gate: planning_gate::current(),
        }
    }

    /// The job is about the files of this panel ([`own_removals::started_from`]).
    pub(crate) fn of_panel(mut self, panel: Option<EntityId>) -> Self {
        self.panel = panel;
        self
    }

    /// The job is about the files of the panel `job` was started from.
    pub(crate) fn rerun_of(mut self, job: JobId) -> Self {
        self.rerun_of = Some(job);
        self
    }

    /// Puts the job into `queue` with `enqueue`.
    pub(crate) fn queue(
        &self,
        queue: &Arc<QueueManager>,
        enqueue: impl FnOnce() -> JobId,
    ) -> JobId {
        let panel = self
            .panel
            .or_else(|| self.rerun_of.and_then(own_removals::panel_of));
        match panel {
            Some(panel) => own_removals::started_from(panel, queue, enqueue),
            None => enqueue(),
        }
    }

    pub(crate) fn token(&self) -> &CancelToken {
        &self.token
    }

    fn decide(&self, for_what: u8) -> bool {
        let order = Ordering::SeqCst;
        let decided = self
            .state
            .compare_exchange(PLANNING, for_what, order, order);
        decided.is_ok()
    }

    pub(crate) fn is_handed_over(&self) -> bool {
        self.state.load(Ordering::SeqCst) == HANDED_OVER
    }

    /// The job may go into the queue: nobody gave it up, and nobody can now.
    pub(crate) fn hand_over(&self) -> bool {
        let ours = self.decide(HANDED_OVER);
        #[cfg(test)]
        if let (true, Some(gate)) = (ours, &self.gate) {
            gate.after_the_handover();
        }
        ours
    }

    /// Unless the job was handed over, it never gets into the queue. Whether
    /// this is what stops it.
    pub(crate) fn give_up(&self) -> bool {
        let ours = self.decide(GIVEN_UP);
        self.token.cancel();
        ours
    }

    /// Quitting gives the job up too: a system call may return while the rest
    /// of the app is being taken down. For as long as the result is kept.
    pub(crate) fn given_up_at_quit<T: 'static>(&self, cx: &mut Context<T>) -> Subscription {
        let handover = self.clone();
        cx.on_app_quit(move |_, _| {
            handover.give_up();
            async {}
        })
    }

    /// Where a test holds the work back; called when it is started.
    #[cfg(test)]
    pub(crate) fn pass_gate(&self) -> impl Future<Output = ()> + Send + use<> {
        planning_gate::pass(self.gate.clone())
    }
}

/// A job that was given up only after it had been handed over: takes it out
/// of the queue, or stops it. What to tell the user, if it did anything.
pub(crate) fn stop_late(queue: &QueueManager, job: JobId) -> Option<(NoticeLevel, &'static str)> {
    let _ = queue.cancel(job);
    queue.with_job(job, |job| {
        Some((late_level(job.kind), late_text(job.kind, &job.state)?))
    })?
}

/// Where the originals changed, it is not to be missed.
fn late_level(kind: JobKind) -> NoticeLevel {
    match kind {
        JobKind::Move | JobKind::Delete { .. } => NoticeLevel::WarningThatStays,
        _ => NoticeLevel::Warning,
    }
}

/// See [`stop_late`]: `state` is that right after the job was cancelled.
fn late_text(kind: JobKind, state: &JobState) -> Option<&'static str> {
    let (finished, all_done) = match state {
        JobState::Terminal {
            outcome: JobOutcome::Cancelled,
            report,
        } => {
            // Without a start it never ran.
            report.started_at?;
            (false, false)
        }
        JobState::Terminal { outcome, report } => {
            let all_done = *outcome == JobOutcome::Completed && report.errors.is_empty();
            (true, all_done)
        }
        _ => (false, false),
    };
    Some(match (kind, finished) {
        (JobKind::Copy, false) => {
            "Too late to cancel: the copy had begun. Stopping now; what is already copied stays. \
             Ctrl+O shows the job."
        }
        (JobKind::Copy, true) => {
            "Too late to cancel: the copy had already finished. Ctrl+O shows the job."
        }
        // Shift+F6 too.
        (JobKind::Move, false) => {
            "Too late to cancel: the move or rename had begun. Stopping now; what is already \
             moved or renamed stays that way. Ctrl+O shows the job."
        }
        (JobKind::Move, true) => {
            "Too late to cancel: the move or rename had already finished. Ctrl+O shows the job."
        }
        (JobKind::Delete { permanent: false }, false) => {
            "Too late to cancel: files are being moved to the trash. Stopping now; what is \
             already in the trash stays there. Ctrl+O shows the job."
        }
        (JobKind::Delete { permanent: false }, true) if all_done => {
            "Too late to cancel: the files are already in the trash. Ctrl+O shows the job."
        }
        (JobKind::Delete { permanent: true }, false) => {
            "Too late to cancel: the delete had begun. Stopping now; what is already deleted \
             stays deleted. Ctrl+O shows the job."
        }
        (JobKind::Delete { .. }, true) => {
            "Too late to cancel: the delete had already finished. Ctrl+O shows the job."
        }
        (JobKind::ChangeAttributes, false) => {
            "Too late to cancel: the change of attributes had begun. Stopping now; what is \
             already changed stays that way. Ctrl+O shows the job."
        }
        (JobKind::ChangeAttributes, true) => {
            "Too late to cancel: the change of attributes had already finished. Ctrl+O shows the \
             job."
        }
        (_, false) => {
            "Too late to cancel: the job had begun. Stopping now; what is already done stays. \
             Ctrl+O shows the job."
        }
        (_, true) => "Too late to cancel: the job had already finished. Ctrl+O shows the job.",
    })
}

/// A dialog's job and whether it is being prepared, off the UI thread, since
/// Enter was pressed: what the dialog said then is what the job does. Kept in
/// [`Plans::planning`].
#[derive(Default)]
pub(crate) struct Planning {
    running: Option<Running>,
    keys: Option<HeldKeys>,
    failed: Option<Failed>,
    /// Until the user has seen that.
    pause: Pause,
}

/// The last job could not be prepared.
struct Failed {
    /// Nothing went wrong: Enter goes on.
    is_warning: bool,
    /// Why, and what the user can do. It is in the dialog, and goes with it:
    /// "Press Enter" would mean something else afterwards.
    message: String,
}

/// Dropping this gives the job up.
struct Running {
    /// It has taken [`SAID_AFTER`].
    said: bool,
    _timer: Task<()>,
    /// The work stops once this is gone, if it is waiting for something.
    _wanted: oneshot::Sender<()>,
    _quit: Subscription,
    handover: Handover,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.handover.give_up();
    }
}

impl Planning {
    pub(crate) fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Whether an Enter now is for the job: not while one is being prepared,
    /// and after a failure not the second half of a double Enter, nor one
    /// that is held down: the user has not read yet what was said.
    pub(crate) fn takes_enter(&self, cx: &App) -> bool {
        !self.is_running() && (self.failed.is_none() || self.pause.takes_a_press(cx))
    }

    /// Ends it: gives the job up, unless there is an answer already.
    pub(crate) fn end(&mut self) {
        self.running = None;
        self.failed = None;
    }

    /// There is no job, and the dialog says why.
    pub(crate) fn fail(&mut self, why: NotPrepared) -> Option<Box<Found>> {
        self.end();
        self.pause = Pause::begun();
        self.failed = Some(Failed {
            is_warning: why.found.is_some(),
            message: why.message,
        });
        why.found
    }

    /// The same, where there is nothing to prepare yet: `why` is a whole
    /// sentence, and says what to do.
    pub(crate) fn refuse(&mut self, why: impl Into<String>) {
        self.fail(NotPrepared::new(why.into()));
    }

    /// The user is typing: what the dialog said was about the text before.
    /// Whether it said anything.
    pub(crate) fn forget_failure(&mut self) -> bool {
        self.failed.take().is_some()
    }

    /// Why the last job could not be prepared.
    pub(crate) fn failure(&self) -> Option<&str> {
        self.failed.as_ref().map(|failed| failed.message.as_str())
    }

    fn is_warning(&self) -> bool {
        self.failed.as_ref().is_some_and(|failed| failed.is_warning)
    }

    /// The dialog says that it takes a while.
    pub(crate) fn said(&self) -> bool {
        self.running.as_ref().is_some_and(|running| running.said)
    }

    #[cfg(test)]
    pub(crate) fn handover(&self) -> Option<Handover> {
        self.running.as_ref().map(|r| r.handover.clone())
    }
}

/// Where the keyboard is while a dialog's fields may not have it. It stays
/// drawn afterwards ([`planning_cover`]): something that had opened over the
/// dialog meanwhile gives the keyboard back to it.
struct HeldKeys {
    holder: FocusHandle,
    /// What had it, and gets it from `holder` again.
    field: Option<FocusHandle>,
    _passed_on: Subscription,
}

impl HeldKeys {
    fn new<D: Plans>(window: &mut Window, cx: &mut Context<D>) -> Self {
        let holder = cx.focus_handle();
        let passed_on = cx.on_focus(&holder, window, |_, window, cx| {
            // This is still within the drawing of a frame, where a change of
            // focus asks for no other one: the field would not get letters.
            cx.defer_in(window, |this, window, _| {
                this.planning().pass_the_keyboard_on(window);
            });
        });
        Self {
            holder,
            field: None,
            _passed_on: passed_on,
        }
    }
}

impl Planning {
    /// Gives the field the keyboard back, if nothing else has it now.
    fn pass_the_keyboard_on(&self, window: &mut Window) {
        if let (None, Some(keys)) = (&self.running, &self.keys)
            && keys.holder.is_focused(window)
            && let Some(field) = &keys.field
        {
            window.focus(field);
        }
    }

    fn take_the_keyboard<D: Plans>(dialog: &mut D, window: &mut Window, cx: &mut Context<D>) {
        let field = window.focused(cx);
        let mut keys = match dialog.planning().keys.take() {
            Some(keys) => keys,
            None => HeldKeys::new(window, cx),
        };
        if field.as_ref() != Some(&keys.holder) {
            keys.field = field;
        }
        window.focus(&keys.holder);
        dialog.planning().keys = Some(keys);
    }

    /// Something opened over the dialog and has the keyboard.
    fn is_covered(&self, window: &Window) -> bool {
        let keys = self.keys.as_ref();
        keys.is_some_and(|keys| !keys.holder.is_focused(window))
    }
}

/// A dialog that prepares a job on Enter.
pub(crate) trait Plans: Sized + 'static {
    fn planning(&mut self) -> &mut Planning;

    /// The user is told that the folder the job was to go to is not there, or
    /// was replaced.
    fn destination_was_replaced(&mut self, _now: DestinationNow, _cx: &mut Context<Self>) {}

    /// The user is told something before the job goes into the queue.
    fn found(&mut self, _found: Found, _cx: &mut Context<Self>) {}
}

/// The user was told that `folder` is not the one it `was`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DestinationNow {
    pub(crate) folder: VPath,
    pub(crate) was: Option<ShownFolder>,
    pub(crate) enter: Enter,
}

/// What Enter is about by then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Enter {
    /// Also about this one.
    Also(ShownFolder),
    /// About this one: the one before was on another drive. If that is back, the
    /// user is told again.
    Only(ShownFolder),
    /// Still about the one before: what is there is on this computer's own disk,
    /// where nobody would look for the files, or nothing is, or it can't be told
    /// which.
    TheOneBefore,
}

/// `dialog` is being drawn, with why there is no job, if so.
pub(crate) fn drawn<D: Plans>(dialog: &mut D, cx: &mut Context<D>) {
    Pause::drawn(dialog, |dialog| &mut dialog.planning().pause, cx);
}

/// Marks `dialog`'s job as being prepared; `handover` is what the worker asks
/// in the end. What is returned ends once the job is given up.
pub(crate) fn begin_planning<D: Plans>(
    dialog: &mut D,
    handover: Handover,
    cx: &mut Context<D>,
) -> oneshot::Receiver<()> {
    let (wanted, given_up) = oneshot::channel();
    let timer = cx.spawn(async move |this, cx| {
        cx.background_executor().timer(SAID_AFTER).await;
        let _ = this.update(cx, |this, cx| {
            if let Some(running) = &mut this.planning().running {
                running.said = true;
                cx.notify();
            }
        });
    });
    let quit = handover.given_up_at_quit(cx);
    dialog.planning().failed = None;
    dialog.planning().running = Some(Running {
        said: false,
        _timer: timer,
        _wanted: wanted,
        _quit: quit,
        handover,
    });
    cx.notify();
    given_up
}

/// What [`start_job`] works with.
pub(crate) struct JobStart {
    pub(crate) tokio_handle: tokio::runtime::Handle,
    pub(crate) queue: Arc<QueueManager>,
    pub(crate) workspace: WeakEntity<Workspace>,
    pub(crate) handover: Handover,
}

/// A job that is ready for the queue: what [`QueueManager::enqueue`] takes.
pub(crate) struct Prepared {
    pub(crate) kind: JobKind,
    pub(crate) plan: Plan,
    pub(crate) priority: i32,
    pub(crate) fs: Arc<dyn FileSystem>,
    pub(crate) state_dir: PathBuf,
    pub(crate) resolver: Option<Arc<dyn ConflictResolver>>,
    /// The job it is the rest of, if that was left open.
    pub(crate) goes_on_with: Option<Interrupted>,
}

impl Prepared {
    /// Opens the job's journal: call it on the core runtime.
    fn enqueue(self, queue: &QueueManager) -> JobId {
        if let Some(interrupted) = self.goes_on_with {
            let (job, closed) = queue.enqueue_resumed(
                interrupted,
                self.plan,
                self.priority,
                self.fs,
                self.state_dir,
                JOB_CONCURRENCY,
                self.resolver,
            );
            // (The new job's journal names it, so it is not offered all the same.)
            tokio::spawn(async move {
                if let Ok(Err(e)) = closed.await {
                    tracing::error!("the journal of a job that is run again stays open: {e}");
                }
            });
            return job;
        }
        queue.enqueue(
            self.kind,
            self.plan,
            self.priority,
            self.fs,
            self.state_dir,
            JOB_CONCURRENCY,
            self.resolver,
        )
    }
}

/// Runs `work`, which prepares a job, on the core runtime, and puts the job
/// in the queue. Until then, `dialog` is [`Planning`] and its fields take no
/// keys and clicks ([`planning_cover`]). `started` is told about the job, and
/// closes the dialog; after a failure, which it says, the dialog is as it was.
///
/// Nothing is done for a dialog that was closed meanwhile. A job that had
/// been handed over to the queue just before is stopped, and that is said
/// ([`stop_late`]).
pub(crate) fn start_job<D: Plans, E: Into<NotPrepared> + Send + 'static>(
    dialog: &mut D,
    start: JobStart,
    work: impl Future<Output = Result<Prepared, E>> + Send + 'static,
    started: impl FnOnce(&mut Workspace, JobId, &mut Context<Workspace>) + 'static,
    window: &mut Window,
    cx: &mut Context<D>,
) {
    let JobStart {
        tokio_handle,
        queue,
        workspace,
        handover,
    } = start;
    let given_up = begin_planning(dialog, handover.clone(), cx);
    Planning::take_the_keyboard(dialog, window, cx);

    let rx = prepare_and_queue(&tokio_handle, queue.clone(), handover, given_up, work);
    cx.spawn_in(window, async move |this, cx| {
        let outcome = outcome_of(rx.await);
        let job = outcome.as_ref().ok().copied();
        // Whether it is still wanted, and something lies over the dialog.
        let covered = this.update_in(cx, |this, window, cx| {
            let planning = this.planning();
            if !planning.is_running() {
                return None;
            }
            match outcome {
                Ok(_) => planning.end(),
                Err(why) => {
                    let destination = why.destination.clone();
                    let found = planning.fail(why);
                    planning.pass_the_keyboard_on(window);
                    if let Some(now) = destination {
                        this.destination_was_replaced(*now, cx);
                    }
                    if let Some(found) = found {
                        this.found(*found, cx);
                    }
                }
            }
            cx.notify();
            Some(this.planning().is_covered(window))
        });
        let Ok(Some(covered)) = covered else {
            if let Some(job) = job {
                tell_stopped_late(&queue, job, &workspace, cx);
            }
            return;
        };
        if let Some(job) = job {
            let _ = workspace.update(cx, |workspace, cx| {
                started(workspace, job, cx);
                workspace.focus_restore_waits = covered;
            });
        }
    })
    .detach();
}

/// The half of [`start_job`] that is on the core runtime. What is returned
/// has no answer if the job was given up, which `given_up` tells the work and
/// `handover` decides.
pub(crate) fn prepare_and_queue<E: Send + 'static>(
    tokio_handle: &tokio::runtime::Handle,
    queue: Arc<QueueManager>,
    handover: Handover,
    given_up: oneshot::Receiver<()>,
    work: impl Future<Output = Result<Prepared, E>> + Send + 'static,
) -> oneshot::Receiver<Result<JobId, E>> {
    let (tx, rx) = oneshot::channel();
    #[cfg(test)]
    let work = {
        let gate = handover.pass_gate();
        async move {
            gate.await;
            work.await
        }
    };
    tokio_handle.spawn(async move {
        let prepared = tokio::select! {
            biased;
            _ = given_up => return,
            prepared = work => prepared,
        };
        let outcome = match prepared {
            // The work may have been in one system call since before it was
            // given up.
            Ok(_) if !handover.hand_over() => return,
            Ok(job) => Ok(handover.queue(&queue, || job.enqueue(&queue))),
            Err(message) => Err(message),
        };
        let _ = tx.send(outcome);
    });
    rx
}

/// Why no plan could be made.
pub(crate) enum NoPlan {
    /// A reason, to be told after what could not be done.
    Because(String),
    /// The folder it goes to is not there, or not the one that was shown.
    DestinationGone {
        why: String,
        kind: JobKind,
        gone: Gone,
        folder: Box<VPath>,
        /// Which one it was.
        was: Option<ShownFolder>,
    },
}

/// What is at the path of the folder a job goes to.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Gone {
    Nothing,
    /// Another folder than the one the panel shows: this one, if that is known.
    Replaced(Option<ShownFolder>),
    /// Another folder than when Duet began, of one that no panel shows.
    ReplacedMeanwhile(Option<ShownFolder>),
    /// One on this computer's own disk, whoever chose the folder: its drive was
    /// taken out.
    OnOwnDisk,
    /// One on another drive, or on the same one mounted again.
    OnAnotherDrive(Option<ShownFolder>),
}

impl Gone {
    fn enter(self) -> Enter {
        let (Gone::Replaced(now) | Gone::ReplacedMeanwhile(now) | Gone::OnAnotherDrive(now)) = self
        else {
            return Enter::TheOneBefore;
        };
        match (self, now) {
            (_, None) => Enter::TheOneBefore,
            (Gone::OnAnotherDrive(_), Some(now)) => Enter::Only(now),
            (_, Some(now)) => Enter::Also(now),
        }
    }
}

impl NoPlan {
    /// Of a job of this `kind`.
    pub(crate) fn of(kind: JobKind, err: &PlannerError) -> Self {
        let why = describe_planner_error(err);
        match err {
            PlannerError::DestinationGone {
                folder,
                replaced,
                was,
                now,
                other_drive,
            } => Self::DestinationGone {
                why,
                kind,
                gone: match (replaced, other_drive) {
                    (false, _) => Gone::Nothing,
                    (true, Some(OtherDrive::System)) => Gone::OnOwnDisk,
                    (true, Some(OtherDrive::Another)) => {
                        Gone::OnAnotherDrive(now.as_deref().copied())
                    }
                    (true, None) => Gone::Replaced(now.as_deref().copied()),
                },
                folder: folder.clone(),
                was: was.as_deref().copied(),
            },
            _ => Self::Because(why),
        }
    }

    /// The same where only the folder `shown` is one a panel shows, and another
    /// one can have been typed.
    pub(crate) fn of_typed(kind: JobKind, err: &PlannerError, shown: Option<&VPath>) -> Self {
        match err {
            PlannerError::DestinationGone {
                folder,
                replaced: true,
                other_drive: None,
                was,
                now,
            } if shown != Some(&**folder) => {
                let name = crate::location::escape_for_display(folder.inner().as_str());
                Self::DestinationGone {
                    why: format!(
                        "The folder \u{201c}{name}\u{201d} was replaced just now, or its drive \
                         taken out or changed"
                    ),
                    kind,
                    gone: Gone::ReplacedMeanwhile(now.as_deref().copied()),
                    folder: folder.clone(),
                    was: was.as_deref().copied(),
                }
            }
            _ => Self::of(kind, err),
        }
    }
}

impl From<String> for NoPlan {
    fn from(why: String) -> Self {
        Self::Because(why)
    }
}

/// Why there is no job, as the user is told.
pub(crate) struct NotPrepared {
    pub(crate) message: String,
    /// The folder it was to go to is not there or was replaced.
    pub(crate) destination: Option<Box<DestinationNow>>,
    /// There can be one, once the user knows this.
    pub(crate) found: Option<Box<Found>>,
}

impl NotPrepared {
    /// `message` is all that is said.
    pub(crate) fn new(message: String) -> Self {
        Self {
            message,
            destination: None,
            found: None,
        }
    }
}

impl From<String> for NotPrepared {
    fn from(why: String) -> Self {
        Self::new(format!("Couldn't plan the operation: {why}"))
    }
}

impl From<NoPlan> for NotPrepared {
    fn from(why: NoPlan) -> Self {
        match why {
            NoPlan::Because(why) => why.into(),
            NoPlan::DestinationGone {
                why,
                kind,
                gone,
                folder,
                was,
            } => {
                let (done, act) = match kind {
                    JobKind::Move => ("moved", "move"),
                    _ => ("copied", "copy"),
                };
                let mut message = format!("{why}. Nothing was {done}.");
                match gone {
                    Gone::Nothing => {}
                    Gone::Replaced(_) => message.push_str(&format!(
                        " Press Enter to {act} into the one the panel shows now, Esc to cancel."
                    )),
                    Gone::ReplacedMeanwhile(_) => message.push_str(&format!(
                        " Press Enter to {act} into the one that is there now, Esc to cancel."
                    )),
                    Gone::OnAnotherDrive(_) => message.push_str(&format!(
                        " Check that it is the right drive. Press Enter to {act} into the folder \
                         that is there now, Esc to cancel."
                    )),
                    // (The same one can also have come back under another number.)
                    Gone::OnOwnDisk => message.push_str(&format!(
                        " Connect the drive again and press Enter. To {act} into what is there \
                         now, press Esc and start again."
                    )),
                }
                Self {
                    message,
                    destination: Some(Box::new(DestinationNow {
                        folder: *folder,
                        was,
                        enter: gone.enter(),
                    })),
                    found: None,
                }
            }
        }
    }
}

impl From<Replaced> for NotPrepared {
    fn from(Replaced(message): Replaced) -> Self {
        Self::new(message)
    }
}

/// `work`, which then makes sure that the files are the ones that were `shown`.
pub(crate) async fn checked<E: From<String> + From<Replaced>, P: Into<E>>(
    shown: Option<AsShown>,
    work: impl Future<Output = Result<Prepared, P>>,
    cancel: CancelToken,
) -> Result<Prepared, E> {
    match shown {
        Some(shown) => shown.after(work, cancel).await,
        None => work.await.map_err(Into::into),
    }
}

/// [`stop_late`], and says so.
pub(crate) fn tell_stopped_late(
    queue: &QueueManager,
    job: JobId,
    workspace: &WeakEntity<Workspace>,
    cx: &mut AsyncApp,
) {
    if let Some((level, message)) = stop_late(queue, job) {
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.push_pending_notice(level, message, cx);
        });
    }
}

/// A child of a dialog's `relative` root. While the dialog's job is being
/// prepared it lies over all of it, has the keyboard and takes the clicks. The
/// keys mean what they mean in a field, as the dialog's Esc does, but there is
/// none. Afterwards it has no size, and passes the keyboard on ([`HeldKeys`]).
pub(crate) fn planning_cover(planning: &Planning) -> Option<impl IntoElement + use<>> {
    let running = planning.is_running();
    let keys = planning.keys.as_ref()?;
    let cover = div()
        .id("dialog-planning")
        .key_context("Input")
        .track_focus(&keys.holder)
        .absolute()
        .when(!running, |cover| cover.size_0())
        .when(running, |cover| {
            cover
                .debug_selector(|| "dialog-planning".into())
                .inset_0()
                .occlude()
        })
        // Else they go on to the window, which moves the focus to a field.
        .on_action(|_: &IndentInline, _, _| {})
        .on_action(|_: &OutdentInline, _, _| {});
    Some(cover)
}

/// The last line of a dialog: its `hint`, and in its place `preparing` when
/// that takes a while. The hint keeps its room, so that nothing moves. Above
/// it is why the last job could not be prepared.
pub(crate) fn hint_or_preparing(
    hint: impl IntoElement,
    planning: &Planning,
    preparing: impl Into<SharedString>,
    tokens: &TokenPalette,
) -> gpui::Div {
    let said = planning.said();
    let preparing = preparing.into();
    let hint = hint.into_any_element();
    let line = div()
        .relative()
        .child(div().when(said, |hint| hint.invisible()).child(hint))
        .when(said, |line| {
            line.child(
                div()
                    .debug_selector(|| preparing.to_string())
                    .absolute()
                    .top_0()
                    .left_0()
                    .whitespace_nowrap()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child(preparing.clone()),
            )
        });
    div()
        .flex()
        .flex_col()
        .gap_2()
        .min_w(px(0.))
        .children(planning.failure().map(|why| {
            div()
                .id("dialog-not-prepared")
                .debug_selector(|| "dialog-not-prepared".into())
                .text_size(px(11.))
                .min_w(px(0.))
                // It may name long paths.
                .max_h(px(120.))
                .overflow_y_scroll()
                .text_color(match planning.is_warning() {
                    true => tokens.color.warning_fg,
                    false => tokens.color.error,
                })
                .children(why.lines().map(|line| div().child(line.to_string())))
        }))
        .child(line)
}

/// Runs `plan` and makes a `kind` job of the resulting [`Plan`]: the work for
/// [`start_job`], on the core runtime.
///
/// `plan` receives the same `Arc<dyn FileSystem>` the job will later be
/// executed against, so a planner that needs to `stat` something
/// (`duet_ops::plan_mkdir`, `duet_ops::plan_hardlink`) and one that needs
/// nothing at all (`duet_ops::plan_rename_in_place`,
/// `duet_ops::plan_symlink`) both fit the same signature -- the latter two
/// simply ignore the argument.
///
/// `priority: 0` ("run now") is fixed here rather
/// than taken as a parameter: every dialog that routes through this helper
/// is a single-target, effectively-instant operation with no queue-versus-
/// run-now choice to offer. `resolver` is passed through because
/// T-5.1.9's conflict engine runs underneath *all* of these -- a rename
/// onto an occupied name, a symlink at a path that already exists -- and
/// without a live resolver those would silently take
/// `PlanOptions::default_conflict` (`Skip`) instead of asking. See
/// `duet_ops::executor`'s own `create_dir_step`/`link_step`/`symlink_step`,
/// each of which already builds a real `ConflictPrompt` for its step kind.
pub(crate) async fn prepare<F, Fut>(
    kind: JobKind,
    state_dir: PathBuf,
    resolver: Arc<dyn ConflictResolver>,
    guard: Option<(FlatSource, Vec<VPath>)>,
    plan: F,
) -> Result<Prepared, NoPlan>
where
    F: FnOnce(Arc<dyn FileSystem>) -> Fut,
    Fut: Future<Output = Result<Plan, PlannerError>>,
{
    // T-6.1.13: entries of a flat listing are checked first (see
    // `crate::flat_source`).
    let flat = guard.as_ref().map(|(flat, _)| flat.clone());
    if let Some((flat, targets)) = guard {
        check_flat(Some(flat), &targets).await?;
    }
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
    let mut plan = plan(Arc::clone(&fs))
        .await
        .map_err(|err| NoPlan::of(kind, &err))?;
    crate::flat_source::confine_plan(flat.as_ref(), &mut plan, fs.as_ref()).await;
    Ok(Prepared {
        kind,
        plan,
        priority: 0,
        fs,
        state_dir,
        resolver: Some(resolver),
        goes_on_with: None,
    })
}

/// The job in the queue, or why there is none.
pub(crate) fn outcome_of<E: Into<NotPrepared>>(
    outcome: Result<Result<JobId, E>, oneshot::error::RecvError>,
) -> Result<JobId, NotPrepared> {
    match outcome {
        Ok(outcome) => outcome.map_err(Into::into),
        Err(_) => Err(NotPrepared::new(NOT_STARTED.to_string())),
    }
}

/// Says in a notice that a job asked for without a dialog, which would say it
/// itself, could not be prepared.
///
/// Goes through `Workspace::push_pending_notice` rather than
/// `window.push_notification` because its call site is an async
/// continuation with no live `Window` (see that method's own doc comment).
pub(crate) fn tell_not_prepared(
    NotPrepared { message, .. }: NotPrepared,
    workspace: &WeakEntity<Workspace>,
    cx: &mut AsyncApp,
) {
    let _ = workspace.update(cx, |workspace, cx| {
        workspace.push_pending_notice(NoticeLevel::Error, message, cx);
    });
}

/// Holds back what [`start_job`] and the deletes start on this thread, for
/// tests.
#[cfg(test)]
pub(crate) mod planning_gate {
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub(crate) enum Where {
        /// The work waits, as for an answer.
        Waiting,
        /// It holds its thread, as a system call does.
        InASystemCall,
        /// The job is handed over and not in the queue yet.
        HandedOver,
    }

    pub(crate) struct Gate {
        at: Where,
        open: AtomicBool,
        inside: AtomicUsize,
        reached: AtomicBool,
    }

    impl Gate {
        fn hold_the_thread(&self) {
            self.reached.store(true, Ordering::SeqCst);
            while !self.open.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        pub(super) fn after_the_handover(&self) {
            if self.at == Where::HandedOver {
                self.hold_the_thread();
            }
        }
    }

    thread_local! {
        static HELD: RefCell<Option<Arc<Gate>>> = const { RefCell::new(None) };
    }

    /// Lets it go on when dropped.
    pub(crate) struct Held(Arc<Gate>);

    pub(crate) fn hold(at: Where) -> Held {
        let gate = Arc::new(Gate {
            at,
            open: AtomicBool::new(false),
            inside: AtomicUsize::new(0),
            reached: AtomicBool::new(false),
        });
        HELD.set(Some(gate.clone()));
        Held(gate)
    }

    impl Drop for Held {
        fn drop(&mut self) {
            self.open();
        }
    }

    impl Held {
        pub(crate) fn open(&self) {
            HELD.set(None);
            self.0.open.store(true, Ordering::SeqCst);
        }

        /// How many wait here.
        pub(crate) fn waiting(&self) -> usize {
            self.0.inside.load(Ordering::SeqCst)
        }

        /// One holds its thread here.
        pub(crate) fn reached(&self) -> bool {
            self.0.reached.load(Ordering::SeqCst)
        }

        /// Everything that was started has ended, after [`Self::open`].
        pub(crate) fn is_over(&self) -> bool {
            Arc::strong_count(&self.0) == 1
        }
    }

    pub(super) fn current() -> Option<Arc<Gate>> {
        HELD.with_borrow(Clone::clone)
    }

    struct Inside(Arc<Gate>);

    impl Drop for Inside {
        fn drop(&mut self) {
            self.0.inside.fetch_sub(1, Ordering::SeqCst);
        }
    }

    pub(super) fn pass(gate: Option<Arc<Gate>>) -> impl Future<Output = ()> + Send + use<> {
        let inside = gate.map(|gate| {
            gate.inside.fetch_add(1, Ordering::SeqCst);
            Inside(gate)
        });
        async move {
            let Some(Inside(gate)) = &inside else {
                return;
            };
            match gate.at {
                Where::Waiting => {
                    while !gate.open.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }
                Where::InASystemCall => gate.hold_the_thread(),
                Where::HandedOver => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use duet_ops::JobReport;

    use super::*;

    /// One of the two comes first, and the other one hears of it.
    #[test]
    fn a_job_is_handed_over_or_given_up() {
        for _ in 0..200 {
            let handover = Handover::new();
            let worker = std::thread::spawn({
                let handover = handover.clone();
                move || handover.hand_over()
            });
            handover.give_up();
            assert!(handover.token().is_cancelled());
            let handed_over = worker.join().unwrap();
            let state = if handed_over { HANDED_OVER } else { GIVEN_UP };
            assert_eq!(handover.state.load(Ordering::SeqCst), state);
            assert!(!handover.hand_over());
        }
    }

    fn ended(outcome: JobOutcome, ran: bool, failed: bool) -> JobState {
        let error = duet_ops::StepFailure {
            step_index: 0,
            path: None,
            kind: duet_types::ErrorKind::Permission,
            message: "no".into(),
        };
        JobState::Terminal {
            outcome,
            report: JobReport {
                started_at: ran.then(|| duet_types::Timestamp::new(1, 0)),
                errors: if failed { vec![error] } else { Vec::new() },
                ..JobReport::default()
            },
        }
    }

    #[test]
    fn a_job_stopped_late_is_told_about_if_it_ran() {
        for kind in [
            JobKind::Copy,
            JobKind::Move,
            JobKind::Delete { permanent: true },
            JobKind::Delete { permanent: false },
            JobKind::CreateDir,
            JobKind::ChangeAttributes,
        ] {
            let text = |state: &JobState| late_text(kind, state);
            let never_ran = ended(JobOutcome::Cancelled, false, false);
            assert_eq!(text(&never_ran), None);
            // It may have stopped by now.
            for state in [
                JobState::Running { current_step: 0 },
                ended(JobOutcome::Cancelled, true, false),
            ] {
                assert!(text(&state).unwrap().contains("Stopping now"));
            }
            let failed = text(&ended(JobOutcome::Failed, true, true)).unwrap();
            assert!(failed.contains("had already finished"), "{failed}");
        }
    }

    #[test]
    fn files_are_in_the_trash_only_if_all_of_them_are() {
        let text = |state| late_text(JobKind::Delete { permanent: false }, &state).unwrap();
        let all = text(ended(JobOutcome::Completed, true, false));
        assert!(all.contains("the files are already in the trash"), "{all}");
        for state in [
            ended(JobOutcome::Failed, true, true),
            ended(JobOutcome::Completed, true, true),
            ended(JobOutcome::CompletedWithSkips, true, false),
        ] {
            let text = text(state);
            assert!(text.contains("the delete had already finished"), "{text}");
        }
    }

    #[test]
    fn what_changed_the_originals_is_said_until_dismissed() {
        for (kind, stays) in [
            (JobKind::Move, true),
            (JobKind::Delete { permanent: true }, true),
            (JobKind::Delete { permanent: false }, true),
            (JobKind::Copy, false),
            (JobKind::CreateDir, false),
            (JobKind::ChangeAttributes, false),
        ] {
            let level = late_level(kind);
            assert_eq!(level == NoticeLevel::WarningThatStays, stays, "{kind:?}");
        }
    }
}
