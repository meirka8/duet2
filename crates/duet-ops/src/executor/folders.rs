// SPDX-License-Identifier: MIT
//! Whose a folder is that a job puts something into. One that was there is the user's,
//! and keeps its mode, access list and times: its `SetMeta` is left out, also by a
//! resume and a re-run. One the job made was made closed, and is to get them.
//!
//! Neither its mode nor its times tell the two apart, so the job looks before it writes
//! the `Intent` for a `CreateDir`, and what it finds is on disk no later than that
//! ([`JournalRecord::WasThere`]). Where it is not known, the folder counts as the user's
//! and is named in the report.

use std::collections::HashSet;

use duet_types::{EntryKind, ErrorKind, Metadata, VPath, VfsError};
use futures_util::StreamExt as _;

use super::{ExecutorContext, did_nothing, inode_of};
use crate::StepOutcome;
use crate::job::{JobKind, SkipEntry};
use crate::journal::JournalRecord;
use crate::plan::{Folders, Whose};
use crate::planner::ACL_ACCESS_XATTR;
use crate::step::Step;

/// The access list a folder gives to what is made in it.
const ACL_FOR_NEW_XATTR: &str = "system.posix_acl_default";

/// How many folders are looked at at once: on a network drive each waits for an answer.
const AT_ONCE: usize = 8;

/// How many folders are asked for a list of their own. Usually there is one, or those of
/// one tree, which have it from the first.
const ASKED_FOR_A_LIST: usize = 100;

/// Finds out which of the folders that `steps`, from number `first` on, are to make are
/// there. For the journal, ahead of the steps' `Intent`s.
pub(super) async fn look(ctx: &ExecutorContext, first: u32, steps: &[Step]) -> Vec<JournalRecord> {
    let look = async |(step_index, step): (u32, &Step)| {
        let Step::CreateDir { dest, .. } = step else {
            return None;
        };
        // (What is not mounted is not there either.)
        let there = match ctx.guard.check_step(&*ctx.fs, step, &ctx.plan.steps).await {
            Ok(()) => ctx.fs.stat(dest, false).await,
            Err(e) => Err(e),
        };
        let found = match there {
            Ok(meta) if meta.kind == EntryKind::Directory => match whose(ctx, dest) {
                Some(Whose::Own) => return None,
                known => {
                    has_a_list(ctx, dest, &meta);
                    known.unwrap_or(Whose::Users)
                }
            },
            Err(e) if e.kind() != ErrorKind::NotFound => Whose::Unsure,
            // Whatever is known is of one that is gone.
            _ => {
                ctx.own.folders.lock().unwrap().remove(dest);
                return None;
            }
        };
        ctx.own.folders.lock().unwrap().insert(dest.clone(), found);
        Some(JournalRecord::WasThere {
            step_index,
            is_unsure: found == Whose::Unsure,
        })
    };
    let all: Vec<_> = (first..).zip(steps).map(look).collect();
    let all = futures_util::stream::iter(all).buffered(AT_ONCE);
    all.filter_map(async |record| record).collect().await
}

fn whose(ctx: &ExecutorContext, folder: &VPath) -> Option<Whose> {
    ctx.own.folders.lock().unwrap().get(folder).copied()
}

pub(super) fn made(ctx: &ExecutorContext, folder: &VPath) {
    let mut all = ctx.own.folders.lock().unwrap();
    all.insert(folder.clone(), Whose::Own);
}

/// `folder` was there when `CreateDir` number `step_index` was to make it. If [`look`]
/// had not seen it, somebody else made it since, or the job did in an attempt whose
/// answer was lost, or under another spelling of its name.
pub(super) async fn is_there(ctx: &ExecutorContext, step_index: u32, folder: &VPath) {
    if whose(ctx, folder).is_some() {
        return;
    }
    let inode = ctx.fs.entry_identity(folder).await;
    let inode = inode.ok().and_then(|entry| inode_of(&entry));
    let is_own = inode.is_some_and(|inode| ctx.own.inodes.lock().unwrap().contains_key(&inode));
    if is_own {
        return made(ctx, folder);
    }
    unsure(ctx, folder);
    let record = JournalRecord::WasThere {
        step_index,
        is_unsure: true,
    };
    // (If that fails the journal does, and the next step says so.)
    let _ = ctx.journal.append(record).await;
}

/// `folder` could not be made, as far as `e` says.
pub(super) fn failed(ctx: &ExecutorContext, folder: &VPath, e: &VfsError) {
    if !did_nothing(e) && whose(ctx, folder).is_none() {
        unsure(ctx, folder);
    }
}

fn unsure(ctx: &ExecutorContext, folder: &VPath) {
    let mut all = ctx.own.folders.lock().unwrap();
    all.insert(folder.clone(), Whose::Unsure);
}

/// Whether step `index` is the `SetMeta` of a folder that is not the job's.
pub(super) fn is_left_alone(ctx: &ExecutorContext, index: usize) -> bool {
    let Step::SetMeta { target, .. } = &ctx.plan.steps[index] else {
        return false;
    };
    matches!(whose(ctx, target), Some(Whose::Users | Whose::Unsure))
}

/// For the job's report ([`crate::JobReport::folders`]).
pub(super) fn known(ctx: &ExecutorContext) -> Folders<u32> {
    let all = ctx.own.folders.lock().unwrap();
    let mut known = Folders::default();
    for (index, step) in ctx.plan.steps.iter().enumerate() {
        if let Step::CreateDir { dest, .. } = step
            && let Some(&whose) = all.get(dest)
        {
            known.push(index as u32, whose);
        }
    }
    known
}

/// [`crate::JobReport::remarks`].
pub(super) fn remarks(ctx: &ExecutorContext) -> Vec<SkipEntry> {
    let mut remarks = Vec::new();
    if !matches!(ctx.kind, JobKind::Copy | JobKind::Move) {
        return remarks;
    }
    for (index, step) in ctx.plan.steps.iter().enumerate() {
        let Step::SetMeta { target, .. } = step else {
            continue;
        };
        if whose(ctx, target) == Some(Whose::Unsure) {
            remarks.push(SkipEntry {
                step_index: index as u32,
                path: target.clone(),
                reason: "Duet couldn't tell whether this folder was there before, so it left \
                         its permissions as they are. If only you can open it, others may need \
                         access."
                    .to_string(),
            });
        }
    }
    remarks.extend(own_list(ctx));
    remarks
}

/// Asks the folders that the job puts something into, and that it is not to make, for an
/// access list for what is new in them. (Before anything else: what fails here fails
/// again, and is said then. The others: [`look`].)
pub(super) async fn ask_for_lists(ctx: &ExecutorContext) {
    if !matches!(ctx.kind, JobKind::Copy | JobKind::Move) {
        return;
    }
    let steps = ctx.plan.steps.iter();
    let to_make: HashSet<&VPath> = steps
        .filter_map(|step| match step {
            Step::CreateDir { dest, .. } => Some(dest),
            _ => None,
        })
        .collect();
    let mut asked: HashSet<VPath> = HashSet::new();
    for step in &ctx.plan.steps {
        let Some(folder) = list_of_its_own(step).and_then(VPath::parent) else {
            continue;
        };
        if to_make.contains(&folder) || asked.contains(&folder) {
            continue;
        }
        if asked.len() == ASKED_FOR_A_LIST {
            return;
        }
        if whose(ctx, &folder) != Some(Whose::Own)
            && let Ok(there) = ctx.fs.stat(&folder, true).await
        {
            has_a_list(ctx, &folder, &there);
        }
        asked.insert(folder);
    }
}

/// Notes `folder`, which is the user's, if it has an access list for what is new in it.
fn has_a_list(ctx: &ExecutorContext, folder: &VPath, there: &Metadata) {
    let lists = there.xattrs.as_ref();
    if lists.is_some_and(|lists| lists.contains_key(ACL_FOR_NEW_XATTR)) {
        let mut all = ctx.own.lists_for_new.lock().unwrap();
        all.insert(folder.clone());
    }
}

/// What `step` gives the access list of its source, or none if that has none. (What
/// comes out of an archive keeps the one of its new folder.)
fn list_of_its_own(step: &Step) -> Option<&VPath> {
    let Step::SetMeta { target, patch, .. } = step else {
        return None;
    };
    let removes = patch.remove_xattrs.iter().any(|x| x == ACL_ACCESS_XATTR);
    (removes || patch.set_xattrs.contains_key(ACL_ACCESS_XATTR)).then_some(target)
}

/// The first of the folders with a list for what is new in them ([`has_a_list`]) that
/// the job put something into, which does not have it.
fn own_list(ctx: &ExecutorContext) -> Option<SkipEntry> {
    let lists = ctx.own.lists_for_new.lock().unwrap();
    if lists.is_empty() {
        return None;
    }
    let outcomes = ctx.outcomes.lock().unwrap();
    for (index, step) in ctx.plan.steps.iter().enumerate() {
        let index = index as u32;
        let folder = list_of_its_own(step).and_then(VPath::parent);
        let Some(folder) = folder.filter(|folder| lists.contains(folder)) else {
            continue;
        };
        if !matches!(outcomes.get(&index), Some(StepOutcome::Succeeded)) {
            continue;
        }
        let what = match ctx.kind {
            JobKind::Move => "What you move here doesn't get it, so colleagues may be unable",
            _ => "Copies don't get it, so colleagues may be unable",
        };
        return Some(SkipEntry {
            step_index: index,
            path: folder,
            reason: format!(
                "This folder normally gives new files its own access. {what} to read what is new \
                 here. Give them access yourself."
            ),
        });
    }
    None
}
