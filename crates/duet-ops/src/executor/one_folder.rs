// SPDX-License-Identifier: MIT
//! Whether a folder the job takes from is the folder it writes into, seen
//! through a second mount of the same storage.
//!
//! One server folder mounted twice (sshfs, NFS, SMB, rclone), or the upper
//! layer of an overlay and the merged folder, have two device numbers, so no
//! number says that `a/f` and `b/f` are one file. A move of `a/f` to `b`
//! would replace it by its own copy and then remove the "source", which is
//! that copy. [`find`] asks once, before the first step of every job (a
//! re-run and a resume too, where the replacing may already be done), and
//! such a job is stopped with nothing changed, as the planner refuses a move
//! within one mount.
//!
//! # The proof
//!
//! A folder of a name nobody else uses, with a folder in it, is made in the
//! destination. If both show up in the source's folder, the two are one. A
//! network filesystem or a FUSE driver can have listed the source's folder
//! before and not see the new name for minutes (rclone does), so for a move
//! from there the outer folder is made there as well: the server says that it
//! exists, or the driver, which now has a folder it never listed, asks what
//! is in it. Either way the inner one shows up only if the two are one. A
//! copy removes nothing, and does not write where it reads from: there a
//! plain look has to do.
//!
//! # Nothing in the cloud
//!
//! No mark is made or looked for where one side is an rclone mount: each call
//! takes seconds there, some providers put a removed folder in their trash,
//! other devices see it come and go, and buckets have no empty folders. The
//! mount table names the remote and the path in it. The same name and path is
//! one folder. Everything else (two names for one account, a remote that is a
//! folder of this machine) is told by what the job is about to remove: in one
//! folder every such file is there under both paths and looks the same
//! ([`Ask::looks_like_one`]). The driver knows that from its listing; only of
//! files that differ by nothing but their time the first and last bytes are
//! read, as two mounts can show two times for one file. In such
//! a job a file is not replaced either by one that looks the same ([`Doubt`]):
//! only a few are compared before it starts, and an answer to a conflict comes
//! later.
//!
//! Folders below a pair that is two folders are two folders as well, unless
//! something is mounted there: such mount points are pairs of their own. And
//! a moved folder that the destination is in shows the mark like any other.
//!
//! Nothing is asked where both filesystems are local ones the kernel itself
//! keeps ([`FileSystem::exchange_replace_supported`]): there another device
//! number is another drive.
//!
//! A job from thousands of folders is asked for minutes on a slow connection:
//! a pause and a cancel take effect before the next folder. Whatever the
//! answer, and also after a cancel, the marks are removed. If a drive does not
//! answer at all a cancel ends the job all the same ([`find`]).
//!
//! What is left: `documentation/known_issues.md`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duet_platform::mounts::mountinfo::{MountEntry, read_mountinfo};
use duet_types::{EntryKind, ErrorKind, Result, Timestamp, UnixPathBuf, VPath, VfsError};
use duet_vfs::local::local_path;
use duet_vfs::{FileSystem, ListFields, ListOpts, Mode, RemoveKind};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use super::{ControlState, ExecutorContext, wait_out_pause};
use crate::anchor::{AnchorRole, DeviceGuard, Freshness};
use crate::conflict::ConflictPolicy;
use crate::job::JobId;
use crate::plan::{Plan, is_within};
use crate::recovery::producer_of;
use crate::step::{RemoveMode, Step};

/// How many source folders are asked at a time: a flat list can have
/// thousands, on a slow connection. (Each holds a thread.)
const AT_ONCE: usize = 4;
const MARK: &str = "-duet-one-folder";
const INNER: &str = "in";

/// Whether `name` is a mark of `job` (one that was killed leaves it).
pub(crate) fn is_mark_of(name: &str, job: JobId) -> bool {
    name.starts_with(&format!(".duet-partial-{}-", job.0)) && name.ends_with(MARK)
}

/// Removes a mark. Only ever empty folders: nothing else is lost by it.
/// `false`: somebody else had removed what was in it.
pub(crate) async fn remove_mark(fs: &dyn FileSystem, mark: &VPath) -> bool {
    let inner = mark.join(INNER).expect("a plain name");
    let was_there = remove_empty(fs, &inner).await;
    remove_empty(fs, mark).await;
    was_there
}

/// Whether it was there. Not given up by a cancel.
async fn remove_empty(fs: &dyn FileSystem, folder: &VPath) -> bool {
    let remove = || fs.remove(folder, RemoveKind::EmptyDir);
    let removed = again(remove, || Box::pin(std::future::ready(true))).await;
    !removed.is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

fn may_pass(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::Retryable | ErrorKind::Fatal)
}

/// Up to five times while `go_on`, if it fails for no reason that will stay:
/// neither may a dropped connection hide that two folders are one, nor a mark
/// stay behind.
async fn again<'a, T>(
    call: impl Fn() -> BoxFuture<'a, Result<T>>,
    go_on: impl Fn() -> BoxFuture<'a, bool>,
) -> Result<T> {
    let mut wait = Duration::from_millis(20);
    loop {
        match call().await {
            Err(e) if may_pass(e.kind()) && wait < Duration::from_millis(320) => {
                tokio::time::sleep(wait).await;
                wait *= 2;
                if !go_on().await {
                    return Err(e);
                }
            }
            result => return result,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Answer {
    One,
    Two,
    /// The mark could not be made, or not be looked for.
    Unknown,
}

/// Why the job must not run, if it takes from a folder it writes into. `None`
/// as well if it was cancelled meanwhile.
///
/// A call to a drive that does not answer cannot be ended. After a cancel it
/// gets [`ANSWERS`]; then it is left alone. If it does come back, what is left
/// of the search only removes its marks.
pub(super) async fn find(ctx: &ExecutorContext, is_move: bool) -> Option<String> {
    let mut found = on_a_thread_of_its_own({
        let ctx = ctx.clone();
        async move { search(&ctx, is_move).await }
    });
    let given_up = async {
        while ctx.control.state() != ControlState::Cancelled {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(ANSWERS).await;
    };
    tokio::select! {
        found = &mut found => result_of(found).flatten(),
        () = given_up => None,
    }
}

/// For calls that may hang: they do not yield, and would hold one of the few
/// workers of the runtime, without which nothing else goes on, a cancel
/// neither.
fn on_a_thread_of_its_own<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || runtime.block_on(work))
}

/// `None` if the runtime is being ended, and the job with it.
fn result_of<T>(work: std::result::Result<T, tokio::task::JoinError>) -> Option<T> {
    work.map_err(|e| {
        if e.is_panic() {
            std::panic::resume_unwind(e.into_panic());
        }
    })
    .ok()
}

async fn search(ctx: &ExecutorContext, is_move: bool) -> Option<String> {
    let plan = &*ctx.plan;
    let of = |role| plan.anchors.iter().filter(move |a| a.role == role);
    let mut to = of(AnchorRole::Destination).map(|a| a.path.clone());
    let (to, None) = (to.next()?, to.next()) else {
        return None;
    };
    let from: Vec<VPath> = of(AnchorRole::Source).map(|a| a.path.clone()).collect();
    if from.is_empty() || plan.steps.is_empty() {
        return None;
    }
    let mounts = mounts().await;
    let below = mounted_below(plan, &from, &to, mounts.as_deref().unwrap_or_default());
    let moved = moved_folders(plan);
    let from = from
        .iter()
        .cloned()
        .chain(moved_folders_around(&moved, &from, &to))
        .collect();

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!(".duet-partial-{}-{nanos}{MARK}", ctx.job_id.0);
    let in_use = duet_vfs::unfinished::in_use(&name);
    let ask = Ask {
        plan,
        moved,
        asks: ctx.resolver.is_some(),
        look: Look {
            mounts,
            fs: Arc::clone(&ctx.fs),
            guard: Arc::clone(&ctx.guard),
            go_on: go_on(ctx),
            is_move,
            name: name.into(),
            _in_use: Some(Arc::new(in_use)),
            may_miss: Arc::default(),
            keeps_times: Arc::default(),
        },
        doubtful: Mutex::default(),
    };
    if let Some(reason) = ask.any_is(from, &to).await {
        return Some(reason);
    }
    for (to, from) in below {
        // One filesystem bound to two places: its numbers do tell.
        let bound = ask.look.for_each(from.clone(), |look, from| {
            let to = to.clone();
            async move {
                let answer = same_number(&*look.fs, &from, &to).await;
                // (Not there, or not to be asked, is `Two` here: `any_is`
                // tells the two apart.)
                (answer != Answer::Two).then_some((from, answer))
            }
        });
        if let Some((from, answer)) = bound.await?.into_iter().flatten().next() {
            return Some(match answer {
                Answer::One => says_one(&from, &to),
                _ => format!(
                    "the drive did not say whether {} and {} are the same folder, so the job was \
                     stopped before its first step. Try again",
                    plain(&from),
                    plain(&to)
                ),
            });
        }
        if let Some(reason) = ask.any_is(from, &to).await {
            return Some(reason);
        }
    }
    let from = ask.doubtful.into_inner().unwrap();
    if !from.is_empty() {
        let control = ctx.control.clone();
        // (Not `go_on`: that has the context, which has this.)
        let go_on: GoOn = Arc::new(move || {
            Box::pin(std::future::ready(
                control.state() != ControlState::Cancelled,
            ))
        });
        // (It makes no marks: one that could not be removed is seen from now on.)
        let look = Look {
            go_on,
            _in_use: None,
            ..ask.look
        };
        let _ = ctx.doubt.set(Doubt {
            look,
            from,
            elsewhere: Mutex::default(),
        });
    }
    None
}

/// Whether the folders `a` and `b` are one by their numbers. FAT and exFAT
/// give a folder another number when it is loaded again, which can happen
/// between two looks: two numbers are two folders only if the first is still
/// what it was. `Unknown`: it never was.
async fn same_number(fs: &dyn FileSystem, a: &VPath, b: &VPath) -> Answer {
    const TRIES: usize = 16;
    let number = async |path| {
        let entry = fs.entry_identity(path).await.ok()?;
        Some((entry.dev, entry.ino?))
    };
    let Some(mut before) = number(a).await else {
        return Answer::Two;
    };
    for _ in 0..TRIES {
        match number(b).await {
            Some(other) if other == before => return Answer::One,
            Some(other) if other.0 == before.0 => {}
            _ => return Answer::Two,
        }
        match number(a).await {
            Some(now) if now != before => before = now,
            _ => return Answer::Two,
        }
    }
    Answer::Unknown
}

/// What was not cleared up about a move before its first step.
pub(super) struct Doubt {
    look: Look,
    /// The source folders that can be one with the destination.
    from: HashSet<VPath>,
    /// [`Look::is_elsewhere`] by one of them and a folder of the
    /// destination: a disk that hangs is not to be waited for at every file.
    elsewhere: Mutex<HashMap<(VPath, VPath), bool>>,
}

impl Doubt {
    /// Why `there` must not be replaced by `source` and that then removed, if
    /// the two can be one file. (Also if the job is cancelled meanwhile.)
    pub(super) async fn about(&self, source: &VPath, there: &VPath) -> Option<String> {
        let mut above = source.parent();
        while let Some(at) = above {
            if self.from.contains(&at) {
                let found = self.look.compare(source, there).await;
                if found == Compared::Different || self.is_elsewhere(at, there.parent()?).await {
                    return None;
                }
                let unread = match found {
                    Compared::OtherTime { size, .. } => {
                        self.look.same_ends(source, there, size).await?.unread
                    }
                    _ => String::new(),
                };
                let [source, there] = [source, there].map(plain);
                return Some(format!(
                    "it cannot be told whether {source} and {there} are one file, seen through \
                     two mounts of the same storage, so it was not replaced. {unread}If they are \
                     two files, rename {there} first, then move again"
                ));
            }
            above = at.parent();
        }
        None
    }

    /// [`Doubt::about`] for the step that makes `there` without reading what
    /// it stands for (a symlink, a hard link): the source is what is removed
    /// after it.
    pub(super) async fn about_link(
        &self,
        plan: &Plan,
        made_by: u32,
        there: &VPath,
    ) -> Option<String> {
        let source = plan.steps.iter().find_map(|step| match step {
            Step::Remove {
                target,
                depends_on: Some(gate),
                ..
            } if producer_of(plan, *gate) == made_by => Some(target),
            _ => None,
        })?;
        self.about(source, there).await
    }

    async fn is_elsewhere(&self, from: VPath, to: VPath) -> bool {
        let folders = (from, to);
        let known = self.elsewhere.lock().unwrap().get(&folders).copied();
        if let Some(known) = known {
            return known;
        }
        let found = self.look.is_elsewhere(&folders.0, &folders.1).await;
        self.elsewhere.lock().unwrap().insert(folders, found);
        found
    }
}

/// `None` if the kernel does not say.
async fn mounts() -> Option<Arc<[MountEntry]>> {
    let read = || read_mountinfo(Path::new("/proc/self/mountinfo"));
    let mounts = tokio::task::spawn_blocking(read).await.ok()?.ok()?;
    (!mounts.is_empty()).then(|| mounts.into())
}

/// Waits while the job is paused; `false` once it is cancelled.
type GoOn = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

fn go_on(ctx: &ExecutorContext) -> GoOn {
    // One of the tasks waits and tells the UI; the others wait for that one.
    let waits = Arc::new(tokio::sync::Mutex::new(ctx.clone()));
    let control = ctx.control.clone();
    Arc::new(move || {
        let state = control.state();
        let waits = Arc::clone(&waits);
        Box::pin(async move {
            match state {
                ControlState::Running => true,
                ControlState::Cancelled => false,
                ControlState::Paused => {
                    wait_out_pause(&*waits.lock().await).await == ControlState::Running
                }
            }
        })
    })
}

struct Ask<'a> {
    plan: &'a Plan,
    /// [`moved_folders`] of it.
    moved: HashSet<&'a VPath>,
    asks: bool,
    look: Look,
    /// For [`Doubt`].
    doubtful: Mutex<HashSet<VPath>>,
}

/// What it takes to look at one folder, in a task of its own.
#[derive(Clone)]
struct Look {
    /// `None`: not known.
    mounts: Option<Arc<[MountEntry]>>,
    fs: Arc<dyn FileSystem>,
    guard: Arc<DeviceGuard>,
    go_on: GoOn,
    is_move: bool,
    /// Of the mark.
    name: Arc<str>,
    /// No list shows it.
    _in_use: Option<Arc<duet_vfs::unfinished::InUse>>,
    /// [`FileSystem::may_miss_new_names`] by device.
    may_miss: Arc<Mutex<HashMap<u64, bool>>>,
    /// [`Look::has_time`] by folder and by mount point.
    keeps_times: Arc<Mutex<HashMap<PathBuf, bool>>>,
}

impl Ask<'_> {
    /// Why not, if one of the folders `from` is `to`.
    async fn any_is(&self, from: Vec<VPath>, to: &VPath) -> Option<String> {
        let look = &self.look;
        let to_dev = look.device(to).await?;
        let to_is_local = look.fs.exchange_replace_supported(to).await;
        // Those that could be. The planner compared the numbers on one device.
        let open = look.for_each(from, |look, from| async move {
            let dev = look.device(&from).await?;
            let other = dev.is_none() || dev != to_dev;
            let known = other && to_is_local && look.fs.exchange_replace_supported(&from).await;
            (other && !known).then_some((from, dev))
        });
        let open: Vec<(VPath, Option<u64>)> = open.await?.into_iter().flatten().collect();
        let to_cloud = look.cloud(to).await;
        let clouds = look.for_each(open, |look, (from, dev)| async move {
            (look.cloud(&from).await, from, dev)
        });
        let (mut open, mut unmarked) = (Vec::new(), Vec::new());
        for (cloud, from, dev) in clouds.await? {
            if cloud.is_none() && to_cloud.is_none() {
                open.push((from, dev));
                continue;
            }
            if let (Some(Some(a)), Some(Some(b))) = (&cloud, &to_cloud)
                && let Some(names) = below(a, b)
                && self.is_or_is_moved(&from, &names)
            {
                return Some(says_one(&from, to));
            }
            unmarked.push(from);
        }
        if let Some(reason) = self.looks_like_one(unmarked, to).await {
            return Some(reason);
        }
        // (Nor is anything written where a drive was unmounted.)
        if open.is_empty() || !look.is_mounted(to).await {
            return None;
        }

        // (That took a while, perhaps longer than the job.)
        if !(look.go_on)().await {
            return None;
        }
        let mark = to.join(&look.name).ok()?;
        let made = look.make(&mark).await;
        // T-10.2.1 crash point: the mark is in the destination.
        duet_vfs::failpoint::hit("one_folder.marked", 0);
        let answers = if made.is_ok() {
            let answers = look.for_each(open, |look, (from, dev)| async move {
                let answer = look.shows_up_in(&from, dev).await;
                (from, answer.unwrap_or(Answer::Unknown))
            });
            answers.await
        } else {
            let unknown = open.into_iter().map(|(from, _)| (from, Answer::Unknown));
            Some(unknown.collect())
        };
        // (Then that it was not in the source's folder says nothing.)
        let was_removed = !remove_mark(&*look.fs, &mark).await;
        let answers = answers?;
        if let Some((from, _)) = answers.iter().find(|(_, answer)| *answer == Answer::One) {
            return Some(says_one(from, to));
        }
        if !look.is_move {
            return None;
        }
        let unknown = answers.into_iter().filter_map(|(from, answer)| {
            (was_removed || answer == Answer::Unknown).then_some(from)
        });
        self.looks_like_one(unknown.collect(), to).await
    }

    /// Whether `names` lead from `from` to itself, or into a folder that is
    /// being moved away from there.
    fn is_or_is_moved(&self, from: &VPath, names: &[&str]) -> bool {
        let mut into = (1..=names.len()).filter_map(|n| under(from, &names[..n]));
        names.is_empty() || into.any(|folder| self.moved.contains(&folder))
    }

    /// Without a mark: the files that the job would remove from one of the
    /// folders `from` are compared with what `to` has under the same names
    /// ([`Look::compare`]). In one folder each looks like itself.
    ///
    /// One that may be replaced and is alike is enough to stop: the job would
    /// replace the file by its copy and then remove that. If it was copied by
    /// a job that is over, it is alike in two folders as well. So is an empty
    /// folder that `to` has too, which would be removed for itself. Then the
    /// job goes on only if something else is not alike.
    ///
    /// More than one is looked at because a driver can remember an old state
    /// of a file; only a few, as this is done for every job.
    async fn looks_like_one(&self, from: Vec<VPath>, to: &VPath) -> Option<String> {
        if from.is_empty() || !self.look.is_move {
            return None;
        }
        self.doubtful.lock().unwrap().extend(from.iter().cloned());
        let mut samples: HashMap<VPath, Vec<Sample>> =
            from.into_iter().map(|from| (from, Vec::new())).collect();
        let replaced = |policy| match policy {
            ConflictPolicy::Overwrite => State::MayBeReplaced,
            ConflictPolicy::OverwriteIfOlder => State::ReplacedIfOlder,
            _ => State::Kept,
        };
        let default = replaced(self.plan.options.default_conflict);
        let in_folders = with_parents(self.plan.steps.iter().filter_map(|step| match step {
            Step::Remove { target, mode, .. } if *mode != RemoveMode::EmptyDir => target.parent(),
            _ => None,
        }));
        for step in &self.plan.steps {
            let Step::Remove {
                target,
                mode,
                depends_on,
            } = step
            else {
                continue;
            };
            let made_by = depends_on.map(|gate| producer_of(self.plan, gate));
            let made_by = made_by.and_then(|made_by| self.plan.steps.get(made_by as usize));
            let state = if *mode == RemoveMode::EmptyDir {
                // The files in a folder speak for it.
                if in_folders.contains(target) {
                    continue;
                }
                State::Folder
            } else {
                match made_by {
                    Some(Step::CopyFile { conflict, .. } | Step::Reflink { conflict, .. }) => {
                        match conflict {
                            Some(own) => replaced(*own),
                            // Not before somebody said so ([`Doubt`]).
                            None if self.asks => State::Kept,
                            None => default,
                        }
                    }
                    Some(Step::Link { .. } | Step::Symlink { .. }) if self.asks => State::Kept,
                    Some(Step::Link { .. }) => default,
                    // An older symlink is not replaced.
                    Some(Step::Symlink { .. }) if default != State::MayBeReplaced => State::Kept,
                    Some(step) if step.written_path().is_some() => State::MayBeReplaced,
                    _ => State::Copied,
                }
            };
            let mut folder = target.parent();
            while let Some(at) = folder {
                if let Some(of_folder) = samples.get_mut(&at)
                    && of_folder.iter().filter(|s| s.state == state).count() < SAMPLES
                    && let Some(there) = relative(target, &at).and_then(|names| under(to, &names))
                {
                    of_folder.push(Sample {
                        state,
                        source: target.clone(),
                        there,
                    });
                }
                folder = at.parent();
            }
        }
        let found = self
            .look
            .for_each(samples.into_iter().collect(), |look, (from, samples)| {
                let to = to.clone();
                async move {
                    let suspect = look.suspect(&samples, &from, &to).await;
                    suspect.map(|suspect| (from, suspect))
                }
            });
        for (from, suspect) in found.await?.into_iter().flatten() {
            if !(self.look.go_on)().await {
                return None;
            }
            if suspect.can_be_one || !self.look.is_elsewhere(&from, to).await {
                return Some(suspect.cannot_be_told());
            }
        }
        None
    }
}

/// How many files of a folder are compared, of each [`State`].
const SAMPLES: usize = 8;

/// What the job does, or did, with the file at the new name.
#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    MayBeReplaced,
    /// If it is older than the source.
    ReplacedIfOlder,
    /// Whatever is there stays, and then the source does too.
    Kept,
    /// By a job that is over.
    Copied,
    /// Not a file: a folder without any.
    Folder,
}

/// See [`Look::compare`].
#[derive(Debug, Clone, Copy, PartialEq)]
enum Compared {
    /// Or one of them is not there.
    Different,
    Alike {
        /// By no more than drivers round.
        there_is_older: bool,
    },
    /// Files that differ by nothing but the time: [`Look::same_ends`] tells.
    /// Two remotes for one storage can have two times for a file (S3, one of
    /// them with `--use-server-modtime`), and one without times shows that of
    /// the folder, of which the kernel can remember several.
    OtherTime { there_is_older: bool, size: u64 },
    /// Two empty files, whatever their times: nothing tells them apart, nor
    /// does that say anything about their folders.
    Empty,
    /// Not known to be different. One has no time that says anything, or
    /// cannot be looked at.
    Perhaps,
}

/// Two files can be one ([`Look::same_ends`]).
#[derive(Debug, Default)]
struct SameEnds {
    /// A sentence for the user if one could not be read, else empty.
    unread: String,
}

/// How far apart a drive and a server can have the time of one file: many
/// protocols count in seconds, FAT in two.
const ROUNDED: i128 = 2_000_000_000;

/// How much is read at either end of a file ([`Look::same_ends`]).
const END: u64 = 64 * 1024;

const A_DAY: i128 = 24 * 60 * 60 * 1_000_000_000;

fn nanos(time: Timestamp) -> i128 {
    i128::from(time.secs) * 1_000_000_000 + i128::from(time.nanos)
}

#[derive(Debug, Clone)]
struct Sample {
    state: State,
    source: VPath,
    /// The same name in the destination.
    there: VPath,
}

/// What [`Look::suspect`] finds.
#[derive(Debug)]
struct Suspect {
    sample: Sample,
    /// [`SameEnds::unread`]
    unread: String,
    /// Whether [`Look::is_elsewhere`] was asked already, and said no.
    can_be_one: bool,
}

impl Suspect {
    fn cannot_be_told(&self) -> String {
        let Suspect { sample, unread, .. } = self;
        let Sample {
            state,
            source,
            there,
        } = sample;
        let [source, there] = [source, there].map(plain);
        let what = if *state == State::Folder {
            "folder"
        } else {
            "file"
        };
        let then = match state {
            // Moved again, it would be there twice.
            State::Copied => format!(
                "A job before this one has copied it. If they are two files, both are there: \
                 remove {source} yourself"
            ),
            State::Folder => format!("Rename {there} first, then move again"),
            // Of hundreds that are there already the message names one.
            State::MayBeReplaced | State::ReplacedIfOlder | State::Kept => format!(
                "Rename {there} first, or choose \"Skip\", which leaves every file that is \
                 there already, then move again"
            ),
        };
        format!(
            "it cannot be told whether {source} and {there} are one {what}, seen through two \
             mounts of the same storage, so the job was stopped before its first step. \
             {unread}{then}"
        )
    }
}

/// `inner` as names below `outer`, both as [`place_on_rclone`] gives them.
fn below<'a>(outer: &str, inner: &'a str) -> Option<Vec<&'a str>> {
    let rest = inner.strip_prefix(outer)?;
    (rest.is_empty() || rest.starts_with('/') || outer.ends_with([':', '/']))
        .then(|| rest.split('/').filter(|name| !name.is_empty()).collect())
}

/// The filesystem `path`, which has no symlinks in it, is on. (Of several
/// mounted at one place the last one is seen.)
fn mount_of<'a>(mounts: &'a [MountEntry], path: &Path) -> Option<&'a MountEntry> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.mount_point))
        .max_by_key(|m| m.mount_point.components().count())
}

/// Whether rclone has mounted what is at `path`; then `remote:path` of it, if
/// the mount says so. The remote's name is taken as it is: one with options
/// (`name{hash}:`, from a connection string) or without a name (`:local:`) is
/// another one, and `--devname` can put anything there.
fn place_on_rclone(mounts: &[MountEntry], path: &Path) -> Option<Option<String>> {
    let mount = mount_of(mounts, path).filter(|m| m.fs_type == "fuse.rclone")?;
    let place = || {
        let source = mount.source.to_str()?;
        if !source.contains(':') && !source.starts_with('/') {
            return None;
        }
        let mut at = source.trim_end_matches('/').to_string();
        let within = mount.root.strip_prefix("/").ok()?;
        let below = path.strip_prefix(&mount.mount_point).ok()?;
        for name in within.components().chain(below.components()) {
            if !at.ends_with(':') {
                at.push('/');
            }
            at.push_str(name.as_os_str().to_str()?);
        }
        Some(at)
    };
    Some(place())
}

/// Filesystems on a disk or in the memory of this machine.
const ON_THIS_MACHINE: [&str; 17] = [
    "ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs", "tmpfs", "zfs", "vfat", "exfat", "ntfs3",
    "ntfs", "fuseblk", "jfs", "bcachefs", "hfsplus", "overlay",
];

/// Whether one of two paths is on a disk of this machine and the other an
/// rclone mount of something else. A remote that is a folder here has the size
/// of the disk that is on, or of the quota on a folder of it (XFS and ext4
/// projects). `size`: of the filesystem at a path.
async fn is_elsewhere<'a>(
    mounts: &[MountEntry],
    at_a: &Path,
    at_b: &Path,
    size: impl Fn(PathBuf) -> BoxFuture<'a, Option<u64>>,
) -> bool {
    let is_cloud = |at| place_on_rclone(mounts, at).is_some();
    let is_local = |m: &MountEntry| ON_THIS_MACHINE.contains(&&*m.fs_type);
    let is_here = |at| mount_of(mounts, at).is_some_and(is_local);
    let (cloud, here) = if is_cloud(at_a) && is_here(at_b) {
        (at_a, at_b)
    } else if is_cloud(at_b) && is_here(at_a) {
        (at_b, at_a)
    } else {
        return false;
    };
    // The size of a zfs changes with what is on it.
    if mounts.iter().any(|m| m.fs_type == "zfs") {
        return false;
    }
    let cloud = tokio::time::timeout(ANSWERS, size(cloud.to_path_buf()));
    let Ok(Some(cloud)) = cloud.await else {
        return false;
    };
    // rclone says 1 PiB if it does not know.
    if cloud == 0 || cloud >= 1 << 50 {
        return false;
    }
    // One that does not answer (its driver hangs, the drive was pulled out)
    // can be the one. (rclone counts in blocks of 4 KiB.)
    let is_other = async |at: &Path| {
        let found = tokio::time::timeout(ANSWERS, size(at.to_path_buf())).await;
        found.map(|size| size.map(|size| size.abs_diff(cloud) > 1 << 20))
    };
    // Of a folder bound to another place (not a btrfs subvolume, which has the
    // size of its disk) the ones above it are not seen, and one can have a
    // quota.
    let is_bound = |m: &MountEntry| m.root != Path::new("/") && m.fs_type != "btrfs";
    if mount_of(mounts, here).is_none_or(is_bound) {
        return false;
    }
    // The remote is the folder here or one that it is in.
    let of_mount = |at: &Path| {
        let root = mount_of(mounts, here).map(|m| &m.mount_point);
        root.is_some_and(|root| at.starts_with(root))
    };
    for at in here.ancestors().take_while(|at| of_mount(at)) {
        if is_other(at).await != Ok(Some(true)) {
            return false;
        }
    }
    // A disk that cannot be looked at (a container's) is not the
    // one: the file that is here can be.
    let mut disks = HashSet::new();
    for mount in mounts.iter().filter(|m| is_local(m)) {
        // (A folder of it that is bound to another place can have a quota.)
        let disk = (mount.dev_major, mount.dev_minor, &mount.root);
        if disks.contains(&disk) {
            continue;
        }
        match is_other(&mount.mount_point).await {
            Ok(Some(true)) => disks.insert(disk),
            Ok(None) => continue,
            Ok(Some(false)) | Err(_) => return false,
        };
    }
    true
}

/// How long a drive may take to say its size, and to answer at all once the
/// job is cancelled.
const ANSWERS: Duration = Duration::from_secs(2);

impl Look {
    /// `call` for each of `folders`, [`AT_ONCE`] at a time; `None` if the job
    /// was cancelled before the last one. None of the calls runs on after it.
    async fn for_each<A: Send + 'static, T: Send + 'static, F>(
        &self,
        folders: Vec<A>,
        call: impl Fn(Look, A) -> F,
    ) -> Option<Vec<T>>
    where
        F: Future<Output = T> + Send + 'static,
    {
        let done: Vec<Option<T>> = futures_util::stream::iter(folders)
            .map(|folder| {
                let go_on = Arc::clone(&self.go_on);
                let look = call(self.clone(), folder);
                on_a_thread_of_its_own(async move {
                    match go_on().await {
                        true => Some(look.await),
                        false => None,
                    }
                })
            })
            .buffered(AT_ONCE)
            .map(|done| result_of(done).flatten())
            .collect()
            .await;
        done.into_iter().collect()
    }

    /// [`again`], until the job is cancelled.
    async fn again<'a, T>(&self, call: impl Fn() -> BoxFuture<'a, Result<T>>) -> Result<T> {
        again(call, || (self.go_on)()).await
    }

    /// [`place_on_rclone`] of a folder, wherever symlinks lead. Without a
    /// mount table every folder can be on rclone.
    async fn cloud(&self, folder: &VPath) -> Option<Option<String>> {
        let at = real_path(folder).await?;
        match &self.mounts {
            Some(mounts) => place_on_rclone(mounts, &at),
            None => Some(None),
        }
    }

    /// The file that speaks for the folder `from` being `to`
    /// ([`Ask::looks_like_one`]).
    ///
    /// Reading takes much longer than looking, so only what decides is read:
    /// a file that would be replaced, and the others if nothing else has shown
    /// that there are two folders.
    ///
    /// An empty file that would be replaced is left to [`Doubt`], which keeps
    /// it: one `.gitkeep` is no reason not to move all the others.
    async fn suspect(&self, samples: &[Sample], from: &VPath, to: &VPath) -> Option<Suspect> {
        let suspect = |sample: &Sample, unread: String, are_two: Option<bool>| {
            Some(Suspect {
                sample: sample.clone(),
                unread,
                can_be_one: are_two == Some(false),
            })
        };
        let mut there_too = None;
        let mut all_alike = true;
        let mut unread = Vec::new();
        let mut are_two = None;
        for sample in samples {
            if !(self.go_on)().await {
                return None;
            }
            let Sample { source, there, .. } = sample;
            let found = if sample.state == State::Folder {
                self.compare_folders(source, there).await
            } else {
                self.compare(source, there).await
            };
            let is_newer = Compared::Alike {
                there_is_older: false,
            };
            if let Compared::OtherTime {
                there_is_older,
                size,
            } = found
            {
                let is_replaced = sample.state == State::MayBeReplaced
                    || (sample.state == State::ReplacedIfOlder && there_is_older);
                if !is_replaced {
                    unread.push((sample, size));
                    continue;
                }
                if are_two.is_none() {
                    are_two = Some(self.is_elsewhere(from, to).await);
                }
                if are_two == Some(true) {
                    return None;
                }
                if let Some(same) = self.same_ends(source, there, size).await {
                    return suspect(sample, same.unread, are_two);
                }
                all_alike = false;
                continue;
            }
            match (sample.state, found) {
                (_, Compared::Different) => all_alike = false,
                (State::MayBeReplaced | State::ReplacedIfOlder, Compared::Empty) => {}
                (State::MayBeReplaced, _) => return suspect(sample, String::new(), are_two),
                (State::ReplacedIfOlder, found) if found != is_newer => {
                    return suspect(sample, String::new(), are_two);
                }
                (State::Copied | State::Folder, _) => {
                    there_too.get_or_insert((sample, String::new()));
                }
                (State::ReplacedIfOlder | State::Kept, _) => {}
            }
        }
        // What a job before this one copied, or a folder, is not to be removed
        // if all the others are alike as well.
        let is_copied = |sample: &Sample| sample.state == State::Copied;
        if !all_alike
            || (there_too.is_none() && !unread.iter().any(|(sample, _)| is_copied(sample)))
        {
            return None;
        }
        // (Not asked so far: what would be replaced has ended the search or
        // was different.)
        if !unread.is_empty() {
            are_two = Some(self.is_elsewhere(from, to).await);
            if are_two == Some(true) {
                return None;
            }
        }
        for (sample, size) in unread {
            let same = self.same_ends(&sample.source, &sample.there, size).await?;
            if is_copied(sample) {
                there_too.get_or_insert((sample, same.unread));
            }
        }
        let (sample, unread) = there_too?;
        suspect(sample, unread, are_two)
    }

    /// Whether two files of `size` begin and end with the same bytes. `None`
    /// only if the bytes certainly differ; `Some` also if a file can't be read
    /// or the job is cancelled, which does not wait for the drive.
    ///
    /// There is no time limit: on a slow drive every file would be refused.
    async fn same_ends(&self, a: &VPath, there: &VPath, size: u64) -> Option<SameEnds> {
        let last = size.saturating_sub(END);
        for from in [0, last].into_iter().take(1 + usize::from(last > 0)) {
            let len = END.min(size - from);
            let (a, there) = tokio::join!(
                self.read_part(a, from, len),
                self.read_part(there, from, len)
            );
            match (a, there) {
                (Ok(a), Ok(there)) if a == there => {}
                (Ok(_), Ok(_)) => return None,
                (Err(unread), _) | (_, Err(unread)) => return Some(SameEnds { unread }),
            }
        }
        Some(SameEnds::default())
    }

    /// `len` bytes of a file, or [`SameEnds::unread`].
    async fn read_part(
        &self,
        path: &VPath,
        from: u64,
        len: u64,
    ) -> std::result::Result<Vec<u8>, String> {
        let shown = plain(path);
        let (fs, path) = (Arc::clone(&self.fs), path.clone());
        let mut reads = on_a_thread_of_its_own(async move {
            let read = || Box::pin(read_part(&*fs, &path, from, len)) as BoxFuture<'_, _>;
            again(read, || Box::pin(std::future::ready(true))).await
        });
        loop {
            tokio::select! {
                read = &mut reads => return match result_of(read) {
                    Some(read) => {
                        read.map_err(|e| format!("{shown} could not be read ({}). ", e.message()))
                    }
                    None => Err(String::new()),
                },
                () = tokio::time::sleep(Duration::from_millis(20)) => {
                    if !(self.go_on)().await {
                        return Err(String::new());
                    }
                }
            }
        }
    }

    /// Whether `a` and `there` can be one file, by kind, size and time.
    async fn compare(&self, a: &VPath, there: &VPath) -> Compared {
        let look = async |path: &VPath| match self.again(|| self.fs.stat(path, false)).await {
            Ok(meta) => Some(Some(meta)),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(_) => Some(None),
        };
        // (Mostly nothing is there yet.)
        let Some(meta_there) = look(there).await else {
            return Compared::Different;
        };
        let Some(meta_a) = look(a).await else {
            return Compared::Different;
        };
        let (Some(meta_a), Some(meta_there)) = (meta_a, meta_there) else {
            return Compared::Perhaps;
        };
        if (meta_a.kind, meta_a.size) != (meta_there.kind, meta_there.size) {
            return Compared::Different;
        }
        if meta_a.kind == EntryKind::File && meta_a.size == 0 {
            return Compared::Empty;
        }
        if !self.has_time(a, meta_a.modified).await
            || !self.has_time(there, meta_there.modified).await
        {
            return Compared::Perhaps;
        }
        let [a, there] = [meta_a.modified, meta_there.modified].map(|time| time.map_or(0, nanos));
        let there_is_older = there < a;
        if (a - there).abs() <= ROUNDED {
            return Compared::Alike { there_is_older };
        }
        match meta_a.kind {
            EntryKind::File => Compared::OtherTime {
                there_is_older,
                size: meta_a.size,
            },
            EntryKind::Symlink if meta_a.symlink_target != meta_there.symlink_target => {
                Compared::Different
            }
            _ => Compared::Perhaps,
        }
    }

    /// Whether `time` is one of the file `path` itself, not the one its folder
    /// has at the moment, which every write there changes: rclone's
    /// `--no-modtime` shows that. Some remotes give the present time.
    async fn has_time(&self, path: &VPath, time: Option<Timestamp>) -> bool {
        if !time.is_some_and(|time| time.secs > 0) {
            return false;
        }
        let Some(folder) = path.parent() else {
            return true;
        };
        let Some(at) = real_path(&folder).await else {
            return true;
        };
        let mount = match self.mounts.as_deref() {
            Some(mounts) if place_on_rclone(mounts, &at).is_none() => return true,
            Some(mounts) => mount_of(mounts, &at).map(|m| m.mount_point.clone()),
            None => None,
        };
        // What one folder shows goes for its mount; that it does not, only
        // for the folder.
        let known = |at: &PathBuf| self.keeps_times.lock().unwrap().get(at).copied();
        if mount.as_ref().and_then(known) == Some(true) {
            return true;
        }
        if let Some(keeps) = known(&at) {
            return keeps;
        }
        let keeps = self.has_files_of_two_times(&folder).await;
        let mut keeps_times = self.keeps_times.lock().unwrap();
        keeps_times.insert(at, keeps);
        if let Some(mount) = mount.filter(|_| keeps) {
            keeps_times.insert(mount, true);
        }
        keeps
    }

    /// Two files in `folder` that were changed at different times, both more
    /// than a day ago. If it is the folder's time that they show, or the
    /// present one, that cannot be: until something is written there it is
    /// one, and then it is new. No clock has to be right for this, only not
    /// wrong by a day, and it does not matter when the job, or one before it,
    /// began to write.
    async fn has_files_of_two_times(&self, folder: &VPath) -> bool {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let Ok(now) = now.map(|now| now.as_nanos() as i128) else {
            return false;
        };
        let with_times = ListOpts {
            fields: ListFields::MODIFIED,
            ..ListOpts::default()
        };
        let mut first = None;
        let mut chunks = self.fs.read_dir(folder, with_times);
        while let Some(Ok(chunk)) = chunks.next().await {
            let files = chunk.iter().filter(|entry| entry.metadata.kind.is_file());
            let times = files.filter_map(|entry| entry.metadata.modified.map(nanos));
            for time in times.filter(|time| *time > 0 && now - time > A_DAY) {
                if time != *first.get_or_insert(time) {
                    return true;
                }
            }
        }
        false
    }

    /// The same for two folders without files: one folder has the same names
    /// in it as itself. (Those of files that were moved already are only in
    /// the other of two.)
    async fn compare_folders(&self, a: &VPath, there: &VPath) -> Compared {
        match (self.names_in(a).await, self.names_in(there).await) {
            (Ok(a), Ok(there)) if a != there => Compared::Different,
            (Err(e), _) | (_, Err(e)) if e.kind() == ErrorKind::NotFound => Compared::Different,
            _ => Compared::Perhaps,
        }
    }

    async fn names_in(&self, folder: &VPath) -> Result<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        let mut chunks = self.fs.read_dir(folder, ListOpts::default());
        while let Some(chunk) = chunks.next().await {
            names.extend(chunk?.into_iter().map(|entry| entry.name.to_string()));
        }
        Ok(names)
    }

    /// [`is_elsewhere`] for two folders.
    async fn is_elsewhere(&self, a: &VPath, b: &VPath) -> bool {
        let (Some(at_a), Some(at_b)) = (real_path(a).await, real_path(b).await) else {
            return false;
        };
        let Some(mounts) = &self.mounts else {
            return false;
        };
        is_elsewhere(mounts, &at_a, &at_b, |at| {
            let fs = Arc::clone(&self.fs);
            let size = on_a_thread_of_its_own(async move {
                let at = VPath::local(UnixPathBuf::new(at.to_str()?).ok()?);
                Some(fs.volume_stats(&at).await.ok()?.total_bytes)
            });
            Box::pin(async { size.await.ok().flatten() })
        })
        .await
    }

    /// `None`: there is no such folder. `Some(None)`: not known.
    async fn device(&self, folder: &VPath) -> Option<Option<u64>> {
        match self.again(|| self.fs.device_of(folder)).await {
            Ok(id) => Some(id.dev),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(_) => Some(None),
        }
    }

    /// Whether `folder` is still on its drive; if not, the job is stopped.
    async fn is_mounted(&self, folder: &VPath) -> bool {
        let folder = [folder];
        let check = || {
            let now = Freshness::Now;
            Box::pin(self.guard.check_paths(&*self.fs, &folder, now)) as BoxFuture<'_, _>
        };
        let _ = self.again(check).await;
        self.guard.halted().is_none()
    }

    async fn make(&self, mark: &VPath) -> Result<()> {
        let mode = Some(Mode::new(0o700));
        self.again(|| self.fs.create_dir(mark, mode)).await?;
        let inner = mark.join(INNER).expect("a plain name");
        self.again(|| self.fs.create_dir(&inner, mode)).await
    }

    /// Whether the mark is in `from` as well (module docs).
    async fn shows_up_in(&self, from: &VPath, dev: Option<u64>) -> Result<Answer> {
        let mark = from.join(&self.name).expect("a plain name");
        let inner = mark.join(INNER).expect("a plain name");
        let mut answer = Answer::Two;
        if self.exists(&inner).await? {
            answer = Answer::One;
        } else if self.is_move
            && self.may_miss(from, dev).await
            && self.is_mounted(from).await
            && (self.go_on)().await
        {
            let mode = Some(Mode::new(0o700));
            let made = self.again(|| self.fs.create_dir(&mark, mode)).await;
            // T-10.2.1 crash point: the mark is in the source's folder too.
            duet_vfs::failpoint::hit("one_folder.marked_source", 0);
            let shown = self.exists(&inner).await;
            answer = match (&shown, &made) {
                (Ok(true), _) => Answer::One,
                (Ok(false), Ok(())) => Answer::Two,
                // (Also if nothing can be made there: perhaps it can in the
                // folders below.)
                _ => Answer::Unknown,
            };
            // The answer to a call that worked can get lost, and then the next
            // one finds it there. (Nobody else has the name. If it is the one
            // in the destination, that is not empty and stays.)
            let is_there = made.as_ref().map_or_else(
                |e| may_pass(e.kind()) || e.kind() == ErrorKind::Conflict,
                |()| true,
            );
            if is_there && answer != Answer::One {
                remove_empty(&*self.fs, &mark).await;
            }
        }
        if answer == Answer::One {
            // Through this mount too, or its driver may go on listing it.
            remove_mark(&*self.fs, &mark).await;
        }
        Ok(answer)
    }

    async fn may_miss(&self, folder: &VPath, dev: Option<u64>) -> bool {
        let known = |dev| self.may_miss.lock().unwrap().get(&dev).copied();
        if let Some(may_miss) = dev.and_then(known) {
            return may_miss;
        }
        let may_miss = self.fs.may_miss_new_names(folder).await;
        if let Some(dev) = dev {
            self.may_miss.lock().unwrap().insert(dev, may_miss);
        }
        may_miss
    }

    async fn exists(&self, path: &VPath) -> Result<bool> {
        match self.again(|| self.fs.entry_identity(path)).await {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Fails if the file ends before.
async fn read_part(fs: &dyn FileSystem, path: &VPath, from: u64, len: u64) -> Result<Vec<u8>> {
    let io = |e| Box::new(VfsError::from_io(e));
    let mut file = fs.open_read(path).await?;
    file.seek(SeekFrom::Start(from)).await.map_err(io)?;
    let mut bytes = vec![0; len as usize];
    file.read_exact(&mut bytes).await.map_err(io)?;
    Ok(bytes)
}

/// Where `folder` is, without symlinks.
pub(super) async fn real_path(folder: &VPath) -> Option<PathBuf> {
    let path = local_path(folder).ok()?;
    let real = {
        let path = path.clone();
        tokio::task::spawn_blocking(move || std::fs::canonicalize(path)).await
    };
    Some(real.ok().and_then(|real| real.ok()).unwrap_or(path))
}

/// As the panels show it.
fn plain(path: &VPath) -> String {
    local_path(path).map_or_else(|_| path.to_string(), |path| path.display().to_string())
}

fn says_one(from: &VPath, to: &VPath) -> String {
    let [from, to] = [from, to].map(plain);
    format!(
        "{to} is the same folder as {from}, seen through another mount of the same storage; the \
         job would have put the files onto or into themselves, so it was stopped before its \
         first step"
    )
}

/// `path` below `folder`, by component.
fn relative<'a>(path: &'a VPath, folder: &VPath) -> Option<Vec<&'a str>> {
    is_within(path, folder).then(|| {
        let depth = folder.inner().components().count();
        path.inner().components().skip(depth).collect()
    })
}

fn under(folder: &VPath, names: &[&str]) -> Option<VPath> {
    names
        .iter()
        .try_fold(folder.clone(), |at, name| at.join(name).ok())
}

fn moved_folders(plan: &Plan) -> HashSet<&VPath> {
    let folder = |step| match step {
        &Step::Remove {
            ref target,
            mode: RemoveMode::EmptyDir,
            ..
        } => Some(target),
        _ => None,
    };
    plan.steps.iter().filter_map(folder).collect()
}

/// The folders being moved in which `to` may be, by name: below one of
/// `from`, the end of `to`'s own path.
fn moved_folders_around(moved: &HashSet<&VPath>, from: &[VPath], to: &VPath) -> Vec<VPath> {
    if moved.is_empty() {
        return Vec::new();
    }
    let names: Vec<&str> = to.inner().components().collect();
    from.iter()
        .flat_map(|from| (0..names.len()).filter_map(|n| under(from, &names[n..])))
        .filter(|folder| moved.contains(folder))
        .collect()
}

/// `paths` and all the folders they are in.
fn with_parents(paths: impl Iterator<Item = VPath>) -> HashSet<VPath> {
    let mut found = HashSet::new();
    for path in paths {
        let mut at = Some(path);
        while let Some(path) = at.filter(|path| !found.contains(path)) {
            at = path.parent();
            found.insert(path);
        }
    }
    found
}

/// What `step` reads or removes.
fn taken_from(step: &Step) -> Option<&VPath> {
    match step {
        Step::CopyFile { source, .. }
        | Step::Reflink { source, .. }
        | Step::Rename { source, .. }
        | Step::Link { source, .. }
        | Step::Verify { source, .. } => Some(source),
        Step::Remove { target, .. } => Some(target),
        _ => None,
    }
}

/// The folders below one of `from` that the job takes something from where
/// something else is mounted, there or at the same names below `to`. With
/// each such folder below `to`, which comes first.
///
/// Thousands of steps from thousands of folders are gone over once each.
fn mounted_below(
    plan: &Plan,
    from: &[VPath],
    to: &VPath,
    mounts: &[MountEntry],
) -> Vec<(VPath, Vec<VPath>)> {
    let points: HashSet<VPath> = mounts
        .iter()
        .filter_map(|m| UnixPathBuf::new(m.mount_point.to_str()?).ok())
        .map(VPath::local)
        .collect();
    let folders: HashSet<&VPath> = from.iter().collect();
    // Each as (below `to`, below a source folder).
    let mut found: Vec<(VPath, VPath)> = Vec::new();
    let mut in_to: Vec<Vec<&str>> = Vec::new();
    for point in &points {
        if let Some(names) = relative(point, to).filter(|names| !names.is_empty()) {
            in_to.push(names);
        }
        let mut above = point.parent();
        while let Some(at) = above {
            if folders.contains(&at)
                && let Some(there) = relative(point, &at).and_then(|names| under(to, &names))
            {
                found.push((there, point.clone()));
            }
            above = at.parent();
        }
    }
    if found.is_empty() && in_to.is_empty() {
        return Vec::new();
    }
    let taken = with_parents(plan.steps.iter().filter_map(taken_from).cloned());
    for names in &in_to {
        let there = under(to, names).expect("a path that is there");
        let here = from.iter().filter_map(|from| under(from, names));
        found.extend(here.map(|here| (there.clone(), here)));
    }
    let mut pairs: BTreeMap<String, (VPath, Vec<VPath>)> = BTreeMap::new();
    let mut seen = HashSet::new();
    for (there, here) in found {
        if taken.contains(&here) && seen.insert((there.clone(), here.clone())) {
            let pair = pairs.entry(there.to_string());
            pair.or_insert((there, Vec::new())).1.push(here);
        }
    }
    pairs.into_values().collect()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use duet_platform::mounts::mountinfo::parse_mountinfo;
    use duet_vfs::LocalFs;

    use super::*;
    use crate::plan::PlanOptions;

    fn at(path: &str) -> VPath {
        VPath::local(UnixPathBuf::new(path).unwrap())
    }

    /// Where nothing is mounted by rclone.
    fn look_at(fs: Arc<dyn FileSystem>) -> Look {
        Look {
            mounts: Some(Arc::default()),
            fs,
            guard: Arc::new(DeviceGuard::new(&[])),
            go_on: Arc::new(|| Box::pin(async { true })),
            is_move: true,
            name: "".into(),
            _in_use: None,
            may_miss: Arc::default(),
            keeps_times: Arc::default(),
        }
    }

    fn plan_of(dirs: &[&str]) -> Plan {
        let steps = dirs.iter().map(|dir| Step::Remove {
            target: at(dir),
            mode: RemoveMode::EmptyDir,
            depends_on: None,
        });
        Plan::new(steps.collect(), PlanOptions::default())
    }

    /// `/all` shows the whole server, and its `docs` is also mounted in the
    /// destination.
    #[test]
    fn a_mount_point_the_job_works_in_is_a_pair_of_its_own() {
        let mounts = parse_mountinfo(
            b"1 0 0:1 / / rw - ext4 /dev/x rw\n\
              2 1 0:2 / /all rw - fuse.sshfs u@h:/ rw\n\
              3 1 0:3 / /home/u/docs rw - fuse.sshfs u@h:/docs rw\n\
              4 1 0:4 / /home/u/other rw - fuse.sshfs u@h:/other rw\n",
        );
        let (from, to) = ([at("/all")], at("/home/u"));
        let plan = plan_of(&["/all/docs", "/all/docs/x"]);
        assert_eq!(
            mounted_below(&plan, &from, &to, &mounts),
            [(at("/home/u/docs"), vec![at("/all/docs")])]
        );
        let elsewhere = plan_of(&["/all/pictures"]);
        assert_eq!(mounted_below(&elsewhere, &from, &to, &mounts), []);
        // The other way round.
        let plan = plan_of(&["/home/u/docs"]);
        assert_eq!(
            mounted_below(&plan, &[at("/home/u")], &at("/all"), &mounts),
            [(at("/all/docs"), vec![at("/home/u/docs")])]
        );
    }

    /// Gone over once each: folders times steps would take minutes.
    #[test]
    fn a_mount_point_below_the_destination_costs_little() {
        let mounts = parse_mountinfo(
            b"1 0 0:1 / / rw - ext4 /dev/x rw\n\
              2 1 0:2 / /home/u/cloud rw - fuse.rclone r: rw\n",
        );
        let names: Vec<String> = (0..20_000)
            .map(|n| format!("/server/{}/{n}", n % 5000))
            .chain(["/server/7/cloud/f".to_string()])
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let plan = plan_of(&names);
        let from: Vec<VPath> = (0..5000).map(|n| at(&format!("/server/{n}"))).collect();
        let since = std::time::Instant::now();
        assert_eq!(
            mounted_below(&plan, &from, &at("/home/u"), &mounts),
            [(at("/home/u/cloud"), vec![at("/server/7/cloud")])]
        );
        let took = since.elapsed();
        assert!(took < Duration::from_secs(5), "{took:?}");
    }

    /// The remote is 15 GiB big; the disks here are of other sizes, or not.
    #[tokio::test]
    async fn a_remote_of_the_size_of_no_disk_is_elsewhere() {
        const REMOTE: u64 = 15 << 30;
        const HANGS: u64 = 1;
        const HOME: &str = "2 1 0:2 / /disk rw - ext4 /dev/x rw\n";
        const CLOUD: &str = "3 1 0:3 / /cloud rw - fuse.rclone r: rw\n";
        let ask = async |more: &str, [a, b]: [&str; 2], remote: Option<u64>, disk: Option<u64>| {
            let mounts = parse_mountinfo(format!("{HOME}{CLOUD}{more}").as_bytes());
            let asked = Mutex::new(Vec::new());
            let found = is_elsewhere(&mounts, Path::new(a), Path::new(b), |at| {
                asked.lock().unwrap().push(at.clone());
                Box::pin(async move {
                    match at.to_str().unwrap() {
                        at if at.starts_with("/cloud") => match remote {
                            Some(HANGS) => std::future::pending().await,
                            _ => remote,
                        },
                        "/disk/quota" | "/disk/quota/in" => Some(REMOTE),
                        at if at.starts_with("/disk") => Some(500 << 30),
                        "/dead" => std::future::pending().await,
                        _ => disk,
                    }
                })
            });
            (found.await, asked.into_inner().unwrap().len())
        };
        let usb = "4 1 0:4 / /usb rw - fuseblk /dev/y rw\n";
        let (to, back) = (["/disk/d", "/cloud/d"], ["/cloud/d", "/disk/d"]);
        for sides in [to, back] {
            assert!(ask("", sides, Some(REMOTE), None).await.0);
            assert!(
                ask(usb, sides, Some(REMOTE), Some(REMOTE + (2 << 20)))
                    .await
                    .0
            );
            assert!(!ask(usb, sides, Some(REMOTE), Some(REMOTE + 4096)).await.0);
            // A container's, which cannot be looked at.
            assert!(ask(usb, sides, Some(REMOTE), None).await.0);
            for unknown in [None, Some(0), Some(1 << 50)] {
                assert!(!ask("", sides, unknown, None).await.0, "{unknown:?}");
            }
            // (Not even a disk is asked after it.)
            assert_eq!(ask("", sides, Some(HANGS), None).await, (false, 1));
            let dead = "4 1 0:4 / /dead rw - fuseblk /dev/y rw\n";
            assert!(!ask(dead, sides, Some(REMOTE), None).await.0);
            // The remote is a folder with a quota, or below one.
            for quota in ["/disk/quota", "/disk/quota/in", "/disk/quota/in/x"] {
                let sides = sides.map(|side| if side == "/disk/d" { quota } else { side });
                assert!(!ask("", sides, Some(REMOTE), None).await.0, "{quota}");
            }
            // So can one be that is not seen above a folder bound to /at.
            // (A subvolume has the size of its disk.)
            for (fs, root, elsewhere) in [
                ("ext4", "/quota/x", false),
                ("xfs", "/x", false),
                ("btrfs", "/@home", true),
                ("ext4", "/", true),
            ] {
                let at = format!("4 1 0:4 {root} /at rw - {fs} /dev/y rw\n");
                let sides = sides.map(|side| if side == "/disk/d" { "/at/d" } else { side });
                let found = ask(&at, sides, Some(REMOTE), Some(500 << 30)).await;
                assert_eq!(found.0, elsewhere, "{fs} {root}");
            }
            // Nothing is asked for that cannot help.
            let zfs = "4 1 0:4 / /pool rw - zfs pool rw\n";
            assert_eq!(ask(zfs, sides, Some(REMOTE), None).await, (false, 0));
        }
        let server = "4 1 0:4 / /server rw - fuse.sshfs u@h: rw\n";
        for sides in [
            ["/cloud/a", "/cloud/b"],
            ["/disk", "/disk"],
            ["/cloud", "/server"],
        ] {
            assert_eq!(ask(server, sides, Some(REMOTE), None).await, (false, 0));
        }
    }

    #[test]
    fn rclone_mounts_are_compared_by_remote_and_path() {
        let mounts = parse_mountinfo(
            b"1 0 0:1 / / rw - ext4 /dev/x rw\n\
              2 1 0:2 / /drive rw - fuse.rclone r: rw\n\
              3 1 0:3 / /sub rw - fuse.rclone r:bucket/sub rw\n\
              4 1 0:3 /x /bound rw - fuse.rclone r:bucket/sub rw\n\
              5 1 0:5 / /other rw - fuse.rclone s: rw\n\
              6 1 0:6 / /option rw - fuse.rclone r{b6816}: rw\n\
              7 1 0:7 / /local rw - fuse.rclone :local:/srv/ rw\n\
              8 1 0:8 / /path rw - fuse.rclone /srv rw\n\
              9 1 0:9 / /named rw - fuse.rclone cloud rw\n\
              10 1 0:10 / /sshfs rw - fuse.sshfs u@h:/ rw\n",
        );
        let at = |path: &str| place_on_rclone(&mounts, Path::new(path));
        let place = |place: &str| Some(Some(place.to_string()));
        assert_eq!(at("/drive"), place("r:"));
        assert_eq!(at("/drive/bucket/sub"), place("r:bucket/sub"));
        assert_eq!(at("/sub"), place("r:bucket/sub"));
        assert_eq!(at("/bound/y"), place("r:bucket/sub/x/y"));
        assert_eq!(at("/other/bucket/sub"), place("s:bucket/sub"));
        assert_eq!(at("/option/bucket"), place("r{b6816}:bucket"));
        assert_eq!(at("/local/x"), place(":local:/srv/x"));
        assert_eq!(at("/path/x"), place("/srv/x"));
        assert_eq!(at("/named/x"), Some(None));
        assert_eq!(at("/sshfs/x"), None);
        assert_eq!(at("/home"), None);
        assert_eq!(below("r:", "r:"), Some(vec![]));
        assert_eq!(below("r:", "r:a/b"), Some(vec!["a", "b"]));
        assert_eq!(below("r:a", "r:a/b"), Some(vec!["b"]));
        assert_eq!(below("r:a", "r:ab"), None);
        assert_eq!(below("r:a/b", "r:a"), None);
        assert_eq!(below("r:", "r{b6816}:"), None);
    }

    /// Without a mount table every folder can be on rclone.
    #[tokio::test]
    async fn a_time_counts_only_where_files_have_their_own() {
        const DAY: i64 = 24 * 60 * 60;
        for (ages, own) in [
            (&[400 * DAY, 300 * DAY][..], true),
            (&[0, 400 * DAY, 300 * DAY], true),
            // The folder's, before or after something was written.
            (&[400 * DAY, 400 * DAY], false),
            (&[400 * DAY, 0], false),
            (&[400 * DAY, 60, 0], false),
            // By a clock that is in another time zone.
            (&[400 * DAY, DAY / 2, 0], false),
            (&[400 * DAY], false),
            (&[400 * DAY, -300 * DAY], false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let now = std::time::SystemTime::now();
            for (n, age) in ages.iter().enumerate() {
                let file = std::fs::File::create(dir.path().join(format!("f{n}"))).unwrap();
                let past = Duration::from_secs(age.unsigned_abs());
                let time = if *age < 0 { now + past } else { now - past };
                file.set_modified(time).unwrap();
            }
            // Nor does that of another kind of entry say anything.
            std::fs::create_dir(dir.path().join("folder")).unwrap();
            let look = Look {
                mounts: None,
                fs: Arc::new(LocalFs),
                guard: Arc::new(DeviceGuard::new(&[])),
                go_on: Arc::new(|| Box::pin(async { true })),
                is_move: true,
                name: "".into(),
                _in_use: None,
                may_miss: Arc::default(),
                keeps_times: Arc::default(),
            };
            let file = at(dir.path().join("f0").to_str().unwrap());
            let time = LocalFs.stat(&file, false).await.unwrap().modified;
            // (Asked again it is remembered.)
            for _ in 0..2 {
                assert_eq!(look.has_time(&file, time).await, own, "{ages:?}");
            }
            assert!(!look.has_time(&file, None).await);
        }
    }

    /// What decides without a mark, on two folders and every state a file can
    /// have in them.
    #[tokio::test]
    async fn what_the_job_removes_tells_one_folder_from_two() {
        use State::{Copied, Folder, Kept, MayBeReplaced, ReplacedIfOlder};
        let dir = tempfile::tempdir().unwrap();
        let file_at = |name: &str, text: &str, ms: i64| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let ms = (1_000_000_000_000 + ms) as u64;
            let time = std::time::UNIX_EPOCH + Duration::from_millis(ms);
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
            at(path.to_str().unwrap())
        };
        let look = look_at(Arc::new(LocalFs));
        let file = |name: &str, text: &str| file_at(name, text, 700);
        let folder = |name: &str| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            at(path.to_str().unwrap())
        };
        let (one, same) = (file("one", "text"), file("same", "text"));
        // What a server that counts in seconds makes of it, and FAT.
        let (down, up) = (file_at("down", "text", 0), file_at("up", "text", 2000));
        let (older, newer) = (file_at("old", "text", -9000), file_at("new", "text", 9000));
        // Of two files.
        let (older_too, newer_too) = (file_at("o2", "TEXT", -9000), file_at("n2", "TEXT", 9000));
        let (empty, empty_too) = (folder("empty"), folder("empty_too"));
        let (full, no_folder) = (folder("full/x").parent().unwrap(), at("/duet-none"));
        let (other, none) = (
            file("other", "longer"),
            at(dir.path().join("none").to_str().unwrap()),
        );
        for (samples, is_one) in [
            (vec![], false),
            (vec![(MayBeReplaced, &same)], true),
            (vec![(MayBeReplaced, &none)], false),
            (vec![(MayBeReplaced, &other)], false),
            // One of them remembered as it was before.
            (vec![(MayBeReplaced, &other), (MayBeReplaced, &same)], true),
            // Nothing is removed for a file that stays.
            (vec![(Kept, &same)], false),
            // Only removals left.
            (vec![(Copied, &same), (Copied, &same)], true),
            (vec![(Copied, &same), (Copied, &other)], false),
            (vec![(Copied, &same), (MayBeReplaced, &none)], false),
            (vec![(Copied, &same), (Kept, &none)], false),
            // Rounded.
            (vec![(MayBeReplaced, &down)], true),
            (vec![(MayBeReplaced, &up)], true),
            // Only the time is another one: what is in them tells.
            (vec![(MayBeReplaced, &older)], true),
            (vec![(MayBeReplaced, &newer)], true),
            (vec![(MayBeReplaced, &older_too)], false),
            (vec![(MayBeReplaced, &newer_too)], false),
            (
                vec![(MayBeReplaced, &newer_too), (MayBeReplaced, &newer)],
                true,
            ),
            (vec![(Copied, &newer), (Copied, &older)], true),
            (vec![(Copied, &newer), (Copied, &older_too)], false),
            (vec![(Copied, &same), (Copied, &older_too)], false),
            (vec![(Copied, &older), (Kept, &newer)], true),
            (vec![(Copied, &older), (Kept, &newer_too)], false),
            (vec![(Kept, &newer), (Kept, &older)], false),
            (vec![(Copied, &down)], true),
            // Only an older one is replaced.
            (vec![(ReplacedIfOlder, &down)], true),
            (vec![(ReplacedIfOlder, &same)], false),
            (vec![(ReplacedIfOlder, &up)], false),
            (
                vec![(ReplacedIfOlder, &same), (ReplacedIfOlder, &down)],
                true,
            ),
            (vec![(ReplacedIfOlder, &newer)], false),
            (vec![(ReplacedIfOlder, &older)], true),
            (vec![(ReplacedIfOlder, &older_too)], false),
            // There is no file to tell.
            (vec![(Folder, &empty_too)], true),
            (vec![(Folder, &empty_too), (Kept, &same)], true),
            (vec![(Folder, &empty_too), (Kept, &none)], false),
            (vec![(Folder, &empty_too), (Kept, &newer)], true),
            (vec![(Folder, &empty_too), (Kept, &newer_too)], false),
            (vec![(Folder, &empty_too), (Folder, &full)], false),
            (vec![(Folder, &full)], false),
            (vec![(Folder, &no_folder)], false),
        ] {
            let context = format!("{samples:?}");
            let samples: Vec<Sample> = samples
                .into_iter()
                .map(|(state, there)| Sample {
                    state,
                    source: if state == Folder { &empty } else { &one }.clone(),
                    there: there.clone(),
                })
                .collect();
            let found = look.suspect(&samples, &empty, &empty_too).await;
            assert_eq!(found.is_some(), is_one, "{context}");
            // Moved again under another name, it would be there twice.
            if let Some(found) = found {
                let told = found.cannot_be_told();
                assert!(!told.contains("file://"), "{told}");
                let state = found.sample.state;
                let copied = state == Copied;
                assert_eq!(told.contains("yourself"), copied, "{told}");
                assert_eq!(told.contains("move again"), !copied, "{told}");
                let is_file = !copied && state != Folder;
                assert_eq!(told.contains("\"Skip\""), is_file, "{told}");
                // That is refused as well where the times are not certain.
                assert!(!told.contains("if older"), "{told}");
            }
        }
    }

    /// Empty files that may be replaced are kept one by one later. Those that a
    /// job before copied are not looked at again.
    #[tokio::test]
    async fn empty_files_say_nothing_about_their_folders() {
        use State::{Copied, Folder, Kept, MayBeReplaced, ReplacedIfOlder};
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str, age: u64| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let time = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000 - age);
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
            at(path.to_str().unwrap())
        };
        let empty = (file("a", "", 0), file("b", "", 0));
        let other_time = (file("c", "", 0), file("d", "", 9000));
        let (same, other) = (
            (file("e", "text", 0), file("f", "text", 0)),
            (file("g", "text", 0), file("h", "longer", 0)),
        );
        let look = look_at(Arc::new(LocalFs));
        let folder = at(dir.path().to_str().unwrap());
        for empty in [&empty, &other_time] {
            for (samples, stops) in [
                (vec![(MayBeReplaced, empty)], false),
                (vec![(ReplacedIfOlder, empty)], false),
                (vec![(MayBeReplaced, empty), (MayBeReplaced, &same)], true),
                (vec![(MayBeReplaced, empty), (Copied, &same)], true),
                (vec![(MayBeReplaced, empty), (Copied, &other)], false),
                (vec![(Copied, empty)], true),
                (vec![(Copied, empty), (Kept, &same)], true),
                (vec![(Copied, empty), (Kept, &other)], false),
                (vec![(Kept, empty)], false),
                (vec![(Kept, empty), (Copied, &same)], true),
            ] {
                let context = format!("{samples:?}");
                let samples: Vec<Sample> = samples
                    .into_iter()
                    .map(|(state, (source, there))| {
                        assert!(state != Folder);
                        let (source, there) = (source.clone(), there.clone());
                        Sample {
                            state,
                            source,
                            there,
                        }
                    })
                    .collect();
                let found = look.suspect(&samples, &folder, &folder).await;
                assert_eq!(found.is_some(), stops, "{context}");
            }
        }
    }

    /// `LocalFs`, with an account of 15 GiB at `cloud`, that counts readings.
    struct Sized {
        cloud: PathBuf,
        here: u64,
        opened: Mutex<usize>,
        /// The numbers the next looks find, if any are left.
        numbers: Mutex<VecDeque<u64>>,
    }

    #[async_trait::async_trait]
    impl FileSystem for Sized {
        async fn entry_identity(&self, p: &VPath) -> Result<duet_vfs::EntryIdentity> {
            let mut entry = LocalFs.entry_identity(p).await?;
            entry.ino = self.numbers.lock().unwrap().pop_front().or(entry.ino);
            Ok(entry)
        }
        fn scheme(&self) -> &'static str {
            LocalFs.scheme()
        }
        fn caps(&self) -> duet_types::Caps {
            LocalFs.caps()
        }
        fn caps_for(&self, p: &VPath) -> duet_types::Caps {
            LocalFs.caps_for(p)
        }
        fn read_dir(
            &self,
            p: &VPath,
            opts: ListOpts,
        ) -> futures_util::stream::BoxStream<'_, Result<Vec<duet_vfs::DirEntry>>> {
            LocalFs.read_dir(p, opts)
        }
        async fn stat(&self, p: &VPath, follow: bool) -> Result<duet_types::Metadata> {
            LocalFs.stat(p, follow).await
        }
        async fn volume_stats(&self, p: &VPath) -> Result<duet_vfs::VolumeStats> {
            let in_cloud = local_path(p).unwrap().starts_with(&self.cloud);
            Ok(duet_vfs::VolumeStats {
                total_bytes: if in_cloud { 15 << 30 } else { self.here },
                available_bytes: 0,
                free_inodes: None,
            })
        }
        async fn open_read(&self, p: &VPath) -> Result<Box<dyn duet_vfs::AsyncReadSeek>> {
            *self.opened.lock().unwrap() += 1;
            LocalFs.open_read(p).await
        }
        async fn open_write(
            &self,
            _: &VPath,
            _: duet_vfs::WriteOpts,
        ) -> Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
            unreachable!()
        }
        async fn create_dir(&self, _: &VPath, _: Option<Mode>) -> Result<()> {
            unreachable!()
        }
        async fn remove(&self, _: &VPath, _: RemoveKind) -> Result<()> {
            unreachable!()
        }
        async fn rename(&self, _: &VPath, _: &VPath, _: duet_vfs::RenameFlags) -> Result<()> {
            unreachable!()
        }
        async fn link(&self, _: &VPath, _: &VPath) -> Result<()> {
            unreachable!()
        }
        async fn symlink(&self, _: &str, _: &VPath) -> Result<()> {
            unreachable!()
        }
        async fn set_meta(&self, _: &VPath, _: &duet_types::MetaPatch) -> Result<()> {
            unreachable!()
        }
        fn watch(
            &self,
            _: &VPath,
        ) -> Result<futures_util::stream::BoxStream<'_, duet_vfs::ChangeEvent>> {
            unreachable!()
        }
        async fn server_side_copy(
            &self,
            _: &VPath,
            _: &VPath,
            _: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> Result<duet_vfs::CopyOutcome> {
            unreachable!()
        }
        async fn sync(&self, _: &VPath) -> Result<()> {
            unreachable!()
        }
    }

    /// One FAT drive bound to two places, whose folder gets another number
    /// between two looks at it.
    #[tokio::test]
    async fn a_folder_that_gets_another_number_is_not_taken_for_two() {
        let dir = tempfile::tempdir().unwrap();
        let here = at(dir.path().to_str().unwrap());
        for (numbers, answer) in [
            (vec![7, 7], Answer::One),
            (vec![7, 8, 7], Answer::Two),
            // Loaded again after the first look: then 8 is both.
            (vec![7, 8, 8, 8], Answer::One),
            (vec![7, 8, 9, 10, 9], Answer::Two),
            ((1..100).collect(), Answer::Unknown),
        ] {
            let fs = Sized {
                cloud: PathBuf::new(),
                here: 0,
                opened: Mutex::default(),
                numbers: Mutex::new(numbers.clone().into()),
            };
            assert_eq!(same_number(&fs, &here, &here).await, answer, "{numbers:?}");
        }
        let missing = here.join("missing").unwrap();
        for (a, b) in [(&here, &missing), (&missing, &here)] {
            assert_eq!(same_number(&LocalFs, a, b).await, Answer::Two);
        }
    }

    /// A folder here and an account of another size, with the same files of
    /// other times: they are two, and no file is read to find that out.
    #[tokio::test]
    async fn nothing_is_read_where_the_sizes_of_the_drives_tell() {
        const DAY: u64 = 24 * 60 * 60;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (folder, age) in [("here", 0), ("cloud", 90)] {
            std::fs::create_dir(root.join(folder)).unwrap();
            for n in 0..2 {
                let path = root.join(folder).join(format!("f{n}"));
                std::fs::write(&path, "text").unwrap();
                let secs = 1_000_000_000 - (age + n) * DAY;
                let file = std::fs::File::options().write(true).open(&path).unwrap();
                let time = std::time::UNIX_EPOCH + Duration::from_secs(secs);
                file.set_modified(time).unwrap();
            }
        }
        let mounts = format!(
            "1 0 0:1 / / rw - ext4 /dev/x rw\n\
             2 1 0:2 / {} rw - fuse.rclone r: rw\n",
            root.join("cloud").display()
        );
        let mounts: Arc<[MountEntry]> = parse_mountinfo(mounts.as_bytes()).into();
        for (gib, are_two) in [(500, true), (15, false)] {
            for sides in [["here", "cloud"], ["cloud", "here"]] {
                let fs = Arc::new(Sized {
                    cloud: root.join("cloud"),
                    here: gib << 30,
                    opened: Mutex::default(),
                    numbers: Mutex::default(),
                });
                let opened = || std::mem::take(&mut *fs.opened.lock().unwrap());
                let mut look = look_at(Arc::clone(&fs) as Arc<_>);
                look.mounts = Some(Arc::clone(&mounts));
                let [from, to] = sides.map(|side| at(root.join(side).to_str().unwrap()));
                let file = |n: &str| (from.join(n).unwrap(), to.join(n).unwrap());
                for state in [State::MayBeReplaced, State::Copied] {
                    let samples = ["f0", "f1"].map(|n| {
                        let (source, there) = file(n);
                        Sample {
                            state,
                            source,
                            there,
                        }
                    });
                    let found = look.suspect(&samples, &from, &to).await;
                    let context = format!("{gib} GiB, {sides:?}, {state:?}");
                    assert_eq!(found.is_none(), are_two, "{context}");
                    assert_eq!(opened() == 0, are_two, "{context}");
                }
                let doubt = Doubt {
                    look,
                    from: HashSet::from([from.clone()]),
                    elsewhere: Mutex::default(),
                };
                let (source, there) = file("f0");
                let found = doubt.about(&source, &there).await;
                assert_eq!(found.is_none(), are_two, "{gib} GiB, {sides:?}");
                assert_eq!(opened() == 0, are_two, "{gib} GiB, {sides:?}");
            }
        }
    }

    /// The first and the last 64 KiB are, of files of every length.
    #[tokio::test]
    async fn files_are_compared_at_both_ends() {
        let dir = tempfile::tempdir().unwrap();
        let look = look_at(Arc::new(LocalFs));
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            at(path.to_str().unwrap())
        };
        let end = END as usize;
        for size in [0, 1, end - 1, end, end + 1, 2 * end, 2 * end + 1, 5 * end] {
            let one = file("one", &vec![7; size]);
            let same = file("same", &vec![7; size]);
            let found = look.same_ends(&one, &same, size as u64).await;
            assert_eq!(found.unwrap().unread, "", "{size}");
            for at in [0, end - 1, end, size / 2, size.saturating_sub(end), size] {
                let at = at.min(size.saturating_sub(1));
                let mut bytes = vec![7; size];
                let Some(byte) = bytes.get_mut(at) else {
                    continue;
                };
                *byte = 8;
                let other = file("other", &bytes);
                let is_read = at < end || at >= size.saturating_sub(end);
                let found = look.same_ends(&one, &other, size as u64).await;
                assert_eq!(found.is_some(), !is_read, "{size} {at}");
            }
            // One that cannot be read, or not as far as it says.
            let none = at("/duet-none");
            let found = look.same_ends(&one, &none, size as u64).await.unwrap();
            assert!(
                found.unread.starts_with("/duet-none could not be read ("),
                "{found:?}"
            );
            let (longer, other) = (size as u64 + 1, file("other", &vec![8; size]));
            assert!(look.same_ends(&one, &other, longer).await.is_some() || size >= end);
        }
    }

    /// Every folder can be in the cloud then: no mark is made in it.
    #[tokio::test]
    async fn without_a_mount_table_no_mark_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let folder = at(dir.path().to_str().unwrap());
        let mut look = Look {
            mounts: mounts().await,
            fs: Arc::new(LocalFs),
            guard: Arc::new(DeviceGuard::new(&[])),
            go_on: Arc::new(|| Box::pin(async { true })),
            is_move: true,
            name: "".into(),
            _in_use: None,
            may_miss: Arc::default(),
            keeps_times: Arc::default(),
        };
        assert_eq!(look.cloud(&folder).await, None);
        look.mounts = None;
        assert_eq!(look.cloud(&folder).await, Some(None));
    }

    /// Two folders with the same file: it only matters if the job could
    /// replace the one and then remove the other.
    #[tokio::test]
    async fn a_job_that_replaces_nothing_is_not_stopped() {
        use ConflictPolicy::{AutoRename, Overwrite, Skip};
        let dir = tempfile::tempdir().unwrap();
        let [a, b] = ["a", "b"].map(|name| {
            let folder = dir.path().join(name);
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("f"), "text").unwrap();
            let file = std::fs::File::options()
                .write(true)
                .open(folder.join("f"))
                .unwrap();
            let time = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
            file.set_modified(time).unwrap();
            at(folder.to_str().unwrap())
        });
        for (own, default, asks, stops) in [
            (None, Overwrite, false, true),
            (None, Skip, false, false),
            (None, AutoRename, false, false),
            // Whatever the answer will be: then it is looked at again.
            (None, Overwrite, true, false),
            (Some(Skip), Overwrite, true, false),
            (Some(Overwrite), Skip, false, true),
        ] {
            let (source, dest) = (a.join("f").unwrap(), b.join("f").unwrap());
            let copy = Step::CopyFile {
                source: source.clone(),
                dest,
                size: 0,
                conflict: own,
            };
            let remove = Step::Remove {
                target: source,
                mode: RemoveMode::File,
                depends_on: Some(0),
            };
            let options = PlanOptions {
                default_conflict: default,
                ..PlanOptions::default()
            };
            let ask = Ask {
                plan: &Plan::new(vec![copy, remove], options),
                moved: HashSet::new(),
                asks,
                doubtful: Mutex::default(),
                look: look_at(Arc::new(LocalFs)),
            };
            let reason = ask.looks_like_one(vec![a.clone()], &b).await;
            assert_eq!(reason.is_some(), stops, "{own:?} {default:?} {asks}");
        }
    }

    #[test]
    fn a_mark_is_known_by_its_job() {
        assert!(is_mark_of(".duet-partial-7-123-duet-one-folder", JobId(7)));
        assert!(!is_mark_of(
            ".duet-partial-77-123-duet-one-folder",
            JobId(7)
        ));
        assert!(!is_mark_of(".duet-partial-7-123-0-file", JobId(7)));
    }
}
