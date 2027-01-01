// SPDX-License-Identifier: MIT
//! Whose a folder is that a job puts something into. One that was there is the user's,
//! and keeps its mode, access list and times: its `SetMeta` is left out, also by a
//! resume and a re-run. One the job made was made closed, and is to get them.
//!
//! Neither its mode nor its times tell the two apart, so the job looks before it writes
//! the `Intent` for a `CreateDir`, and what it finds is on disk no later than that
//! ([`JournalRecord::WasThere`]). Where it is not known, the folder counts as the user's
//! and is named in the report.
//!
//! The user can have put a folder of their own in the place of one the job made, while
//! nothing ran: a resume or re-run compares what is there with what the job noted when it
//! made it ([`is_replaced`]).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duet_types::{EntryKind, ErrorKind, Metadata, VPath, VfsError};
use duet_vfs::EntryIdentity;
use futures_util::StreamExt as _;

use super::{ControlState, ExecutorContext, did_nothing, inode_of};
use crate::StepOutcome;
use crate::job::{JobKind, SkipEntry};
use crate::journal::JournalRecord;
use crate::plan::{Folders, MadeFolder, Whose};
use crate::planner::ACL_ACCESS_XATTR;
use crate::step::{Step, StepKind};

/// The access list a folder gives to what is made in it.
const ACL_FOR_NEW_XATTR: &str = "system.posix_acl_default";

/// How many folders are looked at at once: on a network drive each waits for an answer.
const AT_ONCE: usize = 8;

/// How many folders are asked for a list of their own. Usually there is one, or those of
/// one tree, which have it from the first.
const ASKED_FOR_A_LIST: usize = 100;

/// How long a drive may take to say which folders have a list for new files: that is
/// only for a remark.
const ASKED_FOR: Duration = Duration::from_secs(2);

/// How often a call that does not return is asked about.
const LOOK_EVERY: Duration = Duration::from_millis(50);

/// What `work` comes to, which runs on a thread of its own, as a drive that hangs blocks
/// it. Not waited for once the job is cancelled, nor for longer than `limit`: `None`.
async fn unless_cancelled<T: Send + 'static>(
    ctx: &ExecutorContext,
    limit: Option<Duration>,
    work: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    let runtime = tokio::runtime::Handle::current();
    let work = tokio::task::spawn_blocking(move || runtime.block_on(work));
    let began = tokio::time::Instant::now();
    let end = async {
        while ctx.control.state() != ControlState::Cancelled
            && limit.is_none_or(|limit| began.elapsed() < limit)
        {
            tokio::time::sleep(LOOK_EVERY).await;
        }
    };
    tokio::select! {
        biased;
        done = work => Some(super::panicked::result_of(done)),
        () = end => None,
    }
}

/// Finds out which of the folders that `steps`, from number `first` on, are to make are
/// there. For the journal, ahead of the steps' `Intent`s. `None`: the job was cancelled
/// before that was known, and nothing may be begun.
pub(super) async fn look(
    ctx: &ExecutorContext,
    first: usize,
    steps: &[Step],
) -> Option<Vec<JournalRecord>> {
    if !steps.iter().any(|step| step.kind() == StepKind::CreateDir) {
        return Some(Vec::new());
    }
    let (all, last) = (ctx.clone(), first + steps.len());
    let work = async move { look_at(&all, first as u32, &all.plan.steps[first..last]).await };
    unless_cancelled(ctx, None, work).await
}

async fn look_at(ctx: &ExecutorContext, first: u32, steps: &[Step]) -> Vec<JournalRecord> {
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
                Some(Whose::Own(made)) => {
                    let now = EntryIdentity {
                        ino: meta.ino,
                        made: meta.created.map(|created| (meta.kind, created)),
                        ..EntryIdentity::default()
                    };
                    if is_it(ctx, dest, made, &now).await {
                        return None;
                    }
                    Whose::Unsure
                }
                known => {
                    has_a_list(&ctx.own.lists_for_new, dest, &meta);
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

/// The job made `folder`, which is `entry` if that is known.
pub(super) fn made(ctx: &ExecutorContext, folder: &VPath, entry: Option<&EntryIdentity>) {
    let entry = entry.filter(|entry| entry.is_dir != Some(false));
    let made = entry.and_then(MadeFolder::of);
    let mut all = ctx.own.folders.lock().unwrap();
    all.insert(folder.clone(), Whose::Own(made));
}

/// Puts on disk that `CreateDir` number `step_index` made `folder`, before anything
/// else is done: a folder that only the step's `Intent` names may be the user's, made
/// after the job was killed before its `mkdir`, and a resume leaves it alone
/// (`JournalReader`'s fold). This is the step's `Completion`, as it will be; the one
/// that follows says the same. (One `fsync` for each folder the job makes.)
pub(super) async fn on_record(
    ctx: &ExecutorContext,
    step_index: u32,
    folder: &VPath,
) -> duet_types::Result<()> {
    let made = match whose(ctx, folder) {
        Some(Whose::Own(made)) => made,
        _ => None,
    };
    let completion = JournalRecord::Completion {
        step_index,
        not_tried: false,
        outcome: StepOutcome::Succeeded,
        made,
    };
    ctx.journal.append(completion).await
}

/// The folder of the job's own that `step` was to make, for its `Completion`.
pub(super) fn made_by(ctx: &ExecutorContext, step: &Step) -> Option<MadeFolder> {
    let Step::CreateDir { dest, .. } = step else {
        return None;
    };
    match whose(ctx, dest) {
        Some(Whose::Own(made)) => made,
        _ => None,
    }
}

/// Whether `now`, at `folder`, is the one the job `made`. (FAT gives its entries another
/// number whenever it likes, and has no rights to give.)
async fn is_it(
    ctx: &ExecutorContext,
    folder: &VPath,
    made: Option<MadeFolder>,
    now: &EntryIdentity,
) -> bool {
    let is_same = match (made, MadeFolder::of(now)) {
        (Some(made), Some(now)) => made.is(&now),
        _ => true,
    };
    is_same || ctx.fs.numbers_are_lent(folder).await
}

/// Whether `target`, which `SetMeta` number `step_index` is for, is a folder in the place
/// of one that an earlier run of the job made. It is left alone then. (Of this run's own
/// nobody asks: some network drives number their entries anew after a while.)
pub(super) async fn is_replaced(ctx: &ExecutorContext, step_index: u32, target: &VPath) -> bool {
    let step = ctx.plan.steps.get(step_index as usize);
    let Some(Whose::Own(made @ Some(_))) = whose(ctx, target) else {
        return false;
    };
    if step.and_then(Step::depends_on).is_some() {
        return false;
    }
    // (What cannot be asked cannot be changed either, and that is said.)
    let Ok(now) = ctx.fs.entry_identity(target).await else {
        return false;
    };
    let is_replaced = !is_it(ctx, target, made, &now).await;
    if is_replaced {
        // (Not for the journal: a resume of this one finds the same.)
        let _ = unsure(ctx, step_index, target);
    }
    is_replaced
}

/// `folder` was there when `CreateDir` number `step_index` was to make it. If [`look`]
/// had not seen it, somebody else made it since, or the job did in an attempt whose
/// answer was lost, or under another spelling of its name.
pub(super) async fn is_there(ctx: &ExecutorContext, step_index: u32, folder: &VPath) {
    let known = whose(ctx, folder);
    if matches!(known, Some(Whose::Own(_) | Whose::Users)) {
        return;
    }
    let entry = ctx.fs.entry_identity(folder).await.ok();
    let inode = entry.as_ref().and_then(inode_of);
    let is_own = inode.is_some_and(|inode| ctx.own.inodes.lock().unwrap().contains_key(&inode));
    if is_own && known.is_none() {
        return made(ctx, folder, entry.as_ref());
    }
    // (If that fails the journal does, and the next step says so.)
    let _ = ctx.journal.append(unsure(ctx, step_index, folder)).await;
}

/// `CreateDir` number `step_index` could not make `folder`, as far as `e` says. It can be
/// there all the same, or somebody else's by the next try.
pub(super) fn failed(ctx: &ExecutorContext, step_index: u32, folder: &VPath, e: &VfsError) {
    if !did_nothing(e) && whose(ctx, folder).is_none() {
        // (On disk no later than the `Intent` of the next try.)
        let record = unsure(ctx, step_index, folder);
        ctx.journal.append_nowait(record);
    }
}

/// It is not known whose `folder` is. With what the journal is to say of that.
fn unsure(ctx: &ExecutorContext, step_index: u32, folder: &VPath) -> JournalRecord {
    let mut all = ctx.own.folders.lock().unwrap();
    all.insert(folder.clone(), Whose::Unsure);
    JournalRecord::WasThere {
        step_index,
        is_unsure: true,
    }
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
                         its permissions as they are. Check them: perhaps only you can open it."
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
    let mut asked: Vec<VPath> = Vec::new();
    let mut seen: HashSet<VPath> = HashSet::new();
    for step in &ctx.plan.steps {
        let Some(folder) = list_of_its_own(step).and_then(VPath::parent) else {
            continue;
        };
        if to_make.contains(&folder) || !seen.insert(folder.clone()) {
            continue;
        }
        if !matches!(whose(ctx, &folder), Some(Whose::Own(_))) {
            asked.push(folder);
        }
        if asked.len() == ASKED_FOR_A_LIST {
            break;
        }
    }
    if asked.is_empty() {
        return;
    }
    // (Not the whole job, which the call may outlive.)
    let (fs, lists) = (Arc::clone(&ctx.fs), Arc::clone(&ctx.own.lists_for_new));
    let work = async move {
        for folder in asked {
            if let Ok(there) = fs.stat(&folder, true).await {
                has_a_list(&lists, &folder, &there);
            }
        }
    };
    unless_cancelled(ctx, Some(ASKED_FOR), work).await;
}

/// Notes `folder`, which is the user's, if it has an access list for what is new in it.
fn has_a_list(all: &Mutex<HashSet<VPath>>, folder: &VPath, there: &Metadata) {
    let lists = there.xattrs.as_ref();
    if lists.is_some_and(|lists| lists.contains_key(ACL_FOR_NEW_XATTR)) {
        all.lock().unwrap().insert(folder.clone());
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
            JobKind::Move => "What you move here doesn't",
            _ => "Copies don't",
        };
        return Some(SkipEntry {
            step_index: index,
            path: folder,
            reason: format!(
                "Files created in this folder normally get access for others too. {what}, so \
                 colleagues may be unable to read what is new here. Give them access yourself."
            ),
        });
    }
    None
}
