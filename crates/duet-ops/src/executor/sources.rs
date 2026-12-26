// SPDX-License-Identifier: MIT
//! Whether a source is still what was copied.
//!
//! A move to another drive copies everything first and removes the sources
//! last, which can be hours later; and of several hard links to one file it
//! copies one and links the others to that copy. A file that another program
//! saves in between must neither be removed for a copy of its older content
//! nor get its name on a copy of another file.
//!
//! **Every removal of a source goes through [`before_removal`]**, in the job
//! itself, after a retry, in a re-run and in any resume of a resume. It lets
//! a source go only if it knows the copy, and the source looks now as it did
//! at a [`Look`] taken *before* its content was read: by the copy itself, or
//! by a comparison with the copy. Without such a look, or if it looks
//! different, it makes the comparison, and looks again after it.
//!
//! For that the plan has to name the copy, also where the copy was made by a
//! job that is over. There the removal waits for a [`Step::Verify`] of its
//! own, which waits for nothing ([`crate::rerun`] puts them in, for re-runs
//! and resumes); it is in the journal like every step. A removal in a move
//! that names no copy is not carried out.
//!
//! A source that turns out not to be the file its link was planned to is
//! copied itself: a lost hard link does no harm.
//!
//! A look shows what was written, not what is about to be. So a file that a
//! program has open for writing, or mapped so, is not removed; and while the
//! last look is taken and until the file is gone, none can open it so
//! ([`FileSystem::hold_off_writers`]), where the filesystem can tell. Nor does
//! a look have to show a write through a mapping that was there before: one
//! taken while the file was open for writing proves nothing, and the file is
//! compared. Nothing is held off while a file is read or flushed: the copy, and
//! whatever a comparison relied on, is on disk before writers are held off,
//! and only the last look and the removal come after.
//!
//! And the drive the copy is on has to be one it can be left to alone
//! ([`crate::drives`]).
//!
//! What is left is a file renamed over the source between the last look and
//! the removal, for which there is no call that does both, and changes that do
//! not show (`documentation/known_issues.md`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use duet_types::{EntryKind, ErrorKind, Metadata, Result, Timestamp, VPath};
use duet_vfs::{EntryIdentity, FileSystem, WriterHold, Writers};

use super::{
    ActiveGuard, ExecutorContext, ProgressCounters, StepAttempt, copy_file_step, entry_turns_on,
    one_folder::real_path, verify_step,
};
use crate::anchor::AnchorRole;
use crate::chosen::{Again, Compare, Differs, Left, NOTE_OF_ANOTHER, Numbers, TakenFrom, differs};
use crate::deleter::Inside;
use crate::drives::{self, Mount};
use crate::durability::settle;
use crate::job::{JobKind, StepFailure};
use crate::journal::StepOutcome;
use crate::plan::{Durability, birth_of};
use crate::planner::metadata_to_patch;
use crate::recovery::producer_of;
use crate::step::{Step, StepKind, VerifyAlgorithm};
use crate::trash_restore::content_of_note;

/// How files looked, by path.
pub(crate) type Looks = HashMap<VPath, Look>;

/// What tells that a file was changed, short of reading it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Look {
    /// Just before it.
    at: Timestamp,
    kind: EntryKind,
    size: u64,
    modified: Option<Timestamp>,
    changed: Option<Timestamp>,
    /// `(st_dev, st_ino)`.
    number: Option<(u64, u64)>,
    has_links: bool,
    /// A program had it open for writing just after.
    has_writer: bool,
}

/// How long a file can be changed again without another time: FAT counts in
/// steps of 2 s, and what a server or a FUSE driver does is not known.
const COARSE: Duration = Duration::from_secs(2);
/// The same on the filesystems [`numbers_are_kept`] knows: the kernel's
/// clock tick, with room to spare.
const FINE: Duration = Duration::from_millis(50);

impl Look {
    /// At `path` itself, not through a symlink.
    pub(crate) async fn take(fs: &dyn FileSystem, path: &VPath) -> Result<(Look, Metadata)> {
        let at = Timestamp::from(SystemTime::now());
        let meta = fs.stat(path, false).await?;
        let look = Look {
            at,
            kind: meta.kind,
            size: meta.size,
            modified: meta.modified,
            changed: meta.changed,
            number: meta.dev.zip(meta.ino),
            has_links: meta.nlink > Some(1),
            has_writer: false,
        };
        Ok((look, meta))
    }

    /// The same before the file is read, with [`Look::has_writer`].
    ///
    /// The look comes first: a program that opens the file after the question
    /// and writes to it changes its time from then on.
    pub(crate) async fn take_to_read(
        fs: &dyn FileSystem,
        path: &VPath,
        asked: &Asked,
    ) -> Result<(Look, Metadata)> {
        let (mut look, meta) = Look::take(fs, path).await?;
        if look.kind.is_file() {
            let dev = look.number.map(|(dev, _)| dev);
            look.has_writer = matches!(asked.hold_off(fs, path, dev).await, Writers::Present);
        }
        Ok((look, meta))
    }

    /// Whether a change after it could have the times it saw. (A time in the
    /// future is another clock's.) `kept`: [`numbers_are_kept`].
    fn is_young(&self, kept: bool, sources: &Sources) -> bool {
        let nanos = |t: Timestamp| i128::from(t.secs) * 1_000_000_000 + i128::from(t.nanos);
        let step = if kept { FINE } else { COARSE }.as_nanos() as i128;
        let changed = self.changed.filter(|_| kept && !sources.unlinked(self));
        let mut times = [self.modified, changed].into_iter().flatten();
        times.any(|time| (0..step).contains(&(nanos(self.at) - nanos(time))))
    }
}

/// The filesystems (`st_dev`) that cannot tell whether a file is open for
/// writing: they are not asked for every file.
#[derive(Default)]
pub(crate) struct Asked(Mutex<HashSet<u64>>);

impl Asked {
    /// [`FileSystem::hold_off_writers`]; whatever goes wrong is for the call
    /// that needs the file to report.
    async fn hold_off(&self, fs: &dyn FileSystem, path: &VPath, dev: Option<u64>) -> Writers {
        if dev.is_some_and(|dev| self.0.lock().unwrap().contains(&dev)) {
            return Writers::Unsupported;
        }
        let found = fs.hold_off_writers(path).await;
        let found = found.unwrap_or(Writers::Unknown);
        if let (Writers::Unsupported, Some(dev)) = (&found, dev) {
            self.0.lock().unwrap().insert(dev);
        }
        found
    }
}

type LeftIn = Mutex<(HashSet<VPath>, HashSet<PathBuf>)>;

/// What the running job knows of its sources.
#[derive(Default)]
pub(super) struct Sources {
    is_move: bool,
    /// In a job that goes on after another: the mounts that one began on.
    began_on: Option<Vec<Mount>>,
    /// By the step that carried it over, or compared it: how the source
    /// looked just before.
    looks: Mutex<HashMap<u32, Look>>,
    makes_links: OnceLock<bool>,
    /// Files of which the job has removed a hard link, which gives the others
    /// a new change time.
    unlinked: Mutex<HashSet<(u64, u64)>>,
    /// Folders the job has taken something out of, which gives them another write time
    /// (only noted on drives without times of birth).
    taken_from: Mutex<HashMap<VPath, TakenFrom>>,
    /// The folders above what was left alone because it is not what the user chose, as
    /// they are written and without links: to take one would take that.
    left_in: LeftIn,
    /// The same for what could not be taken away.
    failed_in: LeftIn,
    /// [`crate::chosen::Chosen::has_waited`], when the job began.
    has_waited: bool,
    /// By device.
    numbers: Mutex<HashMap<u64, Numbers>>,
    asked: Asked,
}

impl Sources {
    pub(super) fn of(
        kind: JobKind,
        plan: &crate::plan::Plan,
        began_on: Option<Vec<Mount>>,
    ) -> Sources {
        Sources {
            is_move: kind == JobKind::Move,
            has_waited: plan.chosen.has_waited(),
            began_on,
            ..Sources::default()
        }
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
        folders.extend(
            inside
                .get(path)
                .into_iter()
                .flat_map(|is| is.folders.clone()),
        );
        for folder in folders {
            self.leave_folder(folder, left).await;
        }
    }

    /// `folder` is to stay, and those above it.
    async fn leave_folder(&self, folder: VPath, left: Left) {
        let real = real_path(&folder).await;
        let mut left_in = self.left_in(left).lock().unwrap();
        let above = std::iter::successors(Some(folder), VPath::parent);
        left_in.0.extend(above);
        let real = real.iter().flat_map(|folder| folder.ancestors());
        left_in.1.extend(real.map(Path::to_path_buf));
    }

    fn left_in(&self, left: Left) -> &LeftIn {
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
                let left_in = self.left_in(left).lock().unwrap();
                if left_in.0.contains(path) {
                    return Some(left);
                }
                if left_in.0.is_empty() {
                    continue;
                }
            }
            if real.is_none() {
                real = real_path(path).await;
            }
            let in_there = |real| self.left_in(left).lock().unwrap().1.contains(real);
            if real.as_ref().is_some_and(in_there) {
                return Some(left);
            }
        }
        None
    }

    fn look(&self, step: u32) -> Option<Look> {
        self.looks.lock().unwrap().get(&step).copied()
    }

    /// Whether the job itself gave the file its change time ([`Sources::unlinked`]).
    fn unlinked(&self, look: &Look) -> bool {
        let unlinked = self.unlinked.lock().unwrap();
        look.number.is_some_and(|number| unlinked.contains(&number))
    }

    fn record(&self, step: u32, look: Look) {
        self.looks.lock().unwrap().insert(step, look);
    }
}

/// Looks at `source`, which `step_index` is about to copy.
pub(super) async fn before_copy(ctx: &ExecutorContext, step_index: u32, source: &VPath) {
    // Only a job that removes sources, or makes links, asks later.
    let makes_links = || ctx.plan.steps.iter().any(|s| s.kind() == StepKind::Link);
    let look = if ctx.sources.is_move {
        Look::take_to_read(&*ctx.fs, source, &ctx.sources.asked).await
    } else if ctx.durable_publish || *ctx.sources.makes_links.get_or_init(makes_links) {
        Look::take(&*ctx.fs, source).await
    } else {
        return;
    };
    if let Ok((look, _)) = look {
        ctx.sources.record(step_index, look);
    }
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
    let (now, meta) = match Look::take(&*ctx.fs, source).await {
        Ok(look) => look,
        // Nothing that could be lost.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    ctx.sources.record(step_index, now);
    if let Some(copied) = copied_by.and_then(|step| ctx.sources.look(step))
        && numbers_are_kept(ctx, source, now).await
        && is_unchanged(ctx, source, copied, now).await
    {
        return Ok(None);
    }
    let (now, meta) = if ctx.sources.is_move {
        Look::take_to_read(&*ctx.fs, source, &ctx.sources.asked).await?
    } else {
        (now, meta)
    };
    ctx.sources.record(step_index, now);
    match same_content(ctx, step_index, source, now, copy).await? {
        Compared::Same => return Ok(None),
        Compared::Interrupted => return Ok(Some(StepAttempt::Interrupted)),
        Compared::Different | Compared::NoCopy | Compared::Open => {}
    }
    if !now.kind.is_file() {
        let reason = format!("{source} was a file when the job was planned and is not any more");
        return Ok(Some(skipped(reason)));
    }
    // On disk under its name before the step is done: no window of the job's
    // knows of this copy.
    let durable = ctx.plan.options.durability != Durability::None;
    // Counted as the link it was planned as: the totals have neither its
    // bytes nor it. It is shown as the current file.
    let patch = metadata_to_patch(&meta);
    let uncounted = ExecutorContext {
        staged_modes: Arc::new([(step_index, crate::plan::made_with(&patch))].into()),
        durable_publish: ctx.durable_publish || durable,
        counters: Arc::new(ProgressCounters {
            active_copies: Arc::clone(&ctx.counters.active_copies),
            ..ProgressCounters::default()
        }),
        ..ctx.clone()
    };
    let attempt = copy_file_step(
        &uncounted,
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
        ctx.fs.set_meta(&at, &patch).await?;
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

/// The comparison a removal waits for whose source was copied by a job that
/// is over (module docs). `copy` is where that copy is.
pub(super) async fn compare_again(
    ctx: &ExecutorContext,
    step_index: u32,
    source: &VPath,
    copy: &VPath,
) -> Result<StepAttempt> {
    // Compared when the resume was prepared, and neither changed since.
    if let (Some(then), Some(copy_then)) = (ctx.plan.looks.get(source), ctx.plan.looks.get(copy)) {
        let (now, _) = Look::take(&*ctx.fs, source).await?;
        if is_unchanged(ctx, source, *then, now).await
            && let Ok((copy_now, _)) = Look::take(&*ctx.fs, copy).await
            && is_unchanged(ctx, copy, *copy_then, copy_now).await
        {
            flush_content(ctx, copy, now.kind).await?;
            ctx.sources.record(step_index, *then);
            return Ok(StepAttempt::Done(StepOutcome::Succeeded));
        }
    }
    let (now, compared) = compare(ctx, step_index, source, copy).await?;
    Ok(match compared {
        Compared::Same => {
            flush_content(ctx, copy, now.kind).await?;
            ctx.sources.record(step_index, now);
            StepAttempt::Done(StepOutcome::Succeeded)
        }
        Compared::Interrupted => StepAttempt::Interrupted,
        // A comparison that finds a difference has failed, like any other
        // `Verify`.
        other => StepAttempt::Done(StepOutcome::Failed(StepFailure {
            step_index,
            path: Some(source.clone()),
            kind: ErrorKind::Fatal,
            message: why_kept(source, copy, &other),
        })),
    })
}

/// Whether the comparison `step_index` is one for [`compare_again`].
pub(super) fn is_for_removal(ctx: &ExecutorContext, gate: Option<u32>) -> bool {
    ctx.sources.is_move && gate.is_none()
}

pub(super) enum Removal {
    /// The step ends so, and the file stays.
    Kept(StepAttempt),
    /// To be carried out while this lives, if there is one.
    Now(Option<Box<dyn WriterHold>>),
}

/// Whether `step_index`, the removal of `target` once step `gate` has
/// succeeded, is to be carried out (module docs).
pub(super) async fn before_removal(
    ctx: &ExecutorContext,
    step_index: u32,
    target: &VPath,
    gate: Option<u32>,
) -> Result<Removal> {
    if !ctx.sources.is_move {
        // Somebody wants it deleted, whatever it is, or it is a `.trashinfo`.
        return Ok(Removal::Now(None));
    }
    let kept = |reason| Ok(Removal::Kept(skipped(reason)));
    let producer = gate.map(|gate| producer_of(&ctx.plan, gate));
    let copy = match producer.and_then(|step| ctx.plan.steps.get(step as usize)) {
        Some(Step::Verify { dest, .. }) => Some(dest),
        Some(
            step @ (Step::CopyFile { .. }
            | Step::Reflink { .. }
            | Step::Link { .. }
            | Step::Symlink { .. }),
        ) => step.written_path(),
        _ => None,
    };
    let (Some(producer), Some(copy)) = (producer, copy) else {
        return kept(format!(
            "it is not known where {target} was copied to, so it was not removed. Move it again"
        ));
    };
    let copy = ctx.own.follow(&ctx.plan, Some(producer), copy);
    // Asked first: a comparison would be for nothing.
    if let Some(why) = drive_objects(ctx, Some(&copy)).await {
        return kept(format!("{target} was not removed: {why}"));
    }
    let mut then = ctx.sources.look(producer);
    let mut compared = false;
    // A comparison takes minutes for a big file: the look after it counts.
    for tries_left in (0..3).rev() {
        let is_link = then.is_some_and(|then| !then.kind.is_file());
        let dev = then.and_then(|then| then.number).map(|(dev, _)| dev);
        let writers = if is_link {
            Writers::Unknown
        } else {
            ctx.sources.asked.hold_off(&*ctx.fs, target, dev).await
        };
        if matches!(writers, Writers::Present) {
            return kept(is_open(target));
        }
        let now = match Look::take(&*ctx.fs, target).await {
            Ok((now, _)) => now,
            // For the removal to report.
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Removal::Now(None)),
            Err(e) => return Err(e),
        };
        let hold = match writers {
            // (A hold on another file is worth nothing. Where numbers are not
            // to be trusted that need not be so, but cannot be told.)
            Writers::HeldOff(hold) => Some(hold).filter(|hold| is_at(hold.entry(), now)),
            _ => None,
        };
        if let Some(then) = then
            && looks_the_same(ctx, target, then, now).await
            // Right after the comparison a young file has to do, or one
            // without a time: it cannot be read for ever.
            && !then.has_writer
            && (compared || !could_hide_a_change(ctx, target, then).await)
        {
            if hold.as_ref().is_some_and(|hold| !hold.is_undisturbed()) {
                return kept(is_open(target));
            }
            // And last, after every flush, also those of other copies.
            if let Some(why) = drive_objects(ctx, Some(&copy)).await {
                return kept(format!("{target} was not removed: {why}"));
            }
            if let Some(number) = now.number.filter(|_| now.has_links) {
                ctx.sources.unlinked.lock().unwrap().insert(number);
            }
            return Ok(Removal::Now(hold));
        }
        if tries_left == 0 {
            break;
        }
        // Nobody is to wait for a comparison, nor for a flush.
        drop(hold);
        match compare(ctx, step_index, target, &copy).await? {
            (now, Compared::Same) => {
                flush_compared(ctx, &copy, now.kind).await?;
                then = Some(now);
                compared = true;
            }
            (_, Compared::Interrupted) => return Ok(Removal::Kept(StepAttempt::Interrupted)),
            (_, other) => return kept(why_kept(target, &copy, &other)),
        }
    }
    kept(format!(
        "{target} is being changed by another program, so it was not removed. Move it again"
    ))
}

/// Whether the drive that `copy` is on is one that it is not entrusted to
/// ([`crate::drives`]), and why. Without a copy, any the job writes to.
async fn drive_objects(ctx: &ExecutorContext, copy: Option<&VPath>) -> Option<String> {
    let into: Vec<VPath> = match copy {
        Some(_) => Vec::new(),
        None => {
            let roots = ctx.plan.roots.iter();
            let into = roots.filter(|root| root.role == AnchorRole::Destination);
            into.map(|root| root.path.clone()).collect()
        }
    };
    drives::why_kept(&*ctx.fs, ctx.sources.began_on.as_deref(), copy, &into).await
}

/// [`before_removal`] for the emptied folder `target`, whose copy step `made`
/// has made, if that is known. (That the copy is on disk has been seen to.)
pub(super) async fn folder_kept(
    ctx: &ExecutorContext,
    target: &VPath,
    made: Option<u32>,
) -> Option<StepAttempt> {
    if !ctx.sources.is_move {
        return None;
    }
    let made = made.map(|made| producer_of(&ctx.plan, made));
    let copy = made.and_then(|made| {
        let copy = ctx.plan.steps.get(made as usize)?.written_path()?;
        Some(ctx.own.follow(&ctx.plan, Some(made), copy))
    });
    let why = drive_objects(ctx, copy.as_ref()).await?;
    Some(skipped(format!("{target} was not removed: {why}")))
}

/// Puts `copy` on disk, content and name, once it was found to be what the
/// source is. It was flushed when it was made, but what was read just now can
/// be something another program has put there since. (Not of a symlink: that
/// what was flushed is still there was seen at the start of this very step.)
async fn flush_compared(ctx: &ExecutorContext, copy: &VPath, kind: EntryKind) -> Result<()> {
    if !kind.is_file() {
        return Ok(());
    }
    flush_content(ctx, copy, kind).await?;
    // Writing, not stalled, for the progress estimate.
    let _flushing = ActiveGuard::new(&ctx.counters.inline_syncs);
    settle(&*ctx.fs, &ctx.plan, &ctx.folders, copy).await
}

/// The same where the name of `copy` is known to be on disk.
async fn flush_content(ctx: &ExecutorContext, copy: &VPath, kind: EntryKind) -> Result<()> {
    let _flushing = ActiveGuard::new(&ctx.counters.inline_syncs);
    match kind.is_file() {
        true => ctx.fs.sync(copy).await,
        false => Ok(()),
    }
}

fn is_at(entry: EntryIdentity, now: Look) -> bool {
    now.number.is_some() && entry.dev.zip(entry.ino) == now.number
}

/// Whether the file that looked like `then` when it was read still is that
/// file. `false` where that is not certain.
async fn is_unchanged(ctx: &ExecutorContext, path: &VPath, then: Look, now: Look) -> bool {
    looks_the_same(ctx, path, then, now).await && !could_hide_a_change(ctx, path, then).await
}

/// Whether the file can have been changed after `then` and look the same.
async fn could_hide_a_change(ctx: &ExecutorContext, path: &VPath, then: Look) -> bool {
    let kept = numbers_are_kept(ctx, path, then).await;
    then.has_writer || then.modified.is_none() || then.is_young(kept, &ctx.sources)
}

async fn looks_the_same(ctx: &ExecutorContext, path: &VPath, then: Look, now: Look) -> bool {
    let kept = numbers_are_kept(ctx, path, now).await;
    (then.kind, then.size, then.modified) == (now.kind, now.size, now.modified)
        && (!kept
            || then.number == now.number
                && (then.changed == now.changed || ctx.sources.unlinked(&now)))
}

/// Whether a number says which file it is where `source` is, and the change
/// time is kept. Not on FAT, where a file gets a new number whenever it was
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
    NoCopy,
    /// Not compared: a program has the source open for writing.
    Open,
    /// Paused or cancelled.
    Interrupted,
}

/// Compares `source` with `copy`, and says how it looked before.
async fn compare(
    ctx: &ExecutorContext,
    step_index: u32,
    source: &VPath,
    copy: &VPath,
) -> Result<(Look, Compared)> {
    let (now, _) = Look::take_to_read(&*ctx.fs, source, &ctx.sources.asked).await?;
    if now.has_writer {
        return Ok((now, Compared::Open));
    }
    let compared = same_content(ctx, step_index, source, now, copy).await?;
    Ok((now, compared))
}

/// The entries themselves: of a symlink its text, not what it points at.
async fn same_content(
    ctx: &ExecutorContext,
    step_index: u32,
    source: &VPath,
    now: Look,
    copy: &VPath,
) -> Result<Compared> {
    let made = match ctx.fs.stat(copy, false).await {
        Ok(made) => made,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Compared::NoCopy),
        Err(e) => return Err(e),
    };
    if made.kind != now.kind {
        return Ok(Compared::Different);
    }
    if now.kind.is_symlink() {
        let text = ctx.fs.stat(source, false).await?.symlink_target;
        let same = text.is_some() && text == made.symlink_target;
        return Ok(if same {
            Compared::Same
        } else {
            Compared::Different
        });
    }
    if !now.kind.is_file() || made.size != now.size {
        return Ok(Compared::Different);
    }
    let blake3 = VerifyAlgorithm::Blake3;
    Ok(
        match verify_step(ctx, step_index, source, copy, blake3).await? {
            StepAttempt::Done(StepOutcome::Succeeded) => Compared::Same,
            StepAttempt::Done(_) | StepAttempt::Refused(_) => Compared::Different,
            StepAttempt::Interrupted => Compared::Interrupted,
        },
    )
}

fn is_open(source: &VPath) -> String {
    format!(
        "{source} is open for writing in another program, so it was not removed. Its copy may \
         already be out of date: close the file there, then re-run the skipped items"
    )
}

fn why_kept(source: &VPath, copy: &VPath, why: &Compared) -> String {
    match why {
        Compared::Open => is_open(source),
        Compared::NoCopy => {
            format!("{copy} is not there any more, so {source} was not removed. Move it again")
        }
        _ => format!(
            "{source} changed since it was copied, so it was not removed; {copy} has the older \
             version. Move it again"
        ),
    }
}

/// What [`not_the_chosen`] says.
pub(super) enum Chosen {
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
) -> Result<Chosen> {
    let checked = is_the_chosen(ctx, step_index, path).await?;
    if matches!(checked, Chosen::Not(_)) {
        ctx.sources.leave(path, &ctx.plan.inside, Left::Alone).await;
    }
    Ok(checked)
}

async fn is_the_chosen(ctx: &ExecutorContext, step_index: u32, path: &VPath) -> Result<Chosen> {
    let not = |reason: String| Ok(Chosen::Not(skipped(reason)));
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
        return not(Differs::Another.reason(again));
    }
    let Some(item) = ctx.plan.chosen.get(step_index) else {
        return Ok(Chosen::Is(Taking::default()));
    };
    let meta = match ctx.fs.stat(path, false).await {
        Ok(meta) => meta,
        // For the step to report.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Chosen::Is(Taking::default())),
        Err(e) => return Err(e),
    };
    if meta.is_dir()
        && let Some(left) = ctx.sources.holds_one(path).await
    {
        return not(again.holds_one(left));
    }
    let drive = ctx.sources.numbers_at(&*ctx.fs, path, &meta).await;
    let takes_along = ctx.sources.is_move || restores;
    let number = meta.dev.zip(meta.ino);
    let compare = Compare {
        content: ctx.sources.has_waited && !(takes_along && drive.kept),
        by_the_job: number.is_some_and(|n| ctx.sources.unlinked.lock().unwrap().contains(&n)),
        taken_from: ctx.sources.taken_from.lock().unwrap().get(path).copied(),
        drive,
    };
    if let Some(differs) = differs(item, path, &meta, compare).await {
        return not(match about {
            Some(_) => NOTE_OF_ANOTHER.to_string(),
            None => differs.reason(again),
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
    Ok(Chosen::Is(taking))
}

/// The step that was to take `taking` ended with `attempt`: what it changed elsewhere is
/// no change by somebody else. (Steps of these kinds run one by one.)
pub(super) async fn has_taken(ctx: &ExecutorContext, taking: Taking, attempt: &StepAttempt) {
    if !matches!(attempt, StepAttempt::Done(StepOutcome::Succeeded)) {
        return;
    }
    if let Some(number) = taking.number {
        ctx.sources.unlinked.lock().unwrap().insert(number);
    }
    let Some((folder, before)) = taking.from else {
        return;
    };
    let after = written(&*ctx.fs, &folder).await;
    let mut taken_from = ctx.sources.taken_from.lock().unwrap();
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
        return ctx.sources.leave(path, inside, Left::Failed).await;
    }
    if let Some(is_in) = inside.get(path)
        && let Some(real) = &is_in.real
        && !is_gone(&*ctx.fs, real).await
    {
        for folder in &is_in.folders {
            ctx.sources.leave_folder(folder.clone(), Left::Failed).await;
        }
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

fn skipped(reason: String) -> StepAttempt {
    StepAttempt::Done(StepOutcome::Skipped { reason })
}
