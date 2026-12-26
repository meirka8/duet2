// SPDX-License-Identifier: MIT
//! What a finished copy is still to get: its mode, owner, group and access list.
//!
//! Until its `SetMeta`, which runs after the last file of the job, a copy or a new
//! folder is open to nobody who could not get at the source
//! ([`Plan::private_until_the_end`], [`crate::planner::folder_made_with`]). So a job
//! that is cancelled may not just stop: what it did finish would stay closed to
//! people who are to have it, a file they shared that was replaced too.

use std::collections::HashSet;

use duet_types::{MetaPatch, VPath};
use duet_vfs::Mode;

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

/// Runs the `SetMeta` of everything the cancelled job finished that is not as open
/// yet as it is to be, or whose source it has removed, which was the last to know its
/// times. The others are left, as a cancelled job is to end soon. Nothing is tried again, and nothing more once a
/// drive does not answer; what is not done is in the report.
pub(super) async fn give_their_modes(
    ctx: &ExecutorContext,
    kind: JobKind,
    plan: &Plan,
    report: &mut JobReport,
) {
    if !matches!(kind, JobKind::Copy | JobKind::Move) {
        return;
    }
    let moved = moved(ctx, plan);
    let due: Vec<u32> = (0..plan.steps.len() as u32)
        .filter(|&i| is_due(ctx, plan, i, &moved))
        .collect();
    let mut over = None;
    for window in due.chunks(INTENT_WINDOW) {
        over = over.or_else(|| ctx.guard.halted());
        if over.is_none() {
            let intents = window.iter().map(|&i| JournalRecord::Intent {
                step_index: i,
                step: plan.steps[i as usize].clone(),
                partial_name: copy_partial_name(&plan.steps[i as usize]),
            });
            if let Err(e) = ctx.journal.append_all(intents.collect()).await {
                over = Some(format!("couldn't write the job's record: {e}"));
            }
        }
        for &i in window {
            let step = &plan.steps[i as usize];
            let outcome = match &over {
                Some(reason) => not_attempted(i, step, reason),
                None => match give(ctx, i, step).await {
                    Ok(()) => StepOutcome::Succeeded,
                    Err(e) => {
                        if e.kind().is_retryable() {
                            over = Some(format!("the job was cancelled, and before: {e}"));
                        }
                        over = over.or_else(|| ctx.guard.halted());
                        StepOutcome::Failed(StepFailure {
                            step_index: i,
                            path: step_primary_path(step),
                            kind: e.kind(),
                            message: e.to_string(),
                        })
                    }
                },
            };
            ctx.outcomes.lock().unwrap().insert(i, outcome.clone());
            ctx.journal.append_nowait(JournalRecord::Completion {
                step_index: i,
                outcome: outcome.clone(),
            });
            apply_outcome(report, i, step, outcome);
        }
    }
}

async fn give(ctx: &ExecutorContext, step_index: u32, step: &Step) -> duet_types::Result<()> {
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
    set_meta_step(ctx, step_index, &target, patch).await?;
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
    if outcomes.contains_key(&i) {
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
        // Not one of the user's, which files were added to. In a job that goes on it
        // may be the earlier run's.
        Some(Step::CreateDir { mode, .. }) => {
            let is_ours =
                plan.goes_on_with.is_some() || !ctx.own.was_there.lock().unwrap().contains(made_by);
            is_ours && !is_made_as_it_stays(patch, mode.map_or(Mode::DEFAULT_DIR, Mode::new))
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
    let (mode, gid) = (patch.mode?, patch.gid?);
    let list = patch.set_xattrs.get(ACL_ACCESS_XATTR);
    if list.is_none() && (mode >> 3 ^ mode) & 0o5 == 0 {
        return None;
    }
    let now = ctx.fs.stat(target, false).await.ok()?;
    let is_closed = mode & 0o55 & !now.mode? != 0;
    let other_group = now.gid != Some(gid);
    let what = match list {
        Some(list) if now.acl.as_ref() == Some(list) => return None,
        Some(_) if now.acl.is_none() && is_closed => "access list".to_string(),
        Some(_) if now.acl.is_none() => return None,
        _ if other_group && (is_closed || list.is_some()) => format!("group (number {gid})"),
        _ => return None,
    };
    Some(SkipEntry {
        step_index,
        path: target.clone(),
        reason: format!(
            "copied, but its {what} could not be kept. What that decided, the copy allows to \
             nobody but its owner"
        ),
    })
}
