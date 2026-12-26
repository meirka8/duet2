// SPDX-License-Identifier: MIT
//! The archive a job reads from is not replaced by it (T-6.1.10).
//!
//! The planner refuses such a job ([`crate::PlannerError::OverItsArchive`]), but
//! the archive can be moved to where one of its files goes after that. Once it is
//! replaced, what the job has not read is lost.

use duet_types::{ErrorKind, Result, VPath};

use super::{ExecutorContext, StepAttempt, StepFailure};
use crate::planner::{numbers, same_inode};

/// How a replace of `dest` ends if that is one of [`crate::Plan::containers`],
/// wherever that was then. Asked just before, under the replace's turn. Nothing is
/// asked in a job that reads from none.
///
/// An archive is known by its number or, on a drive that gives its files none, or
/// others now and then (FAT), by its looks: then a copy of it is not replaced
/// either.
///
/// # Errors
/// If that cannot be told: then nothing is replaced.
pub(super) async fn refused(
    ctx: &ExecutorContext,
    step_index: u32,
    dest: &VPath,
) -> Result<Option<StepAttempt>> {
    if ctx.plan.containers.is_empty() {
        return Ok(None);
    }
    let there = match ctx.fs.stat(dest, false).await {
        Ok(there) => there,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    for archive in &ctx.plan.containers {
        if !there.kind.is_file() || archive.path.mount() != dest.mount() {
            continue;
        }
        let looks = (archive.size, archive.modified) == (there.size, there.modified);
        let is_it = match same_inode((archive.dev, archive.ino), numbers(&there)) {
            Some(true) => true,
            Some(false) => looks && ctx.fs.numbers_are_lent(dest).await,
            None => looks,
        };
        if is_it {
            return Ok(Some(StepAttempt::Refused(StepFailure {
                step_index,
                path: Some(dest.clone()),
                kind: ErrorKind::Conflict,
                message: format!(
                    "not replaced: this is the archive that is being copied from ({}). Copy to \
                     another folder",
                    archive.path
                ),
            })));
        }
    }
    Ok(None)
}
