// SPDX-License-Identifier: MIT
//! The off-UI-thread "plan it, then enqueue it" half every operation
//! dialog in this crate shares, plus the toast-on-failure reporting half
//! that bridges the result back onto GPUI.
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
//! [`plan_and_enqueue`] is the work itself, parameterised on the part that
//! differs between callers: which planner to call and with what.
//!
//! [`report_job_outcome`] is T-5.2.6's own `report_delete_job_outcome`,
//! moved here and renamed -- nothing about it was ever delete-specific
//! (it matches on `Result<Result<JobId, String>, RecvError>` and toasts
//! the two failure arms), and it is exactly what all six dialogs' GPUI-side
//! continuations need.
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
//! destination, Shift+F6's stem, both link dialogs' link path): each one
//! is pre-filled with something the user is expected to *extend*
//! (`.../newdir` -> type the new segment; the source's basename -> tweak
//! it), not retype from scratch, so the cursor belongs at the end, ready
//! to keep typing or backspace. UAT (T-5.2.7, post-merge): F7 shipped with
//! the cursor sitting at the very start of the pre-filled directory path,
//! forcing an End keypress (or a mouse click) before typing the new
//! folder name would land in the right place at all.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use duet_ops::{ConflictResolver, JobId, JobKind, Plan, PlannerError, QueueManager};
use duet_types::VPath;
use duet_vfs::{FileSystem, LocalFs};
use duet_widgets::input::{IndentInline, InputState, OutdentInline, Position};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AsyncApp, Context, FocusHandle, InteractiveElement as _, IntoElement, ParentElement as _,
    Styled as _, Task, WeakEntity, Window, div, px,
};
use tokio::sync::oneshot;

use crate::copy_move_dialog::{JOB_CONCURRENCY, describe_planner_error};
use crate::flat_source::{FlatSource, check_flat};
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
const SAID_AFTER: Duration = Duration::from_millis(150);

/// A dialog's job is being prepared, off the UI thread: Enter was pressed,
/// and what the dialog said then is what the job does. Dropping this gives it
/// up. Kept in [`Plans::planning`].
pub(crate) struct Planning {
    /// It has taken [`SAID_AFTER`].
    said: bool,
    _timer: Task<()>,
    /// The work stops once this is gone.
    _wanted: oneshot::Sender<()>,
    held: Option<HeldKeys>,
}

#[cfg(test)]
impl Planning {
    /// The dialog says that it takes a while.
    pub(crate) fn said(&self) -> bool {
        self.said
    }
}

/// The keyboard, taken away from a dialog's fields.
struct HeldKeys {
    holder: FocusHandle,
    /// What had it.
    field: Option<FocusHandle>,
}

/// A dialog that prepares a job on Enter.
pub(crate) trait Plans: Sized + 'static {
    fn planning(&mut self) -> &mut Option<Planning>;
}

/// Marks `dialog`'s job as being prepared. What is returned ends once that is
/// given up.
pub(crate) fn begin_planning<D: Plans>(
    dialog: &mut D,
    cx: &mut Context<D>,
) -> oneshot::Receiver<()> {
    let (wanted, given_up) = oneshot::channel();
    let timer = cx.spawn(async move |this, cx| {
        cx.background_executor().timer(SAID_AFTER).await;
        let _ = this.update(cx, |this, cx| {
            if let Some(planning) = this.planning() {
                planning.said = true;
                cx.notify();
            }
        });
    });
    *dialog.planning() = Some(Planning {
        said: false,
        _timer: timer,
        _wanted: wanted,
        held: None,
    });
    cx.notify();
    given_up
}

/// What [`start_job`] works with.
pub(crate) struct JobStart {
    pub(crate) tokio_handle: tokio::runtime::Handle,
    pub(crate) queue: Arc<QueueManager>,
    pub(crate) workspace: WeakEntity<Workspace>,
}

/// Runs `work`, which prepares a job and puts it in the queue, on the core
/// runtime. Until it ends, `dialog` is [`Planning`] and its fields take no
/// keys and clicks ([`planning_cover`]). `started` is told about the job, and
/// closes the dialog; after a failure, which is said, the dialog is as it was.
///
/// Nothing is done for a dialog that was closed meanwhile: `work` stops, and
/// a job that had just got into the queue is cancelled.
pub(crate) fn start_job<D: Plans>(
    dialog: &mut D,
    start: JobStart,
    work: impl Future<Output = Result<JobId, String>> + Send + 'static,
    started: impl FnOnce(&mut Workspace, JobId, &mut Context<Workspace>) + 'static,
    window: &mut Window,
    cx: &mut Context<D>,
) {
    let JobStart {
        tokio_handle,
        queue,
        workspace,
    } = start;
    let given_up = begin_planning(dialog, cx);
    let holder = cx.focus_handle();
    let field = window.focused(cx);
    window.focus(&holder);
    if let Some(planning) = dialog.planning() {
        planning.held = Some(HeldKeys { holder, field });
    }

    let (tx, rx) = oneshot::channel();
    #[cfg(test)]
    let work = {
        let gate = planning_gate::current();
        async move {
            planning_gate::pass(gate).await;
            work.await
        }
    };
    tokio_handle.spawn(async move {
        tokio::select! {
            biased;
            _ = given_up => {}
            outcome = work => {
                let _ = tx.send(outcome);
            }
        }
    });

    cx.spawn_in(window, async move |this, cx| {
        let outcome = rx.await;
        let job = outcome.as_ref().ok().and_then(|o| o.as_ref().ok()).copied();
        let wanted = this.update_in(cx, |this, window, cx| {
            let planning = this.planning().take()?;
            // Unless something else has the keyboard now.
            if let (None, Some(held)) = (job, planning.held)
                && held.holder.is_focused(window)
                && let Some(field) = held.field
            {
                window.focus(&field);
            }
            cx.notify();
            Some(())
        });
        if !matches!(wanted, Ok(Some(()))) {
            if let Some(job) = job {
                let _ = queue.cancel(job);
            }
            return;
        }
        if report_job_outcome(outcome, &workspace, cx)
            && let Some(job) = job
        {
            let _ = workspace.update(cx, |workspace, cx| started(workspace, job, cx));
        }
    })
    .detach();
}

/// Lies over a dialog, a child of its `relative` root, while its job is being
/// prepared: it has the keyboard and takes the clicks. The keys mean what
/// they mean in a field, as the dialog's Esc does, but there is none.
pub(crate) fn planning_cover(planning: &Option<Planning>) -> Option<impl IntoElement + use<>> {
    let held = planning.as_ref()?.held.as_ref()?;
    let cover = div()
        .id("dialog-planning")
        .debug_selector(|| "dialog-planning".into())
        .key_context("Input")
        .track_focus(&held.holder)
        .absolute()
        .inset_0()
        .occlude()
        // Else they go on to the window, which moves the focus to a field.
        .on_action(|_: &IndentInline, _, _| {})
        .on_action(|_: &OutdentInline, _, _| {});
    Some(cover)
}

/// The last line of a dialog: its `hint`, and in its place `preparing` when
/// that takes a while. The hint keeps its room, so that nothing moves.
pub(crate) fn hint_or_preparing(
    hint: impl IntoElement,
    planning: &Option<Planning>,
    preparing: &'static str,
    tokens: &TokenPalette,
) -> gpui::Div {
    let said = planning.as_ref().is_some_and(|planning| planning.said);
    let hint = hint.into_any_element();
    div()
        .relative()
        .child(div().when(said, |hint| hint.invisible()).child(hint))
        .when(said, |line| {
            line.child(
                div()
                    .debug_selector(|| preparing.into())
                    .absolute()
                    .top_0()
                    .left_0()
                    .whitespace_nowrap()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child(preparing),
            )
        })
}

/// Runs `plan` and, if it succeeds, enqueues the resulting [`Plan`] as a
/// `kind` job: the work for [`start_job`], on the core runtime.
///
/// `plan` receives the same `Arc<dyn FileSystem>` the job will later be
/// executed against, so a planner that needs to `stat` something
/// (`duet_ops::plan_mkdir`, `duet_ops::plan_hardlink`) and one that needs
/// nothing at all (`duet_ops::plan_rename_in_place`,
/// `duet_ops::plan_symlink`) both fit the same signature -- the latter two
/// simply ignore the argument.
///
/// `priority: 0` ("run now") and [`JOB_CONCURRENCY`] are fixed here rather
/// than taken as parameters: every dialog that routes through this helper
/// is a single-target, effectively-instant operation with no queue-versus-
/// run-now choice to offer. `resolver` is passed through because
/// T-5.1.9's conflict engine runs underneath *all* of these -- a rename
/// onto an occupied name, a symlink at a path that already exists -- and
/// without a live resolver those would silently take
/// `PlanOptions::default_conflict` (`Skip`) instead of asking. See
/// `duet_ops::executor`'s own `create_dir_step`/`link_step`/`symlink_step`,
/// each of which already builds a real `ConflictPrompt` for its step kind.
pub(crate) async fn plan_and_enqueue<F, Fut>(
    kind: JobKind,
    queue: Arc<QueueManager>,
    state_dir: PathBuf,
    resolver: Arc<dyn ConflictResolver>,
    guard: Option<(FlatSource, Vec<VPath>)>,
    plan: F,
) -> Result<JobId, String>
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
        .map_err(|err| describe_planner_error(&err))?;
    crate::flat_source::confine_plan(flat.as_ref(), &mut plan, fs.as_ref()).await;
    Ok(queue.enqueue(
        kind,
        plan,
        0,
        fs,
        state_dir,
        JOB_CONCURRENCY,
        Some(resolver),
    ))
}

/// Surfaces a [`start_job`] (or
/// `crate::delete_dialog::spawn_delete_job`) outcome as a toast when it
/// failed, and reports whether the job was actually enqueued -- `true`
/// meaning the caller's dialog should now close.
///
/// Goes through `Workspace::push_pending_notice` rather than
/// `window.push_notification` because every call site is an async
/// continuation with no live `Window` (see that method's own doc comment).
pub(crate) fn report_job_outcome(
    outcome: Result<Result<JobId, String>, tokio::sync::oneshot::error::RecvError>,
    workspace: &WeakEntity<Workspace>,
    cx: &mut AsyncApp,
) -> bool {
    match outcome {
        Ok(Ok(_job_id)) => true,
        Ok(Err(message)) => {
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.push_pending_notice(
                    NoticeLevel::Error,
                    format!("Couldn't plan the operation: {message}"),
                    cx,
                );
            });
            false
        }
        Err(_) => {
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.push_pending_notice(
                    NoticeLevel::Error,
                    crate::dialog_job::NOT_STARTED.to_string(),
                    cx,
                );
            });
            false
        }
    }
}

/// Holds back what [`start_job`] and the delete dialog start on this thread,
/// for tests.
#[cfg(test)]
pub(crate) mod planning_gate {
    use std::cell::RefCell;
    use std::sync::Arc;

    use tokio::sync::Semaphore;

    thread_local! {
        static HELD: RefCell<Option<Arc<Semaphore>>> = const { RefCell::new(None) };
    }

    /// Lets it go on when dropped.
    pub(crate) struct Held(Arc<Semaphore>);

    pub(crate) fn hold() -> Held {
        let gate = Arc::new(Semaphore::new(0));
        HELD.set(Some(gate.clone()));
        Held(gate)
    }

    impl Drop for Held {
        fn drop(&mut self) {
            HELD.set(None);
            self.0.close();
        }
    }

    impl Held {
        /// How many wait here.
        pub(crate) fn waiting(&self) -> usize {
            // One is `HELD`'s, one this.
            Arc::strong_count(&self.0) - 2
        }
    }

    pub(crate) fn current() -> Option<Arc<Semaphore>> {
        HELD.with_borrow(Clone::clone)
    }

    pub(crate) async fn pass(gate: Option<Arc<Semaphore>>) {
        if let Some(gate) = gate {
            let _ = gate.acquire().await;
        }
    }
}
