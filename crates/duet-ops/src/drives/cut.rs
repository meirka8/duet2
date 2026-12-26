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
//! - **It is noted** in the file `cut-drives` beside the journals, and there on
//!   the drive of the state folder, before that journal is closed: by a discard,
//!   by a resume, or by the end of the job. As long as the journal is open it
//!   says the same itself ([`OPEN`]).
//! - **The answer** goes to the same file. It holds for the cuts there were, not
//!   for the next one.
//!
//! Which drive that is now is told by its volume ID and size, not by its place.
//! If one of the two cannot be named, it can be any: the question is asked once
//! too often rather than once too little. Two with the same name are both asked
//! about, and one answer is for both.

use std::io::{Error, ErrorKind as IoKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use duet_platform::mounts::mountinfo;
use duet_types::{ErrorKind, Result, UnixPathBuf, VPath, VfsError};
use duet_vfs::{Drive, DriveId, FileSystem, LocalFs, OnDrive};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};

use super::{Mount, failed, learned, place};
use crate::anchor::AnchorRole;
use crate::job::{JobId, JobKind};
use crate::journal::RecoveryReport;
use crate::plan::{Plan, is_within};
use crate::step::Step;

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
    /// Whether it can be the same drive.
    fn may_be(&self, other: &WrittenTo) -> bool {
        match (&self.name, &other.name) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }

    /// Whether it is mounted still, as it was: here, or in another place. In doubt
    /// it is not, except for a job that runs (`watched`). Before Linux 6.8 the id of
    /// a mount is given out again: another one can have it by the next start, but
    /// hardly while a job is at work, which stops when its drive goes.
    async fn is_still_mounted(&self, fs: &dyn FileSystem, watched: bool) -> bool {
        if self.mount.dev.is_none() || self.mount.boot != super::boot_id() {
            return false;
        }
        let is_it = |there: Result<Drive>| match there {
            Ok(Drive::Is(now)) => self.is_same_mount(&now, watched),
            _ => false,
        };
        if is_it(fs.drive_of(&self.at).await) {
            return true;
        }
        for at in places(self.mount.dev) {
            if is_it(LocalFs.drive_of(&at).await) {
                return true;
            }
        }
        false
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

fn name(id: Option<DriveId>) -> Option<(String, u64)> {
    id.map(|id| (id.uuid, id.size))
}

/// Where the drive `dev` is mounted.
fn places(dev: Option<u64>) -> Vec<VPath> {
    let table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    let entries = mountinfo::parse_mountinfo(&table).into_iter();
    entries
        .filter(|entry| dev == Some(libc::makedev(entry.dev_major, entry.dev_minor)))
        .filter_map(|entry| UnixPathBuf::new(entry.mount_point.to_str()?).ok())
        .map(VPath::local)
        .collect()
}

/// A drive that was cut off while a job wrote to it, not checked since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutDrive {
    job: JobId,
    kind: JobKind,
    drive: WrittenTo,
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

    /// The drives it was cut off from.
    async fn cut(&self, fs: &dyn FileSystem) -> Vec<CutDrive> {
        let mut cut = Vec::new();
        for drive in self.drives(fs).await {
            if !drive.is_still_mounted(fs, self.runs).await {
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
        }
    }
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
    let changed = || plan.steps.iter().flat_map(changed_by);
    if folders.is_empty() {
        for entry in changed() {
            let folder = entry.parent().unwrap_or(entry);
            if folders.last() != Some(&folder) && !folders.contains(&folder) {
                folders.push(folder);
            }
        }
    } else {
        // Another drive mounted in the middle of it.
        let below = places_below(&folders);
        let reached = |place: &VPath| changed().any(|entry| is_within(&entry, place));
        folders.extend(below.into_iter().filter(reached));
    }
    let mut found: Vec<WrittenTo> = Vec::new();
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

fn places_below(folders: &[VPath]) -> Vec<VPath> {
    let table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    let entries = mountinfo::parse_mountinfo(&table).into_iter();
    entries
        .filter(|entry| entry.dev_major != 0)
        .filter_map(|entry| UnixPathBuf::new(entry.mount_point.to_str()?).ok())
        .map(VPath::local)
        .filter(|place| {
            let below = |folder| is_within(place, folder) && place != folder;
            folders.iter().any(below)
        })
        .collect()
}

/// A job begins, whose journal has `written`.
pub(crate) fn begins(state_dir: &Path, job: JobId, kind: JobKind, written: &[WrittenTo]) {
    if written.is_empty() {
        return;
    }
    let job = Open {
        state_dir: state_dir.to_path_buf(),
        job,
        kind,
        runs: true,
        drives: Recorded::Yes(written.to_vec()),
    };
    open(|open| open.push(job));
}

/// It got to its end, and its journal is about to say so: what it was cut off
/// from is noted before.
///
/// # Errors
/// It cannot be noted: then the journal must stay open.
pub(crate) async fn ends(fs: &dyn FileSystem, state_dir: &Path, job: JobId) -> Result<()> {
    let is_it = |open: &Open| open.runs && open.job == job && open.state_dir == state_dir;
    let Some(mut ended) = open(|open| open.iter().find(|open| is_it(open)).cloned()) else {
        return Ok(());
    };
    let mut cut = ended.cut(fs).await;
    for drive in ended.drives(fs).await {
        // It stays mounted, perhaps, and is asked about once it was not.
        let broken = |known: &Mount| known.may_be(&drive.mount);
        if failed(|failed| failed.broken.iter().any(broken)) {
            let drive = ended.cut_from(drive);
            if !cut.contains(&drive) {
                cut.push(drive);
            }
        }
    }
    let noted = note(state_dir, &cut);
    open(|open| open.retain(|open| !is_it(open)));
    if noted.is_err() {
        ended.runs = false;
        open(|open| open.push(ended));
    }
    noted
}

/// The look at the journals in `state_dir` found the interrupted jobs of
/// `reports`, which nobody works on.
pub(crate) fn found(state_dir: &Path, reports: &[RecoveryReport]) {
    // (Also one that had done all but say so.)
    let left = reports
        .iter()
        .filter(|report| report.was_interrupted() || report.needs_attention());
    let left: Vec<Open> = left.map(|report| Open::of(report, state_dir)).collect();
    open(|open| {
        open.retain(|open| open.runs || open.state_dir != state_dir);
        open.extend(left);
    });
}

/// The journal of the interrupted job of `report` is about to be closed.
///
/// # Errors
/// As [`ends`].
pub(crate) fn before_closing(state_dir: &Path, report: &RecoveryReport) -> Result<()> {
    // (`LocalFs` answers all of that at once: system calls.)
    let cut = Open::of(report, state_dir)
        .cut(&LocalFs)
        .now_or_never()
        .ok_or_else(|| Box::new(VfsError::new(ErrorKind::Fatal, "a drive does not answer")))?;
    note(state_dir, &cut)
}

/// It was closed, or never begun.
pub(crate) fn closed(state_dir: &Path, job: JobId) {
    open(|open| open.retain(|open| open.job != job || open.state_dir != state_dir));
}

const NAME: &str = "cut-drives";

/// A line of the file.
#[derive(Serialize, Deserialize)]
enum Note {
    Cut(CutDrive),
    Checked(CutDrive),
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
        for line in text.split(|byte| *byte == b'\n') {
            match serde_json::from_slice(line) {
                Ok(Note::Cut(cut)) => notes.cut.push(cut),
                Ok(Note::Checked(cut)) => notes.checked.push(cut),
                // A newer Duet's, which this one must not pass over.
                Err(_) if serde_json::from_slice::<serde_json::Value>(line).is_ok() => {
                    let why = "it was written by a newer Duet";
                    return Err(error(&at, Error::new(IoKind::InvalidData, why)));
                }
                // Empty, or cut off by a crash before anybody relied on it.
                Err(_) => {}
            }
        }
        Ok(notes)
    }
}

fn append(state_dir: &Path, notes: &[Note]) -> Result<()> {
    let at = state_dir.join(NAME);
    let mut text = Vec::new();
    for note in notes {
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
}

impl Unchecked {
    /// `also`: an interrupted job that the last look may not have found.
    ///
    /// # Errors
    /// What is noted cannot be read.
    pub(crate) async fn now(
        fs: &dyn FileSystem,
        state_dir: &Path,
        also: Option<&RecoveryReport>,
    ) -> Result<Unchecked> {
        let Notes { mut cut, checked } = Notes::read(state_dir)?;
        let mut jobs: Vec<Open> = open(|open| open.clone());
        jobs.retain(|open| open.state_dir == state_dir);
        let also = also.map(|report| Open::of(report, state_dir));
        let mut of_the_job = Vec::new();
        if let Some(job) = &also {
            of_the_job.extend(job.cut(fs).await.into_iter().map(|cut| cut.drive));
        }
        jobs.extend(also);
        for job in jobs {
            cut.extend(job.cut(fs).await);
        }
        let mut unchecked: Vec<CutDrive> = Vec::new();
        for cut in cut {
            if !checked.contains(&cut)
                && !unchecked.contains(&cut)
                && !cut.drive.is_still_mounted(fs, false).await
            {
                unchecked.push(cut);
            }
        }
        Ok(Unchecked {
            drives: unchecked,
            of_the_job,
        })
    }

    /// Those that one of `drives` can be.
    fn among(&self, drives: &[WrittenTo]) -> Vec<CutDrive> {
        let is_one = |cut: &&CutDrive| drives.iter().any(|drive| drive.may_be(&cut.drive));
        self.drives.iter().filter(is_one).cloned().collect()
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
    let unchecked = Unchecked::now(fs, state_dir, None).await?;
    Ok(unchecked.of_a_job(fs, kind, plan).await)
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
