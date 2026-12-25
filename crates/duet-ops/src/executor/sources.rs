// SPDX-License-Identifier: MIT
//! Whether a source is still what was copied.
//!
//! A move to another drive copies everything first and removes the sources
//! last, which can be hours later; and of several hard links to one file it
//! copies one and links the others to that copy. A file that another program
//! saves in between must neither be removed for a copy of its older content
//! nor get its name on a copy of another file.
//!
//! So each source is looked at just before it is copied, and again before
//! anything relies on it: before a link is made in its place, and before it
//! is removed. Only if it looks different is its content compared with the
//! copy, which settles files that were merely touched. What is left is the
//! moment between that look and the removal, for which there is no call that
//! does both; and a change that leaves size and time as they were. A source
//! that turns out not to be the file its link was planned to is copied
//! itself: a lost hard link does no harm.
//!
//! All of this is known to the running job only. "Re-run failed" therefore
//! compares the content again ([`crate::rerun`]), and so does a resume, before
//! it lets a removal go (`crate::recovery::prepare_resume`); how the sources
//! looked then goes with the plan ([`Plan::looks`]).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use duet_types::{EntryKind, ErrorKind, Metadata, Result, Timestamp, VPath};
use duet_vfs::FileSystem;

use super::{ExecutorContext, StepAttempt, copy_file_step, entry_turns_on, verify_step};
use crate::job::StepFailure;
use crate::journal::StepOutcome;
use crate::plan::{Durability, Plan};
use crate::planner::metadata_to_patch;
use crate::recovery::producer_of;
use crate::step::{RemoveMode, Step, StepKind, VerifyAlgorithm};

/// How files looked, by path. `None`: it was not there, or could not be
/// looked at.
pub(crate) type Looks = HashMap<VPath, Option<Look>>;

/// What tells that a file was changed, short of reading it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Look {
    kind: EntryKind,
    size: u64,
    modified: Option<Timestamp>,
    /// `(st_dev, st_ino)`.
    number: Option<(u64, u64)>,
}

impl Look {
    fn of(meta: &Metadata) -> Look {
        Look {
            kind: meta.kind,
            size: meta.size,
            modified: meta.modified,
            number: meta.dev.zip(meta.ino),
        }
    }
}

/// What the running job knows of its sources.
#[derive(Default)]
pub(super) struct Sources {
    /// By the step that carried it over: how the source looked just before.
    /// `None` if it could not be looked at.
    looks: Mutex<HashMap<u32, Option<Look>>>,
    makes_links: OnceLock<bool>,
}

impl Sources {
    fn look(&self, step: u32) -> Option<Look> {
        self.looks.lock().unwrap().get(&step).copied().flatten()
    }

    fn record(&self, step: u32, look: Option<Look>) {
        self.looks.lock().unwrap().insert(step, look);
    }
}

/// Looks at `source`, which `step_index` is about to copy.
pub(super) async fn before_copy(ctx: &ExecutorContext, step_index: u32, source: &VPath) {
    // Only a job that removes sources, or makes links, asks later.
    let makes_links = || ctx.plan.steps.iter().any(|s| s.kind() == StepKind::Link);
    if ctx.durable_publish || *ctx.sources.makes_links.get_or_init(makes_links) {
        let meta = ctx.fs.stat(source, false).await.ok();
        ctx.sources.record(step_index, meta.as_ref().map(Look::of));
    }
}

/// Looks at every file `plan` removes. For a resume, before it compares them
/// with their copies.
pub(crate) async fn look_at_removals(fs: &dyn FileSystem, plan: &Plan) -> Looks {
    let mut looks = Looks::new();
    for step in &plan.steps {
        if let Step::Remove {
            target,
            mode: RemoveMode::File,
            ..
        } = step
        {
            let meta = fs.stat(target, false).await.ok();
            looks.insert(target.clone(), meta.as_ref().map(Look::of));
        }
    }
    looks
}

/// Before `step_index` links `dest` to `copy` (made by step `copied_by`):
/// copies `source`, which it stands for, to `dest` instead, if that is not
/// the file that was copied. `None` if it is, and the link can be made.
///
/// It is that file if it has the number and looks as when it was copied, on a
/// filesystem whose numbers are to be trusted. Elsewhere all files may have
/// one number, so the content decides.
pub(super) async fn copy_instead(
    ctx: &ExecutorContext,
    step_index: u32,
    source: &VPath,
    copy: &VPath,
    dest: &VPath,
    copied_by: Option<u32>,
    partial_name: Option<&str>,
) -> Result<Option<StepAttempt>> {
    let meta = match ctx.fs.stat(source, false).await {
        Ok(meta) => meta,
        // Nothing that could be lost.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let now = Look::of(&meta);
    ctx.sources.record(step_index, Some(now));
    let copied = copied_by.and_then(|step| ctx.sources.look(step));
    let is_that_file =
        copied == Some(now) && now.modified.is_some() && numbers_are_kept(ctx, source, now).await;
    if is_that_file {
        return Ok(None);
    }
    match same_content(ctx, step_index, source, now, copy).await? {
        Compared::Same => return Ok(None),
        Compared::Interrupted => return Ok(Some(StepAttempt::Interrupted)),
        Compared::Different => {}
    }
    if !now.kind.is_file() {
        let reason = format!("{source} was a file when the job was planned and is not any more");
        return Ok(Some(skipped(reason)));
    }
    let attempt = copy_file_step(
        ctx,
        step_index,
        None,
        source,
        dest,
        now.size,
        partial_name,
        None,
    )
    .await?;
    if !matches!(attempt, StepAttempt::Done(StepOutcome::Succeeded)) {
        return Ok(Some(attempt));
    }
    // What the steps after it do for a planned copy.
    let at = ctx.own.follow(&ctx.plan, Some(step_index), dest);
    let finish = async {
        ctx.fs.set_meta(&at, &metadata_to_patch(&meta)).await?;
        if ctx.plan.options.durability == Durability::None {
            return Ok(());
        }
        ctx.fs.sync_published(&at).await
    };
    Ok(Some(match finish.await {
        Ok(()) => attempt,
        // Not an `Err`: tried again, it would meet its own copy.
        Err(e) => StepAttempt::Done(StepOutcome::Failed(StepFailure {
            step_index,
            path: Some(at),
            kind: e.kind(),
            message: format!("copied, but not completely: {e}"),
        })),
    }))
}

/// How `step_index`, the removal of `target` once step `gate` has succeeded,
/// ends if `target` is not what was copied any more.
pub(super) async fn before_removal(
    ctx: &ExecutorContext,
    step_index: u32,
    target: &VPath,
    gate: Option<u32>,
) -> Result<Option<StepAttempt>> {
    let changed =
        || "changed since it was copied, so it was not removed. Move it again".to_string();
    let producer = gate.map(|gate| producer_of(&ctx.plan, gate));
    let made = producer.and_then(|step| ctx.plan.steps.get(step as usize));
    let (then, copy) = match made {
        None => match ctx.plan.looks.get(target) {
            Some(then) => (*then, None),
            // Not a resumed move.
            None => return Ok(None),
        },
        Some(
            Step::CopyFile { dest, .. } | Step::Reflink { dest, .. } | Step::Link { dest, .. },
        ) => {
            let then = producer.and_then(|step| ctx.sources.look(step));
            (then, Some(ctx.own.follow(&ctx.plan, producer, dest)))
        }
        Some(Step::Symlink { target: text, .. }) => {
            return Ok(match ctx.fs.stat(target, false).await {
                Ok(now) if now.symlink_target.as_ref() != Some(text) => Some(skipped(changed())),
                Ok(_) => None,
                Err(e) if e.kind() == ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            });
        }
        Some(_) => return Ok(None),
    };
    let now = match ctx.fs.stat(target, false).await {
        Ok(meta) => Look::of(&meta),
        // For the removal to report.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if let Some(then) = then
        && now.modified.is_some()
        && (then.kind, then.size, then.modified) == (now.kind, now.size, now.modified)
        && (then.number == now.number || !numbers_are_kept(ctx, target, now).await)
    {
        return Ok(None);
    }
    let Some(copy) = copy else {
        return Ok(Some(skipped(changed())));
    };
    let compared = same_content(ctx, step_index, target, now, &copy).await?;
    Ok(match compared {
        Compared::Same => None,
        Compared::Different => Some(skipped(changed())),
        Compared::Interrupted => Some(StepAttempt::Interrupted),
    })
}

/// Whether another number means another file where `source` is, and the same
/// one the same file. Not on FAT, where a file gets a new one whenever it was
/// out of the cache, and nothing is known of FUSE drivers and remotes. Before
/// a removal size and time have to do there, or a big move off a stick would
/// read everything twice more.
async fn numbers_are_kept(ctx: &ExecutorContext, source: &VPath, now: Look) -> bool {
    match now.number {
        Some((dev, _)) => entry_turns_on(ctx, source, dev).await,
        None => false,
    }
}

enum Compared {
    Same,
    Different,
    /// Paused or cancelled.
    Interrupted,
}

async fn same_content(
    ctx: &ExecutorContext,
    step_index: u32,
    source: &VPath,
    now: Look,
    copy: &VPath,
) -> Result<Compared> {
    if !now.kind.is_file() || ctx.fs.stat(copy, false).await?.size != now.size {
        return Ok(Compared::Different);
    }
    let blake3 = VerifyAlgorithm::Blake3;
    Ok(
        match verify_step(ctx, step_index, source, copy, blake3).await? {
            StepAttempt::Done(StepOutcome::Succeeded) => Compared::Same,
            StepAttempt::Done(_) => Compared::Different,
            StepAttempt::Interrupted => Compared::Interrupted,
        },
    )
}

fn skipped(reason: String) -> StepAttempt {
    StepAttempt::Done(StepOutcome::Skipped { reason })
}
