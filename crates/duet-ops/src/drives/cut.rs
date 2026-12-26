// SPDX-License-Identifier: MIT
//! Drives that were cut off while a job wrote to them, and that nobody has
//! checked since.
//!
//! Without a journal such a drive can have two files on the same blocks, and
//! blocks in use that count as free: whatever is written to it or removed from
//! it can then destroy a file that looks fine ([`super::DriveCheck`]). No later
//! look at it finds that out, so it is remembered until the user says that the
//! drive was checked.
//!
//! - **What a job writes to** is in its journal from its first record on
//!   ([`Drives::written`]): what names the drive, and the mount.
//! - **It was cut off** if the job did not get to its end, and that mount is
//!   gone: another boot, unmounted, pulled out. A Duet that was only killed has
//!   not harmed the drive: the kernel goes on writing. A job that did get to its
//!   end was cut off if the mount is gone by then, or if a write to it failed.
//! - **At its end the drive is flushed** ([`FileSystem::flush_drive`]), before the
//!   journal says that it is done: a job makes its files durable, not the lists of
//!   what is used, which the kernel writes up to half a minute later. A stick
//!   pulled out in that time is as damaged as in the middle of the job. If that
//!   fails, or takes longer than [`LONGEST`], it counts as cut off.
//! - **It is noted** in the file `cut-drives` beside the journals, and there on
//!   the drive of the state folder, before that journal is closed: by a discard,
//!   by a resume, or by the end of the job. As long as the journal is open it
//!   says the same itself ([`OPEN`]), for the mount it was written on.
//! - **A discard or a resume removes files**, mostly after a cut and a check, when
//!   the drive has another mount than that. So before the first of them is removed
//!   the drives are noted as cut off with the mount they have now
//!   ([`before_clearing`]), which is no question as long as it is there; and as
//!   checked once they were flushed after it.
//! - **The answer** goes to the same file. It holds for the cuts there were, not
//!   for the next one.
//!
//! Which drive that is now is told by its volume ID and size, not by its place.
//! If one of the two cannot be named, it can be any: the question is asked once
//! too often rather than once too little. Two with the same name are both asked
//! about, and one answer is for both.

use std::io::{Error, ErrorKind as IoKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duet_platform::mounts::mountinfo;
use duet_types::{ErrorKind, Result, UnixPathBuf, VPath, VfsError};
use duet_vfs::local::{drive_by_number, local_path};
use duet_vfs::{Drive, DriveId, FileSystem, LocalFs, OnDrive};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::{
    Moment, Mount, Watched, failed, failed_since, flush_turn, learned, others_done, place,
};
use crate::anchor::AnchorRole;
use crate::job::{JobId, JobKind};
use crate::journal::{JournalReader, RecoveryReport};
use crate::plan::{Plan, is_within};
use crate::step::{RemoveMode, Step};

/// A drive without a certain journal that a job writes to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrittenTo {
    /// Its volume ID and size; `None` if it has none that can be told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<(String, u64)>,
    mount: Mount,
    /// [`OnDrive::attached`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attached: Option<u64>,
    /// The job's folder on it.
    at: VPath,
}

impl WrittenTo {
    pub(super) fn at(&self) -> &VPath {
        &self.at
    }

    #[cfg(test)]
    pub(super) fn of_a_test(at: &VPath, mount: Mount, name: Option<(String, u64)>) -> Self {
        WrittenTo {
            name,
            mount,
            attached: None,
            at: at.clone(),
        }
    }

    /// Which drive its mount is of.
    pub(super) fn known(&self) -> (Mount, Option<(String, u64)>) {
        (self.mount.clone(), self.name.clone())
    }

    /// Whether it can be the same drive.
    fn may_be(&self, other: &WrittenTo) -> bool {
        match (&self.name, &other.name) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }

    /// Whether it is the same drive, mounted as it was.
    fn is_as(&self, other: &WrittenTo) -> bool {
        self.name == other.name && self.mount == other.mount && self.attached == other.attached
    }

    /// Whether it is mounted still, as it was: here, or in another place. In doubt
    /// it is not, except for a job that runs (`watched`). Before Linux 6.8 the id of
    /// a mount is given out again: another one can have it by the next start, but
    /// hardly while a job is at work, which stops when its drive goes.
    async fn is_still_mounted(&self, fs: &dyn FileSystem, watched: bool) -> bool {
        if self.place(fs, watched).await.is_none() {
            return false;
        }
        if watched {
            return true;
        }
        // Other drives are opened for that, and one can be slow.
        if tokio::runtime::Handle::try_current().is_err() {
            return !self.is_back();
        }
        let drive = self.clone();
        let is_back = tokio::task::spawn_blocking(move || drive.is_back());
        !is_back.await.unwrap_or(true)
    }

    /// Where it is mounted, as it was.
    async fn place(&self, fs: &dyn FileSystem, watched: bool) -> Option<Place> {
        if self.mount.dev.is_none() || self.mount.boot != super::boot_id() {
            return None;
        }
        let mut at = self.at.clone();
        loop {
            match fs.drive_of(&at).await {
                Ok(Drive::Is(now)) if self.is_same_mount(&now, watched) => {
                    return Some(Place::Backend(at));
                }
                // (The job can have removed it.)
                Err(e) if e.kind() == ErrorKind::NotFound => match at.parent() {
                    Some(parent) => at = parent,
                    None => break,
                },
                _ => break,
            }
        }
        for (_, at) in places(|dev| Some(dev) == self.mount.dev)? {
            if let Ok(Drive::Is(now)) = LocalFs.drive_of(&at).await
                && self.is_same_mount(&now, watched)
            {
                return Some(Place::Local(at));
            }
        }
        None
    }

    /// Whether a drive of its name is mounted under another number. An encrypted
    /// one keeps its mapping and its mount when it is pulled out, and gets new ones
    /// when it is plugged in again. (One that does not answer is not asked: the
    /// system knows the names.)
    ///
    /// Without a name it can be any that was plugged in later. Blocks.
    fn is_back(&self) -> bool {
        let others = places(|dev| libc::major(dev) != 0 && Some(dev) != self.mount.dev);
        // (In doubt it is.)
        let Some(others) = others else {
            return true;
        };
        for (dev, at) in others {
            let (id, attached) = drive_by_number(dev);
            let is_it = match &self.name {
                Some(_) => name(id) == self.name,
                None if !self.can_be_older_than(attached) => false,
                // (`LocalFs` answers when it is asked: system calls.)
                None => !matches!(
                    LocalFs.drive_of(&at).now_or_never(),
                    Some(Ok(Drive::Is(now))) if now.journal_is_certain
                ),
            };
            if is_it {
                return true;
            }
        }
        false
    }

    /// Whether the one that got the number `attached` can have come after it.
    fn can_be_older_than(&self, attached: Option<u64>) -> bool {
        match (self.attached, attached) {
            (Some(then), Some(now)) => then < now,
            _ => true,
        }
    }

    fn is_same_mount(&self, now: &OnDrive, watched: bool) -> bool {
        let mount = Mount::from(now.mount);
        let same = mount.is_surely(&self.mount) || watched && mount.may_be(&self.mount);
        // One that was pulled out stays mounted for a while: then nothing has its
        // device number, or the next one that was plugged in.
        same && match (now.attached, self.attached) {
            (None, Some(_)) => false,
            (Some(now), Some(then)) => now == then,
            (_, None) => name(now.id.clone()) == self.name,
        }
    }
}

/// Whether each of `drives` is one of `known`, mounted as it was then.
pub(crate) fn all_among(drives: &[WrittenTo], known: &[WrittenTo]) -> bool {
    let is_known = |drive: &WrittenTo| known.iter().any(|one| one.is_as(drive));
    drives.iter().all(is_known)
}

pub(super) fn name(id: Option<DriveId>) -> Option<(String, u64)> {
    id.map(|id| (id.uuid, id.size))
}

/// By whom a place on a drive can be reached.
enum Place {
    /// The backend that was asked.
    Backend(VPath),
    /// [`LocalFs`].
    Local(VPath),
}

/// Where the drives are mounted whose number `is_one`, each with that. `None`: the
/// table cannot be read.
fn places(is_one: impl Fn(u64) -> bool) -> Option<Vec<(u64, VPath)>> {
    let table = std::fs::read("/proc/self/mountinfo");
    let table = table.inspect_err(|e| tracing::warn!("the mounts cannot be read: {e}"));
    let entries = mountinfo::parse_mountinfo(&table.ok()?).into_iter();
    let found = entries
        .filter_map(|entry| {
            let dev = libc::makedev(entry.dev_major, entry.dev_minor);
            let at = is_one(dev).then(|| entry.mount_point.to_str())??;
            Some((dev, VPath::local(UnixPathBuf::new(at).ok()?)))
        })
        .collect();
    Some(found)
}

/// A drive that was cut off while a job wrote to it, not checked since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutDrive {
    job: JobId,
    kind: JobKind,
    drive: WrittenTo,
    /// Of those in the middle of a [`Clearing`]: which one it is ([`next_number`]).
    /// There can be several on one mount, and an answer is for one of them. None for
    /// what the journal tells of, or the end of the job, which are one and the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    number: Option<u64>,
}

/// That no other cut has had, also if Duet was closed since.
fn next_number() -> u64 {
    static LAST: Mutex<u64> = Mutex::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.map_or(0, |now| u64::try_from(now.as_nanos()).unwrap_or(0));
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    *last = now.max(*last + 1);
    *last
}

impl CutDrive {
    /// What the job was that was cut off.
    pub fn kind(&self) -> JobKind {
        self.kind
    }

    /// The folder on the drive that job worked in, by its path then.
    pub fn at(&self) -> &VPath {
        &self.drive.at
    }

    /// Whether the drive is known by its volume ID. If not, the one that is to
    /// be written to now can also be another.
    pub fn is_named(&self) -> bool {
        self.drive.name.is_some()
    }
}

/// What a job that has not closed its journal writes to.
#[derive(Clone)]
struct Open {
    state_dir: PathBuf,
    job: JobId,
    kind: JobKind,
    /// In this process.
    runs: bool,
    /// [`Plan::goes_on_with`].
    goes_on_with: Option<JobId>,
    drives: Recorded,
}

#[derive(Clone)]
enum Recorded {
    Yes(Vec<WrittenTo>),
    /// By a Duet that did not know of it.
    No(Vec<Folder>),
}

/// A folder of such a job, with its device and inode number.
#[derive(Clone)]
struct Folder {
    at: VPath,
    identity: Option<(u64, u64)>,
}

/// Those of this process and those the last look at the journals found.
static OPEN: Mutex<Vec<Open>> = Mutex::new(Vec::new());

fn open<T>(with: impl FnOnce(&mut Vec<Open>) -> T) -> T {
    with(&mut OPEN.lock().unwrap_or_else(|e| e.into_inner()))
}

impl Open {
    fn of(report: &RecoveryReport, state_dir: &Path) -> Open {
        let plan = &report.plan;
        Open {
            state_dir: state_dir.to_path_buf(),
            job: report.job_id,
            kind: report.kind,
            runs: false,
            goes_on_with: plan.goes_on_with,
            drives: match &plan.drives.written {
                Some(written) => Recorded::Yes(written.clone()),
                None => Recorded::No(folders_on_record(plan, report.kind)),
            },
        }
    }

    async fn drives(&self, fs: &dyn FileSystem) -> Vec<WrittenTo> {
        let folders = match &self.drives {
            Recorded::Yes(written) => return written.clone(),
            Recorded::No(folders) => folders,
        };
        let mut found = Vec::new();
        for folder in folders {
            found.extend(folder.drive(fs).await);
        }
        found
    }

    /// The drives it was cut off from. Only those are asked that can be one of
    /// `wanted`; of the others it is not known.
    async fn cut(&self, fs: &dyn FileSystem, wanted: Option<&[WrittenTo]>) -> Vec<CutDrive> {
        let mut cut = Vec::new();
        for drive in self.drives(fs).await {
            if !can_be_one(&drive, wanted) || !drive.is_still_mounted(fs, self.runs).await {
                cut.push(self.cut_from(drive));
            }
        }
        cut
    }

    fn cut_from(&self, drive: WrittenTo) -> CutDrive {
        CutDrive {
            job: self.job,
            kind: self.kind,
            drive,
            number: None,
        }
    }

    /// The same for `drives` as they are now.
    fn cut_now(&self, drives: Vec<WrittenTo>) -> Vec<CutDrive> {
        let cut = |drive| CutDrive {
            number: Some(next_number()),
            ..self.cut_from(drive)
        };
        drives.into_iter().map(cut).collect()
    }
}

/// Whether `drive` can be one of `wanted` (`None`: any).
fn can_be_one(drive: &WrittenTo, wanted: Option<&[WrittenTo]>) -> bool {
    wanted.is_none_or(|wanted| wanted.iter().any(|one| one.may_be(drive)))
}

impl Folder {
    /// The drive it can have been on: one that cannot be told, unless it was none
    /// or the very folder is on one with a journal.
    async fn drive(&self, fs: &dyn FileSystem) -> Option<WrittenTo> {
        // In an archive, or on another computer.
        if !self.at.mount().is_local() {
            return None;
        }
        if let Some((dev, ino)) = self.identity {
            if libc::major(dev) == 0 {
                return None;
            }
            let there = fs.stat(&self.at, true).await;
            if there.is_ok_and(|there| there.ino == Some(ino))
                && written_to(fs, &self.at).await.is_none()
            {
                return None;
            }
        }
        Some(WrittenTo {
            name: None,
            mount: Mount {
                dev: None,
                ids: Vec::new(),
                boot: String::new(),
            },
            attached: None,
            at: self.at.clone(),
        })
    }
}

/// Whether a job of `kind` changes the folder its sources are in.
fn changes(kind: JobKind, role: AnchorRole) -> bool {
    role == AnchorRole::Destination || kind != JobKind::Copy
}

fn folders_on_record(plan: &Plan, kind: JobKind) -> Vec<Folder> {
    let roots = plan.roots.iter().filter(|root| changes(kind, root.role));
    let mut folders: Vec<Folder> = roots
        .map(|root| Folder {
            at: root.path.clone(),
            identity: root.identity,
        })
        .collect();
    if folders.is_empty() {
        let first = plan.steps.iter().find_map(|step| changed_by(step).pop());
        folders.extend(first.map(|at| Folder { at, identity: None }));
    }
    folders
}

/// The entries `step` makes, changes or removes.
fn changed_by(step: &Step) -> Vec<VPath> {
    let also = match step {
        Step::Rename { source, .. } => Some(source),
        Step::Remove { target, .. } | Step::SetMeta { target, .. } => Some(target),
        Step::WriteTrashInfo { info_path, .. } => Some(info_path),
        _ => None,
    };
    let makes = match step {
        Step::Skip { .. } => None,
        step => step.written_path(),
    };
    makes.into_iter().chain(also).cloned().collect()
}

/// The drive the folder `at`, or the nearest above it that is there, is on;
/// `None` if a cut does it no harm.
async fn written_to(fs: &dyn FileSystem, at: &VPath) -> Option<WrittenTo> {
    let mut there = at.clone();
    loop {
        match fs.drive_of(&there).await {
            Ok(Drive::None) => return None,
            Ok(Drive::Is(on)) => {
                return (!on.journal_is_certain).then(|| WrittenTo {
                    name: name(on.id),
                    mount: Mount::from(on.mount),
                    attached: on.attached,
                    at: at.clone(),
                });
            }
            Err(e) if e.kind() == ErrorKind::NotFound => there = there.parent()?,
            // An archive, or a server that is away.
            Err(_) if !there.mount().is_local() => return None,
            // It does not answer. The kernel knows what it is all the same.
            Err(_) => {
                let mount = place::mount_over(&there).unwrap_or_else(Mount::unknown);
                if mount.dev.is_some_and(|dev| libc::major(dev) == 0) {
                    return None;
                }
                return Some(WrittenTo {
                    name: None,
                    mount,
                    attached: None,
                    at: at.clone(),
                });
            }
        }
    }
}

/// Whether `plan`, the rest of an interrupted job, was made with its drives mounted as
/// they are now, and nobody has said since that one was checked. If not, what it found
/// finished can be damaged by now: by the cut, or by the check after it. In doubt it was
/// not.
///
/// (The answers, since the mounts do not say enough before Linux 6.8: there the numbers
/// of a mount are given out again. The answers themselves and not how many, since those
/// that are not needed any more are left out of the notes.)
pub(crate) async fn is_as_prepared(
    fs: &dyn FileSystem,
    state_dir: &Path,
    kind: JobKind,
    plan: &Plan,
) -> bool {
    let Some(then) = &plan.drives.written else {
        return false;
    };
    let now = written_by(fs, kind, plan).await;
    if !all_among(&now, then) || !all_among(then, &now) {
        return false;
    }
    let state_dir = state_dir.to_path_buf();
    let notes = tokio::task::spawn_blocking(move || Notes::read(&state_dir)).await;
    let Ok(Ok(Notes { checked, .. })) = notes else {
        return false;
    };
    let is_new = |answer: &CutDrive| {
        can_be_one(&answer.drive, Some(&now)) && !plan.drives.checked.contains(answer)
    };
    !checked.iter().any(is_new)
}

/// `plan` as the journal of a job of `kind` has it that began now, for a report a
/// test makes up.
#[doc(hidden)]
pub async fn as_begun(fs: &dyn FileSystem, kind: JobKind, mut plan: Plan) -> Plan {
    plan.drives.written = Some(written_by(fs, kind, &plan).await);
    plan
}

/// The drives a job of `kind` with this plan writes to that a cut harms.
pub(crate) async fn written_by(fs: &dyn FileSystem, kind: JobKind, plan: &Plan) -> Vec<WrittenTo> {
    let roots = plan.roots.iter().filter(|root| changes(kind, root.role));
    let mut folders: Vec<VPath> = roots.map(|root| root.path.clone()).collect();
    let removed = plan.steps.iter().filter_map(|step| match step {
        Step::Remove {
            target,
            mode: RemoveMode::Recursive,
            ..
        } => Some(target),
        _ => None,
    });
    let changed = || plan.steps.iter().flat_map(changed_by);
    if folders.is_empty() {
        for entry in changed() {
            let folder = entry.parent().unwrap_or(entry);
            if folders.last() != Some(&folder) && !folders.contains(&folder) {
                folders.push(folder);
            }
        }
    }
    // Another drive mounted in the middle of it. What is removed as a whole has no
    // step for each entry.
    let is_reached = |place: &VPath| {
        changed().any(|entry| is_within(&entry, place))
            || removed.clone().any(|folder| is_within(place, folder))
    };
    let mut found: Vec<WrittenTo> = Vec::new();
    match places_below(&folders) {
        Ok(below) => {
            let below = below.into_iter();
            let below = below.filter(|(as_named, _)| is_reached(as_named));
            folders.extend(below.map(|(_, place)| place));
        }
        // Then there can be any.
        Err(at) => found.push(WrittenTo {
            name: None,
            mount: Mount::unknown(),
            attached: None,
            at,
        }),
    }
    for folder in folders {
        if let Some(drive) = written_to(fs, &folder).await
            && !found
                .iter()
                .any(|known| known.name == drive.name && known.mount == drive.mount)
        {
            found.push(drive);
        }
    }
    found
}

/// Where drives are mounted below `folders`: as the steps of the job name it, and
/// as it is. (A folder can be a symlink, or below one; in it the job follows none.)
///
/// # Errors
/// One of `folders`: the table of mounts cannot be read, and there can be some below.
fn places_below(folders: &[VPath]) -> std::result::Result<Vec<(VPath, VPath)>, VPath> {
    let mounted = places(|dev| libc::major(dev) != 0);
    let mut found = Vec::new();
    for folder in folders {
        let Ok(as_named) = local_path(folder) else {
            continue;
        };
        let Some(mounted) = &mounted else {
            return Err(folder.clone());
        };
        let real = std::fs::canonicalize(&as_named).unwrap_or_else(|_| as_named.clone());
        for (_, place) in mounted {
            let below = local_path(place).ok().and_then(|at| {
                let below = at.strip_prefix(&real).ok()?;
                (!below.as_os_str().is_empty()).then(|| as_named.join(below))
            });
            let below = below.and_then(|at| UnixPathBuf::new(at.to_str()?).ok());
            found.extend(below.map(|at| (VPath::local(at), place.clone())));
        }
    }
    Ok(found)
}

/// A job begins, whose journal has `plan`.
pub(crate) fn begins(state_dir: &Path, job: JobId, kind: JobKind, plan: &Plan) {
    let job = Open {
        state_dir: state_dir.to_path_buf(),
        job,
        kind,
        runs: true,
        goes_on_with: plan.goes_on_with,
        drives: Recorded::Yes(plan.drives.written.clone().unwrap_or_default()),
    };
    open(|open| open.push(job));
}

/// If it is known what the job writes to, the one it goes on with. (The first record
/// of its journal says both, which does not change.)
pub(crate) fn known(state_dir: &Path, job: JobId) -> Option<Option<JobId>> {
    open(|open| {
        let is_it = |open: &&Open| open.job == job && open.state_dir == state_dir;
        open.iter().find(is_it).map(|open| open.goes_on_with)
    })
}

/// How long the end of a job waits for a drive to write everything out. Mostly
/// there is next to nothing left; but it is also what other programs have written.
pub(crate) const LONGEST: Duration = Duration::from_secs(10);

enum Flushed {
    Yes,
    No,
    /// Not yet. Whether it was in the end.
    Later(oneshot::Receiver<bool>),
}

/// For a drive that is reached by its place in the kernel's table. A flush that
/// fails there is remembered as a job's own is.
pub(crate) fn at_its_place() -> Arc<dyn FileSystem> {
    let untold = Box::new(|_| Box::pin(async { true }) as BoxFuture<'static, bool>);
    Arc::new(Watched::new(Arc::new(LocalFs), untold, Vec::new()))
}

/// Writes out the drive `dev`, which `at` is on. In its turn: the kernel tells only
/// one of several flushes of a write that failed, and this one must not hear of it
/// in place of another job's window ([`flush_turn`]). `fs` notes it before the turn
/// ends ([`Watched`]).
pub(crate) fn write_out(
    fs: &dyn FileSystem,
    runtime: &tokio::runtime::Handle,
    at: &VPath,
    dev: Option<u64>,
) -> bool {
    let turn = flush_turn(dev);
    let _turn = turn.lock().unwrap_or_else(|e| e.into_inner());
    let flushed = runtime.block_on(fs.flush_drive(at));
    if let Err(e) = &flushed {
        tracing::warn!("the drive was not written out at the end of the job: {e}");
    }
    // The flush of a file beside it may have been told instead, and notes it.
    runtime.block_on(others_done(dev));
    flushed.is_ok()
}

/// Has `drives` write out everything, all at once and at most for `longest`. In threads of their own: the runtime
/// waits for its own ones when Duet is closed, and a drive can hang for minutes.
async fn flush(
    fs: &Arc<dyn FileSystem>,
    drives: impl Iterator<Item = &WrittenTo>,
    longest: Duration,
) -> Vec<Flushed> {
    let until = tokio::time::Instant::now() + longest;
    let mut begun = Vec::new();
    for drive in drives {
        let (fs, at) = match drive.place(&**fs, true).await {
            Some(Place::Backend(at)) => (Arc::clone(fs), at),
            Some(Place::Local(at)) => (at_its_place(), at),
            // (Or it cannot be told.)
            None => {
                begun.push(None);
                continue;
            }
        };
        let runtime = tokio::runtime::Handle::current();
        let dev = drive.mount.dev;
        let (done, flushed) = oneshot::channel();
        let flush = move || {
            let _ = done.send(write_out(&*fs, &runtime, &at, dev));
        };
        // (Without a thread `done` is dropped, which counts as failed.)
        let thread = std::thread::Builder::new().name("flush-drive".into());
        if let Err(e) = thread.spawn(flush) {
            tracing::warn!("no thread to write out the drive: {e}");
        }
        begun.push(Some(flushed));
    }
    let mut flushed = Vec::new();
    for flush in begun {
        flushed.push(match flush {
            None => Flushed::No,
            Some(mut flush) => match tokio::time::timeout_at(until, &mut flush).await {
                Ok(Ok(true)) => Flushed::Yes,
                Ok(_) => Flushed::No,
                Err(_) => Flushed::Later(flush),
            },
        });
    }
    flushed
}

/// It got to its end, and its journal is about to say so: its drives are flushed,
/// and what it was cut off from is noted before. It stays known until it is said
/// that the journal is [`closed`].
///
/// # Errors
/// It cannot be noted: then the journal must stay open.
pub(crate) async fn ends(
    fs: &Arc<dyn FileSystem>,
    state_dir: &Path,
    job: JobId,
    longest: Duration,
) -> Result<()> {
    let is_it = |open: &Open| open.runs && open.job == job && open.state_dir == state_dir;
    let Some(ended) = open(|open| open.iter().find(|open| is_it(open)).cloned()) else {
        return Ok(());
    };
    // (The same cut as the open journal tells of.)
    let drives = ended.drives(&**fs).await.into_iter();
    let drives = drives.map(|drive| ended.cut_from(drive)).collect();
    finish(fs, state_dir, drives, false, longest)
        .await
        .map(drop)
}

/// Whether a write to it is known to have failed.
fn is_broken(mount: &Mount) -> bool {
    failed(|failed| failed.broken.iter().any(|known| known.may_be(mount)))
}

/// Flushes `drives`, which a job in `state_dir` wrote to, and notes the cut of those
/// that are not certain to have everything, unless that `is_noted`. Returns the others.
async fn finish(
    fs: &Arc<dyn FileSystem>,
    state_dir: &Path,
    drives: Vec<CutDrive>,
    is_noted: bool,
    longest: Duration,
) -> Result<Vec<CutDrive>> {
    if drives.is_empty() {
        return Ok(Vec::new());
    }
    let since = super::now();
    let flushed = flush(fs, drives.iter().map(|cut| &cut.drive), longest).await;
    let (mut cut, mut late, mut sound) = (Vec::new(), Vec::new(), Vec::new());
    for (cut_off, flushed) in drives.into_iter().zip(flushed) {
        let drive = &cut_off.drive;
        // One that is broken stays mounted, perhaps, and is asked about once it was
        // not.
        let is_sound = drive.is_still_mounted(&**fs, true).await && !is_broken(&drive.mount);
        if is_sound && matches!(flushed, Flushed::Yes) {
            sound.push(cut_off);
            continue;
        }
        if let (true, Flushed::Later(flush)) = (is_sound, flushed) {
            late.push((cut_off.clone(), flush));
        }
        cut.push(cut_off);
    }
    if !cut.is_empty() && !is_noted {
        in_the_notes(state_dir, move |state_dir| note(state_dir, &cut)).await?;
    }
    take_back(fs, state_dir, late, since);
    Ok(sound)
}

/// `write` with the folder of the notes. (Another Duet can hold up the file.)
async fn in_the_notes(
    state_dir: &Path,
    write: impl FnOnce(&Path) -> Result<()> + Send + 'static,
) -> Result<()> {
    let state_dir = state_dir.to_path_buf();
    let written = tokio::task::spawn_blocking(move || write(&state_dir)).await;
    written.map_err(|e| Box::new(VfsError::new(ErrorKind::Fatal, e.to_string())))?
}

/// Once such a flush, begun after `since`, is done after all, nothing is wrong with
/// the drive: if it is still there, and nobody else was told of a failed write.
fn take_back(
    fs: &Arc<dyn FileSystem>,
    state_dir: &Path,
    late: Vec<(CutDrive, oneshot::Receiver<bool>)>,
    since: Moment,
) {
    for (cut, flush) in late {
        let (fs, state_dir) = (Arc::clone(fs), state_dir.to_path_buf());
        tokio::spawn(async move {
            let is_done = flush.await.is_ok_and(|done| done);
            let (drive, mount) = (&cut.drive, &cut.drive.mount);
            if !is_done
                || is_broken(mount)
                || failed_since(mount.dev, since)
                || !drive.is_still_mounted(&*fs, true).await
            {
                return;
            }
            let noted = tokio::task::spawn_blocking(move || drives_checked(&state_dir, &[cut]));
            if let Ok(Err(e)) = noted.await {
                tracing::warn!("a drive will be asked about without need: {e}");
            }
        });
    }
}

/// What files of an interrupted job are about to be removed from.
#[must_use]
pub(crate) struct Clearing {
    fs: Arc<dyn FileSystem>,
    state_dir: PathBuf,
    drives: Vec<CutDrive>,
}

/// Files of the interrupted job of `report` are about to be removed: notes the
/// drives they can be on as cut off, as those are mounted now. (After a cut the
/// mounts on record are gone, and the question about them was answered. Those that
/// are not still have what the job wrote before Duet was killed.) `fs`: see
/// [`at_its_place`].
///
/// # Errors
/// It cannot be noted: then nothing may be removed.
pub(crate) async fn before_clearing(
    fs: Arc<dyn FileSystem>,
    state_dir: &Path,
    report: &RecoveryReport,
) -> Result<Clearing> {
    let job = Open::of(report, state_dir);
    let mut drives = written_by(&*fs, report.kind, &report.plan).await;
    if let Recorded::Yes(written) = &job.drives {
        for drive in written {
            if drive.is_still_mounted(&*fs, true).await
                && !drives
                    .iter()
                    .any(|now| now.name == drive.name && now.mount == drive.mount)
            {
                drives.push(drive.clone());
            }
        }
    }
    let drives = job.cut_now(drives);
    if !drives.is_empty() {
        let cut = drives.clone();
        in_the_notes(state_dir, move |state_dir| {
            note(state_dir, &cut)?;
            // Crash point: noted, nothing removed.
            duet_vfs::failpoint::hit("drives.clearing.noted", 0);
            Ok(())
        })
        .await?;
    }
    Ok(Clearing {
        fs,
        state_dir: state_dir.to_path_buf(),
        drives,
    })
}

impl Clearing {
    /// Why nothing is to be removed in the folder `at`: its drive was mounted after
    /// they were noted, so a cut of it would go unnoticed.
    pub(crate) async fn forbids(&self, at: &VPath) -> Option<Box<VfsError>> {
        let now = written_to(&*self.fs, at).await?;
        let is_it = |cut: &CutDrive| {
            let noted = &cut.drive;
            noted.mount == now.mount && noted.name == now.name || noted.mount.is_surely(&now.mount)
        };
        (!self.drives.iter().any(is_it)).then(|| {
            let why = "its drive was mounted only a moment ago; try again";
            Box::new(VfsError::new(ErrorKind::Fatal, why).with_path(at.clone()))
        })
    }

    /// What could be removed is: the drives are flushed as at the end of a job, and
    /// those that have everything are not cut off. Returns these: they are answered for
    /// in the notes, though not by the user.
    ///
    /// # Errors
    /// As [`ends`].
    pub(crate) async fn done(self, longest: Duration) -> Result<Vec<CutDrive>> {
        // Crash point: removed, not flushed.
        duet_vfs::failpoint::hit("drives.clearing.removed", 0);
        let sound = finish(&self.fs, &self.state_dir, self.drives, true, longest).await?;
        let answers = sound.clone();
        in_the_notes(&self.state_dir, move |at| drives_checked(at, &answers)).await?;
        Ok(sound)
    }
}

/// The look at the journals in `state_dir` found the interrupted jobs of
/// `reports`, which nobody works on. The journals of `held` somebody writes to: of
/// those `read` could be read.
pub(crate) fn found(
    state_dir: &Path,
    reports: &[RecoveryReport],
    held: &[JobId],
    read: &[RecoveryReport],
) {
    // (Not a job that ended, though it may have left something: that has noted what
    // it was cut off from.)
    let open_ones = |reports: &[RecoveryReport]| {
        let left = reports.iter().filter(|report| report.was_interrupted());
        left.map(|report| Open::of(report, state_dir))
            .collect::<Vec<Open>>()
    };
    let (left, held_by_others) = (open_ones(reports), open_ones(read));
    open(|open| {
        open.retain(|open| open.runs || open.state_dir != state_dir || held.contains(&open.job));
        open.extend(left);
        for job in held_by_others {
            let is_it = |known: &Open| known.job == job.job && known.state_dir == job.state_dir;
            if !open.iter().any(is_it) {
                open.push(job);
            }
        }
    });
}

/// The journal of the interrupted job of `report` is about to be closed.
///
/// # Errors
/// As [`ends`].
pub(crate) fn before_closing(state_dir: &Path, report: &RecoveryReport) -> Result<()> {
    if !report.was_interrupted() {
        return Ok(());
    }
    // (`LocalFs` answers all of that when it is asked: system calls. On a thread that
    // is none of the runtime's nothing is given to another one either.)
    let job = Open::of(report, state_dir);
    let ask = || job.cut(&LocalFs, None).now_or_never();
    let cut = std::thread::scope(|scope| scope.spawn(ask).join().ok().flatten())
        .ok_or_else(|| Box::new(VfsError::new(ErrorKind::Fatal, "a drive does not answer")))?;
    note(state_dir, &cut)
}

/// The journal was closed, or never begun; or the job ended and that could not be
/// written to it: then the next look at the journals finds it interrupted.
pub(crate) fn closed(state_dir: &Path, job: JobId) {
    open(|open| open.retain(|open| open.job != job || open.state_dir != state_dir));
}

const NAME: &str = "cut-drives";

/// A line of the file.
#[derive(Serialize, Deserialize)]
enum Note {
    Cut(CutDrive),
    Checked(CutDrive),
    /// The line before it is one that a crash cut off: [`is_cut_off`].
    Torn,
}

/// Whether a line that is no note is only the beginning of one: a crash cut it off
/// before anybody relied on it. The filesystem can have filled it with zeros.
fn is_cut_off(line: &[u8]) -> bool {
    let end = line
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |i| i + 1);
    let written = &line[..end];
    written.is_empty()
        || end < line.len() && is_note(written)
        || matches!(serde_json::from_slice::<serde_json::Value>(written), Err(e) if e.is_eof())
}

/// Whether nothing was written after a line that was cut off but what comes `after`
/// it now: other ones like it, up to the one that says so ([`Note::Torn`]) or the end.
/// (That one can have been cut off too.)
fn was_at_the_end<'a>(mut after: impl Iterator<Item = &'a [u8]>) -> bool {
    let next = after.find(|line| !(line.is_empty() || !is_note(line) && is_cut_off(line)));
    next.is_none_or(|next| matches!(serde_json::from_slice(next), Ok(Note::Torn)))
}

fn is_note(line: &[u8]) -> bool {
    serde_json::from_slice::<Note>(line).is_ok()
}

/// The cuts in it, and those that were answered for.
#[derive(Default)]
struct Notes {
    cut: Vec<CutDrive>,
    checked: Vec<CutDrive>,
}

fn error(at: &Path, e: Error) -> Box<VfsError> {
    let mut error = VfsError::from_io(e);
    if let Some(Ok(at)) = at.to_str().map(UnixPathBuf::new) {
        error = error.with_path(VPath::local(at));
    }
    Box::new(error)
}

impl Notes {
    fn read(state_dir: &Path) -> Result<Notes> {
        let at = state_dir.join(NAME);
        let text = match learned::content(&at) {
            Ok(text) => text,
            Err(e) if e.kind() == IoKind::NotFound => return Ok(Notes::default()),
            Err(e) => return Err(error(&at, e)),
        };
        let mut notes = Notes::default();
        let mut lines = text.split(|byte| *byte == b'\n');
        while let Some(line) = lines.next() {
            match serde_json::from_slice(line) {
                Ok(Note::Cut(cut)) => notes.cut.push(cut),
                Ok(Note::Checked(cut)) => notes.checked.push(cut),
                Ok(Note::Torn) => {}
                // A newer Duet's, which this one must not pass over.
                Err(_) if serde_json::from_slice::<serde_json::Value>(line).is_ok() => {
                    let why = "it was written by a newer Duet";
                    return Err(error(&at, Error::new(IoKind::InvalidData, why)));
                }
                Err(_) if line.is_empty() => {}
                Err(_) if is_cut_off(line) && was_at_the_end(lines.clone()) => {}
                // It can have been a cut.
                Err(_) => {
                    let why = "a line of it is damaged";
                    return Err(error(&at, Error::new(IoKind::InvalidData, why)));
                }
            }
        }
        Ok(notes)
    }
}

/// So large the file is shortened before the next note.
const LONG: u64 = 64 << 10;

/// Only one Duet at a time changes the file: whoever has the state folder locked.
/// `None` where the filesystem has no locks: then it is only appended to.
fn alone(state_dir: &Path) -> Option<std::fs::File> {
    let folder = std::fs::File::open(state_dir).ok()?;
    rustix::fs::flock(&folder, rustix::fs::FlockOperation::LockExclusive).ok()?;
    Some(folder)
}

/// Leaves out the cuts that were answered for. Not those of a job that can still be
/// gone on with: it has to know that it was cut off, checked or not.
fn shorten(state_dir: &Path) -> Result<()> {
    let at = state_dir.join(NAME);
    let unfinished = JournalReader::look_at_open(state_dir)?;
    let Notes { cut, checked } = Notes::read(state_dir)?;
    let is_needed = |cut: &CutDrive| unfinished.contains(&cut.job);
    let cuts = cut
        .iter()
        .filter(|cut| is_needed(cut) || !checked.contains(cut));
    let answers = checked.iter().filter(|cut| is_needed(cut));
    let all = (cuts.cloned().map(Note::Cut)).chain(answers.cloned().map(Note::Checked));
    let mut text: Vec<Vec<u8>> = Vec::new();
    for note in all {
        let line = serde_json::to_vec(&note).map_err(|e| error(&at, e.into()))?;
        if !text.contains(&line) {
            text.push(line);
        }
    }
    let new = state_dir.join(format!("{NAME}.new"));
    let write = || {
        // (Left by a crash.)
        match std::fs::remove_file(&new) {
            Err(e) if e.kind() != IoKind::NotFound => return Err(e),
            _ => {}
        }
        let mut lines = text.join(&b'\n');
        lines.push(b'\n');
        learned::append(state_dir, &new, &lines)?;
        // Crash point: both are there, and the old one counts.
        duet_vfs::failpoint::hit("drives.cut.shortened", 0);
        std::fs::rename(&new, &at)?;
        std::fs::File::open(state_dir)?.sync_all()
    };
    write().map_err(|e| error(&at, e))
}

fn append(state_dir: &Path, notes: &[Note]) -> Result<()> {
    let at = state_dir.join(NAME);
    let alone = alone(state_dir);
    if alone.is_some()
        && std::fs::symlink_metadata(&at).is_ok_and(|there| there.is_file() && there.len() > LONG)
        && let Err(e) = shorten(state_dir)
    {
        tracing::warn!("the notes of drives that were cut off were not shortened: {e}");
    }
    let mut text = Vec::new();
    // From now on it is not at the end any more.
    let there = learned::content(&at).unwrap_or_default();
    let mut lines = there.rsplit(|byte| *byte == b'\n');
    let last = lines.find(|line| !line.is_empty()).unwrap_or_default();
    let torn = !last.is_empty() && !is_note(last) && is_cut_off(last);
    for note in torn.then_some(&Note::Torn).into_iter().chain(notes) {
        // A line of its own also after one that a crash cut off.
        text.push(b'\n');
        serde_json::to_writer(&mut text, note).map_err(|e| error(&at, e.into()))?;
        text.push(b'\n');
    }
    learned::append(state_dir, &at, &text).map_err(|e| error(&at, e))
}

fn note(state_dir: &Path, cut: &[CutDrive]) -> Result<()> {
    // (If it cannot be read, one may be there twice.)
    let known = Notes::read(state_dir).unwrap_or_default();
    let is_new = |cut: &&CutDrive| !known.cut.contains(cut) && !known.checked.contains(cut);
    let new: Vec<Note> = cut.iter().filter(is_new).cloned().map(Note::Cut).collect();
    if new.is_empty() {
        return Ok(());
    }
    append(state_dir, &new)?;
    // Crash point: the note is there, the journal is still open.
    duet_vfs::failpoint::hit("drives.cut.noted", 0);
    Ok(())
}

/// The drives that were cut off and not checked, as far as they are not still
/// mounted as they were.
pub(crate) struct Unchecked {
    drives: Vec<CutDrive>,
    /// Those the interrupted job was cut off from, checked or not.
    of_the_job: Vec<WrittenTo>,
    /// What was answered.
    checked: Vec<CutDrive>,
}

impl Unchecked {
    /// `also`: the job that is to be gone on with or discarded. `written`: what the
    /// job writes to that this is asked for. No other drives are asked, as one that
    /// hangs must not hold up a job it has nothing to do with; they count as not
    /// checked.
    ///
    /// # Errors
    /// What is noted cannot be read, or the folder with the journals.
    pub(crate) async fn now(
        fs: &dyn FileSystem,
        state_dir: &Path,
        also: Option<&RecoveryReport>,
        written: &[WrittenTo],
    ) -> Result<Unchecked> {
        // Another Duet can have been cut off since the last look. (Before the notes:
        // it writes them before it closes a journal.)
        let at = state_dir.to_path_buf();
        let look = move || JournalReader::look_at_open(&at).and_then(|_| Notes::read(&at));
        let looked = tokio::task::spawn_blocking(look).await;
        let notes = looked.map_err(|e| VfsError::new(ErrorKind::Fatal, e.to_string()))??;
        let mut jobs: Vec<Open> = open(|open| open.clone());
        jobs.retain(|open| open.state_dir == state_dir);
        let Notes { mut cut, checked } = notes;
        let mut of_the_job = Vec::new();
        if let Some(report) = also {
            // What a job that came to its end was cut off from is only noted.
            let noted = cut.iter().chain(&checked);
            let noted = noted.filter(|noted| noted.job == report.job_id);
            for drive in noted.map(|noted| &noted.drive) {
                if !drive.is_still_mounted(fs, false).await {
                    of_the_job.push(drive.clone());
                }
            }
        }
        if let Some(report) = also.filter(|report| report.was_interrupted()) {
            let job = Open::of(report, state_dir);
            of_the_job.extend(job.cut(fs, None).await.into_iter().map(|cut| cut.drive));
            jobs.push(job);
        }
        for job in jobs {
            cut.extend(job.cut(fs, Some(written)).await);
        }
        let mut unchecked: Vec<CutDrive> = Vec::new();
        for cut in cut {
            if !checked.contains(&cut)
                && !unchecked.contains(&cut)
                && (!can_be_one(&cut.drive, Some(written))
                    || !cut.drive.is_still_mounted(fs, false).await)
            {
                unchecked.push(cut);
            }
        }
        Ok(Unchecked {
            drives: unchecked,
            of_the_job,
            checked,
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.drives.is_empty()
    }

    /// Those that one of `drives` can be.
    pub(super) fn among(&self, drives: &[WrittenTo]) -> Vec<CutDrive> {
        let is_one = |cut: &&CutDrive| drives.iter().any(|drive| drive.may_be(&cut.drive));
        self.drives.iter().filter(is_one).cloned().collect()
    }

    /// The answers about `drives`, for [`is_as_prepared`].
    pub(crate) fn answers_about(&self, drives: &[WrittenTo]) -> Vec<CutDrive> {
        let is_one = |cut: &&CutDrive| can_be_one(&cut.drive, Some(drives));
        self.checked.iter().filter(is_one).cloned().collect()
    }

    /// Those a job of `kind` with this plan would write to.
    pub(crate) async fn of_a_job(
        &self,
        fs: &dyn FileSystem,
        kind: JobKind,
        plan: &Plan,
    ) -> Vec<CutDrive> {
        if self.drives.is_empty() {
            return Vec::new();
        }
        self.among(&written_by(fs, kind, plan).await)
    }

    /// Whether the interrupted job was cut off from the drive the folder `at` is
    /// on. What its journal says of a file there is no evidence then, checked or
    /// not: the check itself shortens the one of two files that share a block, and
    /// that can be the finished one.
    pub(crate) async fn was_cut_off(&self, fs: &dyn FileSystem, at: &VPath) -> bool {
        if self.of_the_job.is_empty() {
            return false;
        }
        match written_to(fs, at).await {
            Some(now) => self.of_the_job.iter().any(|drive| now.may_be(drive)),
            None => false,
        }
    }

    /// Whether the folder `at` can be on one of them: why nothing is to be
    /// removed there.
    pub(crate) async fn forbids(&self, fs: &dyn FileSystem, at: &VPath) -> Option<Box<VfsError>> {
        if self.drives.is_empty() {
            return None;
        }
        let drive = written_to(fs, at).await?;
        (!self.among(&[drive]).is_empty()).then(|| {
            let why = "its drive was cut off and has to be checked for errors first";
            Box::new(VfsError::new(ErrorKind::Fatal, why).with_path(at.clone()))
        })
    }
}

/// The drives a job of `kind` with this plan would write to, move from or delete
/// from although an earlier job was cut off there and nobody has checked them
/// since: to be asked about before the job is queued. Empty: nothing to ask.
///
/// Several can be one drive, cut off more than once. The answer
/// ([`drives_checked`]) is for all of them.
///
/// Reads files of Duet and asks the kernel: not for a UI thread.
///
/// # Errors
/// What is noted about such drives cannot be read: it is not known whether there
/// is something to ask.
pub async fn unchecked_drives(
    fs: &dyn FileSystem,
    state_dir: &Path,
    kind: JobKind,
    plan: &Plan,
) -> Result<Vec<CutDrive>> {
    let written = written_by(fs, kind, plan).await;
    let unchecked = Unchecked::now(fs, state_dir, None, &written).await?;
    Ok(unchecked.among(&written))
}

/// The user has checked `drives` for errors: they are not asked about again
/// unless they are cut off once more. On the drive when it returns. Blocks.
///
/// # Errors
/// It cannot be written down: the question stays.
pub fn drives_checked(state_dir: &Path, drives: &[CutDrive]) -> Result<()> {
    if drives.is_empty() {
        return Ok(());
    }
    let checked: Vec<Note> = drives.iter().cloned().map(Note::Checked).collect();
    append(state_dir, &checked)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use async_trait::async_trait;
    use duet_types::{Caps, MetaPatch, Metadata, Timestamp};
    use duet_vfs::{
        AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DeviceIdentity, DirEntry,
        ListOpts, Mode, RemoveKind, RenameFlags, VolumeStats, WriteOpts,
    };
    use futures_util::stream::BoxStream;
    use tempfile::TempDir;

    use super::super::{Because, FIRST_UNIQUE, failed_now, remember_because};
    use super::*;
    use crate::journal::{Journal, JournalRecord};
    use crate::plan::PlanOptions;

    type OnLook = Box<dyn Fn(&Stick) -> bool + Send>;

    /// Every path is on it. (Its number no other test has, and no real drive.)
    struct Stick {
        dev: u64,
        /// How often it was plugged in; 0: it is not there.
        mounted: AtomicU64,
        fails: AtomicBool,
        /// While set, a flush does not return.
        hold: AtomicBool,
        flushes: AtomicU64,
        /// How often it was asked which one it is.
        asked: AtomicU64,
        /// So often it does not say which one it is.
        silent: AtomicU64,
        /// What happens when the files to be removed are looked for: whether that
        /// succeeds.
        on_look: Mutex<Option<OnLook>>,
    }

    /// What a discard does, whose removals are left out.
    async fn cleared(
        fs: &Arc<dyn FileSystem>,
        state_dir: &Path,
        report: &RecoveryReport,
        longest: Duration,
    ) -> Result<()> {
        let clearing = before_clearing(Arc::clone(fs), state_dir, report).await?;
        clearing.done(longest).await.map(drop)
    }

    /// The cuts that were not answered for.
    fn open_ones(state_dir: &Path) -> Vec<CutDrive> {
        let Notes { mut cut, checked } = Notes::read(state_dir).unwrap();
        cut.retain(|cut| !checked.contains(cut));
        cut.dedup();
        cut
    }

    impl Stick {
        fn new() -> Arc<Stick> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let minor = NEXT.fetch_add(1, Ordering::SeqCst) as u32;
            Arc::new(Stick {
                dev: libc::makedev(4000, minor),
                mounted: AtomicU64::new(1),
                fails: AtomicBool::new(false),
                hold: AtomicBool::new(false),
                flushes: AtomicU64::new(0),
                asked: AtomicU64::new(0),
                silent: AtomicU64::new(0),
                on_look: Mutex::default(),
            })
        }

        fn drive(&self) -> VfsResult<Drive> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let mounted = self.mounted.load(Ordering::SeqCst);
            let less = |silent: u64| silent.checked_sub(1);
            let is_silent = self
                .silent
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, less);
            if mounted == 0 || is_silent.is_ok() {
                return unused();
            }
            Ok(Drive::Is(OnDrive {
                mount: DeviceIdentity {
                    dev: Some(self.dev),
                    mount_id: Some(FIRST_UNIQUE + mounted),
                },
                journal_is_certain: false,
                id: Some(DriveId {
                    uuid: format!("{:x}", self.dev),
                    size: 1 << 30,
                }),
                attached: Some(mounted),
            }))
        }

        /// An interrupted delete on it, as the journal has it.
        async fn interrupted(self: &Arc<Self>, state_dir: &Path) -> RecoveryReport {
            let kind = JobKind::Delete { permanent: true };
            let step = Step::Remove {
                target: VPath::local(UnixPathBuf::new("/stick/file").unwrap()),
                mode: RemoveMode::File,
                depends_on: None,
            };
            let plan = Plan::new(vec![step], PlanOptions::default());
            let plan = as_begun(&**self, kind, plan).await;
            assert_eq!(plan.drives.written.as_ref().unwrap().len(), 1);
            let mut journal = Journal::open(JobId(1), state_dir).unwrap();
            let started = JournalRecord::JobStarted {
                job_id: JobId(1),
                started_at: Timestamp::EPOCH,
                plan,
                kind,
            };
            journal.append(&started).unwrap();
            drop(journal);
            JournalReader::scan(state_dir).unwrap().pop().unwrap()
        }
    }

    type VfsResult<T> = duet_types::Result<T>;

    fn unused<T>() -> VfsResult<T> {
        Err(Box::new(VfsError::new(ErrorKind::Fatal, "not there")))
    }

    #[async_trait]
    impl FileSystem for Stick {
        fn scheme(&self) -> &'static str {
            "file"
        }
        fn caps(&self) -> Caps {
            Caps::empty()
        }
        fn read_dir(&self, _: &VPath, _: ListOpts) -> BoxStream<'_, VfsResult<Vec<DirEntry>>> {
            if let Some(happens) = self.on_look.lock().unwrap().as_ref()
                && !happens(self)
            {
                return Box::pin(futures_util::stream::iter([unused()]));
            }
            Box::pin(futures_util::stream::empty())
        }
        async fn stat(&self, _: &VPath, _: bool) -> VfsResult<Metadata> {
            unused()
        }
        async fn volume_stats(&self, _: &VPath) -> VfsResult<VolumeStats> {
            unused()
        }
        async fn open_read(&self, _: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
            unused()
        }
        async fn open_write(
            &self,
            _: &VPath,
            _: WriteOpts,
        ) -> VfsResult<Box<dyn AsyncWriteCommit>> {
            unused()
        }
        async fn create_dir(&self, _: &VPath, _: Option<Mode>) -> VfsResult<()> {
            unused()
        }
        async fn remove(&self, _: &VPath, _: RemoveKind) -> VfsResult<()> {
            unused()
        }
        async fn rename(&self, _: &VPath, _: &VPath, _: RenameFlags) -> VfsResult<()> {
            unused()
        }
        async fn link(&self, _: &VPath, _: &VPath) -> VfsResult<()> {
            unused()
        }
        async fn symlink(&self, _: &str, _: &VPath) -> VfsResult<()> {
            unused()
        }
        async fn set_meta(&self, _: &VPath, _: &MetaPatch) -> VfsResult<()> {
            unused()
        }
        fn watch(&self, _: &VPath) -> VfsResult<BoxStream<'_, ChangeEvent>> {
            unused()
        }
        async fn server_side_copy(
            &self,
            _: &VPath,
            _: &VPath,
            _: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> VfsResult<CopyOutcome> {
            Ok(CopyOutcome::Unsupported)
        }
        async fn drive_of(&self, _: &VPath) -> VfsResult<Drive> {
            self.drive()
        }
        async fn flush_drive(&self, _: &VPath) -> VfsResult<()> {
            while self.hold.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            self.flushes.fetch_add(1, Ordering::SeqCst);
            match self.fails.load(Ordering::SeqCst) {
                true => unused(),
                false => Ok(()),
            }
        }
    }

    const SOON: Duration = Duration::from_millis(50);

    /// After a cut the mounts on record are gone, and a discard removes files from
    /// the drive where it is mounted then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_discard_flushes_the_drive_as_it_is_mounted_now() {
        for fails in [false, true] {
            let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
            let report = stick.interrupted(dir.path()).await;
            stick.mounted.store(2, Ordering::SeqCst);
            stick.fails.store(fails, Ordering::SeqCst);
            let fs: Arc<dyn FileSystem> = stick.clone();
            cleared(&fs, dir.path(), &report, LONGEST).await.unwrap();
            assert_eq!(stick.flushes.load(Ordering::SeqCst), 1, "fails: {fails}");
            let cut = open_ones(dir.path());
            let mounts: Vec<_> = cut.iter().map(|cut| cut.drive.mount.ids.clone()).collect();
            let expected = if fails {
                vec![vec![FIRST_UNIQUE + 2]]
            } else {
                vec![]
            };
            assert_eq!(mounts, expected, "fails: {fails}");
        }
    }

    /// Only killed: the drive has what the job wrote, and perhaps not yet on it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_discard_flushes_a_drive_that_is_still_mounted_once() {
        let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
        let report = stick.interrupted(dir.path()).await;
        let fs: Arc<dyn FileSystem> = stick.clone();
        cleared(&fs, dir.path(), &report, LONGEST).await.unwrap();
        assert_eq!(stick.flushes.load(Ordering::SeqCst), 1);
        assert_eq!(open_ones(dir.path()), []);
        // Also if the job's folder is on another drive by now.
        let mut elsewhere = report;
        elsewhere.plan.steps.clear();
        let cleared = cleared(&fs, dir.path(), &elsewhere, LONGEST);
        cleared.await.unwrap();
        assert_eq!(stick.flushes.load(Ordering::SeqCst), 2);
    }

    /// It was not there when the drives were noted: nothing is removed from it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nothing_is_removed_from_a_drive_that_was_mounted_after_the_note() {
        for mounted in [1, 0] {
            let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
            let path = |p: &str| VPath::local(UnixPathBuf::new(p).unwrap());
            let mut report = stick.interrupted(dir.path()).await;
            report.plan.steps = vec![Step::CopyFile {
                source: path("/elsewhere/file"),
                dest: path("/stick/file"),
                conflict: None,
                size: 1,
            }];
            report.incomplete_steps = vec![0];
            report.orphaned_partials = vec![(0, ".duet-partial-1-file".to_string())];
            let fs: Arc<dyn FileSystem> = stick.clone();
            let written = written_by(&*stick, report.kind, &report.plan).await;
            let unchecked = Unchecked::now(&*stick, dir.path(), None, &written);
            let unchecked = unchecked.await.unwrap();
            assert!(unchecked.is_empty());
            stick.mounted.store(mounted, Ordering::SeqCst);
            let clearing = before_clearing(fs, dir.path(), &report).await.unwrap();
            stick.mounted.store(1, Ordering::SeqCst);
            let may = crate::recovery::May {
                unchecked: &unchecked,
                clearing: &clearing,
            };
            let cleared = crate::recovery::clear_up(&*stick, &report, may).await;
            // (Any removal fails on this one.)
            assert_eq!(cleared.is_ok(), mounted == 0);
            assert_eq!(
                clearing.forbids(&path("/stick")).await.is_some(),
                mounted == 0
            );
            drop(clearing);
        }
    }

    /// Only what a crash cut off while it was written counts as never written.
    #[test]
    fn a_damaged_line_of_the_notes_is_no_torn_one() {
        let cut = |job| CutDrive {
            job: JobId(job),
            kind: JobKind::Copy,
            drive: WrittenTo {
                name: Some(("ABCD".into(), 1)),
                mount: Mount::unknown(),
                attached: None,
                at: VPath::local(UnixPathBuf::new("/stick/\u{e4}").unwrap()),
            },
            number: None,
        };
        let dir = TempDir::new().unwrap();
        let at = dir.path().join(NAME);
        note(dir.path(), &[cut(1)]).unwrap();
        let first = std::fs::read(&at).unwrap();
        let line = first.trim_ascii();
        let jobs = || {
            let notes = Notes::read(dir.path()).ok()?;
            Some(notes.cut.iter().map(|cut| cut.job.0).collect::<Vec<_>>())
        };
        // Every length it can have been cut off at, and what comes after it.
        for zeros in [0, 7] {
            for len in 0..line.len() {
                let tail = [&line[..len], &vec![0; zeros]].concat();
                std::fs::write(&at, [&first, &b"\n"[..], &tail].concat()).unwrap();
                assert_eq!(jobs(), Some(vec![1]), "{len}, {zeros}");
                note(dir.path(), &[cut(2)]).unwrap();
                note(dir.path(), &[cut(3)]).unwrap();
                assert_eq!(jobs(), Some(vec![1, 2, 3]), "{len}, {zeros}");
                shorten(dir.path()).unwrap();
                assert_eq!(jobs(), Some(vec![1, 2, 3]), "{len}, {zeros}");
            }
        }
        // The line that says so is cut off itself, once or again and again.
        let half = [&first[..], &line[..line.len() / 2]].concat();
        let next = b"\n\"Torn\"\n\n{\"Cut\":";
        for len in 0..=next.len() {
            for times in 1..4 {
                std::fs::write(&at, [&half, &next[..len].repeat(times)[..]].concat()).unwrap();
                assert_eq!(jobs(), Some(vec![1]), "{len}, {times}");
                note(dir.path(), &[cut(2)]).unwrap();
                assert_eq!(jobs(), Some(vec![1, 2]), "{len}, {times}");
            }
        }
        let mut wrong = line.to_vec();
        wrong[6] = b';';
        let half = &line[..line.len() / 2];
        let middle = |what: &[u8]| [&first, what, b"\n", &first].concat();
        for text in [
            middle(half),
            middle(&wrong),
            middle(&[0; 9]),
            middle(&[&[0; 9], line].concat()),
            [&first, &wrong[..]].concat(),
            vec![0xff; 40],
        ] {
            std::fs::write(&at, &text).unwrap();
            assert_eq!(jobs(), None, "{}", String::from_utf8_lossy(&text));
            // What comes after it is noted all the same.
            note(dir.path(), &[cut(4)]).unwrap();
            assert!(std::fs::read(&at).unwrap().len() > text.len());
            assert_eq!(jobs(), None);
        }
    }

    /// The rest of a job is worked out while nothing is wrong with its drive: that the
    /// flush after its clearing-up answers for itself does not make it an old one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_answers_of_others_make_a_plan_an_old_one() {
        let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
        let report = stick.interrupted(dir.path()).await;
        for _ in 0..3 {
            let places: Arc<dyn FileSystem> = stick.clone();
            let resume = crate::recovery::decide(&*stick, &report, dir.path(), places).await;
            let plan = resume.unwrap().plan;
            let is_as_prepared = async || {
                let kind = report.kind;
                super::is_as_prepared(&*stick, dir.path(), kind, &plan).await
            };
            assert!(is_as_prepared().await);
            let its = written_by(&*stick, report.kind, &plan).await;
            let cut = CutDrive {
                job: JobId(7),
                kind: JobKind::Copy,
                drive: its[0].clone(),
                number: Some(next_number()),
            };
            drives_checked(dir.path(), &[cut]).unwrap();
            assert!(!is_as_prepared().await);
        }
        assert!(stick.flushes.load(Ordering::SeqCst) >= 3);
    }

    /// By its volume ID and size alone; what is on any other one stays as it was, and
    /// is refused.
    #[tokio::test]
    async fn the_folders_of_a_job_are_known_again_on_its_own_drive_only() {
        for (is_its_own, mounted) in [(true, 2), (false, 2), (true, 1)] {
            let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
            let mut plan = stick.interrupted(dir.path()).await.plan;
            plan.anchors = vec![crate::anchor::DeviceAnchor {
                path: VPath::local(UnixPathBuf::new("/stick").unwrap()),
                role: crate::anchor::AnchorRole::Destination,
                dev: Some(stick.dev),
                mount_id: Some(FIRST_UNIQUE + 1),
                mount_root: true,
            }];
            if !is_its_own {
                let written = plan.drives.written.as_mut().unwrap();
                written[0].name = Some(("another".to_string(), 1 << 30));
            }
            stick.mounted.store(mounted, Ordering::SeqCst);
            let known = super::super::held::Known::by(&[&plan], None);
            let now = known.as_mounted_now(&*stick, plan).await;
            let expected = FIRST_UNIQUE + if is_its_own { mounted } else { 1 };
            assert_eq!(now.anchors[0].mount_id, Some(expected));
        }
    }

    /// What hangs or not is nothing to a job that writes to another drive.
    #[tokio::test]
    async fn only_drives_that_can_be_the_jobs_are_asked() {
        let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
        let report = stick.interrupted(dir.path()).await;
        let its = written_by(&*stick, report.kind, &report.plan).await;
        note(
            dir.path(),
            &[CutDrive {
                job: JobId(7),
                kind: JobKind::Copy,
                drive: its[0].clone(),
                number: None,
            }],
        )
        .unwrap();
        let other = WrittenTo {
            name: Some(("another".to_string(), 1)),
            ..its[0].clone()
        };
        let asked = async |written: &[WrittenTo]| {
            stick.asked.store(0, Ordering::SeqCst);
            let unchecked = Unchecked::now(&*stick, dir.path(), None, written).await;
            assert_eq!(unchecked.unwrap().among(written), []);
            stick.asked.load(Ordering::SeqCst)
        };
        assert_eq!(asked(&[other]).await, 0);
        assert!(asked(&its).await > 1);
    }

    /// The flush took longer than the job waited, and succeeded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_flush_answers_only_for_a_drive_that_is_there_and_lost_no_write() {
        for meanwhile in [
            "nothing",
            "pulled out",
            "plugged in again",
            "another flush was told of a failed write",
            "it is known as broken",
        ] {
            let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
            let report = stick.interrupted(dir.path()).await;
            stick.hold.store(true, Ordering::SeqCst);
            let fs: Arc<dyn FileSystem> = stick.clone();
            cleared(&fs, dir.path(), &report, SOON).await.unwrap();
            let notes = || Notes::read(dir.path()).unwrap();
            assert_eq!(notes().cut.len(), 1, "{meanwhile}");
            assert_eq!(notes().checked, [], "{meanwhile}");
            match meanwhile {
                "pulled out" => stick.mounted.store(0, Ordering::SeqCst),
                "plugged in again" => stick.mounted.store(2, Ordering::SeqCst),
                "another flush was told of a failed write" => failed_now(Some(stick.dev)),
                "it is known as broken" => {
                    let broken = notes().cut[0].drive.mount.clone();
                    remember_because(&[broken], Because::Broken);
                }
                _ => {}
            }
            stick.hold.store(false, Ordering::SeqCst);
            let is_taken_back = async {
                while notes().checked.is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            let longest = match meanwhile {
                "nothing" => Duration::from_secs(20),
                _ => Duration::from_millis(500),
            };
            let taken_back = tokio::time::timeout(longest, is_taken_back).await.is_ok();
            assert_eq!(taken_back, meanwhile == "nothing", "{meanwhile}");
            assert_eq!(stick.flushes.load(Ordering::SeqCst), 1, "{meanwhile}");
        }
    }

    /// The user has answered for the cut, a resume or a discard removes what is left,
    /// and the stick is pulled out before that is flushed; or Duet is killed there.
    /// That is another cut, whatever becomes of the resume or the discard.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drive_that_goes_while_files_are_removed_is_asked_about_again() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum By {
            Discard,
            Resume,
            Killed,
        }
        for by in [By::Discard, By::Resume, By::Killed] {
            for (pulled, seen) in [(true, true), (true, false), (false, true), (false, false)] {
                let what = format!("{by:?}, pulled: {pulled}, seen: {seen}");
                let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
                let mut report = stick.interrupted(dir.path()).await;
                let path = |p: &str| VPath::local(UnixPathBuf::new(p).unwrap());
                report.plan.steps = vec![Step::CopyFile {
                    source: path("/elsewhere/file"),
                    dest: path("/stick/file"),
                    conflict: None,
                    size: 1,
                }];
                report.incomplete_steps = vec![0];
                report.orphaned_partials = vec![(0, ".duet-partial-1-file".to_string())];
                let ask = || async {
                    let plan = &report.plan;
                    let asked = unchecked_drives(&*stick, dir.path(), report.kind, plan);
                    asked.await.unwrap()
                };
                stick.mounted.store(2, Ordering::SeqCst);
                let cut = ask().await;
                assert_eq!(cut.len(), 1, "{what}: the premise");
                drives_checked(dir.path(), &cut).unwrap();
                *stick.on_look.lock().unwrap() = Some(Box::new(move |stick| {
                    if pulled {
                        stick.mounted.store(0, Ordering::SeqCst);
                    }
                    seen
                }));
                let places = || -> Arc<dyn FileSystem> { stick.clone() };
                let ended = match by {
                    By::Discard => {
                        let discarded =
                            crate::recovery::discard(&*stick, &report, dir.path(), places());
                        discarded.await.is_ok()
                    }
                    By::Resume => {
                        let resumed =
                            crate::recovery::decide(&*stick, &report, dir.path(), places());
                        let resumed = resumed.await;
                        resumed.is_ok_and(|resumed| !resumed.plan.steps.is_empty())
                    }
                    By::Killed => {
                        let clearing = before_clearing(places(), dir.path(), &report).await;
                        drop(clearing.unwrap());
                        false
                    }
                };
                if by != By::Killed && !pulled {
                    assert_eq!(ended, seen, "{what}");
                }
                // The question waits until the stick is mounted anew.
                if !pulled {
                    assert_eq!(ask().await, [], "{what}: it is still there");
                }
                stick.mounted.store(3, Ordering::SeqCst);
                let asked = usize::from(pulled || by == By::Killed);
                assert_eq!(ask().await.len(), asked, "{what}");
            }
        }
    }

    /// The job wrote to it, and when it is to be flushed the drive does not say for a
    /// moment which one it is, or is gone: that is no flush.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drive_that_could_not_be_flushed_is_asked_about() {
        let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
        let report = stick.interrupted(dir.path()).await;
        let fs: Arc<dyn FileSystem> = stick.clone();
        let mut noted = 0;
        for silent in 1..=2 {
            let job = JobId(2 + silent);
            begins(dir.path(), job, report.kind, &report.plan);
            stick.silent.store(silent, Ordering::SeqCst);
            ends(&fs, dir.path(), job, LONGEST).await.unwrap();
            closed(dir.path(), job);
            assert_eq!(stick.silent.load(Ordering::SeqCst), 0, "the premise");
            noted += 1;
            assert_eq!(open_ones(dir.path()).len(), noted);
        }
    }

    /// The flush of a file that ran beside the one at the end is told of the failed
    /// write, and says so later.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_flush_at_the_end_waits_for_those_beside_it() {
        let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
        let report = stick.interrupted(dir.path()).await;
        let beside = super::super::running::Flushing::of(Some(stick.dev));
        let mount = stick.drive().map(|drive| match drive {
            Drive::Is(on) => Mount::from(on.mount),
            Drive::None => unreachable!(),
        });
        let says_so = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            remember_because(&[mount.unwrap()], Because::Broken);
            beside.noted();
        });
        let fs: Arc<dyn FileSystem> = stick.clone();
        cleared(&fs, dir.path(), &report, LONGEST).await.unwrap();
        says_so.join().unwrap();
        assert_eq!(open_ones(dir.path()).len(), 1);
    }

    /// What was answered for one removal is no answer for the next on the same mount.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_discard_is_noted_like_the_first() {
        let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
        let report = stick.interrupted(dir.path()).await;
        let fs: Arc<dyn FileSystem> = stick.clone();
        cleared(&fs, dir.path(), &report, LONGEST).await.unwrap();
        assert_eq!(open_ones(dir.path()), []);
        let second = before_clearing(Arc::clone(&fs), dir.path(), &report).await;
        assert_eq!(open_ones(dir.path()).len(), 1);
        shorten(dir.path()).unwrap();
        assert_eq!(open_ones(dir.path()).len(), 1);
        second.unwrap().done(LONGEST).await.unwrap();
        assert_eq!(open_ones(dir.path()), []);
    }

    /// Another Duet has the notes locked: the threads of the runtime go on.
    #[tokio::test]
    async fn whoever_waits_for_the_notes_holds_up_nobody_else() {
        for after_the_flush in [false, true] {
            let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
            let report = stick.interrupted(dir.path()).await;
            stick.mounted.store(2, Ordering::SeqCst);
            stick.fails.store(true, Ordering::SeqCst);
            let fs: Arc<dyn FileSystem> = stick.clone();
            let begun = match after_the_flush {
                true => Some(
                    before_clearing(fs.clone(), dir.path(), &report)
                        .await
                        .unwrap(),
                ),
                false => None,
            };
            let locked = alone(dir.path()).expect("it has locks");
            let at = dir.path().to_path_buf();
            let discard = tokio::spawn(async move {
                match begun {
                    Some(begun) => begun.done(LONGEST).await.map(drop),
                    None => cleared(&fs, &at, &report, LONGEST).await,
                }
            });
            // (It is the only thread. Held up, it would never get to the end of this,
            // so another one ends that.)
            let (free, is_free) = std::sync::mpsc::channel::<()>();
            let guard = std::thread::spawn(move || {
                let went_on = is_free.recv_timeout(Duration::from_secs(20)).is_ok();
                drop(locked);
                went_on
            });
            tokio::time::sleep(Duration::from_millis(200)).await;
            let flushes = stick.flushes.load(Ordering::SeqCst);
            assert_eq!(flushes, u64::from(after_the_flush));
            // (A cut that is noted already needs no second note.)
            assert!(
                after_the_flush || !discard.is_finished(),
                "the premise: it waits"
            );
            free.send(()).ok();
            assert!(guard.join().unwrap(), "held up");
            discard.await.unwrap().unwrap();
            assert_eq!(open_ones(dir.path()).len(), 1);
        }
    }

    /// All was done and flushed, but the journal does not say so: a cut after that
    /// is asked about.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_job_whose_end_cannot_be_written_stays_one_that_can_be_cut_off() {
        for batches in [1, 2] {
            let (dir, stick) = (TempDir::new().unwrap(), Stick::new());
            let mut plan = Plan::new(Vec::new(), PlanOptions::default());
            plan.roots.push(crate::plan::JobRoot {
                path: VPath::local(UnixPathBuf::new("/stick").unwrap()),
                identity: None,
                born: None,
                mount: None,
                role: AnchorRole::Destination,
            });
            let kind = JobKind::Copy;
            let report = crate::executor::execute(
                stick.clone(),
                JobId(1),
                kind,
                plan.clone(),
                Journal::that_takes(batches, JobId(1), dir.path()),
                1,
                tokio::sync::mpsc::unbounded_channel().0,
                crate::executor::ExecutionControl::new(),
                None,
            )
            .await;
            assert_eq!(report.errors.len(), 2 - batches, "{report:?}");
            assert_eq!(stick.flushes.load(Ordering::SeqCst), 1);
            let asked = || unchecked_drives(&*stick, dir.path(), kind, &plan);
            assert_eq!(asked().await.unwrap(), [], "it is still mounted");
            stick.mounted.store(2, Ordering::SeqCst);
            assert_eq!(asked().await.unwrap().len(), 2 - batches);
        }
    }

    #[test]
    fn a_drive_without_a_name_can_be_one_that_was_plugged_in_later() {
        let numbered = |attached| WrittenTo {
            name: None,
            mount: Mount::unknown(),
            attached,
            at: VPath::local(UnixPathBuf::new("/stick").unwrap()),
        };
        assert!(numbered(Some(7)).can_be_older_than(Some(8)));
        assert!(!numbered(Some(7)).can_be_older_than(Some(6)));
        assert!(numbered(Some(7)).can_be_older_than(None));
        assert!(numbered(None).can_be_older_than(Some(6)));
    }
}
