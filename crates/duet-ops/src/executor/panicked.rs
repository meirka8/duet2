// SPDX-License-Identifier: MIT
//! What a panic does to a job: a mistake in the code of a step, of a backend or of
//! whoever answers its questions.
//!
//! The step fails, and the job stops as it does when a drive is gone
//! (`crate::anchor`): what is being copied stops, the rest is reported as not
//! attempted, and nothing gated on the step runs, so no source goes whose copy did
//! not succeed. What the step held (turns, slots, its place in a window or group)
//! goes with it.
//!
//! What it left on disk nobody knows, as after a crash. So the journal is left as
//! after one: the step has no `Completion`, the job no `JobFinished`, and the next
//! start offers to go on with it (`docs/crash-safety.md`, "A step that panics").

use std::any::Any;

use super::*;

/// What `panic` said, for people: its first line, and not all of a long one.
pub(crate) fn what(panic: &(dyn Any + Send)) -> String {
    let said = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .and_then(|said| said.lines().next())
        .unwrap_or("no more is known");
    said.chars().take(200).collect()
}

/// The result of a task a step waited for. A panic of that is the step's.
pub(super) fn result_of<T>(work: std::result::Result<T, tokio::task::JoinError>) -> T {
    work.unwrap_or_else(|e| match e.try_into_panic() {
        Ok(panic) => std::panic::resume_unwind(panic),
        Err(e) => panic!("{e}"),
    })
}

/// `step` panicked, and `what` is what that said.
pub(super) fn stop_job(
    ctx: &ExecutorContext,
    step_index: u32,
    step: &Step,
    what: &str,
) -> StepOutcome {
    stop_after(ctx, step, what);
    ctx.counters.abandon(step);
    let failure = StepFailure {
        step_index,
        path: step_primary_path(step),
        kind: ErrorKind::Fatal,
        message: format!(
            "a mistake in Duet stopped the job here ({what}). {}",
            goes_on(ctx.kind)
        ),
    };
    let outcome = StepOutcome::Failed(failure.clone());
    // (Whatever happened to the others' lock.)
    ctx.outcomes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(step_index, outcome.clone());
    let _ = ctx.events.send(JobEvent::StepFailed {
        job_id: ctx.job_id,
        failure,
    });
    outcome
}

/// Both take the job over from its journal ([`crate::run_again`]).
const GOES_ON: &str = "\u{201c}Re-run failed\u{201d} goes on with it now; otherwise Duet offers \
                       to do that the next time it starts. A file it had begun to replace is left \
                       alone then, and named: that can be many.";

/// The same for a job that deletes nothing more.
const LISTS_THE_REST: &str = "\u{201c}Re-run failed\u{201d} lists what is left and deletes nothing \
                              more; otherwise Duet offers that list the next time it starts.";

fn goes_on(kind: JobKind) -> &'static str {
    match kind.deletes_for_good() {
        true => LISTS_THE_REST,
        false => GOES_ON,
    }
}

/// The job stops at `step`, which has failed: something panicked.
pub(super) fn stop_after(ctx: &ExecutorContext, step: &Step, what: &str) {
    ctx.own.broken.store(true, Ordering::Relaxed);
    let path = step_primary_path(step);
    let name = path.as_ref().and_then(|path| path.inner().file_name());
    let at = name.map_or_else(String::new, |name| format!(" at \u{201c}{name}\u{201d}"));
    ctx.guard
        .stop(format!("a mistake in Duet stopped the job{at} ({what})"));
}

/// The job itself panicked, between two steps, and
/// `what` is what that said: it ends with what `report` has. `left_open`: see
/// [`JobReport::left_open`].
#[allow(clippy::too_many_arguments)]
pub(super) async fn end_job(
    job_id: JobId,
    kind: JobKind,
    what: String,
    journal: &JournalHandle,
    events: &mpsc::UnboundedSender<JobEvent>,
    control: &ExecutionControl,
    report: &mut JobReport,
    left_open: JobId,
) {
    report.was_cancelled = control.state() == ControlState::Cancelled;
    // Whatever of it still runs.
    control.cancel();
    control.published().settle();
    journal.let_go().await;
    let then = match report.started_at {
        Some(_) => format!(" {}", goes_on(kind)),
        None => String::new(),
    };
    report.left_open = Some(left_open);
    report.errors.push(StepFailure {
        // (No step's.)
        step_index: u32::MAX,
        path: None,
        kind: ErrorKind::Fatal,
        message: format!("a mistake in Duet stopped the job ({what}).{then}"),
    });
    report.finished_at = Some(Timestamp::from(SystemTime::now()));
    let _ = events.send(JobEvent::Finished {
        job_id,
        outcome: JobOutcome::Failed,
        report: Box::new(report.clone()),
    });
}
