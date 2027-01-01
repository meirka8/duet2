// SPDX-License-Identifier: MIT
//! `Plan` — a materialised, ordered list of [`Step`]s (design.md §9.3).
//!
//! "A job is a `Plan`: a materialised, ordered list of `Step`s produced by
//! walking the source set. Planning is itself async and cancellable and
//! produces the totals (files, bytes) that make honest progress possible."
//! The actual async/cancellable walk is T-5.1.1's job; this task's scope is
//! the `Plan` *data shape* the walk produces — required to be serializable
//! (T-2.3.1's AC: "a hand-written plan for 'copy a 3-file directory'
//! serialises and deserialises") since it is also exactly what a journal's
//! `JournalRecord::JobStarted` record and a resume-after-crash reader
//! persist and reload (see [`crate::journal`]).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use duet_types::{ContainerStamp, EntryKind, MetaPatch, Metadata, Timestamp, VPath};
use duet_vfs::{ConfineRoot, DeviceIdentity, EntryIdentity, FileSystem, Mode};

use crate::anchor::{AnchorRole, DeviceAnchor};
use crate::conflict::ConflictPolicy;
use crate::drives::boot_id;
use crate::planner::ACL_ACCESS_XATTR;
use crate::step::Step;

/// Options in effect when a [`Plan`] was produced, carried alongside the
/// step list so a serialized plan is self-describing — a recovery reader
/// replaying a journal doesn't need a live `Job`/queue to reinterpret what
/// "the default" meant at plan time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlanOptions {
    /// The policy for any conflict nothing else has answered. The executor
    /// asks a live resolver, when the job has one, *before* falling back
    /// to this, so it applies to every conflict only in a job enqueued
    /// without a resolver (see the crate doc's `conflict` entry).
    pub default_conflict: ConflictPolicy,
    /// FR-OPS-08: run post-copy verification (BLAKE3) as part of this job.
    pub verify: bool,
    /// When a copied file is made durable before it is published under its
    /// final name (FR-OPS-07; `docs/crash-safety.md`). Absent from journals
    /// written before the field existed, which therefore resume with the
    /// default.
    #[serde(default)]
    pub durability: Durability,
}

impl Default for PlanOptions {
    /// The conservative default: never clobber silently, no extra
    /// verification pass unless the caller opts in, every copy durable
    /// before it is published.
    fn default() -> Self {
        PlanOptions {
            default_conflict: ConflictPolicy::Skip,
            verify: false,
            durability: Durability::default(),
        }
    }
}

/// How a copied file is made durable before the step that wrote it is
/// reported done (FR-OPS-07: never a silently truncated destination, power
/// loss included). Applies to plain copies: a plan that removes sources on
/// the strength of its copies (a cross-device move) always runs as
/// [`Durability::PerFile`], whatever this says.
///
/// The setting `operations.copy_durability` (`docs/config-schema.md`)
/// selects it; its values are this type's [`std::str::FromStr`] spellings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Durability {
    /// `cp` semantics: published by rename with no flush. After a power cut
    /// a file can exist under its final name with less than its content
    /// while the journal says it was copied. The same without one: nobody
    /// asks whether the drive took what was written after the copy was
    /// reported done, so a write that fails later (a stick pulled out, a bad
    /// block) goes unnoticed. Kept for a user who chooses speed over that
    /// guarantee, explicitly.
    None,
    /// Group commit (the default). Staged copies are collected into a
    /// window -- up to 4096 files, 64 MiB or 400 ms, or until every copy in
    /// flight is waiting -- and made durable with one whole-filesystem
    /// flush (`syncfs`); then each is renamed into place, and the renames
    /// are made durable by the next flush before the step reports success.
    /// A backend without a trustworthy whole-filesystem flush gets one
    /// `fsync` per file and per directory entry, issued together for the
    /// window. Same guarantee as `PerFile`, at roughly the cost of one
    /// flush per window (`docs/perf-baseline.md`).
    #[default]
    Batched,
    /// One `fsync` of each file before its rename and one of its directory
    /// after, inline in the step. What a cross-device move uses.
    PerFile,
}

impl Durability {
    /// The spelling `operations.copy_durability` uses.
    pub fn as_setting(self) -> &'static str {
        match self {
            Durability::None => "none",
            Durability::Batched => "batched",
            Durability::PerFile => "per_file",
        }
    }
}

impl std::str::FromStr for Durability {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(Durability::None),
            "batched" => Ok(Durability::Batched),
            "per_file" => Ok(Durability::PerFile),
            other => Err(format!(
                "copy_durability must be \"batched\", \"per_file\" or \"none\", not {other:?}"
            )),
        }
    }
}

/// Totals a `Plan` reports up front, so `duet-ops`'s progress reporting is
/// honest (FR-OPS-03) rather than inferred from steps executed so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PlanTotals {
    /// Count of `CreateDir` steps.
    pub dirs: u64,
    /// Count of steps that produce a file-shaped destination entry
    /// (`CopyFile`, `Reflink`, `Link`) — what "N files remaining" (FR-OPS-03)
    /// counts against.
    pub files: u64,
    /// Sum of `Step::planned_bytes()` across the whole plan.
    pub bytes: u64,
    /// Count of `Link` steps specifically — T-5.1.7's hardlink-graph dedup
    /// "reports" itself through this field (a subset of `files`, which
    /// already counts every `Link` step too): how many of this job's files
    /// were preserved as a hardlink to an already-copied inode instead of
    /// a second physical copy.
    pub hardlinks_preserved: u64,
}

/// A materialised, ordered list of [`Step`]s, with the totals that make
/// honest two-level progress (FR-OPS-03) possible from the moment a job
/// starts running, before a single byte has moved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub steps: Vec<Step>,
    pub totals: PlanTotals,
    pub options: PlanOptions,
    /// The folders the job works in and the device each was on when it
    /// was planned: the executor stops the job when one of them is no
    /// longer there (an unmounted drive; see [`DeviceAnchor`]). Empty for a
    /// plan with nothing to guard, and in journals written before the field
    /// existed.
    #[serde(default)]
    pub anchors: Vec<DeviceAnchor>,
    /// The items the planner gave another name because an earlier item of
    /// the same job wanted the same one: a copy or move from a flat list
    /// (search results, the branch view) whose items come from different
    /// folders, all into one (see `crate::planner`, "Items with the same
    /// name"). Each entry's `dest` is already the destination of the steps
    /// for that item, so a resume or a re-run, which run steps out of this
    /// plan, uses the same name. `renamed.len()` is the count a dialog
    /// shows; the job's report lists each entry whose item was carried
    /// over ([`crate::JobReport::renamed`]). Empty in journals written
    /// before the field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renamed: Vec<SameNameRename>,
    /// Destinations written by an earlier run of this job -- the steps a
    /// resume found done or a re-run did not redo -- that share a name
    /// (compared without case) with a destination this plan writes. The
    /// executor never overwrites one of them, whatever the conflict policy
    /// says, exactly as it never overwrites what the same run wrote (see
    /// `crate::executor`, "A job never overwrites its own output"). Filled
    /// in by `rerun::rebuild_subset`; empty for a fresh plan.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "claimed_paths")]
    pub claimed: Vec<VPath>,
    /// Where an earlier run of this plan put a step's output under another
    /// name than the step's own, because a conflict answer (`AutoRename`,
    /// `RenameTarget`) chose one: read back from the journal's
    /// [`crate::JournalRecord::Landed`] records by the recovery scan. A
    /// resume checks such a step at its alternate, and points the steps
    /// that follow it (its `SetMeta`, `Verify`, a `Link` to it) there.
    /// Empty for a fresh plan.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landed: Vec<Landing>,
    /// The folders the job's paths were listed from: the folder each
    /// source was selected in (or, for a flat listing, the panel's folder:
    /// [`Plan::list_sources_from`]) and the folder it writes into. The
    /// executor resolves every path below one of them without following a
    /// symlink in a folder on the way (`duet_vfs::FileSystem::confined`),
    /// so a folder swapped for a symlink after the job was planned fails
    /// the step instead of redirecting it outside the tree. Empty in
    /// journals written before the field existed, whose jobs resolve by
    /// path as they did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roots: Vec<JobRoot>,
    /// The destination folder, if it was not there when the job was planned: the
    /// first steps make it and what is missing above it. If one of them fails,
    /// nothing else is tried, and a re-run does all of it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub makes_first: Option<VPath>,
    /// The mounts the job writes to, as far as a later one has to know
    /// (`crate::drives`). Empty for a fresh plan, and in journals written
    /// before the field existed, which then counts as "not known".
    #[serde(default, skip_serializing_if = "crate::drives::Drives::is_empty")]
    pub drives: crate::drives::Drives,
    /// The archive files the job reads from (the outermost ones, on the disk) as
    /// they were when it was planned, to be recognised when it goes on later.
    /// Empty for a job that reads from none, and in journals written before the
    /// field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub containers: Vec<ContainerStamp>,
    /// Which items the steps that take one away were planned for: the removals of
    /// a delete, and the renames into the trash and of a move. The executor leaves
    /// alone what is another by then (`crate::chosen`). Empty in journals written
    /// before the field existed, whose jobs take what they find.
    #[serde(default, skip_serializing_if = "crate::chosen::Chosen::is_empty")]
    pub(crate) chosen: Box<crate::chosen::Chosen>,
    /// Of a delete: which of the chosen items each is in
    /// ([`Plan::folders_that_stay_with`]): for the question about write-protected files,
    /// and for the job, which keeps a folder with what it could not take away in it.
    ///
    /// Whatever saves a plan and reads it again, or builds one from another, has to carry
    /// this along: a job without it can take a folder with an item in it that was to
    /// stay. Serialized, it is as little as is needed to find it again
    /// (`Inside::worked_out`, by the executor). Missing in older journals.
    #[serde(
        default,
        skip_serializing_if = "crate::deleter::Inside::is_without_links"
    )]
    pub(crate) inside: crate::deleter::Inside,
    /// The interrupted job this one goes on with, which it therefore takes the
    /// place of from its `JobStarted` on, also if Duet ends before that job's
    /// journal is closed: only this one is offered again
    /// ([`crate::JournalReader::scan_each`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) goes_on_with: Option<crate::JobId>,
    /// Whose the folders are that an earlier run of the job came to: the user's keep
    /// their mode, access list and times, as does any other that is there.
    #[serde(default, skip_serializing_if = "Folders::is_empty")]
    pub(crate) folders: Folders,
    /// In a journal: whether it says which folders were there *before* it says that the
    /// job is to make them ([`crate::JournalRecord::WasThere`]). Those of an older Duet
    /// do not.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) looks_first: bool,
    /// Of that job, which the user had cancelled, the steps that were to be tried
    /// again: its journal says neither, and this one has none until it began
    /// ([`crate::run_again`]).
    #[serde(skip)]
    pub(crate) tries_again: Option<std::collections::BTreeSet<u32>>,
    /// In a resumed move, how the sources and copies looked just before
    /// they were found to be the same: the job need not read them again if
    /// they still look so. Never written to a journal, since another resume
    /// compares again.
    #[serde(skip)]
    pub(crate) looks: crate::executor::sources::Looks,
    /// When the job began whose journal this plan was read from.
    #[serde(skip)]
    pub(crate) began: Option<Timestamp>,
}

/// Whose the folders are that a job was to make: paths in a [`Plan`], steps in a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folders<T = VPath> {
    /// There before.
    pub users: Vec<T>,
    /// Certainly made by the job, and which entry that was. One with another number or
    /// time of birth is not it any more, but the user's.
    pub own: Vec<(T, Option<MadeFolder>)>,
    /// Treated as the user's, and named in the report.
    pub unsure: Vec<T>,
}

impl<T> Default for Folders<T> {
    fn default() -> Self {
        let (users, own, unsure) = (Vec::new(), Vec::new(), Vec::new());
        Folders { users, own, unsure }
    }
}

/// A folder that the job made, to know it again. Without the number of its drive, which
/// is another one after the next start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MadeFolder {
    ino: u64,
    /// Where the drive says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    born: Option<Timestamp>,
}

impl MadeFolder {
    pub(crate) fn of(entry: &EntryIdentity) -> Option<Self> {
        let born = entry.born();
        entry.ino.map(|ino| MadeFolder { ino, born })
    }

    pub(crate) fn is(&self, now: &Self) -> bool {
        let born = self.born.zip(now.born);
        self.ino == now.ino && born.is_none_or(|(then, now)| then == now)
    }
}

/// See [`Folders`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Whose {
    Users,
    Own(Option<MadeFolder>),
    Unsure,
}

impl<T> Folders<T> {
    pub(crate) fn is_empty(&self) -> bool {
        self.users.is_empty() && self.own.is_empty() && self.unsure.is_empty()
    }

    pub(crate) fn push(&mut self, folder: T, whose: Whose) {
        match whose {
            Whose::Users => self.users.push(folder),
            Whose::Own(made) => self.own.push((folder, made)),
            Whose::Unsure => self.unsure.push(folder),
        }
    }

    fn all(&self) -> impl Iterator<Item = (&T, Whose)> {
        let users = self.users.iter().map(|at| (at, Whose::Users));
        let own = self.own.iter().map(|(at, made)| (at, Whose::Own(*made)));
        let unsure = self.unsure.iter().map(|at| (at, Whose::Unsure));
        users.chain(own).chain(unsure)
    }
}

impl Folders {
    pub(crate) fn by_path(&self) -> HashMap<VPath, Whose> {
        self.all().map(|(at, whose)| (at.clone(), whose)).collect()
    }

    pub(crate) fn of(all: HashMap<VPath, Whose>) -> Self {
        let mut folders = Folders::default();
        for (at, whose) in all {
            folders.push(at, whose);
        }
        folders
    }

    /// With what a run of `plan` found out about the folders that `steps` were to make.
    pub(crate) fn and(&self, plan: &Plan, steps: &Folders<u32>) -> Self {
        let mut all = self.by_path();
        for (&step, whose) in steps.all() {
            if let Some(Step::CreateDir { dest, .. }) = plan.steps.get(step as usize) {
                all.insert(dest.clone(), whose);
            }
        }
        Self::of(all)
    }
}

/// The mode to make a copy with that gets `patch` once it is complete: at no time
/// may it be read by somebody who will not be allowed to in the end. The group is not
/// the right one until then either ([`Mode::until_it_is_set`]), and an access list,
/// which can name some who may not, is not there.
pub(crate) fn made_with(patch: &MetaPatch) -> Mode {
    match patch.mode {
        _ if patch.set_xattrs.contains_key(ACL_ACCESS_XATTR) => Mode::PRIVATE_FILE,
        Some(mode) => Mode::new(mode).until_it_is_set(),
        None => Mode::DEFAULT_FILE,
    }
}

/// When `meta`'s entry was made, if that says anything.
pub(crate) fn birth_of(meta: &Metadata) -> Option<Timestamp> {
    duet_vfs::known_birth(meta.created)
}

/// The mount a [`JobRoot`] was on when it was recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootMount {
    /// `duet_vfs::DeviceIdentity::mount_id`; [`NO_MOUNT_IDS`].
    pub id: u64,
    /// The boot it is an id of: the next one counts from the start again.
    pub boot: String,
    /// Folders there have but a lent number
    /// (`duet_vfs::FileSystem::numbers_are_lent`): once unmounted, this one
    /// is never known again.
    #[serde(default)]
    pub lent: bool,
    /// What was there was only kept in memory
    /// (`duet_vfs::FileSystem::is_in_memory`): with this mount it is gone.
    #[serde(default)]
    pub in_memory: bool,
    /// The folder it is mounted at. `None` if that could not be found out, for one in
    /// memory, and in journals from before the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<MountTop>,
}

/// [`RootMount::top`]: `/` for what is always there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountTop {
    /// Above the root as that is written: a symlink to a folder on a drive counts as
    /// the drive.
    pub path: VPath,
    /// When that folder was made, on the drive. Another drive's was at another time,
    /// and so is that of one that is formatted at every start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub born: Option<Timestamp>,
}

/// Whether two folders are on two mounts. (The subvolumes of a btrfs are on one, with
/// a device number each.)
pub(crate) fn is_other_mount(a: DeviceIdentity, b: DeviceIdentity) -> bool {
    match (a.mount_id, b.mount_id) {
        (Some(a), Some(b)) => a != b,
        _ => a.dev != b.dev,
    }
}

/// What the mount `path` is on is mounted at. `asked`: the answers so far.
async fn mount_top(
    fs: &dyn FileSystem,
    path: &VPath,
    asked: &mut HashMap<VPath, Option<DeviceIdentity>>,
) -> Option<MountTop> {
    let mut on = async |at: &VPath| match asked.get(at) {
        Some(on) => *on,
        None => {
            let on = fs.device_of(at).await.ok();
            asked.insert(at.clone(), on);
            on
        }
    };
    let its = on(path).await?;
    let mut top = path.clone();
    while let Some(above) = top.parent() {
        if is_other_mount(on(&above).await?, its) {
            break;
        }
        top = above;
    }
    let born = fs.stat(&top, true).await.ok()?;
    Some(MountTop {
        born: birth_of(&born),
        path: top,
    })
}

/// The backend gives none (Linux before 5.8).
pub(crate) const NO_MOUNT_IDS: u64 = 0;

/// No mount has this id.
const NO_MOUNT: u64 = u64::MAX;

/// One of a plan's [`Plan::roots`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRoot {
    /// A folder the job's paths were listed from or write into.
    pub path: VPath,
    /// The folder `path` resolved to (symlinks followed) when the job was
    /// planned, as `(st_dev, st_ino)`: a root that resolves to another
    /// folder by the time a step runs (replaced, or swapped for a symlink)
    /// fails the step. Kept in a plan rebuilt for a re-run or resume, so a
    /// re-run of a job the guard refused is refused again (a filesystem
    /// whose device number changed across a remount then refuses the
    /// re-run too: plan the operation again; a resume knows the folder by
    /// `born`, and on FAT and exFAT, where a folder's number changes while
    /// a job runs, the guard does by `born` and `mount`). `None` when not recorded --
    /// a root added after planning, or one that could not be looked at --
    /// and then recorded when the job starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<(u64, u64)>,
    /// When that folder was made, where its filesystem says: with the inode
    /// number, what tells it from any other once the device number is
    /// another (after a reboot, or a drive plugged in again;
    /// `Plan::with_roots_as_numbered_now`). No program can set it. `None`
    /// where it is not known, and in journals from before the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub born: Option<Timestamp>,
    /// The mount that folder was on. On FAT and exFAT, where the kernel only
    /// lends folders their numbers and a camera may date every folder 1980,
    /// nothing else tells one stick from the next in its place: there the
    /// guard refuses a folder on another mount, also in a re-run or resume
    /// (the same stick plugged in again as well). `None` where the backend
    /// does not say, and in journals from before the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount: Option<RootMount>,
    /// Which side of the job the folder is on: [`Plan::list_sources_from`]
    /// replaces source roots only.
    pub role: AnchorRole,
}

impl JobRoot {
    /// For a folder that is not there, or not the one recorded: whether it was
    /// on a FAT or exFAT drive and nothing will tell it again, that drive
    /// included. `there`: where what is in its place is.
    ///
    /// As long as its mount exists it may only not be found under this path (it
    /// or a folder on the way was renamed, the mount moved or covered, a
    /// symlink removed): undo that and the job can go on. Before Linux 6.8 the kernel
    /// cannot be asked for a mount, and any drive with that device number,
    /// which the next one gets as well, counts as this one.
    pub(crate) fn is_gone_for_good(&self, there: Option<DeviceIdentity>) -> bool {
        self.mount.as_ref().is_some_and(|mount| mount.lent) && self.has_lost_its_mount(there)
    }

    /// For the same: whether it was only kept in memory, and that was given up.
    pub(crate) fn is_gone_from_memory(&self, there: Option<DeviceIdentity>) -> bool {
        let in_memory = self.mount.as_ref().is_some_and(|mount| mount.in_memory);
        in_memory && self.has_lost_its_mount(there)
    }

    fn has_lost_its_mount(&self, there: Option<DeviceIdentity>) -> bool {
        use duet_vfs::local::{device_is_mounted, mount_exists};
        let Some(on) = &self.mount else {
            return false;
        };
        if on.boot != boot_id() {
            return true;
        }
        match (mount_exists(on.id), self.identity) {
            (Some(false), _) => true,
            (Some(true), _) => false,
            (None, Some((dev, _))) => {
                there.is_some_and(|there| there.dev == Some(dev))
                    || device_is_mounted(dev) == Some(false)
            }
            (None, None) => false,
        }
    }
}

/// The roots of a job on `sources` writing into `dest`: each source's
/// parent folder, and `dest` (see [`Plan::roots`]). One root per folder.
pub(crate) fn roots_of(sources: &[VPath], dest: Option<&VPath>) -> Vec<JobRoot> {
    let mut roots: Vec<JobRoot> = Vec::new();
    let mut add = |path: VPath, role: AnchorRole| {
        if !roots.iter().any(|r| r.path == path && r.role == role) {
            roots.push(JobRoot {
                path,
                role,
                identity: None,
                born: None,
                mount: None,
            });
        }
    };
    for source in sources {
        if let Some(parent) = source.parent() {
            add(parent, AnchorRole::Source);
        }
    }
    if let Some(dest) = dest {
        add(dest.clone(), AnchorRole::Destination);
    }
    roots
}

/// `path` is `folder` or below it (whole components, same mount).
pub(crate) fn is_within(path: &VPath, folder: &VPath) -> bool {
    if path.mount() != folder.mount() {
        return false;
    }
    let mut p = path.inner().components();
    folder.inner().components().all(|c| p.next() == Some(c))
}

/// A step's output published under an alternate name -- see
/// [`Plan::landed`] and [`crate::JobReport::landed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landing {
    /// The step, by its index in the plan it belongs to.
    pub step_index: u32,
    /// Where its output went instead of its planned destination.
    pub dest: VPath,
}

/// [`Plan::claimed`] in a journal: the paths' text sorted and front-coded
/// -- each entry is how many leading bytes it shares with the one before
/// and the rest -- since a re-run of a big copy claims every file it
/// already wrote, and those share long folder prefixes. A plain list of
/// paths (what the first journals with the field wrote) loads too. The
/// paths come back sorted, not in the order they were claimed (nothing
/// depends on that order). Reading is bounded: an entry that shares more
/// than the previous path has, splits a character, or rebuilds a path
/// longer than [`MAX_CLAIMED_PATH`] fails the record -- a damaged or
/// tampered journal cannot make a reader build huge strings.
mod claimed_paths {
    use std::str::FromStr;

    use duet_types::VPath;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    /// The longest path text a front-coded entry may rebuild: `PATH_MAX`
    /// (4096) for each of a few levels of nesting (an archive in an
    /// archive), plus its URL scheme.
    pub(super) const MAX_CLAIMED_PATH: usize = 8 * 4096;

    #[derive(Serialize, Deserialize)]
    struct FrontCoded {
        front_coded: Vec<(usize, String)>,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        FrontCoded(FrontCoded),
        Plain(Vec<VPath>),
    }

    pub(super) fn serialize<S: Serializer>(
        paths: &[VPath],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut texts: Vec<String> = paths.iter().map(VPath::to_string).collect();
        texts.sort_unstable();
        let mut previous = "";
        let mut front_coded = Vec::with_capacity(texts.len());
        for text in &texts {
            let mut shared = previous
                .bytes()
                .zip(text.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            while !text.is_char_boundary(shared) {
                shared -= 1;
            }
            front_coded.push((shared, text[shared..].to_string()));
            previous = text;
        }
        FrontCoded { front_coded }.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<VPath>, D::Error> {
        match Stored::deserialize(deserializer)? {
            Stored::Plain(paths) => Ok(paths),
            Stored::FrontCoded(FrontCoded { front_coded }) => {
                let mut previous = String::new();
                let mut paths = Vec::with_capacity(front_coded.len());
                for (shared, rest) in front_coded {
                    let head = previous.get(..shared).ok_or_else(|| {
                        serde::de::Error::custom(
                            "front-coded path shares more than the previous one has, or \
                             splits a character",
                        )
                    })?;
                    if shared + rest.len() > MAX_CLAIMED_PATH {
                        return Err(serde::de::Error::custom(format!(
                            "front-coded path longer than {MAX_CLAIMED_PATH} bytes"
                        )));
                    }
                    let text = format!("{head}{rest}");
                    paths.push(VPath::from_str(&text).map_err(serde::de::Error::custom)?);
                    previous = text;
                }
                Ok(paths)
            }
        }
    }
}

/// One item the planner renamed because another item of the same job
/// wanted the same name -- see [`Plan::renamed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SameNameRename {
    /// The item as the user selected it.
    pub source: VPath,
    /// The name it would have had: the destination folder joined with its
    /// own name, which an earlier item of the job takes.
    pub requested: VPath,
    /// Where it goes instead (`mod (2).rs`, the `AutoRename` numbering).
    pub dest: VPath,
    /// The sentence the job's report shows for it, e.g. "/p/b/mod.rs was
    /// copied as "mod (2).rs": another item in this job is also named
    /// "mod.rs"".
    pub note: String,
}

impl Plan {
    /// The interrupted job this one takes the place of, if any.
    pub fn goes_on_with(&self) -> Option<crate::JobId> {
        self.goes_on_with
    }

    /// Builds a `Plan` from an already-produced step list, computing
    /// `totals` from the steps themselves so callers (including this
    /// crate's own tests) never have to keep a hand-maintained total in
    /// sync with the step list by hand.
    pub fn new(steps: Vec<Step>, options: PlanOptions) -> Self {
        let totals = Self::compute_totals(&steps);
        Plan {
            steps,
            totals,
            options,
            anchors: Vec::new(),
            renamed: Vec::new(),
            claimed: Vec::new(),
            landed: Vec::new(),
            roots: Vec::new(),
            makes_first: None,
            drives: Default::default(),
            containers: Vec::new(),
            chosen: Default::default(),
            inside: Default::default(),
            goes_on_with: None,
            folders: Folders::default(),
            looks_first: false,
            tries_again: None,
            looks: Default::default(),
            began: None,
        }
    }

    /// The same plan, of a job that reads from these archives
    /// ([`Plan::containers`]): for whoever pinned them for it
    /// (`duet_vfs::mount::MountLease::container`). One that is given twice, by
    /// two archives inside it, is kept once.
    pub fn with_containers(mut self, containers: impl IntoIterator<Item = ContainerStamp>) -> Self {
        for container in containers {
            if !self.containers.contains(&container) {
                self.containers.push(container);
            }
        }
        self
    }

    /// The mode each copy (by its number) is made with until its [`Step::SetMeta`],
    /// which runs after the last copy, or never if the job is killed. Only
    /// those that are not [`Mode::DEFAULT_FILE`].
    pub(crate) fn private_until_the_end(&self) -> HashMap<u32, Mode> {
        let mut modes = HashMap::new();
        for step in &self.steps {
            if let Step::SetMeta {
                patch,
                depends_on: Some(copy),
                ..
            } = step
                && matches!(
                    self.steps.get(*copy as usize),
                    Some(Step::CopyFile { .. } | Step::Reflink { .. })
                )
                && let mode = made_with(patch)
                && mode != Mode::DEFAULT_FILE
            {
                modes.insert(*copy, mode);
            }
        }
        modes
    }

    /// How many files the planner left out because they are protected by a
    /// password that is not known.
    pub fn password_protected(&self) -> usize {
        self.password_protected_files().count()
    }

    /// Which files those are: each is a [`Step::Skip`]. Whoever asks for the
    /// password can try it on the first one.
    pub fn password_protected_files(&self) -> impl Iterator<Item = &VPath> {
        self.steps.iter().filter_map(|step| match step {
            Step::Skip { path, reason }
                if reason.starts_with(crate::planner::PASSWORD_PROTECTED) =>
            {
                Some(path)
            }
            _ => None,
        })
    }

    pub(crate) fn with_first_made(mut self, destination: Option<VPath>) -> Self {
        self.makes_first = destination;
        self
    }

    /// Whether `step` makes the destination folder, or one above it.
    pub(crate) fn makes_destination(&self, step: &Step) -> bool {
        let destination = self.makes_first.as_ref();
        matches!(step, Step::CreateDir { dest, .. }
            if destination.is_some_and(|destination| is_within(destination, dest)))
    }

    /// The same plan, of these items (`Plan::chosen`).
    pub(crate) fn with_chosen(mut self, chosen: crate::chosen::Chosen) -> Self {
        self.chosen = Box::new(chosen);
        self
    }

    /// The same plan, with `roots` (see [`Plan::roots`]).
    pub fn with_roots(mut self, roots: Vec<JobRoot>) -> Self {
        self.roots = roots;
        self
    }

    /// Says the plan's sources were listed from `folder`, a flat listing
    /// (the branch view, search results) naming entries below it
    /// (`sub/dir/file.txt`): the source roots inside `folder` give way to
    /// `folder` itself, so every folder between it and a source is
    /// guarded (see [`Plan::roots`]). Source roots elsewhere, and the
    /// destination's, are kept.
    pub fn list_sources_from(&mut self, folder: &VPath) {
        self.roots
            .retain(|root| root.role != AnchorRole::Source || !is_within(&root.path, folder));
        self.roots.push(JobRoot {
            path: folder.clone(),
            role: AnchorRole::Source,
            identity: None,
            born: None,
            mount: None,
        });
    }

    /// Records, for every root that has none, the folder its path resolves
    /// to now ([`JobRoot::identity`]). Planners call it on the plan they
    /// return, and a caller that adds a root ([`Plan::list_sources_from`])
    /// calls it again; the executor does for whatever is still missing
    /// when the job starts. A root that cannot be looked at, or whose
    /// backend reports no inode, stays unrecorded.
    pub async fn record_root_identities(&mut self, fs: &dyn FileSystem) {
        let mut asked = HashMap::new();
        for root in &mut self.roots {
            if root.identity.is_some() {
                continue;
            }
            // The mount first: if another drive takes its place in between,
            // what is recorded is on no mount that is there.
            let mount = fs.device_of(&root.path).await.ok();
            let lent = fs.numbers_are_lent(&root.path).await;
            if let Ok(meta) = fs.stat(&root.path, true).await {
                root.identity = meta.dev.zip(meta.ino);
                root.born = root.identity.and(birth_of(&meta));
                // (Without an id, still worth it if the numbers are lent.)
                let id = mount.and_then(|on| on.mount_id);
                let in_memory = fs.is_in_memory(&root.path).await;
                let id = id.or((lent || in_memory).then_some(NO_MOUNT_IDS));
                if let Some(id) = root.identity.and(id) {
                    root.mount = Some(RootMount {
                        id,
                        boot: boot_id().to_string(),
                        lent,
                        in_memory,
                        top: match in_memory {
                            true => None,
                            false => mount_top(fs, &root.path, &mut asked).await,
                        },
                    });
                }
            }
        }
    }

    /// The same plan with its roots recorded (see
    /// [`Plan::record_root_identities`]).
    pub(crate) async fn with_recorded_roots(mut self, fs: &dyn FileSystem) -> Self {
        self.record_root_identities(fs).await;
        self
    }

    /// The same plan with the device numbers its roots have now: those are
    /// handed out anew at every boot and mount (USB drives, btrfs), and a
    /// journal can be older than that. A folder counts as the recorded one
    /// only if it has the same inode number *and* the same time of birth;
    /// any other keeps the recorded identity, and so is refused.
    pub(crate) async fn with_roots_as_numbered_now(mut self, fs: &dyn FileSystem) -> Self {
        for root in &mut self.roots {
            if let (Some((_, ino)), Some(born)) = (root.identity, root.born)
                && let Ok(now) = fs.stat(&root.path, true).await
                && let Some(dev) = now.dev
                && now.ino == Some(ino)
                && birth_of(&now) == Some(born)
            {
                root.identity = Some((dev, ino));
            }
        }
        self
    }

    /// [`Plan::roots`] as `FileSystem::confined` takes them.
    pub fn confine_roots(&self) -> Vec<ConfineRoot> {
        self.roots
            .iter()
            .map(|r| ConfineRoot {
                path: r.path.clone(),
                numbers_lent: r.mount.as_ref().is_some_and(|mount| mount.lent),
                identity: r.identity.map(|(dev, ino)| EntryIdentity {
                    dev: Some(dev),
                    ino: Some(ino),
                    is_dir: None,
                    made: r.born.map(|at| (EntryKind::Directory, at)),
                    mount: r.mount.as_ref().and_then(|mount| {
                        if mount.boot != boot_id() {
                            Some(NO_MOUNT)
                        } else {
                            Some(mount.id).filter(|id| *id != NO_MOUNT_IDS)
                        }
                    }),
                }),
            })
            .collect()
    }

    /// `fs`'s confined view of this plan's roots (the symlink-swap guard),
    /// or `None` when the plan has none or the backend has no such view.
    pub fn confined(&self, fs: &dyn FileSystem) -> Option<std::sync::Arc<dyn FileSystem>> {
        if self.roots.is_empty() {
            return None;
        }
        fs.confined(&self.confine_roots())
    }

    /// The same plan, listing the items its planner renamed (see
    /// [`Plan::renamed`]).
    pub fn with_renamed(mut self, renamed: Vec<SameNameRename>) -> Self {
        self.renamed = renamed;
        self
    }

    /// The same plan, guarded by `anchors` (see [`Plan::anchors`]).
    pub fn with_anchors(mut self, anchors: Vec<DeviceAnchor>) -> Self {
        self.anchors = anchors;
        self
    }

    /// Computes [`PlanTotals`] from a step list. Exposed separately from
    /// [`Plan::new`] so a planner that streams steps incrementally (T-5.1.1:
    /// "planning is itself async and cancellable") can recompute totals as
    /// it goes without constructing a throwaway `Plan` each time.
    pub fn compute_totals(steps: &[Step]) -> PlanTotals {
        use crate::step::StepKind;
        let mut totals = PlanTotals::default();
        for step in steps {
            match step.kind() {
                StepKind::CreateDir => totals.dirs += 1,
                StepKind::CopyFile | StepKind::Reflink => totals.files += 1,
                StepKind::Link => {
                    totals.files += 1;
                    totals.hardlinks_preserved += 1;
                }
                // A `Symlink` step does produce a new file-shaped
                // destination entry, so it counts toward `files` exactly
                // as `Link` does -- but never toward
                // `hardlinks_preserved`, which specifically counts
                // T-5.1.7's inode-dedup wins and has nothing to do with
                // symbolic links.
                StepKind::Symlink => totals.files += 1,
                StepKind::Rename
                | StepKind::SetMeta
                | StepKind::Remove
                | StepKind::Verify
                | StepKind::WriteTrashInfo
                // Nothing is carried over, so nothing is promised.
                | StepKind::Skip => {}
            }
            totals.bytes += step.planned_bytes();
        }
        totals
    }
}

#[cfg(test)]
mod tests {

    /// `Plan::roots` round-trips through a journal, and a journal written
    /// before the field existed loads with none; a plan with none writes
    /// no `roots` key at all.
    #[test]
    fn roots_round_trip_and_default_to_none() {
        use crate::anchor::AnchorRole;
        let p = |s: &str| VPath::local(duet_types::UnixPathBuf::new(s).unwrap());
        let mut plan = super::Plan::new(Vec::new(), super::PlanOptions::default());
        let bare = serde_json::to_string(&plan).unwrap();
        assert!(!bare.contains("roots"), "{bare}");
        plan.roots = vec![super::JobRoot {
            path: p("/a"),
            role: AnchorRole::Source,
            identity: Some((1, 2)),
            born: None,
            mount: None,
        }];
        let text = serde_json::to_string(&plan).unwrap();
        let back: super::Plan = serde_json::from_str(&text).unwrap();
        assert_eq!(back.roots, plan.roots);
        let old: super::Plan = serde_json::from_str(&bare).unwrap();
        assert!(old.roots.is_empty());
    }

    /// What the guard compares a root with is everything recorded of it.
    #[tokio::test]
    async fn the_guard_is_told_when_a_root_was_made() {
        let dir = tempfile::TempDir::new().unwrap();
        let path =
            VPath::local(duet_types::UnixPathBuf::new(dir.path().to_str().unwrap()).unwrap());
        let mut plan = super::Plan::new(Vec::new(), super::PlanOptions::default());
        plan.roots = super::roots_of(&[], Some(&path));
        plan.record_root_identities(&duet_vfs::LocalFs).await;
        let told = plan.confine_roots()[0].identity.unwrap();
        assert_eq!(told.dev.zip(told.ino), plan.roots[0].identity);
        assert!(told.born().is_some(), "a filesystem with times of birth");
        assert_eq!(told.born(), plan.roots[0].born);
        // The ids of mounts start again at every boot.
        let mount = plan.roots[0].mount.as_mut().expect("a mount id");
        assert_eq!(told.mount, Some(mount.id));
        mount.lent = true;
        mount.boot.push('x');
        let told = plan.confine_roots()[0].identity.unwrap();
        assert_eq!(told.mount, Some(super::NO_MOUNT));
        assert!(plan.confine_roots()[0].numbers_lent);
        // A kernel without such ids: none to compare, and lent all the same.
        plan.roots[0].mount = Some(super::RootMount {
            id: super::NO_MOUNT_IDS,
            boot: crate::drives::boot_id().to_string(),
            lent: true,
            in_memory: false,
            top: None,
        });
        let told = &plan.confine_roots()[0];
        assert_eq!(
            (told.identity.unwrap().mount, told.numbers_lent),
            (None, true)
        );
    }

    /// Whether a job on a FAT drive can wait for it is asked of the mount: its
    /// device number may be another drive's by now.
    #[tokio::test]
    async fn a_drive_whose_mount_is_gone_is_gone_although_its_number_is_in_use() {
        let path = VPath::local(duet_types::UnixPathBuf::new("/proc").unwrap());
        let mut plan = super::Plan::new(Vec::new(), super::PlanOptions::default());
        plan.roots = super::roots_of(&[], Some(&path));
        plan.record_root_identities(&duet_vfs::LocalFs).await;
        let here = duet_vfs::LocalFs.device_of(&path).await.unwrap();
        let mut root = plan.roots.remove(0);
        assert!(!root.is_gone_for_good(Some(here)), "it keeps its numbers");
        let id = {
            let mount = root.mount.as_mut().expect("a mount id");
            mount.lent = true;
            mount.id
        };
        assert!(!root.is_gone_for_good(None), "only out of sight");
        // Another folder in its place, on the same mount: the old one may have
        // been renamed. (Before Linux 6.8 the mount can be another as well.)
        assert_eq!(
            root.is_gone_for_good(Some(here)),
            duet_vfs::local::mount_exists(id).is_none()
        );
        let mut with_id = |id| {
            root.mount.as_mut().unwrap().id = id;
            root.is_gone_for_good(None)
        };
        // Classic ids are used again, and say nothing.
        assert!(!with_id(1000));
        assert!(!with_id(super::NO_MOUNT_IDS));
        if duet_vfs::local::mount_exists(id) == Some(true) {
            assert!(with_id(id + (1 << 40)));
            // Covered by another folder of the same drive.
            let covered = DeviceIdentity {
                mount_id: Some(id + 1),
                ..here
            };
            root.mount.as_mut().unwrap().id = id;
            assert!(!root.is_gone_for_good(Some(covered)));
        }
        root.mount.as_mut().unwrap().boot.push('x');
        assert!(root.is_gone_for_good(None));
    }

    /// A flat listing's folder replaces the source roots inside it (whole
    /// components only, same mount) and keeps the destination's.
    #[test]
    fn list_sources_from_replaces_the_source_roots_inside_the_folder() {
        use crate::anchor::AnchorRole;
        let p = |s: &str| VPath::local(duet_types::UnixPathBuf::new(s).unwrap());
        let mut plan = super::Plan::new(Vec::new(), super::PlanOptions::default()).with_roots(
            super::roots_of(
                &[p("/p/sub/x"), p("/p/sub/deep/y"), p("/px/z"), p("/q/w")],
                Some(&p("/p/sub/dst")),
            ),
        );
        plan.list_sources_from(&p("/p"));
        let got: Vec<(String, AnchorRole)> = plan
            .roots
            .iter()
            .map(|r| (r.path.inner().as_str().to_string(), r.role))
            .collect();
        assert_eq!(
            got,
            vec![
                ("/px".to_string(), AnchorRole::Source),
                ("/q".to_string(), AnchorRole::Source),
                ("/p/sub/dst".to_string(), AnchorRole::Destination),
                ("/p".to_string(), AnchorRole::Source),
            ]
        );
    }

    /// A rebuilt plan (re-run, resume) keeps its roots with their
    /// identities: a re-run of a refused job must not take the swapped-in
    /// folder as the root.
    #[test]
    fn a_rebuilt_plan_keeps_its_roots_and_their_identities() {
        use crate::anchor::AnchorRole;
        let p = |s: &str| VPath::local(duet_types::UnixPathBuf::new(s).unwrap());
        let mut plan = super::Plan::new(
            vec![crate::step::Step::CreateDir {
                dest: p("/d/x"),
                mode: None,
            }],
            super::PlanOptions::default(),
        );
        plan.roots = vec![super::JobRoot {
            path: p("/d"),
            role: AnchorRole::Destination,
            identity: Some((1, 2)),
            born: None,
            mount: None,
        }];
        let rebuilt = crate::rerun::rebuild_subset(&plan, [0].into_iter().collect(), &[]);
        assert_eq!(rebuilt.roots, plan.roots);
    }
    use duet_types::{MountId, UnixPathBuf, VPath};

    use super::*;
    use crate::step::Step;

    fn vpath(p: &str) -> VPath {
        VPath::new(MountId::local(), UnixPathBuf::new(p).unwrap())
    }

    /// Hand-writes the plan for "copy a 3-file directory" (`src/` containing
    /// `a.txt`, `b.txt`, `c.txt`, copied into a freshly created `dst/`) and
    /// round-trips it through JSON. This is T-2.3.1's AC verbatim: "a
    /// hand-written plan for 'copy a 3-file directory' serialises and
    /// deserialises" — not merely asserting the derive macros exist, but
    /// actually serializing, actually deserializing, and comparing the
    /// result to the original.
    fn copy_three_file_directory_plan() -> Plan {
        let steps = vec![
            Step::CreateDir {
                dest: vpath("/dst"),
                mode: Some(0o755),
            },
            Step::CopyFile {
                source: vpath("/src/a.txt"),
                dest: vpath("/dst/a.txt"),
                size: 100,
                conflict: None,
            },
            Step::CopyFile {
                source: vpath("/src/b.txt"),
                dest: vpath("/dst/b.txt"),
                size: 250,
                conflict: None,
            },
            Step::CopyFile {
                source: vpath("/src/c.txt"),
                dest: vpath("/dst/c.txt"),
                size: 0,
                conflict: Some(ConflictPolicy::AutoRename),
            },
        ];
        Plan::new(steps, PlanOptions::default())
    }

    #[test]
    fn totals_reflect_hand_written_steps() {
        let plan = copy_three_file_directory_plan();
        assert_eq!(plan.totals.dirs, 1);
        assert_eq!(plan.totals.files, 3);
        assert_eq!(plan.totals.bytes, 350);
    }

    #[test]
    fn three_file_directory_plan_serialises_and_deserialises() {
        let plan = copy_three_file_directory_plan();

        let json = serde_json::to_string(&plan).expect("serialize");
        let round_tripped: Plan = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(round_tripped, plan);
        // Not just structural equality -- confirm the wire form actually
        // carries the step data a recovery reader would need, not e.g. an
        // accidentally-opaque blob.
        assert!(json.contains("a.txt"));
        assert!(json.contains("CopyFile"));
        assert!(json.contains("AutoRename"));
    }

    #[test]
    fn a_plan_journaled_before_durability_existed_loads_as_batched() {
        let json = r#"{"steps":[],"totals":{"dirs":0,"files":0,"bytes":0,"hardlinks_preserved":0},"options":{"default_conflict":"Skip","verify":false}}"#;
        let plan: Plan = serde_json::from_str(json).expect("an old journal's plan still loads");
        assert_eq!(plan.options.durability, Durability::Batched);
    }

    /// A plan journaled before items of the same name were renamed, earlier
    /// runs claimed and alternate landings recorded loads with all three
    /// empty -- and a plan that has none writes none of the three fields.
    #[test]
    fn a_plan_journaled_before_renamed_claimed_and_landed_existed_loads_empty() {
        let json = r#"{"steps":[],"totals":{"dirs":0,"files":0,"bytes":0,"hardlinks_preserved":0},"options":{"default_conflict":"Skip","verify":false,"durability":"Batched"},"anchors":[]}"#;
        let plan: Plan = serde_json::from_str(json).expect("an old journal's plan still loads");
        assert!(plan.renamed.is_empty() && plan.claimed.is_empty() && plan.landed.is_empty());
        let written = serde_json::to_string(&plan).unwrap();
        assert!(
            !written.contains("renamed")
                && !written.contains("claimed")
                && !written.contains("landed"),
            "{written}"
        );
        let mut with_all = plan.clone();
        with_all.claimed = vec![vpath("/dst/a.bin")];
        with_all.landed = vec![Landing {
            step_index: 0,
            dest: vpath("/dst/a (2).bin"),
        }];
        let round_tripped: Plan =
            serde_json::from_str(&serde_json::to_string(&with_all).unwrap()).unwrap();
        assert_eq!(round_tripped, with_all);
    }

    /// `claimed` is written front-coded, loads back as the same set of
    /// paths, and a plain list of paths loads too.
    #[test]
    fn claimed_paths_are_front_coded_and_a_plain_list_still_loads() {
        let mut plan = Plan::new(Vec::new(), PlanOptions::default());
        plan.claimed = vec![
            vpath("/home/u/dst/src/b.rs"),
            vpath("/home/u/dst/src/a.rs"),
            vpath("/home/u/dst/caf\u{e9}/x.txt"),
            vpath("/home/u/dst/src (2)/a.rs"),
        ];
        let json = serde_json::to_string(&plan).unwrap();
        assert!(json.contains("front_coded"), "{json}");
        assert!(
            !json.contains("/home/u/dst/src/b.rs"),
            "prefixes are shared: {json}"
        );
        let back: Plan = serde_json::from_str(&json).unwrap();
        let mut want = plan.claimed.clone();
        want.sort_by_key(|p| p.to_string());
        assert_eq!(back.claimed, want);

        let plain = r#"{"steps":[],"totals":{"dirs":0,"files":0,"bytes":0,"hardlinks_preserved":0},"options":{"default_conflict":"Skip","verify":false},"claimed":["file:///dst/a.bin"]}"#;
        let plan: Plan = serde_json::from_str(plain).unwrap();
        assert_eq!(plan.claimed, vec![vpath("/dst/a.bin")]);
    }

    /// A damaged or tampered `claimed` fails to load instead of building
    /// something unbounded or nonsensical.
    #[test]
    fn malformed_front_coded_claims_are_refused() {
        let with = |claimed: &str| {
            format!(
                r#"{{"steps":[],"totals":{{"dirs":0,"files":0,"bytes":0,"hardlinks_preserved":0}},"options":{{"default_conflict":"Skip","verify":false}},"claimed":{claimed}}}"#
            )
        };
        // Shares more than the previous path has.
        assert!(
            serde_json::from_str::<Plan>(&with(r#"{"front_coded":[[0,"file:///a"],[99,"b"]]}"#))
                .is_err()
        );
        // Splits a character of the previous path ("é" is two bytes).
        assert!(
            serde_json::from_str::<Plan>(&with(r#"{"front_coded":[[0,"file:///café"],[12,"x"]]}"#))
                .is_err()
        );
        // Grows a path past the cap: a long one, then one more byte on it.
        let long = "a".repeat(claimed_paths::MAX_CLAIMED_PATH - "file:///".len());
        let entries = [
            format!("[0,\"file:///{long}\"]"),
            format!("[{},\"a\"]", claimed_paths::MAX_CLAIMED_PATH),
        ];
        let json = with(&format!(r#"{{"front_coded":[{}]}}"#, entries.join(",")));
        assert!(serde_json::from_str::<Plan>(&json).is_err());
        // A well-formed one still loads.
        let plan: Plan =
            serde_json::from_str(&with(r#"{"front_coded":[[0,"file:///dst/a"],[12,"b"]]}"#))
                .unwrap();
        assert_eq!(plan.claimed, vec![vpath("/dst/a"), vpath("/dst/b")]);
    }

    #[test]
    fn durability_setting_spellings_round_trip() {
        for durability in [Durability::None, Durability::Batched, Durability::PerFile] {
            assert_eq!(durability.as_setting().parse(), Ok(durability));
        }
        assert!("fsync".parse::<Durability>().is_err());
    }

    #[test]
    fn empty_plan_serialises_and_deserialises() {
        let plan = Plan::new(Vec::new(), PlanOptions::default());
        let json = serde_json::to_string(&plan).expect("serialize");
        let round_tripped: Plan = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(round_tripped, plan);
        assert_eq!(plan.totals, PlanTotals::default());
    }

    /// A known limit, kept on purpose (`docs/crash-safety.md`, "Whose a folder is"):
    /// taking every folder on such a drive for another one would leave the job's own
    /// closed.
    #[test]
    fn a_folder_with_the_same_number_and_no_time_of_birth_counts_as_the_same() {
        let folder = |ino, born: Option<i64>| {
            let made = born.map(|secs| (EntryKind::Directory, Timestamp::new(secs, 0)));
            let entry = EntryIdentity {
                ino: Some(ino),
                made,
                ..EntryIdentity::default()
            };
            MadeFolder::of(&entry).unwrap()
        };
        let (then, later) = (Some(2_000_000_000), Some(2_000_000_001));
        assert!(folder(7, None).is(&folder(7, None)));
        // (The epoch, which such a drive can give, is no time of birth.)
        assert!(folder(7, Some(0)).is(&folder(7, Some(0))));
        assert!(folder(7, then).is(&folder(7, None)));
        assert!(folder(7, then).is(&folder(7, then)));
        assert!(!folder(7, then).is(&folder(7, later)), "its number again");
        assert!(!folder(7, None).is(&folder(8, None)));
        assert!(!folder(7, then).is(&folder(8, then)));
    }
}
