// SPDX-License-Identifier: MIT
//! T-5.2.4's "re-run the failed/skipped items" planner: rebuild a [`Plan`]
//! containing only the steps a finished job's [`JobReport`] says still need
//! doing.
//!
//! `docs/commands.md`'s own title for the command this backs --
//! `ops.queue.retry_failed`, "Re-run the failed/skipped items of a job" --
//! names *both* categories, so both [`JobReport::errors`] and
//! [`JobReport::skipped`] feed the redo set. A skip is not a success: a
//! `ConflictPolicy::Skip` that left the destination untouched is exactly
//! the kind of thing a user re-runs after deciding differently, which is
//! also why `duet_ui`'s retry path hands the live
//! `ConflictResolver` to the new job rather than letting
//! `PlanOptions::default_conflict` silently re-skip it.
//!
//! # Why this is a pure function over `Plan` + `JobReport`
//!
//! Everything needed to rebuild the work is already in those two values:
//! the original `Plan` holds the steps themselves (a `Job` keeps its whole
//! plan for exactly this kind of after-the-fact inspection), and the report
//! holds the `step_index`es that went wrong. No `FileSystem`, no re-walk,
//! no `async` -- re-planning from scratch would risk producing a
//! *different* set of steps than the one the user is looking at in the
//! report, which is the opposite of what "re-run these items" means.
//!
//! # `depends_on` remapping
//!
//! A `Step`'s [`depends_on`](Step::depends_on) is an index into
//! `Plan::steps`, so a filtered subset invalidates every one of them. Two
//! cases, both handled here:
//!
//! - **The dependency is *not* in the redo set.** It succeeded in the
//!   original run, so its physical prerequisite genuinely exists on disk
//!   now (the directory was created, the file was copied). There is
//!   nothing left to gate on, so the dependency is cleared to `None`.
//!   Leaving a stale index in place would be actively wrong: it would
//!   point at whatever unrelated step now occupies that position in the
//!   smaller plan.
//! - **The dependency *is* in the redo set.** It is being redone
//!   alongside its dependent, so the gate still means something -- remap
//!   it to that step's new index within the rebuilt subset.
//!
//! Steps that carry no `depends_on` field at all (`CreateDir`, `CopyFile`,
//! `Reflink`, `WriteTrashInfo`, `Skip`) need nothing done to them, because their
//! ordering is positional -- which is also why the redo set is rebuilt in
//! ascending `step_index` order rather than in whatever order the report
//! happened to record the failures. See [`Step::depends_on`]'s own doc
//! comment (T-5.3.1 added `Rename` to the set of variants that *do* carry
//! one, for the freedesktop-trash `WriteTrashInfo` → `Rename` barrier).
//!
//! # Options are reused verbatim
//!
//! The new `Plan` carries the original's [`PlanOptions`](crate::PlanOptions)
//! unchanged -- same conflict default, same verify flag. There is no UI for
//! choosing different options on a retry (none of T-5.2.1/T-5.2.6/T-5.2.7's
//! own dialogs offers a "different options this time" control either), and
//! inventing one here would mean the rebuilt plan no longer describes the
//! same operation the user asked to re-run.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use duet_types::{ErrorKind, VPath, VfsError};
use duet_vfs::FileSystem;
use duet_vfs::mount::{MountOptions, Vfs};

use crate::anchor::DeviceAnchor;
use crate::job::JobReport;
use crate::journal::{Interrupted, NotTaken};
use crate::plan::Plan;
use crate::recovery::{ResumeError, pin_archives};
use crate::step::{RemoveMode, Step, VerifyAlgorithm};

/// Builds the "re-run what didn't work" plan for a finished job: every
/// step named by `report`'s errors *or* skips, cloned out of `original` in
/// their original relative order, with [`Step::depends_on`] remapped onto
/// the rebuilt, smaller step list (see the module doc comment for both
/// cases).
///
/// An empty redo set produces a valid, empty-steps `Plan` -- the same
/// "nothing to do is success, not an error" convention
/// [`crate::plan_mkdir`]/[`crate::plan_delete`] already establish. Callers
/// are nonetheless expected to gate on the report actually having
/// something in it (`docs/commands.md`'s own `job.has_errors` context
/// predicate for `ops.queue.retry_failed`), so an empty plan here is a
/// defensive floor, not a normal path.
///
/// A `step_index` that isn't a valid index into `original.steps` at all is
/// skipped rather than panicking. That should not happen -- the executor
/// populates both lists from the very plan being run -- but a `JobReport`
/// is serializable and could in principle arrive from a journal written by
/// a different build, and "silently do less work" is the only safe
/// interpretation available.
pub fn plan_from_report(original: &Plan, report: &JobReport) -> Plan {
    let mut redo = steps_that_failed(original, report);

    // A comparison that let a source go says nothing about it by now.
    let removals = redo
        .iter()
        .filter_map(|&index| gate_of_removal(original, index));
    let compared: Vec<u32> = removals
        .filter(|&gate| matches!(original.steps.get(gate as usize), Some(Step::Verify { .. })))
        .collect();
    redo.extend(compared);

    // An empty source folder goes only for one that is there: made again, which
    // does nothing if it still is. (Under another name it was made for good.)
    let folders: Vec<u32> = redo
        .iter()
        .filter_map(|&index| match original.steps.get(index as usize) {
            Some(Step::Remove {
                mode: RemoveMode::EmptyDir,
                depends_on,
                ..
            }) => *depends_on,
            _ => None,
        })
        .filter(|made| {
            let mut landed = original.landed.iter().chain(&report.landed);
            landed.all(|landing| landing.step_index != *made)
        })
        .collect();
    redo.extend(folders);

    include_consequences(original, &mut redo, &|_| report.no_destination);

    let copies = copies_of_ungated(original, &redo, &report.landed);
    compare_before_removal(rebuild_subset(original, redo, &report.landed), &copies)
}

/// The steps `report` names as failed or skipped, but for what the user chose to
/// skip, and what an interrupted delete left: only another choice of theirs can take
/// that away.
fn steps_that_failed(original: &Plan, report: &JobReport) -> BTreeSet<u32> {
    // A `BTreeSet` does two jobs at once: it dedups an index that shows up
    // in *both* lists (an executor could plausibly record a step as
    // skipped and later as failed), and iterating it yields ascending
    // indices, which is precisely the original relative order the
    // positional-ordering step kinds depend on.
    let mut redo: BTreeSet<u32> = BTreeSet::new();
    redo.extend(report.errors.iter().map(|failure| failure.step_index));
    // A write-protected file the user chose to skip stays skipped: that
    // was an answer, not a failure, and only a new delete -- which asks
    // again -- may overturn it. Re-running the `Skip` would only report it
    // again; it is left out instead (the report's reason says how to
    // delete the file after all).
    redo.extend(
        report
            .skipped
            .iter()
            .filter(|skip| {
                !original
                    .steps
                    .get(skip.step_index as usize)
                    .is_some_and(crate::deleter::is_write_protected_skip)
                    && !crate::recovery::is_left_by_a_delete(&skip.reason)
            })
            .map(|skip| skip.step_index),
    );
    redo
}

/// What [`run_again`] is to do.
#[derive(Debug)]
pub struct Again {
    /// Never without steps.
    pub plan: Plan,
    /// The job was left open, and the new one goes on with it: for
    /// [`crate::QueueManager::enqueue_resumed`], which closes it.
    pub goes_on_with: Option<Interrupted>,
}

/// Why a job is not run again. Nothing was changed but, where its scratch files
/// had begun to be cleared away, some of those.
#[derive(Debug)]
pub enum NotAgain {
    /// It was left open ([`JobReport::left_open`]), and its journal is not ours.
    NotTaken(NotTaken),
    /// It cannot be gone on with now.
    NotResumed(ResumeError),
    /// It did nothing, and nothing says what it would have done.
    NeverBegan,
    /// All it still had to do turned out to be done. It is closed.
    AllDone,
    /// Nothing in it failed that could be tried again.
    Nothing,
    /// The same, of one that was left open and that the user had cancelled: there can
    /// be more that it never got to. It is closed.
    Cancelled,
}

/// The rest of the job `original`, which ended with `report`, once more: its failed
/// and skipped items ([`plan_from_report`]), or, if its journal was left open, what
/// that says is left. Two things must not be: that a job ends as done although the
/// report did not know of all that is left, and that the first one is offered again
/// after this one did its work, when there is something new at the old names.
///
/// # Errors
/// [`NotAgain`].
pub async fn run_again(
    fs: &dyn FileSystem,
    original: &Plan,
    report: &JobReport,
    state_dir: &Path,
) -> Result<Again, NotAgain> {
    let (_, again) = rerun(On::This(fs), original, report, state_dir).await?;
    Ok(again)
}

/// [`run_again`] for a job that reads from archives ([`Plan::containers`]): also
/// answers with `vfs` holding them open, which the new job is to run on. They have to
/// be the ones it read from before.
///
/// `options`: see [`Interrupted::pin`].
///
/// # Errors
/// [`NotAgain`]; [`ResumeError::Archive`] and [`ResumeError::Unopened`] also for a job
/// that was not left open.
pub async fn run_again_from_archives(
    vfs: &Vfs,
    options: MountOptions,
    original: &Plan,
    report: &JobReport,
    state_dir: &Path,
) -> Result<(Vfs, Again), NotAgain> {
    let (pinned, again) = rerun(On::Archives(vfs, options), original, report, state_dir).await?;
    Ok((pinned.unwrap_or_else(|| vfs.clone()), again))
}

/// What a job is run again on.
enum On<'a> {
    This(&'a dyn FileSystem),
    /// This, with the job's archives pinned.
    Archives(&'a Vfs, MountOptions),
}

/// `None` for [`On::This`].
async fn rerun(
    on: On<'_>,
    original: &Plan,
    report: &JobReport,
    state_dir: &Path,
) -> Result<(Option<Vfs>, Again), NotAgain> {
    let never_began = report.started_at.is_none();
    let Some(left_open) = report.left_open else {
        if never_began {
            return Err(NotAgain::NeverBegan);
        }
        let mut plan = plan_from_report(original, report);
        let pinned = match on {
            On::Archives(vfs, options) if !plan.steps.is_empty() => {
                let pinned = pin_archives(vfs, &mut plan, options).await;
                Some(pinned.map_err(NotAgain::NotResumed)?)
            }
            _ => None,
        };
        return Ok((pinned, again(plan, None)?));
    };
    // (What it was to go on with is another job, and still offered.)
    if never_began && report.was_cancelled {
        return Err(NotAgain::Nothing);
    }
    let state_dir = state_dir.to_path_buf();
    let taken = tokio::task::spawn_blocking(move || Interrupted::take(left_open, &state_dir));
    let interrupted = match taken.await {
        Ok(Ok(interrupted)) => interrupted,
        // There is no record of it.
        Ok(Err(NotTaken::Closed)) if never_began => return Err(NotAgain::NeverBegan),
        Ok(Err(why)) => return Err(NotAgain::NotTaken(why)),
        Err(e) => {
            let e = Box::new(VfsError::new(ErrorKind::Fatal, e.to_string()));
            return Err(NotAgain::NotTaken(NotTaken::Journal(e)));
        }
    };
    // Of one the user cancelled, what was not begun is not wanted, and what failed is
    // in the report. (This one never began: in that of the one it was to go on with.)
    let only = if never_began {
        original.tries_again.clone()
    } else if report.was_cancelled || !interrupted.report().was_interrupted() {
        Some(steps_that_failed(original, report))
    } else {
        None
    };
    let pinned = match &on {
        On::This(_) => None,
        On::Archives(vfs, options) => {
            let pinned = interrupted.pin(vfs, options.clone()).await;
            Some(pinned.map_err(NotAgain::NotResumed)?)
        }
    };
    let fs: &dyn FileSystem = match (&pinned, &on) {
        (Some(pinned), _) => pinned,
        (None, On::This(fs)) => *fs,
        (None, On::Archives(vfs, _)) => *vfs,
    };
    let resume = match &only {
        None => interrupted.prepare_resume(fs).await,
        Some(only) => interrupted.prepare_re_run(fs, only).await,
    };
    let mut plan = resume.map_err(NotAgain::NotResumed)?.plan;
    plan.tries_again = only;
    if plan.steps.is_empty() {
        let close = move || interrupted.resolve("nothing was left to do");
        // Then it is offered once more, and there is nothing to do again.
        if let Ok(Err(e)) = tokio::task::spawn_blocking(close).await {
            tracing::error!("the journal of a job that is done could not be closed: {e}");
        }
        return Err(match plan.tries_again {
            Some(_) if report.was_cancelled => NotAgain::Cancelled,
            // Whether the user had cancelled the one it was to go on with is not known.
            Some(_) if never_began => NotAgain::Nothing,
            _ => NotAgain::AllDone,
        });
    }
    Ok((pinned, again(plan, Some(interrupted))?))
}

fn again(plan: Plan, goes_on_with: Option<Interrupted>) -> Result<Again, NotAgain> {
    if plan.steps.is_empty() {
        return Err(NotAgain::Nothing);
    }
    Ok(Again { plan, goes_on_with })
}

/// The step the removal of a source waits for.
fn gate_of_removal(plan: &Plan, index: u32) -> Option<u32> {
    match plan.steps.get(index as usize) {
        Some(Step::Remove {
            mode: RemoveMode::File,
            depends_on,
            ..
        }) => *depends_on,
        _ => None,
    }
}

/// The sources that `redo` removes without copying them again, each with the
/// copy an earlier run made of it.
pub(crate) fn copies_of_ungated(
    original: &Plan,
    redo: &BTreeSet<u32>,
    landed: &[crate::plan::Landing],
) -> HashMap<VPath, VPath> {
    let mut copies = HashMap::new();
    for &index in redo {
        let Some(gate) = gate_of_removal(original, index).filter(|gate| !redo.contains(gate))
        else {
            continue;
        };
        let producer = crate::recovery::producer_of(original, gate);
        let copy = match original.steps.get(producer as usize) {
            // Itself a comparison this function's caller put in.
            Some(Step::Verify { dest, .. }) => Some(dest),
            Some(step) => step.written_path(),
            None => None,
        };
        let mut landings = original.landed.iter().chain(landed);
        let landed = landings.rfind(|landing| landing.step_index == producer);
        if let (Step::Remove { target, .. }, Some(copy)) = (
            &original.steps[index as usize],
            landed.map(|landing| &landing.dest).or(copy),
        ) {
            copies.insert(target.clone(), copy.clone());
        }
    }
    copies
}

/// `plan` with a comparison before each removal of one of `copies`' sources:
/// that job is over, and the source can have been changed since. It also
/// keeps the copy's name in the plan, for the next re-run or resume
/// (`crate::executor::sources`).
pub(crate) fn compare_before_removal(mut plan: Plan, copies: &HashMap<VPath, VPath>) -> Plan {
    if copies.is_empty() {
        return plan;
    }
    let mut steps: Vec<Step> = Vec::with_capacity(plan.steps.len() + copies.len());
    let mut new_index: Vec<u32> = Vec::with_capacity(plan.steps.len());
    for mut step in plan.steps {
        if let Some(dependency) = depends_on_mut(&mut step) {
            // (Dependencies point backwards.)
            *dependency = dependency.and_then(|old| new_index.get(old as usize).copied());
        }
        if let Step::Remove {
            target,
            depends_on: depends_on @ None,
            ..
        } = &mut step
            && let Some(copy) = copies.get(target)
        {
            *depends_on = Some(steps.len() as u32);
            steps.push(Step::Verify {
                source: target.clone(),
                dest: copy.clone(),
                algorithm: VerifyAlgorithm::Blake3,
                depends_on: None,
            });
        }
        new_index.push(steps.len() as u32);
        steps.push(step);
    }
    plan.steps = steps;
    plan
}

/// Widens a redo set by what redoing those steps entails, so the rebuilt
/// plan is complete in itself. Shared by [`plan_from_report`] and
/// [`crate::recovery::prepare_resume`]. `undone`: a step, if the destination
/// folder is among those to be made again, that certainly had no effect.
pub(crate) fn include_consequences(
    original: &Plan,
    redo: &mut BTreeSet<u32>,
    undone: &dyn Fn(u32) -> bool,
) {
    // Without its destination folder the job tried nothing else, and said so
    // once. (Not if the folder was made and only not confirmed to be on disk:
    // what was moved into it is not to be moved again. There can be another file
    // at its old name by now.)
    let makes = |&&index: &&u32| {
        let step = original.steps.get(index as usize);
        step.is_some_and(|step| original.makes_destination(step)) && undone(index)
    };
    if let Some(&first) = redo.iter().find(makes) {
        redo.extend((first..original.steps.len() as u32).filter(|&index| undone(index)));
    }

    // A move into the trash that came to nothing takes its `.trashinfo`
    // away again, so repeating it starts with that (writing one that is
    // still there does nothing).
    let sidecars: Vec<u32> = redo
        .iter()
        .filter_map(|&index| match original.steps.get(index as usize) {
            Some(Step::Rename {
                depends_on: Some(gate),
                ..
            }) => Some(*gate),
            _ => None,
        })
        .filter(|&gate| {
            let step = original.steps.get(gate as usize);
            matches!(step, Some(Step::WriteTrashInfo { .. }))
        })
        .collect();
    redo.extend(sidecars);

    // Redoing a step means redoing what is gated on it. The executor does
    // not list a step in the report when it was held back only because its
    // prerequisite was *skipped* (that would report one decision as
    // several), so those dependents are found here, by the dependency
    // itself. Dependencies only ever point backwards, so one ascending
    // pass reaches the whole chain.
    for (index, step) in original.steps.iter().enumerate() {
        if step
            .depends_on()
            .is_some_and(|dependency| redo.contains(&dependency))
        {
            redo.insert(index as u32);
        }
    }

    // Creating something inside a directory changes that directory's
    // mtime. The planner defers every directory's own `SetMeta` to the
    // very end of the plan for exactly that reason -- but on the first
    // run those `SetMeta`s *succeeded*, so they are not in the redo set,
    // and the entries this re-run creates would leave their parent
    // directories stamped "now" instead of with the source's timestamps
    // (found by the data-safety suite, T-10.2.1). So: every `SetMeta`
    // whose target is an ancestor of something a redone step creates is
    // redone too. They sit after those steps in the original order, which
    // is the order `rebuild_subset` keeps.
    let mut touched_dirs: HashSet<VPath> = HashSet::new();
    for &index in redo.iter() {
        let created = match original.steps.get(index as usize) {
            Some(
                Step::CreateDir { dest, .. }
                | Step::CopyFile { dest, .. }
                | Step::Reflink { dest, .. }
                | Step::Rename { dest, .. }
                | Step::Link { dest, .. },
            ) => Some(dest),
            Some(Step::Symlink { link_path, .. }) => Some(link_path),
            _ => None,
        };
        let mut ancestor = created.and_then(VPath::parent);
        while let Some(dir) = ancestor {
            ancestor = dir.parent();
            if !touched_dirs.insert(dir) {
                break;
            }
        }
    }
    if !touched_dirs.is_empty() {
        for (index, step) in original.steps.iter().enumerate() {
            if let Step::SetMeta { target, .. } = step
                && touched_dirs.contains(target)
            {
                redo.insert(index as u32);
            }
        }
    }
}

/// The shared "keep only these step indices, remapping `depends_on` onto
/// the smaller list" transformation behind both [`plan_from_report`]
/// (T-5.2.4: re-run what didn't work) and [`crate::recovery::
/// plan_from_recovery`] (T-5.2.5: resume what was interrupted) -- see the
/// module doc comment's "`depends_on` remapping" section for the two cases
/// (cleared vs. remapped) this implements. Both callers differ only in
/// *how* they arrive at `redo` (a finished job's errors/skips vs. a
/// crash-recovered journal's dangling intents); once they have it, rebuild
/// ing the plan is exactly the same operation, so it lives here once
/// rather than being duplicated per caller.
///
/// `redo` is a `BTreeSet` (not a `Vec`/slice) so this function's own
/// contract -- ascending original order, deduplicated -- is enforced by
/// the type the caller hands in, rather than by a documented-but-
/// unenforced calling convention.
///
/// `landed`: alternate names steps of `original` were published under by
/// the run that is being redone ([`Plan::landed`], from the journal; the
/// report's [`JobReport::landed`] for a re-run), on top of
/// `original.landed`. A redone step that follows one that is *not* redone
/// -- the `SetMeta` of a copy an `AutoRename` answer put at `a (2).bin` --
/// is pointed at the alternate, not at the file that was at the planned
/// name; and every alternate is claimed, so nothing of the rebuilt job
/// overwrites it.
pub(crate) fn rebuild_subset(
    original: &Plan,
    redo: BTreeSet<u32>,
    landed: &[crate::plan::Landing],
) -> Plan {
    let landed: HashMap<u32, &VPath> = original
        .landed
        .iter()
        .chain(landed)
        .map(|landing| (landing.step_index, &landing.dest))
        .collect();
    let claimed = claimed_destinations(original, &redo, &landed);
    let mut new_index_of: HashMap<u32, u32> = HashMap::with_capacity(redo.len());
    let mut steps: Vec<Step> = Vec::with_capacity(redo.len());
    for &old_index in &redo {
        let Some(step) = original.steps.get(old_index as usize) else {
            continue;
        };
        new_index_of.insert(old_index, steps.len() as u32);
        let mut step = step.clone();
        if let Some(producer) = step.depends_on()
            && !redo.contains(&producer)
            && let Some(alternate) = landed.get(&producer)
            && let Some(planned) = original
                .steps
                .get(producer as usize)
                .and_then(Step::written_path)
            && let Some(path) = step.followed_path_mut()
            && path == planned
        {
            *path = (*alternate).clone();
        }
        steps.push(step);
    }

    // A second pass, not a fused one: a step's dependency may point
    // *forward* in principle, and in any case the map isn't complete until
    // every redone step has been assigned its new index.
    for step in &mut steps {
        if let Some(dependency) = depends_on_mut(step) {
            *dependency = dependency.and_then(|old| new_index_of.get(&old).copied());
        }
    }

    // Same folders to guard, each to be re-recorded by the job that runs
    // this plan: a drive re-plugged or remounted since may carry another
    // device number (`crate::anchor`, "Re-run and resume").
    // The renamed items this plan still carries over keep their note, so
    // the rebuilt job's report says where they went too.
    let written: HashSet<&VPath> = steps.iter().filter_map(Step::written_path).collect();
    let renamed = original
        .renamed
        .iter()
        .filter(|renamed| written.contains(&renamed.dest))
        .cloned()
        .collect();
    let mut plan = Plan::new(steps, original.options)
        .with_anchors(
            original
                .anchors
                .iter()
                .map(DeviceAnchor::forget_device)
                .collect(),
        )
        .with_renamed(renamed)
        // Identities kept: a re-run right after the guard refused a
        // swapped root must not record the swapped-in folder as the root.
        .with_roots(original.roots.clone())
        .with_first_made(original.makes_first.clone());
    plan.claimed = claimed;
    plan.drives = crate::drives::Drives::of_the_rest(original);
    plan.containers = original.containers.clone();
    plan
}

/// The destinations an earlier run of `original`'s job wrote that a step
/// being redone could collide with. The executor never overwrites one of
/// them ([`Plan::claimed`]): without this, a re-run or resume would be a
/// new job to which the first run's output is just "a file that was
/// there", and an overwrite policy would replace it -- after a move had
/// already removed its source. They are:
///
/// - every destination of a step *not* in `redo` (it succeeded, or a
///   resume found it done, so its output is on disk). All of them, not
///   only those in a redone step's folder: which names -- folder names
///   included -- a filesystem makes one entry (`Docs/x.txt` and
///   `docs/x.txt` on vfat; NFC and NFD on a casefolding ext4) is the
///   filesystem's business, and the executor decides by inode which one
///   is in the way;
/// - every alternate name a conflict answer published a step's output
///   under (`landed`), wherever it is -- except a `Landed` that names the
///   step's own planned destination (a later attempt came home);
/// - `original`'s own claims.
///
/// In a journal they are written front-coded (`plan::claimed_paths`):
/// a tree's paths share long prefixes.
fn claimed_destinations(
    original: &Plan,
    redo: &BTreeSet<u32>,
    landed: &HashMap<u32, &VPath>,
) -> Vec<VPath> {
    let alternates = landed.iter().filter_map(|(&index, &dest)| {
        let planned = original
            .steps
            .get(index as usize)
            .and_then(Step::written_path);
        (planned != Some(dest)).then_some(dest)
    });
    let finished = original
        .steps
        .iter()
        .enumerate()
        .filter(|(index, _)| !redo.contains(&(*index as u32)))
        .filter_map(|(_, step)| step.written_path());
    let mut seen: HashSet<&VPath> = HashSet::new();
    let mut claimed: Vec<VPath> = Vec::new();
    for path in original.claimed.iter().chain(alternates).chain(finished) {
        if seen.insert(path) {
            claimed.push(path.clone());
        }
    }
    claimed
}

/// Mutable access to whichever variants carry a `depends_on` field, or
/// `None` for the five that don't. The write-side mirror of
/// [`Step::depends_on`] -- kept private and local to this module, since
/// rebuilding a filtered plan is the only thing that has any business
/// rewriting an already-materialised step's dependency index.
fn depends_on_mut(step: &mut Step) -> Option<&mut Option<u32>> {
    match step {
        Step::Link { depends_on, .. }
        | Step::Symlink { depends_on, .. }
        | Step::SetMeta { depends_on, .. }
        | Step::Remove { depends_on, .. }
        | Step::Verify { depends_on, .. }
        | Step::Rename { depends_on, .. } => Some(depends_on),
        Step::CreateDir { .. } | Step::CopyFile { .. } | Step::Reflink { .. } => None,
        Step::WriteTrashInfo { .. } => None,
        Step::Skip { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use duet_types::{ErrorKind, MetaPatch, MountId, UnixPathBuf, VPath};

    use super::*;
    use crate::conflict::ConflictPolicy;
    use crate::job::{JobReport, SkipEntry, StepFailure};
    use crate::plan::PlanOptions;
    use crate::step::{RemoveMode, Step};

    fn vpath(p: &str) -> VPath {
        VPath::new(MountId::local(), UnixPathBuf::new(p).unwrap())
    }

    fn create_dir(path: &str) -> Step {
        Step::CreateDir {
            dest: vpath(path),
            mode: Some(0o755),
        }
    }

    fn copy_file(name: &str, size: u64) -> Step {
        Step::CopyFile {
            source: vpath(&format!("/src/{name}")),
            dest: vpath(&format!("/dst/{name}")),
            size,
            conflict: None,
        }
    }

    fn set_meta(target: &str, depends_on: Option<u32>) -> Step {
        Step::SetMeta {
            target: vpath(target),
            patch: MetaPatch::default(),
            depends_on,
        }
    }

    fn remove(target: &str, depends_on: Option<u32>) -> Step {
        Step::Remove {
            target: vpath(target),
            mode: RemoveMode::File,
            depends_on,
        }
    }

    /// The archives a job reads from are still the ones it was planned for.
    #[test]
    fn the_archives_stay_known() {
        let archive = duet_types::ContainerStamp {
            path: vpath("/a.zip"),
            size: 1,
            dev: None,
            ino: None,
            created: None,
            modified: None,
            changed: None,
        };
        let plan = four_step_plan().with_containers([archive.clone(), archive.clone()]);
        let rebuilt = rebuild_subset(&plan, [1].into_iter().collect(), &[]);
        assert_eq!(rebuilt.containers, [archive]);
    }

    fn failure(step_index: u32) -> StepFailure {
        StepFailure {
            step_index,
            path: None,
            kind: ErrorKind::Permission,
            message: "denied".to_string(),
        }
    }

    fn skip(step_index: u32) -> SkipEntry {
        SkipEntry {
            step_index,
            path: vpath("/dst/whatever"),
            reason: "destination exists".to_string(),
        }
    }

    /// A four-step copy plan: create the destination directory, then copy
    /// three files into it.
    fn four_step_plan() -> Plan {
        Plan::new(
            vec![
                create_dir("/dst"),
                copy_file("a.txt", 100),
                copy_file("b.txt", 200),
                copy_file("c.txt", 300),
            ],
            PlanOptions {
                default_conflict: ConflictPolicy::OverwriteIfOlder,
                verify: true,
                ..PlanOptions::default()
            },
        )
    }

    #[test]
    fn a_report_with_only_errors_redoes_exactly_those_steps() {
        let original = four_step_plan();
        let report = JobReport {
            errors: vec![failure(1), failure(3)],
            ..JobReport::default()
        };

        let redo = plan_from_report(&original, &report);

        assert_eq!(
            redo.steps,
            vec![copy_file("a.txt", 100), copy_file("c.txt", 300)]
        );
        assert_eq!(redo.totals.files, 2);
        assert_eq!(
            redo.totals.bytes, 400,
            "totals are recomputed for the subset"
        );
        assert_eq!(redo.totals.dirs, 0, "the succeeded CreateDir is not redone");
    }

    #[test]
    fn a_report_with_only_skips_redoes_exactly_those_steps() {
        let original = four_step_plan();
        let report = JobReport {
            skipped: vec![skip(2)],
            ..JobReport::default()
        };

        let redo = plan_from_report(&original, &report);

        assert_eq!(redo.steps, vec![copy_file("b.txt", 200)]);
    }

    /// A write-protected file the user chose to skip (T-5.1.8) is not
    /// part of "re-run the skipped items": that was the user's answer, and
    /// only a new delete, which asks again, may overturn it. A failed
    /// removal in the same job is still re-run.
    #[test]
    fn a_skipped_write_protected_file_is_not_rerun() {
        let original = crate::deleter::skip_write_protected(
            Plan::new(
                vec![remove("/d/ro", None), remove("/d/locked", None)],
                PlanOptions::default(),
            ),
            &[vpath("/d/ro")],
        );
        let report = JobReport {
            skipped: vec![SkipEntry {
                step_index: 0,
                path: vpath("/d/ro"),
                reason: crate::deleter::WRITE_PROTECTED_SKIP_REASON.to_string(),
            }],
            errors: vec![failure(1)],
            ..JobReport::default()
        };

        let redo = plan_from_report(&original, &report);

        assert_eq!(redo.steps, vec![remove("/d/locked", None)]);
    }

    /// `docs/commands.md`'s own title for this command is "re-run the
    /// failed/skipped items" -- both categories land in one plan, in
    /// original plan order, not errors-then-skips.
    #[test]
    fn errors_and_skips_combine_into_one_plan_in_original_order() {
        let original = four_step_plan();
        let report = JobReport {
            // Deliberately out of order relative to the plan, and with the
            // later index listed as the error: the rebuilt plan must still
            // read 1, 2, 3.
            errors: vec![failure(3)],
            skipped: vec![skip(2), skip(1)],
            ..JobReport::default()
        };

        let redo = plan_from_report(&original, &report);

        assert_eq!(
            redo.steps,
            vec![
                copy_file("a.txt", 100),
                copy_file("b.txt", 200),
                copy_file("c.txt", 300),
            ]
        );
    }

    #[test]
    fn a_step_reported_both_skipped_and_failed_is_redone_once() {
        let original = four_step_plan();
        let report = JobReport {
            errors: vec![failure(2)],
            skipped: vec![skip(2)],
            ..JobReport::default()
        };

        assert_eq!(plan_from_report(&original, &report).steps.len(), 1);
    }

    #[test]
    fn an_empty_report_produces_an_empty_but_valid_plan() {
        let original = four_step_plan();
        let redo = plan_from_report(&original, &JobReport::default());

        assert!(redo.steps.is_empty());
        assert_eq!(redo.totals, crate::plan::PlanTotals::default());
        assert_eq!(
            redo.options, original.options,
            "even an empty retry keeps the original job's options"
        );
    }

    #[test]
    fn the_original_plan_options_are_reused_verbatim() {
        let original = four_step_plan();
        let report = JobReport {
            errors: vec![failure(1)],
            ..JobReport::default()
        };

        let redo = plan_from_report(&original, &report);

        assert_eq!(
            redo.options.default_conflict,
            ConflictPolicy::OverwriteIfOlder
        );
        assert!(redo.options.verify);
    }

    /// A dependency on a step that *succeeded* has nothing left to gate on
    /// -- the directory really is there now -- so it is cleared rather
    /// than left pointing at whatever step now occupies index 0.
    #[test]
    fn a_dependency_on_a_step_outside_the_redo_set_is_cleared() {
        let original = Plan::new(
            vec![create_dir("/dst"), set_meta("/dst", Some(0))],
            PlanOptions::default(),
        );
        let report = JobReport {
            errors: vec![failure(1)],
            ..JobReport::default()
        };

        let redo = plan_from_report(&original, &report);

        assert_eq!(redo.steps.len(), 1);
        assert_eq!(
            redo.steps[0].depends_on(),
            None,
            "step 0 succeeded in the original run, so there is nothing left to wait for"
        );
    }

    /// Both the barrier step and its dependent are being redone, so the
    /// gate still means something -- and must point at the barrier's *new*
    /// index, not its original one.
    #[test]
    fn a_dependency_inside_the_redo_set_is_remapped_to_its_new_index() {
        let original = Plan::new(
            vec![
                create_dir("/dst"),            // 0: succeeded
                copy_file("a.txt", 10),        // 1: failed, redone
                remove("/src/a.txt", Some(1)), // 2: never reached, redone
            ],
            PlanOptions::default(),
        );
        let report = JobReport {
            errors: vec![failure(1)],
            skipped: vec![skip(2)],
            ..JobReport::default()
        };

        let redo = plan_from_report(&original, &report);

        assert_eq!(redo.steps.len(), 2);
        assert_eq!(
            redo.steps[1].depends_on(),
            Some(0),
            "the cross-device move's Remove must still be gated on its copy, at the copy's \
             new index 0 -- not the stale 1, which is now the Remove itself"
        );
    }

    /// The mixed case in one plan: one dependency remapped, one cleared.
    #[test]
    fn remapping_and_clearing_coexist_within_one_rebuilt_plan() {
        let original = Plan::new(
            vec![
                create_dir("/dst"),              // 0: succeeded
                copy_file("a.txt", 10),          // 1: failed, redone
                set_meta("/dst/a.txt", Some(1)), // 2: redone, dep redone too
                set_meta("/dst", Some(0)),       // 3: redone, dep succeeded
            ],
            PlanOptions::default(),
        );
        let report = JobReport {
            errors: vec![failure(1), failure(2), failure(3)],
            ..JobReport::default()
        };

        let redo = plan_from_report(&original, &report);

        assert_eq!(redo.steps.len(), 3);
        assert_eq!(redo.steps[1].depends_on(), Some(0));
        assert_eq!(redo.steps[2].depends_on(), None);
    }

    /// Defensive floor: a `step_index` past the end of the original plan
    /// is dropped, not panicked on. See [`plan_from_report`]'s own doc
    /// comment for why a serializable report could carry one at all.
    #[test]
    fn an_out_of_range_step_index_is_ignored_rather_than_panicking() {
        let original = four_step_plan();
        let report = JobReport {
            errors: vec![failure(1), failure(99)],
            ..JobReport::default()
        };

        let redo = plan_from_report(&original, &report);

        assert_eq!(redo.steps, vec![copy_file("a.txt", 100)]);
    }

    /// A re-run is a new job: what the first run wrote must still not be
    /// overwritten by a redone step whose name a filesystem may make one
    /// with it (here: the same name but for case, as on a vfat stick). So
    /// everything the first run wrote in the folders the re-run writes into
    /// is claimed -- the executor tells by inode which one is in the way.
    #[test]
    fn a_rebuilt_plan_claims_what_earlier_runs_wrote_under_a_redone_steps_name() {
        let copy = |from: &str, to: &str| Step::CopyFile {
            source: vpath(from),
            dest: vpath(to),
            size: 1,
            conflict: None,
        };
        let original = Plan::new(
            vec![
                copy("/a/README.md", "/dst/README.md"),
                copy("/b/readme.md", "/dst/readme.md"),
                copy("/c/other.md", "/dst/other.md"),
            ],
            PlanOptions::default(),
        );
        let report = JobReport {
            errors: vec![failure(1)],
            ..JobReport::default()
        };
        let rerun = plan_from_report(&original, &report);
        assert_eq!(rerun.steps, vec![copy("/b/readme.md", "/dst/readme.md")]);
        assert_eq!(
            rerun.claimed,
            vec![vpath("/dst/README.md"), vpath("/dst/other.md")]
        );

        // A re-run of the re-run keeps the claims.
        let again = plan_from_report(&rerun, &report_failing(0));
        assert_eq!(again.claimed, rerun.claimed);
    }

    /// The renamed items a rebuilt plan still carries over keep their
    /// note; the others are not listed.
    #[test]
    fn a_rebuilt_plan_keeps_the_renames_of_the_items_it_redoes() {
        let copy = |from: &str, to: &str| Step::CopyFile {
            source: vpath(from),
            dest: vpath(to),
            size: 1,
            conflict: None,
        };
        let rename = |source: &str, dest: &str| crate::plan::SameNameRename {
            source: vpath(source),
            requested: vpath("/dst/mod.rs"),
            dest: vpath(dest),
            note: format!("{source} was copied as ..."),
        };
        let original = Plan::new(
            vec![
                copy("/a/mod.rs", "/dst/mod.rs"),
                copy("/b/mod.rs", "/dst/mod (2).rs"),
                copy("/c/mod.rs", "/dst/mod (3).rs"),
            ],
            PlanOptions::default(),
        )
        .with_renamed(vec![
            rename("/b/mod.rs", "/dst/mod (2).rs"),
            rename("/c/mod.rs", "/dst/mod (3).rs"),
        ]);
        let rerun = plan_from_report(&original, &report_failing(2));
        assert_eq!(rerun.renamed, vec![rename("/c/mod.rs", "/dst/mod (3).rs")]);
        assert_eq!(
            rerun.claimed,
            vec![vpath("/dst/mod.rs"), vpath("/dst/mod (2).rs")]
        );
    }

    /// A copy an `AutoRename` answer put at `a (2).bin`, whose `SetMeta`
    /// and `Verify` did not run: the re-run points both at `a (2).bin`,
    /// never at the file that was at `a.bin`, and claims `a (2).bin`.
    #[test]
    fn a_rebuilt_plan_follows_and_claims_what_landed_under_another_name() {
        let original = Plan::new(
            vec![
                Step::CopyFile {
                    source: vpath("/src/a.bin"),
                    dest: vpath("/dst/a.bin"),
                    size: 1,
                    conflict: None,
                },
                Step::Verify {
                    source: vpath("/src/a.bin"),
                    dest: vpath("/dst/a.bin"),
                    algorithm: crate::step::VerifyAlgorithm::Blake3,
                    depends_on: Some(0),
                },
                set_meta("/dst/a.bin", Some(0)),
            ],
            PlanOptions::default(),
        );
        let report = JobReport {
            errors: vec![failure(1)],
            landed: vec![crate::plan::Landing {
                step_index: 0,
                dest: vpath("/dst/a (2).bin"),
            }],
            ..JobReport::default()
        };
        let rerun = plan_from_report(&original, &report);
        assert!(matches!(
            &rerun.steps[0],
            Step::Verify { dest, depends_on: None, .. } if dest == &vpath("/dst/a (2).bin")
        ));
        assert!(rerun.claimed.contains(&vpath("/dst/a (2).bin")));

        // The same from the journal, for a resume: `Plan::landed`.
        let mut journaled = original.clone();
        journaled.landed = report.landed.clone();
        let resumed = rebuild_subset(&journaled, [2].into_iter().collect(), &[]);
        assert_eq!(resumed.steps, vec![set_meta("/dst/a (2).bin", None)]);
    }

    fn report_failing(step_index: u32) -> JobReport {
        JobReport {
            errors: vec![failure(step_index)],
            ..JobReport::default()
        }
    }
}
