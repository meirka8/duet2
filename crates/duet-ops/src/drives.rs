// SPDX-License-Identifier: MIT
//! Which drives a moved file is not entrusted to.
//!
//! A move removes a source once the copy was flushed. On a drive without a
//! journal that is not enough in two cases, and in both of them no question to
//! the drive finds out: nothing shows it, and comparing the files only shows
//! what the kernel still has in memory. So the source is kept, and the report
//! says why ([`why_kept`]). Copies are made as always.
//!
//! - **A write to it failed.** The kernel reports that once, and nothing writes
//!   the lost block again: the next flush has nothing to do and says "fine".
//!   It can have been a block of a folder or of the list of used blocks, so
//!   every file there is in question, also those of another job, until the
//!   drive is mounted again and what is on it is read afresh. [`Watched`],
//!   which every call of a job goes through, notes such failures, whoever made
//!   the call and whatever became of the answer: in the process
//!   ([`remember`]), and in the job's journal
//!   ([`JournalRecord::DriveFailed`]), from which the scan at the next start
//!   puts them back.
//! - **A job goes on there after it was mounted again** (a resume after a power
//!   cut, a re-run after the drive was pulled out). The list of used blocks may
//!   not have been written before the cut, and new files are then written over
//!   finished ones, which were already compared.
//!
//! A drive that is certain to have a journal has neither
//! ([`FileSystem::journal_is_certain`]). What is left there is a *file* whose
//! own content could not be written: its flush fails once and succeeds the next
//! time, with the content in memory only. That is remembered by file.
//!
//! A mount is known by its id, which Linux gives out only once since 6.8 (until
//! the next boot). Before, ids are used again. Both doubts are resolved in
//! favour of the source: such an id is enough to say "that is the one that
//! failed", and not to say "that is still the one the job began on".
//!
//! A drive can be mounted in a second place and then unmounted in the first: it
//! is the same drive, still not read afresh, under an id that nobody has seen
//! fail. So once a drive has failed, its new ids are learned whenever the table
//! of mounts changes ([`keep_learning`]), and kept for the next start
//! ([`learned`]).
//!
//! Such a drive can also say that it is full when it is not: where the list of
//! used blocks or files could not be written, the driver makes nothing new any
//! more. Freeing space does not help then ([`says_full`]).

use std::collections::HashSet;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once, OnceLock};

use duet_platform::mounts::mountinfo;
use duet_types::{UnixPathBuf, VPath};
use duet_vfs::{DeviceIdentity, FileIdentity, FileSystem, LocalFs};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};

pub use check::DriveCheck;
pub use cut::{CutDrive, as_begun, drives_checked, unchecked_drives};
pub use held::HeldFor;

use crate::anchor::AnchorRole;
use crate::plan::Plan;

mod check;
pub(crate) mod cut;
pub(crate) mod held;
mod learned;
mod place;
mod running;
mod watched;

pub(crate) use running::{Patience, others_done};
pub(crate) use watched::{Tell, Watched, errno, is_refusal};

/// One time a drive was mounted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mount {
    /// `st_dev`. None: not known, so it can be any drive.
    pub dev: Option<u64>,
    /// Its ids ([`DeviceIdentity::mount_id`]): several if the drive could be
    /// reached in several places. None: not known.
    pub ids: Vec<u64>,
    /// The boot they were given out in ([`boot_id`]).
    pub boot: String,
}

/// What a [`Plan`] knows of the drives it writes to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drives {
    /// The mounts the job wrote to when it began. `None` in the plan of a job
    /// that has not begun; none of them known in a journal from before the
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) began_on: Option<Vec<Mount>>,
    /// Mounts a write to which had failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) failed: Vec<Mount>,
    /// Those of them that a cut can harm ([`cut`]), and the ones it takes sources
    /// from or removes something on. `None`: not known, in a journal from before
    /// the field, and in the plan of a job that has not begun. In that of the rest of
    /// an interrupted one: as they were when it was made ([`cut::is_as_prepared`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) written: Option<Vec<cut::WrittenTo>>,
    /// In that plan: what the user had answered about those drives until then.
    #[serde(skip)]
    pub(crate) checked: Vec<CutDrive>,
}

impl Drives {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Drives::default()
    }

    /// For the plan of a job that goes on where `original`'s stopped.
    pub(crate) fn of_the_rest(original: &Plan) -> Drives {
        let drives = &original.drives;
        Drives {
            // (A plan that has none is this process's: a journal's has.)
            began_on: Some(
                drives
                    .began_on
                    .clone()
                    .unwrap_or_else(|| begins_on(original)),
            ),
            failed: drives.failed.clone(),
            // As it finds them when it begins.
            written: None,
            checked: Vec::new(),
        }
    }
}

/// The mounts `plan` was made for, in this boot.
pub(crate) fn begins_on(plan: &Plan) -> Vec<Mount> {
    let anchors = plan.anchors.iter();
    anchors
        .filter(|anchor| anchor.role == AnchorRole::Destination && anchor.dev.is_some())
        .map(|anchor| Mount {
            dev: anchor.dev,
            ids: anchor.mount_id.into_iter().collect(),
            boot: boot_id().to_string(),
        })
        .collect()
}

/// The kernel's name for this boot; empty if it does not tell.
pub(crate) fn boot_id() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id");
        id.unwrap_or_default().trim().to_string()
    })
}

/// From here on a mount id is never given out again (Linux 6.8).
const FIRST_UNIQUE: u64 = 1 << 31;

impl Mount {
    /// The one `at` is on (a symlink is followed), by the id it has there.
    async fn of(fs: &dyn FileSystem, at: &VPath) -> Option<Mount> {
        fs.device_of(at).await.ok().map(Mount::from)
    }

    /// One that could not be told: every drive can be it, until the computer is
    /// started again.
    fn unknown() -> Mount {
        Mount::from(DeviceIdentity {
            dev: None,
            mount_id: None,
        })
    }

    /// The same with the ids it has in all other places: the drive stays
    /// mounted until it is gone from the last of them.
    fn everywhere(mut self) -> Mount {
        for there in mounted_now(&[self.dev]) {
            self.learn(&there);
        }
        self
    }

    fn shares_an_id(&self, other: &Mount) -> bool {
        self.ids.iter().any(|id| other.ids.contains(id))
    }

    /// Whether whoever knows this one knows `other`.
    fn has_every_id_of(&self, other: &Mount) -> bool {
        self.dev == other.dev
            && self.boot == other.boot
            && !other.ids.is_empty()
            && other.ids.iter().all(|id| self.ids.contains(id))
    }

    /// Whether it can be a mount of the same drive.
    fn can_be_drive(&self, other: &Mount) -> bool {
        self.boot == other.boot
            && (self.dev == other.dev || self.dev.is_none() || other.dev.is_none())
    }

    /// Whether it can be the same: also if that cannot be told.
    fn may_be(&self, other: &Mount) -> bool {
        self.can_be_drive(other)
            && (self.ids.is_empty() || other.ids.is_empty() || self.shares_an_id(other))
    }

    /// Whether it is certain to be the same.
    fn is_surely(&self, other: &Mount) -> bool {
        let unique = |mount: &Mount| mount.ids.iter().all(|id| *id >= FIRST_UNIQUE);
        self.dev.is_some()
            && self.dev == other.dev
            && self.may_be(other)
            && self.shares_an_id(other)
            && !self.boot.is_empty()
            && unique(self)
            && unique(other)
    }
}

impl From<DeviceIdentity> for Mount {
    fn from(at: DeviceIdentity) -> Mount {
        Mount {
            dev: at.dev,
            ids: at.mount_id.into_iter().collect(),
            boot: boot_id().to_string(),
        }
    }
}

/// Where the drives `devs` are mounted now, each place by itself.
fn mounted_now(devs: &[Option<u64>]) -> Vec<Mount> {
    let table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    let mut found = Vec::new();
    for entry in mountinfo::parse_mountinfo(&table) {
        let dev = Some(libc::makedev(entry.dev_major, entry.dev_minor));
        let at = entry.mount_point.to_str().map(UnixPathBuf::new);
        // (`LocalFs` answers this at once: one system call.)
        if devs.contains(&dev)
            && let Some(Ok(at)) = at
            && let Some(Ok(there)) = LocalFs.device_of(&VPath::local(at)).now_or_never()
            && there.dev == dev
        {
            found.push(Mount::from(there));
        }
    }
    found
}

/// What failed, for as long as this process lives.
#[derive(Default)]
struct Failed {
    mounts: Vec<Mount>,
    /// Those of them that did not only run out of space when they were flushed:
    /// that is no reason to disbelieve one that says it is full.
    broken: Vec<Mount>,
    /// Files whose content could not be written: on a drive with a journal only
    /// they are in question.
    files: HashSet<FileIdentity>,
    /// Those whose new ids are not in the file yet ([`learned`]).
    unwritten: Vec<Mount>,
    /// How many writes failed, and by drive the last of them ([`failed_since`]).
    count: u64,
    last: Vec<(Option<u64>, Moment)>,
    /// Where that file is: the folders the journals of this process are in.
    state_dirs: Vec<PathBuf>,
}

async fn file_id(fs: &dyn FileSystem, at: &VPath) -> Option<FileIdentity> {
    fs.file_identity(at).await.ok()?
}

/// How many writes have failed by now in this process, on drives a flush of
/// which says nothing about earlier ones ([`failed_since`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Moment(u64);

pub(crate) fn now() -> Moment {
    failed(|failed| Moment(failed.count))
}

/// Whether a write to the drive `dev` failed after `since`, whoever was told: the
/// kernel tells only one of those that flush it, so that the others' flushes say
/// yes. (One that ran out of space has lost nothing that it had taken.) `None`:
/// it can be any.
pub(crate) fn failed_since(dev: Option<u64>, since: Moment) -> bool {
    failed(|failed| {
        failed
            .last
            .iter()
            .any(|(on, at)| *at > since && (*on == dev || on.is_none() || dev.is_none()))
    })
}

/// Why a flush that succeeded is not believed.
pub(crate) const FAILED_MEANWHILE: &str =
    "another write to this drive failed meanwhile, and this one may be missing there as well";

/// `Ok` if no write to the drive of `at` failed after `since` ([`failed_since`]),
/// for whoever has flushed what it wrote there. Waits for the flushes beside that
/// one, which can have been told instead ([`others_done`]); given up on, nothing is
/// known. `None`: `patience` has ended, and nothing is known either.
///
/// # Errors
/// Otherwise.
pub(crate) async fn none_failed_since(
    fs: &dyn FileSystem,
    at: &VPath,
    since: Moment,
    patience: &Patience,
) -> Option<duet_types::Result<()>> {
    let folder = at.parent().unwrap_or_else(|| at.clone());
    let none = none_failed_in(fs, &folder, since, patience).await?;
    Some(none.map_err(|e| Box::new((*e).with_path(at.clone()))))
}

/// [`none_failed_since`] for the drive `folder` leads to.
///
/// # Errors
/// As there.
pub(crate) async fn none_failed_in(
    fs: &dyn FileSystem,
    folder: &VPath,
    since: Moment,
    patience: &Patience,
) -> Option<duet_types::Result<()>> {
    let is_known = running::none() && now() == since;
    if is_known || fs.journal_is_certain(folder).await {
        return Some(Ok(()));
    }
    let dev = fs.device_of(folder).await.ok().and_then(|on| on.dev);
    if !patience.others_done(dev).await {
        return None;
    }
    if failed_since(dev, since) {
        let e = duet_types::VfsError::new(duet_types::ErrorKind::Fatal, FAILED_MEANWHILE);
        return Some(Err(Box::new(e.with_path(folder.clone()))));
    }
    Some(Ok(()))
}

/// The turn to flush the drive `dev` (`None`: one that does not say), of all
/// windows of this process: two that flush it at once would each hear only of
/// some of the writes that failed, and [`failed_since`] can only tell of those
/// that were noted. Whoever holds it must not wait for anybody but the drive.
pub(crate) fn flush_turn(dev: Option<u64>) -> std::sync::Arc<Mutex<()>> {
    type Turns = std::collections::HashMap<Option<u64>, std::sync::Arc<Mutex<()>>>;
    static TURNS: Mutex<Option<Turns>> = Mutex::new(None);
    let mut turns = TURNS.lock().unwrap_or_else(|e| e.into_inner());
    let turns = turns.get_or_insert_default();
    // (Only here is one given out.)
    turns.retain(|_, turn| std::sync::Arc::strong_count(turn) > 1);
    std::sync::Arc::clone(turns.entry(dev).or_default())
}

static FAILED: Mutex<Option<Failed>> = Mutex::new(None);

fn failed<T>(with: impl FnOnce(&mut Failed) -> T) -> T {
    let mut failed = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    with(failed.get_or_insert_default())
}

/// A write to the drive `dev` failed just now.
fn failed_now(dev: Option<u64>) {
    failed(|failed| {
        failed.count += 1;
        let now = Moment(failed.count);
        match failed.last.iter_mut().find(|(on, _)| *on == dev) {
            Some((_, at)) => *at = now,
            None => failed.last.push((dev, now)),
        }
    });
}

/// Why a drive is remembered.
#[derive(Clone, Copy, PartialEq)]
enum Because {
    /// It had no space left for what was flushed.
    Full,
    /// A write failed.
    Broken,
    /// A journal or [`learned`] has it, and they do not say why.
    OnRecord,
}

/// A write to `mounts` failed, as a journal has it.
pub(crate) fn remember(mounts: &[Mount]) {
    remember_because(mounts, Because::OnRecord);
}

fn remember_because(mounts: &[Mount], why: Because) {
    let any = failed(|failed| {
        for mount in mounts.iter().filter(|mount| mount.boot == boot_id()) {
            let is_new = add(&mut failed.mounts, mount);
            // (What this process put on record itself it knows better.)
            if why == Because::Broken || (why == Because::OnRecord && is_new) {
                add(&mut failed.broken, mount);
            }
        }
        !failed.mounts.is_empty()
    });
    if any {
        keep_learning();
    }
}

/// The journals of this process are in `state_dir`.
pub(crate) fn journals_are_in(state_dir: &Path) {
    failed(|failed| {
        if !failed.state_dirs.iter().any(|known| known == state_dir) {
            failed.state_dirs.push(state_dir.to_path_buf());
        }
    });
}

/// Remembers what an earlier process learned.
///
/// # Errors
/// With the file that cannot be read.
pub(crate) fn remember_learned(state_dir: &Path) -> Result<(), (PathBuf, std::io::Error)> {
    remember(&learned::read(state_dir)?);
    Ok(())
}

/// Writes down what was learned. What cannot be written is tried again whenever
/// the mounts change or a move asks about a drive that failed, and until then is
/// known to this process only.
fn write_learned() {
    // (One at a time, so that none is taken for written too early.)
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let (mounts, state_dirs) =
        failed(|failed| (failed.unwritten.clone(), failed.state_dirs.clone()));
    if mounts.is_empty() || state_dirs.is_empty() {
        return;
    }
    let write = |state_dir: &PathBuf| match learned::write(state_dir, &mounts) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(
                "where else a failed drive is mounted can't be kept in {state_dir:?}, and is \
                 forgotten when Duet is closed: {e}"
            );
            false
        }
    };
    // (More than one state folder there is only in tests.)
    if state_dirs.iter().filter(|dir| write(dir)).count() > 0 {
        failed(|failed| failed.unwritten.retain(|mount| !mounts.contains(mount)));
    }
}

/// From now on every change of the table of mounts is looked at
/// ([`learn_places`]), on a thread that otherwise sleeps.
fn keep_learning() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        let thread = std::thread::Builder::new().name("duet-drives".to_string());
        // Without it the ids are still learned whenever a move asks
        // ([`has_failed`]): nothing better can be done here.
        let _ = thread.spawn(learn_whenever_mounts_change);
    });
}

/// Does not return unless that fails.
fn learn_whenever_mounts_change() -> std::io::Result<()> {
    use rustix::event::{PollFd, PollFlags, poll};
    // What changes after it was opened is reported (proc(5)), so that nothing
    // is missed before the first wait.
    let table = std::fs::File::open("/proc/self/mountinfo")?;
    loop {
        learn_places();
        let mut changed = [PollFd::from_borrowed_fd(table.as_fd(), PollFlags::PRI)];
        match poll(&mut changed, None) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Learns every id the drives that failed have now.
fn learn_places() {
    let devs: Vec<_> = failed(|failed| failed.mounts.iter().map(|mount| mount.dev).collect());
    if devs.iter().any(Option::is_some) {
        let there = mounted_now(&devs);
        failed(|failed| {
            let learned = learn_from(&mut failed.mounts, &there);
            failed.unwritten.extend(learned);
        });
    }
    write_learned();
}

/// A drive in `known` is still mounted if one of its ids is `there`: then the
/// others there are its own, too. (A device is one filesystem at a time.)
/// Returns those that something new was learned of.
fn learn_from(known: &mut [Mount], there: &[Mount]) -> Vec<Mount> {
    let mut learned = Vec::new();
    for known in known.iter_mut().filter(|known| known.dev.is_some()) {
        let of_it = |there: &&Mount| there.dev == known.dev && there.boot == known.boot;
        let there: Vec<&Mount> = there.iter().filter(of_it).collect();
        if there.iter().any(|there| known.shares_an_id(there)) {
            let before = known.ids.len();
            there.into_iter().for_each(|there| known.learn(there));
            if known.ids.len() > before {
                learned.push(known.clone());
            }
        }
    }
    learned
}

/// Puts `mount` in `known`, and returns whether it is new there. One without
/// an id stays one that can be any: it is never taken for another.
fn add(known: &mut Vec<Mount>, mount: &Mount) -> bool {
    if known.contains(mount) {
        return false;
    }
    let same = |known: &&mut Mount| {
        known.dev == mount.dev && known.may_be(mount) && known.shares_an_id(mount)
    };
    match known.iter_mut().find(same) {
        Some(known) => {
            known.learn(mount);
            false
        }
        None => {
            known.push(mount.clone());
            true
        }
    }
}

impl Mount {
    fn learn(&mut self, other: &Mount) {
        for id in &other.ids {
            if !self.ids.contains(id) {
                self.ids.push(*id);
            }
        }
    }
}

fn file_failed(file: FileIdentity) {
    failed(|failed| failed.files.insert(file));
}

/// All that is known to have failed, for the journal of a job that begins.
pub(crate) fn known_to_have_failed() -> Vec<Mount> {
    failed(|failed| failed.mounts.clone())
}

/// The mount a write to which failed, if it can be `now`, by whatever way that
/// was reached: one that is known rather than [`Mount::unknown`].
fn has_failed(now: &Mount) -> Option<Mount> {
    if !failed(|failed| failed.mounts.iter().any(|known| known.can_be_drive(now))) {
        return None;
    }
    let now = now.clone().everywhere();
    let has = failed(|failed| {
        let same = failed.mounts.iter().filter(|known| known.may_be(&now));
        let has = same.max_by_key(|known| known.dev.is_some()).cloned()?;
        if has.dev.is_some() && has.dev == now.dev {
            // Mounted in one more place since: that counts as long as it lasts.
            let learned = learn_from(&mut failed.mounts, std::slice::from_ref(&now));
            failed.unwritten.extend(learned);
            add(&mut failed.mounts, &now);
        }
        Some(has)
    });
    write_learned();
    has
}

/// Whether a write to `now` failed, for another reason than that it was full.
fn is_known_broken(now: &Mount) -> bool {
    has_failed(now).is_some_and(|known| {
        known.dev.is_some()
            && failed(|failed| {
                failed
                    .broken
                    .iter()
                    .any(|broken| broken.may_be(&known) && broken.dev.is_some())
            })
    })
}

/// Whether what is written into `folder` can be lost because a write to the drive
/// failed before, by this job or another one, since it was mounted. Not where an
/// entry is only a name ([`FileSystem::entry_is_only_a_name`]).
pub(crate) async fn is_broken(fs: &dyn FileSystem, folder: &VPath) -> bool {
    if failed(|failed| failed.broken.is_empty()) || fs.entry_is_only_a_name(folder).await {
        return false;
    }
    match Mount::of(fs, folder).await {
        Some(now) if now.dev.is_some() => is_known_broken(&now),
        _ => false,
    }
}

/// What a drive shows that said it is full, if that is enough room.
pub(crate) struct ShowsRoom {
    pub(crate) bytes: u64,
    /// A write to it failed before, so that it is not believed; without that
    /// there can be a quota, or a folder that takes no more names.
    pub(crate) is_broken: bool,
    /// What helps then.
    pub(crate) mend: Mend,
}

/// What a user can do about a drive on which writes fail.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mend {
    /// The kernel has found errors in the filesystem.
    pub is_damaged: bool,
    /// The system runs from it, or the user's own files are on it, so it cannot
    /// be unmounted.
    pub is_system: bool,
    /// Unmounting it in one place is not enough.
    pub is_mounted_twice: bool,
}

impl Mend {
    /// Of the drive `at` is on.
    pub(crate) async fn of(at: &VPath) -> Mend {
        let Ok(at) = duet_vfs::local::local_path(at) else {
            return Mend::default();
        };
        let ask = tokio::task::spawn_blocking(move || Mend::of_folder(&at));
        ask.await.unwrap_or_default()
    }

    /// Of the drive `folder` is on. Blocking.
    #[must_use]
    pub fn of_folder(folder: &Path) -> Mend {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let (is_system, is_mounted_twice) =
            place::standing_of(folder, home.as_deref()).unwrap_or_default();
        Mend {
            is_damaged: duet_vfs::local::is_damaged(folder),
            is_system,
            is_mounted_twice,
        }
    }

    /// As the beginning of a sentence.
    pub(crate) fn said(self) -> &'static str {
        // (The first " it" is the drive: the executor puts "the drive" there. A
        // drive whose sixth field in fstab is 0 is not checked at the start.)
        match (self.is_damaged, self.is_system, self.is_mounted_twice) {
            (false, false, false) => "Unmount it and mount it again (unplug a USB drive)",
            (false, false, true) => {
                "Unmount it everywhere it is mounted and mount it again (unplug a USB drive)"
            }
            (true, false, false) => "Unmount it, check it with fsck and mount it again",
            (true, false, true) => {
                "Unmount it everywhere it is mounted, check it with fsck and mount it again"
            }
            (false, true, _) => "Restart the computer",
            (true, true, _) => {
                "Restart the computer, which usually checks this drive while starting (if this \
                 comes back, start from a USB system and run fsck on the drive)"
            }
        }
    }

    /// The same where a write was lost and nobody knows what is missing: the drive
    /// `at` is on has to be checked before anything is written to it or removed
    /// ([`DriveCheck`]), whether the kernel has found errors in it or not. `again`:
    /// what the user is to do then.
    pub(crate) fn after_a_lost_write(self, at: Option<&VPath>, again: &str) -> String {
        const FIRST: &str = "Before you copy or delete anything there, check it for errors";
        if self.is_system {
            return format!(
                "{FIRST}: restart the computer, which usually does that while starting (if this \
                 comes back, start from a USB system and run fsck on the drive). Then {again}"
            );
        }
        let mut check = at.map_or(DriveCheck::UNKNOWN, DriveCheck::of).whole();
        if self.is_mounted_twice {
            let everywhere = "unmount the drive everywhere it is mounted";
            check = check.replacen("unmount the drive", everywhere, 1);
        }
        format!("{FIRST}: {check}. Then mount it again (unplug a USB drive first) and {again}")
    }
}

/// Whether the files in `folder` are on another computer, as far as its kind of
/// filesystem says so. Blocking.
pub(crate) fn is_remote(folder: &Path) -> bool {
    place::is_remote(folder)
}

/// Room to spare for what a filesystem needs besides the content.
const FOR_ITSELF: u64 = 4 << 20;

/// The drive `at` is on said that it is full: whether it shows room for `bytes`
/// more, and `entries`, all the same. `None` if not, or if it cannot be told. Of
/// one that is broken the bytes are enough.
pub(crate) async fn says_full(
    fs: &dyn FileSystem,
    at: &VPath,
    bytes: u64,
    entries: u64,
) -> Option<ShowsRoom> {
    // A failed flush names the folder itself, which can be the top one of the
    // drive. Anything else may not be there, or be a symlink to another drive.
    let is_folder = fs.stat(at, false).await.is_ok_and(|meta| meta.is_dir());
    let folder = match at.parent() {
        Some(parent) if !is_folder => parent,
        _ => at.clone(),
    };
    let shows = fs.volume_stats(&folder).await.ok()?;
    if shows.available_bytes < bytes.saturating_add(FOR_ITSELF) {
        return None;
    }
    let is_broken = match Mount::of(fs, &folder).await {
        // (One that is not known is no reason to blame this one.)
        Some(now) if now.dev.is_some() => is_known_broken(&now),
        _ => false,
    };
    // ext2 and ext4 count every file of a group whose list of used ones is
    // damaged as there. A small drive is one group, and shows no room for a
    // single file then.
    let is_enough = is_broken || shows.free_inodes.is_none_or(|free| free > entries);
    is_enough.then_some(ShowsRoom {
        bytes: shows.available_bytes,
        is_broken,
        mend: match is_broken {
            true => Mend::of(&folder).await,
            false => Mend::default(),
        },
    })
}

/// Why the source of a move is not removed although `copy` (or, without one,
/// every folder a file of the job can be in: `folders`) is in order; `None` if
/// it can be (module docs). `began_on`: of a job that goes on after another.
pub(crate) async fn why_kept(
    fs: &dyn FileSystem,
    began_on: Option<&[Mount]>,
    copy: Option<&VPath>,
    folders: &[VPath],
) -> Option<String> {
    // Not the copy: a symlink leads somewhere else.
    let parent = copy.and_then(VPath::parent);
    for at in parent.as_ref().map_or(folders, std::slice::from_ref) {
        if fs.journal_is_certain(at).await {
            if let Some(copy) = copy
                && !failed(|failed| failed.files.is_empty())
                && let Some(id) = file_id(fs, copy).await
                && failed(|failed| failed.files.contains(&id))
            {
                return Some(format!(
                    "{copy} could not be written to the drive when it was flushed before, and that \
                     another flush succeeds does not mean that it is there. Delete that copy and \
                     move again"
                ));
            }
            continue;
        }
        let Some(now) = Mount::of(fs, at).await else {
            return Some(format!("it cannot be told which drive {at} is on"));
        };
        let failed = has_failed(&now);
        if failed.as_ref().is_some_and(|mount| mount.dev.is_none()) {
            return Some(format!(
                "a write failed, and it could not be told on which drive, so it can have been the \
                 one {at} is on. Before you copy or delete anything there, restart the computer and \
                 check the drive for errors: {}. Then move again",
                DriveCheck::of(at).whole()
            ));
        }
        if failed.is_some() {
            let mend = Mend::of(at).await;
            return Some(format!(
                "a write to the drive {at} is on failed, and Duet can't tell whether more is \
                 missing there. {}",
                mend.after_a_lost_write(Some(at), "move again")
            ));
        }
        if let Some(began_on) = began_on
            && !began_on.iter().any(|then| then.is_surely(&now))
        {
            return Some(format!(
                "the drive {at} is on was mounted again since the operation began, or that cannot \
                 be told. It keeps no journal, so a copy finished before can be damaged without a \
                 sign of it. Before you copy or delete anything there, check it for errors: {}. \
                 Then move again",
                DriveCheck::of(at).whole()
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_helps_can_be_done_with_the_drive() {
        for bits in 0..8 {
            let [is_damaged, is_system, is_mounted_twice] = [1, 2, 4].map(|bit| bits & bit != 0);
            let mend = Mend {
                is_damaged,
                is_system,
                is_mounted_twice,
            };
            let said = mend.said();
            assert_eq!(said.contains("nmount"), !is_system, "{mend:?}");
            assert_eq!(said.contains("fsck"), is_damaged, "{mend:?}");
            let everywhere = is_mounted_twice && !is_system;
            assert_eq!(said.contains("everywhere"), everywhere, "{mend:?}");
            // (What the executor makes of it.)
            let named = said.replacen(" it", " the drive", 1);
            let starts = named.starts_with("Unmount the drive") || said == named;
            assert!(starts && (!is_system || said == named), "{named}");
            let after = mend.after_a_lost_write(None, "move again");
            assert!(
                after.contains("anything there, check it for errors"),
                "{after}"
            );
            assert_eq!(after.contains("unmount"), !is_system, "{after}");
            assert_eq!(after.contains("everywhere"), everywhere, "{after}");
            assert!(after.ends_with("move again"), "{after}");
        }
    }

    fn mount(dev: u64, ids: &[u64]) -> Mount {
        Mount {
            dev: Some(dev),
            ids: ids.to_vec(),
            boot: "this one".to_string(),
        }
    }

    /// The top folder of a drive is on that drive, and its parent is not.
    #[tokio::test]
    async fn a_drive_that_says_it_is_full_is_the_one_the_folder_is_on() {
        let asked = async |p: &str| {
            let at = VPath::local(UnixPathBuf::new(p).unwrap());
            says_full(&LocalFs, &at, 0, 0).await.is_some()
        };
        if !asked("/nothing of this name").await {
            eprintln!("skipped: no room on /");
            return;
        }
        // (No room at all.)
        assert!(!asked("/proc").await);
        assert!(!asked("/proc/nothing of this name").await);
    }

    /// In doubt it is the one that failed, and not the one the job began on.
    #[test]
    fn a_mount_is_the_same_only_if_that_is_certain() {
        let (one, two) = (FIRST_UNIQUE + 1, FIRST_UNIQUE + 2);
        let of_another_boot = Mount {
            boot: "another".to_string(),
            ..mount(1, &[one])
        };
        let of_no_boot = Mount {
            boot: String::new(),
            ..mount(1, &[one])
        };
        let of_no_drive = Mount {
            dev: None,
            ..mount(1, &[one])
        };
        let of_no_id = Mount {
            dev: None,
            ..mount(1, &[])
        };
        for (then, now, may_be, surely) in [
            (mount(1, &[one]), mount(1, &[one]), true, true),
            // In one more place, or no longer in all of them.
            (mount(1, &[one]), mount(1, &[two, one]), true, true),
            (mount(1, &[one]), mount(1, &[two]), false, false),
            // The number of a drive that is gone is given to the next.
            (mount(1, &[one]), mount(2, &[one]), false, false),
            // Before Linux 6.8, and where no id is known at all.
            (mount(1, &[40]), mount(1, &[40]), true, false),
            (mount(1, &[one, 40]), mount(1, &[one]), true, false),
            (mount(1, &[]), mount(1, &[one]), true, false),
            (mount(1, &[]), mount(1, &[]), true, false),
            (mount(1, &[one]), of_another_boot.clone(), false, false),
            (of_no_boot.clone(), of_no_boot, true, false),
            (of_no_drive.clone(), of_no_drive, true, false),
            // One that could not be told can be any, in this boot.
            (of_no_id.clone(), mount(1, &[one]), true, false),
            (mount(1, &[one]), of_no_id.clone(), true, false),
            (of_no_id, of_another_boot, false, false),
        ] {
            assert_eq!(then.may_be(&now), may_be, "{then:?}, {now:?}");
            assert_eq!(then.is_surely(&now), surely, "{then:?}, {now:?}");
        }
    }

    /// Mounted in a second place, then unmounted in the first: still the one
    /// that failed. Mounted again it is not.
    #[test]
    fn the_ids_a_failed_drive_gets_later_are_learned() {
        let mut known = vec![mount(1, &[10]), mount(2, &[20])];
        let unknown = Mount {
            dev: None,
            ..mount(1, &[])
        };
        known.push(unknown.clone());
        let learned = learn_from(&mut known, &[mount(1, &[10]), mount(1, &[11])]);
        assert_eq!(learned, [mount(1, &[10, 11])]);
        assert_eq!(learn_from(&mut known, &[mount(1, &[11])]), []);
        learn_from(&mut known, &[mount(1, &[12]), mount(1, &[11])]);
        // Another drive, and this one mounted again.
        learn_from(&mut known, &[mount(3, &[30]), mount(2, &[21])]);
        assert_eq!(known, [mount(1, &[10, 11, 12]), mount(2, &[20]), unknown]);
        learn_from(&mut known, &[]);
        learn_from(&mut known, &[mount(1, &[13])]);
        assert_eq!(known[0], mount(1, &[10, 11, 12]));
    }

    /// What was learned is written down once, for the next start.
    #[test]
    fn what_was_learned_is_written_beside_the_journals() {
        let dir = tempfile::TempDir::new().unwrap();
        let learned = Mount {
            boot: boot_id().to_string(),
            ..mount(77, &[10, 11])
        };
        failed(|failed| failed.unwritten.push(learned.clone()));
        // (Any journal: the next look at them finds what is beside it.)
        crate::Journal::open(crate::JobId(1), dir.path()).unwrap();
        write_learned();
        write_learned();
        assert_eq!(
            learned::read(dir.path()).unwrap(),
            std::slice::from_ref(&learned)
        );
        assert!(failed(|failed| !failed.unwritten.contains(&learned)));
    }

    /// One without an id is not taken for the next that has one: it can still
    /// be any other.
    #[test]
    fn what_failed_is_not_narrowed_down() {
        let mut known = Vec::new();
        assert!(add(&mut known, &mount(1, &[])));
        assert!(!add(&mut known, &mount(1, &[])));
        assert!(add(&mut known, &mount(1, &[7])));
        assert!(!add(&mut known, &mount(1, &[8, 7])));
        assert!(add(&mut known, &mount(1, &[9])));
        assert_eq!(known, [mount(1, &[]), mount(1, &[7, 8]), mount(1, &[9])]);
    }
}
