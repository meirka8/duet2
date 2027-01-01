// SPDX-License-Identifier: MIT
//! Just before a chosen item is taken away: whether it is still the one the user chose
//! ([`crate::chosen`] compares), and what stays with one that is not, or that could not
//! be taken: the chosen folders it is in.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use duet_types::{ErrorKind, Metadata, Result, Timestamp, VPath};
use duet_vfs::FileSystem;

use super::sources::skipped;
use super::{ExecutorContext, StepAttempt, one_folder::real_path};
use crate::chosen::{Again, Compare, Differs, Left, NOTE_OF_ANOTHER, Numbers, TakenFrom, differs};
use crate::deleter::Inside;
use crate::drives::DriveCheck;
use crate::job::JobKind;
use crate::journal::StepOutcome;
use crate::plan::{Plan, birth_of};
use crate::step::Step;
use crate::trash_restore::content_of_note;

/// What the running job knows of the items the user chose.
#[derive(Default)]
pub(super) struct ChosenItems {
    /// [`crate::chosen::Chosen::has_waited`], when the job began or went on after a
    /// pause.
    has_waited: AtomicBool,
    /// The run goes on after an interruption ([`Plan::goes_on_with`]): that can have
    /// been a cut, and what the user is told to do with what it leaves alone waits for
    /// the check of a drive that does not repair itself.
    after_an_interruption: AtomicBool,
    /// Those checks, by the folder of the item.
    drives: Mutex<HashMap<Option<VPath>, DriveCheck>>,
    /// By device.
    numbers: Mutex<HashMap<u64, Numbers>>,
    /// Folders the job has taken something out of, which gives them another write time
    /// (only noted on drives without times of birth).
    taken_from: Mutex<HashMap<VPath, TakenFrom>>,
    /// The folders above what was left alone because it is not what the user chose: to
    /// take one would take that.
    left_in: Mutex<Folders>,
    /// The same for what could not be taken away.
    failed_in: Mutex<Folders>,
}

#[derive(Default)]
struct Folders {
    /// As their paths are.
    written: HashSet<VPath>,
    /// Without links.
    real: HashSet<PathBuf>,
    /// Those of `written` whose real path was looked for.
    resolved: HashSet<VPath>,
}

impl ChosenItems {
    /// The job begins, or goes on after a pause: did it wait for that? How long the job
    /// itself takes does not count.
    pub(super) fn goes_on(&self, plan: &Plan) {
        if plan.chosen.has_waited() {
            self.has_waited.store(true, Ordering::Relaxed);
        }
        if plan.goes_on_with().is_some() {
            self.after_an_interruption.store(true, Ordering::Relaxed);
        }
    }

    /// The check of the drive `path` is on, for what is said of it when it stays: in a
    /// run that goes on after an interruption only. Looked up once for each folder.
    fn drive_of(&self, path: &VPath) -> Option<DriveCheck> {
        if !self.after_an_interruption.load(Ordering::Relaxed) {
            return None;
        }
        let folder = path.parent();
        if let Some(known) = self.drives.lock().unwrap().get(&folder) {
            return Some(known.clone());
        }
        // (Not with the lock held: it reads what is mounted.)
        let drive = DriveCheck::of(path);
        self.drives.lock().unwrap().insert(folder, drive.clone());
        Some(drive)
    }

    /// Asked once for each drive: a server is asked every time.
    async fn numbers_at(&self, fs: &dyn FileSystem, path: &VPath, meta: &Metadata) -> Numbers {
        let known = |dev| self.numbers.lock().unwrap().get(&dev).copied();
        if let Some(numbers) = meta.dev.and_then(known) {
            return numbers;
        }
        let numbers = Numbers::at(fs, path).await;
        if let Some(dev) = meta.dev {
            self.numbers.lock().unwrap().insert(dev, numbers);
        }
        numbers
    }

    /// The folders of `path` are to stay, since it does: those above it by its path, or
    /// really, and those the plan knows it is in, as a link can lead elsewhere by now.
    async fn leave(&self, path: &VPath, inside: &Inside, left: Left) {
        let mut folders: Vec<VPath> = path.parent().into_iter().collect();
        if let Some(is_in) = inside.get(path) {
            folders.extend(is_in.folders.iter().cloned());
        }
        self.leave_folders(folders, inside, left).await;
    }

    /// `folders` are to stay, and all that those are in.
    async fn leave_folders(&self, folders: Vec<VPath>, inside: &Inside, left: Left) {
        let new: Vec<VPath> = {
            let known = &mut *self.folders(left).lock().unwrap();
            let named = crate::deleter::add_with_theirs(folders, inside, &mut known.written);
            // (One that was only passed on the way up before is not among these.)
            let new = named.into_iter();
            new.filter(|folder| known.resolved.insert(folder.clone()))
                .collect()
        };
        for folder in new {
            if let Some(real) = real_path(&folder).await {
                let above = real.ancestors().map(Path::to_path_buf);
                self.folders(left).lock().unwrap().real.extend(above);
            }
        }
    }

    fn folders(&self, left: Left) -> &Mutex<Folders> {
        match left {
            Left::Alone => &self.left_in,
            Left::Failed => &self.failed_in,
        }
    }

    /// Whether something in the folder `path`, by whatever way, stays.
    async fn holds_one(&self, path: &VPath) -> Option<Left> {
        let mut real = None;
        for left in [Left::Alone, Left::Failed] {
            {
                let folders = self.folders(left).lock().unwrap();
                if folders.written.contains(path) {
                    return Some(left);
                }
                if folders.written.is_empty() {
                    continue;
                }
            }
            if real.is_none() {
                real = real_path(path).await;
            }
            let in_there = |real| self.folders(left).lock().unwrap().real.contains(real);
            if real.as_ref().is_some_and(in_there) {
                return Some(left);
            }
        }
        None
    }
}

/// What [`not_the_chosen`] says.
pub(super) enum Checked {
    /// How the step ends: it is not the item the user chose any more.
    Not(StepAttempt),
    /// It may be taken. [`has_taken`] wants this then.
    Is(Taking),
}

#[derive(Default)]
pub(super) struct Taking {
    /// It has other names.
    number: Option<(u64, u64)>,
    /// The folder it is taken out of, and when that was written to.
    from: Option<(VPath, Option<Timestamp>)>,
}

/// Before `step_index` takes `path` away: whether that is still the item the user chose
/// ([`crate::chosen`]).
///
/// A delete also leaves a file that was written to since, if the job had to wait. A
/// move, or a restore from the trash, takes that along; only where nothing else tells
/// one file from another does it count there too.
///
/// What is left alone is not taken with a chosen folder it is in, either.
pub(super) async fn not_the_chosen(
    ctx: &ExecutorContext,
    step_index: u32,
    path: &VPath,
) -> Result<Checked> {
    let checked = is_the_chosen(ctx, step_index, path).await?;
    if matches!(checked, Checked::Not(_)) {
        ctx.chosen_items
            .leave(path, &ctx.plan.inside, Left::Alone)
            .await;
    }
    Ok(checked)
}

async fn is_the_chosen(ctx: &ExecutorContext, step_index: u32, path: &VPath) -> Result<Checked> {
    let not = |reason: String| Ok(Checked::Not(skipped(reason)));
    let of_the_trash = matches!(ctx.kind, JobKind::RestoreFromTrash | JobKind::PurgeTrash);
    let about = content_of_note(path).filter(|_| of_the_trash);
    if let Some(about) = &about {
        // The job has taken that away before it comes here.
        match ctx.fs.stat(about, false).await {
            Ok(_) => return not(NOTE_OF_ANOTHER.to_string()),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let restores = ctx.kind == JobKind::RestoreFromTrash && about.is_none();
    let again = match ctx.kind {
        JobKind::Move => Again::Move,
        JobKind::RestoreFromTrash => Again::Restore,
        _ => Again::Delete,
    };
    // Its note says that another item has the name now.
    if restores && is_of_another_note(ctx, step_index).await? {
        let drive = ctx.chosen_items.drive_of(path);
        return not(Differs::Another.reason(again, drive.as_ref()));
    }
    let Some(item) = ctx.plan.chosen.get(step_index) else {
        return Ok(Checked::Is(Taking::default()));
    };
    let meta = match ctx.fs.stat(path, false).await {
        Ok(meta) => meta,
        // For the step to report.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Checked::Is(Taking::default())),
        Err(e) => return Err(e),
    };
    if meta.is_dir()
        && let Some(left) = ctx.chosen_items.holds_one(path).await
    {
        let drive = ctx.chosen_items.drive_of(path);
        return not(again.holds_one(left, drive.as_ref()));
    }
    let drive = ctx.chosen_items.numbers_at(&*ctx.fs, path, &meta).await;
    let takes_along = (ctx.kind == JobKind::Move) || restores;
    let number = meta.dev.zip(meta.ino);
    let compare = Compare {
        content: ctx.chosen_items.has_waited.load(Ordering::Relaxed)
            && !(takes_along && drive.kept),
        by_the_job: number.is_some_and(|n| ctx.sources.has_unlinked(n)),
        taken_from: ctx
            .chosen_items
            .taken_from
            .lock()
            .unwrap()
            .get(path)
            .copied(),
        drive,
    };
    if let Some(differs) = differs(item, path, &meta, compare).await {
        return not(match about {
            Some(_) => NOTE_OF_ANOTHER.to_string(),
            None => differs.reason(again, ctx.chosen_items.drive_of(path).as_ref()),
        });
    }
    let mut taking = Taking {
        number: number.filter(|_| meta.nlink > Some(1)),
        from: None,
    };
    if birth_of(&meta).is_none()
        && let Some(folder) = path.parent()
    {
        let before = written(&*ctx.fs, &folder).await;
        taking.from = Some((folder, before));
    }
    Ok(Checked::Is(taking))
}

/// The step that was to take `taking` ended with `attempt`: what it changed elsewhere is
/// no change by somebody else. (Steps of these kinds run one by one.)
pub(super) async fn has_taken(ctx: &ExecutorContext, taking: Taking, attempt: &StepAttempt) {
    if !matches!(attempt, StepAttempt::Done(StepOutcome::Succeeded)) {
        return;
    }
    if let Some(number) = taking.number {
        ctx.sources.unlinks(number);
    }
    let Some((folder, before)) = taking.from else {
        return;
    };
    let after = written(&*ctx.fs, &folder).await;
    let mut taken_from = ctx.chosen_items.taken_from.lock().unwrap();
    match taken_from.get_mut(&folder) {
        // Somebody wrote to it since the last time: it stays as it was then, and so
        // another one.
        Some(last) if last.after != before => {}
        Some(last) => last.after = after,
        None => {
            taken_from.insert(folder, TakenFrom { before, after });
        }
    }
}

async fn written(fs: &dyn FileSystem, folder: &VPath) -> Option<Timestamp> {
    fs.stat(folder, true).await.ok()?.modified
}

/// `step` ended with `outcome`: if it could not take a chosen item away, the chosen
/// folders that is in are to stay. They would go with it in them.
///
/// One that is not there needs nothing. But it may only not be found by its path any
/// more, which led through a link.
pub(super) async fn has_ended(
    ctx: &ExecutorContext,
    step_index: u32,
    step: &Step,
    outcome: &StepOutcome,
) {
    let (Step::Remove { target: path, .. } | Step::Rename { source: path, .. }) = step else {
        return;
    };
    let StepOutcome::Failed(failure) = outcome else {
        return;
    };
    // (Once the job was stopped, nothing goes any more.)
    if ctx.plan.chosen.get(step_index).is_none() || ctx.guard.halted().is_some() {
        return;
    }
    let inside = &ctx.plan.inside;
    if failure.kind != ErrorKind::NotFound || !is_gone(&*ctx.fs, path).await {
        return ctx.chosen_items.leave(path, inside, Left::Failed).await;
    }
    if let Some(is_in) = inside.get(path)
        && let Some(real) = &is_in.real
        && !is_gone(&*ctx.fs, real).await
    {
        let folders = is_in.folders.clone();
        let state = &ctx.chosen_items;
        state.leave_folders(folders, inside, Left::Failed).await;
    }
}

async fn is_gone(fs: &dyn FileSystem, path: &VPath) -> bool {
    matches!(fs.stat(path, false).await, Err(e) if e.kind() == ErrorKind::NotFound)
}

/// Whether the `.trashinfo` of what `step_index` restores is not the one that was there
/// when the job was planned. One that is missing says nothing.
async fn is_of_another_note(ctx: &ExecutorContext, step_index: u32) -> Result<bool> {
    let note = step_index + 1;
    let Some(Step::Remove {
        target,
        depends_on: Some(content),
        ..
    }) = ctx.plan.steps.get(note as usize)
    else {
        return Ok(false);
    };
    let Some(item) = ctx.plan.chosen.get(note).filter(|_| *content == step_index) else {
        return Ok(false);
    };
    match crate::chosen::is_untouched(&*ctx.fs, item, target).await {
        Ok(is_untouched) => Ok(!is_untouched),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
