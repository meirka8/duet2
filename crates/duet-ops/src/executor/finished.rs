// SPDX-License-Identifier: MIT
//! What a finished copy is still to get: its mode, owner, group and access list.
//!
//! Until its `SetMeta`, which runs after the last file of the job, a copy or a new
//! folder is open to nobody who could not get at the source
//! ([`Plan::private_until_the_end`], [`crate::planner::folder_made_with`]). So a job
//! that is cancelled may not just stop: what it did finish would stay closed to
//! people who are to have it, a file they shared that was replaced too. Nor may one
//! whose source is gone.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duet_types::{ErrorKind, MetaPatch, VPath};
use duet_vfs::Mode;
use futures_util::StreamExt as _;
use tokio::time::Instant;

use super::{
    ControlState, ExecutorContext, INTENT_WINDOW, apply_outcome, copy_partial_name,
    folders::is_left_alone, set_meta_step, step_primary_path,
};
use crate::StepOutcome;
use crate::job::{JobKind, JobReport, SkipEntry, StepFailure};
use crate::journal::JournalRecord;
use crate::plan::{Plan, made_with};
use crate::planner::ACL_ACCESS_XATTR;
use crate::recovery::producer_of;
use crate::step::Step;

/// How many entries get their mode at once: on a network drive each waits for some
/// answers.
const AT_ONCE: usize = 8;

/// How long all of it may take.
const NO_LONGER_THAN: Duration = Duration::from_secs(5);

/// How often a call that does not return is asked about.
const LOOK_EVERY: Duration = Duration::from_millis(50);

/// How the failure of a `SetMeta` begins that a job had left at its end.
pub const PERMISSIONS_NOT_SET: &str = "Permissions may not be set, so perhaps only you can read \
                                       this: ";

/// Whether `failure` is that a finished copy may have stayed closed to others, as the job
/// ended before it could be opened to them. A re-run does that.
pub fn is_left_closed(failure: &StepFailure) -> bool {
    failure.message.starts_with(PERMISSIONS_NOT_SET)
}

/// Runs the `SetMeta` of everything the job finished that is not as open yet as it
/// is to be, or whose source it has removed, which was the last to know its times:
/// a job that was cancelled, or lost its source. The others are left, as such a job
/// is to end soon. Nothing is tried again, and nothing more begun once a drive does
/// not answer. After [`NO_LONGER_THAN`], or when the user cancels it again, a call that
/// has not returned is not waited for either. What is not done is in the report, and
/// is no reason to offer the job for a resume.
pub(super) async fn give_their_modes(ctx: &ExecutorContext, plan: &Plan, report: &mut JobReport) {
    if !matches!(ctx.kind, JobKind::Copy | JobKind::Move) {
        return;
    }
    let was_cancelled = ctx.control.state() == ControlState::Cancelled;
    ctx.control.begin_closing();
    let moved = moved(ctx, plan);
    // A folder after what is in it: its own mode can keep the job out.
    let depth = |i: u32| {
        let path = step_primary_path(&plan.steps[i as usize]);
        path.map_or(0, |path| path.inner().components().count())
    };
    let mut due: Vec<(usize, u32)> = (0..plan.steps.len() as u32)
        .filter(|&i| is_due(ctx, plan, i, &moved))
        .map(|i| (depth(i), i))
        .collect();
    due.sort_by_key(|&(depth, i)| (Reverse(depth), i));

    let closing = Closing {
        ctx,
        plan,
        was_cancelled,
        until: Instant::now() + NO_LONGER_THAN,
        failed: Mutex::default(),
        is_given_up: Arc::default(),
    };
    for window in due.chunks(INTENT_WINDOW) {
        if closing.is_over().is_none() {
            let intents = window.iter().map(|&(_, i)| JournalRecord::Intent {
                step_index: i,
                step: plan.steps[i as usize].clone(),
                partial_name: copy_partial_name(&plan.steps[i as usize]),
            });
            if let Err(e) = ctx.journal.append_all(intents.collect()).await {
                closing.fail(format!("couldn't write the job's record: {e}"));
            }
        }
        for level in window.chunk_by(|a, b| a.0 == b.0) {
            let all: Vec<_> = level.iter().map(|&(_, i)| closing.one(i)).collect();
            let mut all = futures_util::stream::iter(all).buffer_unordered(AT_ONCE);
            while let Some((i, outcome)) = all.next().await {
                ctx.outcomes.lock().unwrap().insert(i, outcome.clone());
                ctx.journal.append_nowait(JournalRecord::Completion {
                    step_index: i,
                    not_tried: false,
                    outcome: outcome.clone(),
                    made: None,
                });
                apply_outcome(report, i, &plan.steps[i as usize], outcome);
            }
        }
    }
}

/// One [`give_their_modes`].
struct Closing<'a> {
    ctx: &'a ExecutorContext,
    plan: &'a Plan,
    was_cancelled: bool,
    until: Instant,
    /// Why nothing more is begun, if it is not the time or the user.
    failed: Mutex<Option<String>>,
    /// Nothing is begun any more by a call that returns after all.
    is_given_up: Arc<AtomicBool>,
}

impl Closing<'_> {
    fn fail(&self, reason: String) {
        self.failed.lock().unwrap().get_or_insert(reason);
    }

    /// Why nothing is waited for any more.
    fn has_ended(&self) -> Option<String> {
        if self.ctx.control.is_cut_short() {
            let why = match self.was_cancelled {
                true => "you cancelled again.",
                false => "you cancelled the job.",
            };
            return Some(why.to_string());
        }
        let seconds = NO_LONGER_THAN.as_secs();
        (Instant::now() >= self.until)
            .then(|| format!("setting them took more than {seconds} seconds. Re-run sets them."))
    }

    fn is_over(&self) -> Option<String> {
        let failed = self.failed.lock().unwrap().clone();
        failed
            .or_else(|| self.ctx.guard.halted_for_more_than_a_source())
            .or_else(|| self.has_ended())
    }

    async fn end(&self) -> String {
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            if let Some(reason) = self.has_ended() {
                return reason;
            }
        }
    }

    async fn one(&self, i: u32) -> (u32, StepOutcome) {
        let not_done = |kind: ErrorKind, reason: &dyn std::fmt::Display| {
            let failure = StepFailure {
                step_index: i,
                path: step_primary_path(&self.plan.steps[i as usize]),
                kind,
                message: format!("{PERMISSIONS_NOT_SET}{reason}"),
            };
            (i, StepOutcome::Failed(failure))
        };
        if let Some(reason) = self.is_over() {
            return not_done(ErrorKind::Fatal, &reason);
        }
        // On a thread of its own, which a call of a local drive blocks.
        let (ctx, given_up) = (self.ctx.clone(), self.is_given_up.clone());
        let runtime = tokio::runtime::Handle::current();
        let work = duet_vfs::until_given_up(given_up, async move { give(&ctx, i).await });
        let done = tokio::select! {
            biased;
            done = tokio::task::spawn_blocking(move || runtime.block_on(work)) => done,
            reason = self.end() => {
                self.is_given_up.store(true, Ordering::SeqCst);
                return not_done(ErrorKind::Fatal, &reason);
            }
        };
        match done {
            Ok(Ok(())) => (i, StepOutcome::Succeeded),
            Ok(Err(e)) => {
                if e.kind().is_retryable() {
                    self.fail(e.to_string());
                }
                not_done(e.kind(), &e)
            }
            Err(e) => {
                let what = match e.try_into_panic() {
                    Ok(panic) => super::panicked::what(&*panic),
                    Err(e) => e.to_string(),
                };
                let what = format!("a mistake in Duet ({what})");
                self.fail(what.clone());
                not_done(ErrorKind::Fatal, &what)
            }
        }
    }
}

async fn give(ctx: &ExecutorContext, step_index: u32) -> duet_types::Result<()> {
    let step = &ctx.plan.steps[step_index as usize];
    let Step::SetMeta {
        target,
        patch,
        depends_on,
    } = step
    else {
        return Ok(());
    };
    duet_vfs::failpoint::hit("step.before_effect", u64::from(step_index));
    ctx.guard
        .check_step(&*ctx.fs, step, &ctx.plan.steps)
        .await?;
    let target = ctx.own.follow(&ctx.plan, *depends_on, target);
    let mut patch = patch.clone();
    // The user may copy the rest into it later.
    if let Some(mode) = patch.mode.filter(|mode| mode & 0o200 == 0)
        && ctx.fs.stat(&target, false).await?.is_dir()
    {
        patch.mode = Some(mode | 0o200);
    }
    // (A backend may not ask.)
    duet_vfs::go_on(&target)?;
    set_meta_step(ctx, step_index, &target, &patch).await?;
    duet_vfs::failpoint::hit("step.after_effect", u64::from(step_index));
    Ok(())
}

/// The steps that made the copies of what the job has removed by now.
fn moved(ctx: &ExecutorContext, plan: &Plan) -> HashSet<u32> {
    let outcomes = ctx.outcomes.lock().unwrap();
    let removed = plan.steps.iter().enumerate().filter_map(|(i, step)| {
        let Step::Remove {
            depends_on: Some(gate),
            ..
        } = step
        else {
            return None;
        };
        let is_done = matches!(outcomes.get(&(i as u32)), Some(StepOutcome::Succeeded));
        is_done.then(|| producer_of(plan, *gate))
    });
    removed.collect()
}

/// Whether step `i` is the `SetMeta` of something finished that was made with less, or
/// that was `moved`.
fn is_due(ctx: &ExecutorContext, plan: &Plan, i: u32, moved: &HashSet<u32>) -> bool {
    let Step::SetMeta {
        patch, depends_on, ..
    } = &plan.steps[i as usize]
    else {
        return false;
    };
    let outcomes = ctx.outcomes.lock().unwrap();
    if outcomes.contains_key(&i) || is_left_alone(ctx, i as usize) {
        return false;
    }
    // Of what an earlier run of the job finished, it has no step any more.
    let Some(made_by) = depends_on else {
        return !is_made_as_it_stays(patch, Mode::DEFAULT_FILE);
    };
    if !matches!(outcomes.get(made_by), Some(StepOutcome::Succeeded)) {
        return false;
    }
    if moved.contains(made_by) {
        return true;
    }
    match plan.steps.get(*made_by as usize) {
        Some(Step::CreateDir { mode, .. }) => {
            !is_made_as_it_stays(patch, mode.map_or(Mode::DEFAULT_DIR, Mode::new))
        }
        _ => !is_made_as_it_stays(patch, made_with(patch)),
    }
}

/// Whether something made with `made` lets in all that it is to let in.
fn is_made_as_it_stays(patch: &MetaPatch, made: Mode) -> bool {
    let has_list = patch.set_xattrs.contains_key(ACL_ACCESS_XATTR);
    !has_list && patch.mode.unwrap_or(0) & 0o7777 & !made.bits() == 0
}

/// What to tell the user of `target`, which has got `patch`: it is closed to somebody
/// who can get at the source, as its group or access list could not be kept
/// (`FileSystem::set_meta`). Somebody who could only write to it is not mentioned,
/// nor a filesystem that keeps no modes and lets everybody in anyway.
///
/// # Errors
/// `target` could not be looked at: the step fails with that, as it is not known
/// whom it lets in (a drive that went away, for one, says nothing else).
pub(super) async fn closed_to_somebody(
    ctx: &ExecutorContext,
    step_index: u32,
    target: &VPath,
    patch: &MetaPatch,
) -> duet_types::Result<Option<SkipEntry>> {
    if !matches!(ctx.kind, JobKind::Copy | JobKind::Move) {
        return Ok(None);
    }
    let (Some(mode), Some(gid)) = (patch.mode, patch.gid) else {
        return Ok(None);
    };
    let list = patch.set_xattrs.get(ACL_ACCESS_XATTR);
    if list.is_none() && (mode >> 3 ^ mode) & 0o5 == 0 {
        return Ok(None);
    }
    let now = ctx.fs.stat(target, false).await?;
    let Some(mode_now) = now.mode else {
        return Ok(None);
    };
    let is_closed = mode & 0o55 & !mode_now != 0;
    let other_group = now.gid != Some(gid);
    let has_none = now.acl.as_ref().is_none_or(Vec::is_empty);
    let what = match list {
        Some(list) if !list.is_empty() && now.acl.as_ref() == Some(list) => return Ok(None),
        Some(_) if has_none && is_closed => "Its list of who may read it couldn't be kept.".into(),
        Some(_) if has_none => return Ok(None),
        _ if other_group && (is_closed || list.is_some()) => {
            format!("Its group (number {gid}) couldn't be set.")
        }
        _ => return Ok(None),
    };
    let who = match (mode_now & 0o77, ctx.kind) {
        (0, JobKind::Move) => "Only you can read it.",
        (0, _) => "Only you can read the copy.",
        (_, JobKind::Move) => "Fewer people can read it than before.",
        _ => "Fewer people can read the copy than the original.",
    };
    Ok(Some(SkipEntry {
        step_index,
        path: target.clone(),
        reason: format!("{what} {who}"),
    }))
}
