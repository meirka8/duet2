// SPDX-License-Identifier: MIT
//! The data-safety suite (T-10.2.1, design.md §14.4, NFR-08) -- Duet's
//! release gate for file operations.
//!
//! One assertion, checked after every fault this suite can inject:
//!
//! > for every injection point, either the source is intact and the
//! > destination is absent/partial-and-marked, or the destination is
//! > complete. Never anything else.
//!
//! Layout:
//!
//! - [`model`] -- an independent prediction of what a `Plan` does to a
//!   tree, and the checker that turns the sentence above into a path-by
//!   -path comparison. The suite never asks the engine what the right
//!   answer is.
//! - [`harness`] -- the child process that runs a job and is killed in it,
//!   and the same resume/discard path the product's recovery dialog uses.
//! - [`sigkill_matrix`] -- `docs/crash-safety.md`'s table, one test per
//!   row, each killed at exactly its interruption point.
//! - [`sigkill_sweep`] -- real copy/move/delete plans killed at every
//!   boundary of every step, and at arbitrary instants.
//! - [`faults`] -- I/O errors and mid-transfer disconnects, injected at
//!   every backend call of a job.
//! - [`foreign`] -- steps naming entries inside an archive: the local file
//!   the inner path spells is never touched, and the journal can always be
//!   retired.
//! - [`permissions`] -- real `EACCES` from real permission bits.
//! - [`private_files`] -- what only its owner may read stays so while it is
//!   copied, and if the job is killed.
//! - [`enospc`] -- real `ENOSPC` from a real, full filesystem.
//! - [`privileged`] -- the cases that need root: a loop-device filesystem
//!   and `dm-flakey`. `#[ignore]`d in an ordinary run and run by CI's
//!   `data-safety (privileged)` job; see that module.
//! - [`same_name`] -- items of the same name from different folders (a
//!   flat list: search results, the branch view) carried into one: each
//!   arrives under a name of its own, and a job never overwrites what it
//!   wrote itself.
//! - [`second_mount`] -- one storage mounted twice: a job that would put a
//!   file onto itself changes nothing.
//! - [`swap`] -- a folder swapped for a symbolic link between planning
//!   and execution: the step reaching through it is refused, and nothing
//!   outside the tree changes.
//! - [`unmount`] -- a drive unmounted under a job: the device guard stops
//!   it, and nothing lands on the filesystem underneath the mount point.
//! - [`drives`] -- a drive without a journal that failed a write once, or was
//!   mounted again since the job began: copies are made, sources stay.
//! - [`journal_lock`] -- two Duets: one writes to a journal, and an
//!   interrupted job is gone on with once.
//! - [`linked_folder`] -- moves into and trashing from folders reached
//!   through a symbolic link, to the same and to another drive.
//! - [`destinations`] -- a folder that would go into itself, a destination
//!   below a file, and a new name for a copy that is taken as well.
//! - [`while_planned`] -- another folder, or no drive, at the destination by
//!   the time the job is planned.
//! - [`panics`] -- a mistake in the code of a step: its job ends, and is
//!   offered again as after a crash.
//! - [`chosen_items`] -- a job takes away what the user chose, not what has got its name.
//! - [`left_deletes`] -- an interrupted delete deletes nothing more, and one that
//!   waited takes only what it was planned for.
//! - [`two_jobs`] -- two jobs of one Duet writing to a drive that goes.
//! - [`checklist`] -- keeps the table in `docs/crash-safety.md` and the
//!   tests here from drifting apart.
//!
//! No test here may be marked flaky, retried into passing, or skipped when
//! its environment is missing: a case that cannot run fails, saying why.

mod checklist;
mod chosen_items;
mod conflicts;
mod destinations;
mod drive_trash;
mod drives;
mod enospc;
mod faults;
mod foreign;
mod harness;
mod journal_lock;
mod late_errors;
mod left_deletes;
mod linked_folder;
mod model;
mod mounted_inside;
mod new_name;
mod no_rename_flags;
mod panics;
mod permissions;
mod private_files;
mod privileged;
mod same_name;
mod scenarios;
mod second_mount;
mod sigkill_matrix;
mod sigkill_sweep;
mod source_changed;
mod swap;
mod two_jobs;
mod unmount;
mod while_planned;

/// The child half of every crash test: a no-op unless this process was
/// spawned by [`harness::Child::spawn`], in which case it runs one job and
/// never returns. It has to be a `#[test]` because re-executing the test
/// binary with `--exact` is the only way to reach code in it.
#[test]
fn child_process_entry() {
    harness::child_main();
}
