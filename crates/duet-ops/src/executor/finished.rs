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

use duet_types::{ErrorKind, MetaPatch, Metadata, VPath, VfsError};
use duet_vfs::Mode;
use futures_util::StreamExt as _;
use tokio::time::Instant;

use super::{
    ExecutorContext, INTENT_WINDOW, apply_outcome, copy_partial_name, not_attempted, set_meta_step,
    step_primary_path,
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

/// `existing` is where `CreateDir` number `step_index` was to make `dest`. It is the
/// user's, which the job only puts something into, and keeps its mode, access list and
/// times: its `SetMeta` is left out, also by a resume and a re-run. An earlier run of the
/// job can have made it, though, and not have got to say so: with this mode then, or
/// the one it is to have.
pub(super) fn was_there(
    ctx: &ExecutorContext,
    step_index: u32,
    dest: &VPath,
    made_with: Option<u32>,
    existing: &Metadata,
) {
    let mut all = ctx.own.were_there.lock().unwrap();
    if all.contains(dest) {
        return;
    }
    let is = |mode: Option<u32>| {
        let both = mode.zip(existing.mode);
        both.is_some_and(|(mode, now)| (mode ^ now) & 0o777 == 0)
    };
    let is_finished = || {
        let mut steps = ctx.plan.steps.iter();
        steps.any(|step| match step {
            Step::SetMeta {
                patch,
                depends_on: Some(made_by),
                ..
            } if *made_by == step_index => {
                let list = patch.set_xattrs.get(ACL_ACCESS_XATTR);
                is(patch.mode) && list == existing.acl.as_ref()
            }
            _ => false,
        })
    };
    let has_run_before = ctx.plan.were_there.is_some();
    if has_run_before && (is(made_with) && existing.acl.is_none() || is_finished()) {
        return;
    }
    all.insert(dest.clone());
    ctx.journal
        .append_nowait(JournalRecord::WasThere { step_index });
}

/// Whether step `index` is the `SetMeta` of a folder of the user's ([`was_there`]).
pub(super) fn is_left_alone(ctx: &ExecutorContext, index: usize) -> bool {
    let Step::SetMeta { target, .. } = &ctx.plan.steps[index] else {
        return false;
    };
    ctx.own.were_there.lock().unwrap().contains(target)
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
    ctx.control.begin_closing();
    let until = Instant::now() + NO_LONGER_THAN;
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

    let failed: Mutex<Option<String>> = Mutex::new(None);
    let ended = || {
        if ctx.control.is_cut_short() {
            return Some("the job was cancelled while it set the permissions".to_string());
        }
        let seconds = NO_LONGER_THAN.as_secs();
        (Instant::now() >= until).then(|| {
            format!("the job had ended, and setting the permissions took over {seconds} s")
        })
    };
    let over = || {
        let failed = failed.lock().unwrap().clone();
        failed
            .or_else(|| ctx.guard.halted_for_more_than_a_source())
            .or_else(ended)
    };
    let end = async || {
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            if let Some(reason) = ended() {
                return reason;
            }
        }
    };
    // Nothing is begun any more by a call that returns after all.
    let is_given_up = Arc::new(AtomicBool::new(false));
    for window in due.chunks(INTENT_WINDOW) {
        if over().is_none() {
            let intents = window.iter().map(|&(_, i)| JournalRecord::Intent {
                step_index: i,
                step: plan.steps[i as usize].clone(),
                partial_name: copy_partial_name(&plan.steps[i as usize]),
            });
            if let Err(e) = ctx.journal.append_all(intents.collect()).await {
                let reason = format!("couldn't write the job's record: {e}");
                failed.lock().unwrap().get_or_insert(reason);
            }
        }
        let one = async |i: u32| {
            let step = &plan.steps[i as usize];
            if let Some(reason) = over() {
                return (i, not_attempted(i, step, &reason));
            }
            // On a thread of its own, which a call of a local drive blocks.
            let (all, given_up) = (ctx.clone(), is_given_up.clone());
            let runtime = tokio::runtime::Handle::current();
            let work = move || runtime.block_on(give(&all, i, &given_up));
            let done = tokio::select! {
                biased;
                done = tokio::task::spawn_blocking(work) => done,
                reason = end() => {
                    is_given_up.store(true, Ordering::SeqCst);
                    let kind = ErrorKind::Fatal;
                    let message = format!("not known to be done: {reason}");
                    let path = step_primary_path(step);
                    let failure = StepFailure { step_index: i, path, kind, message };
                    return (i, StepOutcome::Failed(failure));
                }
            };
            let done = done.unwrap_or_else(|panicked| {
                let what = format!("a mistake in Duet ({panicked})");
                Err(Box::new(VfsError::new(ErrorKind::Fatal, what)))
            });
            let Err(e) = done else {
                return (i, StepOutcome::Succeeded);
            };
            if e.kind().is_retryable() {
                let reason = format!("the job had ended, and before: {e}");
                failed.lock().unwrap().get_or_insert(reason);
            }
            let failure = StepFailure {
                step_index: i,
                path: step_primary_path(step),
                kind: e.kind(),
                message: e.to_string(),
            };
            (i, StepOutcome::Failed(failure))
        };
        for level in window.chunk_by(|a, b| a.0 == b.0) {
            let all: Vec<_> = level.iter().map(|&(_, i)| one(i)).collect();
            let mut all = futures_util::stream::iter(all).buffer_unordered(AT_ONCE);
            while let Some((i, outcome)) = all.next().await {
                ctx.outcomes.lock().unwrap().insert(i, outcome.clone());
                ctx.journal.append_nowait(JournalRecord::Completion {
                    step_index: i,
                    outcome: outcome.clone(),
                });
                apply_outcome(report, i, &plan.steps[i as usize], outcome);
            }
        }
    }
}

async fn give(
    ctx: &ExecutorContext,
    step_index: u32,
    is_given_up: &AtomicBool,
) -> duet_types::Result<()> {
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
    if is_given_up.load(Ordering::SeqCst) {
        return Ok(());
    }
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
pub(super) async fn closed_to_somebody(
    ctx: &ExecutorContext,
    step_index: u32,
    target: &VPath,
    patch: &MetaPatch,
) -> Option<SkipEntry> {
    let done = match ctx.kind {
        JobKind::Copy => "Copied",
        JobKind::Move => "Moved",
        _ => return None,
    };
    let (mode, gid) = (patch.mode?, patch.gid?);
    let list = patch.set_xattrs.get(ACL_ACCESS_XATTR);
    if list.is_none() && (mode >> 3 ^ mode) & 0o5 == 0 {
        return None;
    }
    let now = ctx.fs.stat(target, false).await.ok()?;
    let mode_now = now.mode?;
    let is_closed = mode & 0o55 & !mode_now != 0;
    let other_group = now.gid != Some(gid);
    let has_none = now.acl.as_ref().is_none_or(Vec::is_empty);
    let what = match list {
        Some(list) if !list.is_empty() && now.acl.as_ref() == Some(list) => return None,
        Some(_) if has_none && is_closed => "its access list could not be kept".into(),
        Some(_) if has_none => return None,
        _ if other_group && (is_closed || list.is_some()) => {
            format!("it could not be given to its group (number {gid})")
        }
        _ => return None,
    };
    let who = match (mode_now & 0o77, ctx.kind) {
        (0, JobKind::Move) => "Only you can open it.",
        (0, _) => "Only you can open the copy.",
        (_, JobKind::Move) => "It lets in fewer people than before.",
        _ => "The copy lets in fewer people than the original.",
    };
    Some(SkipEntry {
        step_index,
        path: target.clone(),
        reason: format!("{done}, but {what}. {who}"),
    })
}
