// SPDX-License-Identifier: MIT
//! Reading what need not come at once, or at all: members of archives, which
//! are unpacked on the way (T-6.1.10).

use std::future::Future;
use std::time::Duration;

use duet_types::{ErrorKind, VPath, VfsError};
use duet_vfs::mount::ArchiveChanged;

use super::{ExecutorContext, StepOutcome, step_primary_path};
use crate::job::StepFailure;
use crate::step::Step;

/// How often a member is tried again for want of memory. Every time the archive
/// has waited itself for others to give some back.
pub(super) const MEMORY_RETRIES: u32 = 3;

/// The outcome of `reading`, or `None` once `interrupted`: looked at every
/// 20 ms, like `wait_out_pause`. What is there already is never given up.
pub(super) async fn unless_interrupted<T>(
    interrupted: impl Fn() -> bool,
    reading: impl Future<Output = T>,
) -> Option<T> {
    let mut reading = std::pin::pin!(reading);
    loop {
        tokio::select! {
            biased;
            outcome = &mut reading => return Some(outcome),
            () = tokio::time::sleep(Duration::from_millis(20)) => {
                if interrupted() {
                    return None;
                }
            }
        }
    }
}

/// Whether `step` reads a file out of an archive.
pub(super) fn is_out_of_an_archive(ctx: &ExecutorContext, step: &Step) -> bool {
    source(step).is_some_and(|source| ctx.fs.read_locality(source).is_some())
}

fn source(step: &Step) -> Option<&VPath> {
    match step {
        Step::CopyFile { source, .. }
        | Step::Reflink { source, .. }
        | Step::Verify { source, .. } => Some(source),
        _ => None,
    }
}

/// Why `step` is not to be run any more, if it would read a file.
pub(super) fn is_over(ctx: &ExecutorContext, step: &Step) -> Option<String> {
    source(step)?;
    ctx.no_more.get().cloned()
}

/// `step` failed with `e`, and so would every other file of its archive: the
/// job reads no more. What it has read to the end is whole: it is published
/// and gets its time and mode (which a stop by the device guard would leave
/// out). The rest is reported as not attempted, and can be run again.
pub(super) fn ends_the_reading(
    ctx: &ExecutorContext,
    step_index: u32,
    step: &Step,
    e: &VfsError,
) -> StepOutcome {
    let reason = match ArchiveChanged::of(e) {
        Some(changed) => format!(
            "{} was changed, moved or deleted while files were being copied from it",
            changed.container
        ),
        None => format!("there is not enough memory to go on ({})", e.message()),
    };
    debug_assert!(e.kind() == ErrorKind::Memory || ArchiveChanged::of(e).is_some());
    let _ = ctx.no_more.set(reason);
    StepOutcome::Failed(StepFailure {
        step_index,
        path: step_primary_path(step),
        kind: e.kind(),
        message: e.to_string(),
    })
}
