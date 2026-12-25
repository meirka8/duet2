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
//! ([`Ask::looks_like_one`]). The driver knows that from its listing.
//!
//! Folders below a pair that is two folders are two folders as well, unless
//! something is mounted there: such mount points are pairs of their own. And
//! a moved folder that the destination is in shows the mark like any other.
//!
//! Nothing is asked where both filesystems are local ones the kernel itself
//! keeps ([`FileSystem::exchange_replace_supported`]): there another device
//! number is another drive.
//!
//! What is left: `documentation/known_issues.md`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duet_platform::mounts::mountinfo::{MountEntry, read_mountinfo};
use duet_types::{ErrorKind, Result, UnixPathBuf, VPath};
use duet_vfs::local::local_path;
use duet_vfs::{FileSystem, Mode, RemoveKind};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;

use crate::anchor::{AnchorRole, DeviceGuard, Freshness};
use crate::conflict::ConflictPolicy;
use crate::job::JobId;
use crate::plan::{Plan, is_within};
use crate::recovery::producer_of;
use crate::step::{RemoveMode, Step};

/// How many source folders are asked at a time: a flat list can have
/// thousands, on a slow connection. (Each holds a worker of the runtime.)
const AT_ONCE: usize = 4;
const MARK: &str = "-duet-one-folder";
const INNER: &str = "in";

/// Whether `name` is a mark of `job` (one that was killed leaves it).
pub(crate) fn is_mark_of(name: &str, job: JobId) -> bool {
    name.starts_with(&format!(".duet-partial-{}-", job.0)) && name.ends_with(MARK)
}

/// Removes a mark. Only ever empty folders: nothing else is lost by it.
pub(crate) async fn remove_mark(fs: &dyn FileSystem, mark: &VPath) {
    if let Ok(inner) = mark.join(INNER) {
        let _ = again(|| fs.remove(&inner, RemoveKind::EmptyDir)).await;
    }
    let _ = again(|| fs.remove(mark, RemoveKind::EmptyDir)).await;
}

/// Up to five times, if it fails for no reason that will stay: neither may a
/// dropped connection hide that two folders are one, nor a mark stay behind.
async fn again<'a, T>(call: impl Fn() -> BoxFuture<'a, Result<T>>) -> Result<T> {
    let mut wait = Duration::from_millis(20);
    loop {
        match call().await {
            Err(e)
                if matches!(e.kind(), ErrorKind::Retryable | ErrorKind::Fatal)
                    && wait < Duration::from_millis(320) =>
            {
                tokio::time::sleep(wait).await;
                wait *= 2;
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

/// Why the job must not run, if it takes from a folder it writes into.
/// `asks`: somebody answers its conflicts.
pub(super) async fn find(
    fs: &Arc<dyn FileSystem>,
    plan: &Plan,
    guard: &Arc<DeviceGuard>,
    is_move: bool,
    asks: bool,
    job: JobId,
) -> Option<String> {
    let of = |role| plan.anchors.iter().filter(move |a| a.role == role);
    let mut to = of(AnchorRole::Destination).map(|a| a.path.clone());
    let (to, None) = (to.next()?, to.next()) else {
        return None;
    };
    let from: Vec<VPath> = of(AnchorRole::Source).map(|a| a.path.clone()).collect();
    if from.is_empty() || plan.steps.is_empty() {
        return None;
    }
    let mounts: Arc<[MountEntry]> = read_mountinfo(Path::new("/proc/self/mountinfo"))
        .unwrap_or_default()
        .into();
    let below = mounted_below(plan, &from, &to, &mounts);
    let from = from
        .iter()
        .cloned()
        .chain(moved_folders_around(plan, &from, &to))
        .collect();

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!(".duet-partial-{}-{nanos}{MARK}", job.0);
    let ask = Ask {
        plan,
        asks,
        look: Look {
            mounts,
            fs: Arc::clone(fs),
            guard: Arc::clone(guard),
            is_move,
            name: name.into(),
            may_miss: Arc::default(),
        },
    };
    if let Some(reason) = ask.any_is(from, &to).await {
        return Some(reason);
    }
    for (from, to) in below {
        // One filesystem bound to two places: its numbers do tell.
        let bound = match (fs.entry_identity(&from).await, fs.entry_identity(&to).await) {
            (Ok(a), Ok(b)) => a.ino.is_some() && (a.dev, a.ino) == (b.dev, b.ino),
            // (Not there, or not to be asked: `any_is` tells the two apart.)
            _ => false,
        };
        if bound {
            return Some(says_one(&from, &to));
        }
        if let Some(reason) = ask.any_is(vec![from], &to).await {
            return Some(reason);
        }
    }
    None
}

struct Ask<'a> {
    plan: &'a Plan,
    asks: bool,
    look: Look,
}

/// What it takes to look at one folder, in a task of its own.
#[derive(Clone)]
struct Look {
    mounts: Arc<[MountEntry]>,
    fs: Arc<dyn FileSystem>,
    guard: Arc<DeviceGuard>,
    is_move: bool,
    /// Of the mark.
    name: Arc<str>,
    /// [`FileSystem::may_miss_new_names`] by device.
    may_miss: Arc<Mutex<HashMap<u64, bool>>>,
}

/// `call` for each of `folders`, [`AT_ONCE`] at a time.
async fn for_each<A, T: Send + 'static, F: Future<Output = T> + Send + 'static>(
    folders: Vec<A>,
    call: impl Fn(A) -> F,
) -> Vec<T> {
    futures_util::stream::iter(folders)
        .map(|folder| tokio::spawn(call(folder)))
        .buffered(AT_ONCE)
        .map(|done| done.expect("a look at a folder does not panic"))
        .collect()
        .await
}

impl Ask<'_> {
    /// Why not, if one of the folders `from` is `to`.
    async fn any_is(&self, from: Vec<VPath>, to: &VPath) -> Option<String> {
        let look = &self.look;
        let to_dev = look.device(to).await?;
        let to_is_local = look.fs.exchange_replace_supported(to).await;
        // Those that could be. The planner compared the numbers on one device.
        let open = for_each(from, |from| {
            let look = look.clone();
            async move {
                let dev = look.device(&from).await?;
                let other = dev.is_none() || dev != to_dev;
                let known = other && to_is_local && look.fs.exchange_replace_supported(&from).await;
                (other && !known).then_some((from, dev))
            }
        });
        let open: Vec<(VPath, Option<u64>)> = open.await.into_iter().flatten().collect();
        let to_cloud = look.cloud(to).await;
        let clouds = for_each(open, |(from, dev)| {
            let look = look.clone();
            async move { (look.cloud(&from).await, from, dev) }
        });
        let (mut open, mut unmarked) = (Vec::new(), Vec::new());
        for (cloud, from, dev) in clouds.await {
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

        let mark = to.join(&look.name).ok()?;
        let made = look.make(&mark).await;
        // T-10.2.1 crash point: the mark is in the destination.
        duet_vfs::failpoint::hit("one_folder.marked", 0);
        let answers = if made.is_ok() {
            for_each(open, |(from, dev)| {
                let look = look.clone();
                async move {
                    let answer = look.shows_up_in(&from, dev).await;
                    (from, answer.unwrap_or(Answer::Unknown))
                }
            })
            .await
        } else {
            open.into_iter()
                .map(|(from, _)| (from, Answer::Unknown))
                .collect()
        };
        remove_mark(&*look.fs, &mark).await;
        if let Some((from, _)) = answers.iter().find(|(_, answer)| *answer == Answer::One) {
            return Some(says_one(from, to));
        }
        if !look.is_move {
            return None;
        }
        let unknown = answers
            .into_iter()
            .filter_map(|(from, answer)| (answer == Answer::Unknown).then_some(from));
        self.looks_like_one(unknown.collect(), to).await
    }

    /// Whether `names` lead from `from` to itself, or into a folder that is
    /// being moved away from there.
    fn is_or_is_moved(&self, from: &VPath, names: &[&str]) -> bool {
        let moved = moved_folders(self.plan);
        let mut into = (1..=names.len()).filter_map(|n| under(from, &names[..n]));
        names.is_empty() || into.any(|folder| moved.contains(&folder))
    }

    /// Without a mark: the files that the job would remove from one of the
    /// folders `from` are compared with what `to` has under the same names, by
    /// kind, size and time. In one folder each looks like itself.
    ///
    /// One that may be replaced and is alike is enough to stop: the job would
    /// replace the file by its copy and then remove that. If it was copied by
    /// a job that is over, it is alike in two folders as well. Then the job
    /// goes on only if another file is not alike.
    ///
    /// More than one is looked at because a driver can remember an old state
    /// of a file; only a few, as this is done for every job.
    async fn looks_like_one(&self, from: Vec<VPath>, to: &VPath) -> Option<String> {
        if from.is_empty() || !self.look.is_move {
            return None;
        }
        let mut samples: HashMap<VPath, Vec<Sample>> =
            from.into_iter().map(|from| (from, Vec::new())).collect();
        let may_replace = |own: Option<ConflictPolicy>| match own {
            Some(policy) => policy == ConflictPolicy::Overwrite,
            None => self.asks || self.plan.options.default_conflict == ConflictPolicy::Overwrite,
        };
        for step in &self.plan.steps {
            let Step::Remove {
                target,
                mode,
                depends_on,
            } = step
            else {
                continue;
            };
            if *mode == RemoveMode::EmptyDir {
                continue;
            }
            let made_by = depends_on.map(|gate| producer_of(self.plan, gate));
            let state = match made_by.and_then(|made_by| self.plan.steps.get(made_by as usize)) {
                Some(Step::CopyFile { conflict, .. } | Step::Reflink { conflict, .. })
                    if !may_replace(*conflict) =>
                {
                    State::Kept
                }
                Some(Step::Link { .. } | Step::Symlink { .. }) if !may_replace(None) => State::Kept,
                Some(step) if step.written_path().is_some() => State::MayBeReplaced,
                _ => State::Copied,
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
        let found = for_each(samples.into_iter().collect(), |(from, samples)| {
            let look = self.look.clone();
            async move { look.suspect(&samples).await.map(|sample| (from, sample)) }
        });
        for (from, Sample { source, there, .. }) in found.await.into_iter().flatten() {
            if !self.look.is_elsewhere(&from, to).await {
                return Some(format!(
                    "it cannot be told whether {source} and {there} are one file, seen through \
                     two mounts of the same storage, so the job was stopped before its first \
                     step. Rename {there} first, then move again"
                ));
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
    /// Whatever is there stays, and then the source does too.
    Kept,
    /// By a job that is over.
    Copied,
}

#[derive(Debug, Clone)]
struct Sample {
    state: State,
    source: VPath,
    /// The same name in the destination.
    there: VPath,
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

impl Look {
    /// [`place_on_rclone`] of a folder, wherever symlinks lead.
    async fn cloud(&self, folder: &VPath) -> Option<Option<String>> {
        place_on_rclone(&self.mounts, &real_path(folder).await?)
    }

    /// The file that speaks for one folder ([`Ask::looks_like_one`]).
    async fn suspect(&self, samples: &[Sample]) -> Option<Sample> {
        let mut copied = None;
        let mut all_alike = true;
        for sample in samples {
            if !self.is_alike(&sample.source, &sample.there).await {
                all_alike = false;
            } else if sample.state == State::MayBeReplaced {
                return Some(sample.clone());
            } else if sample.state == State::Copied {
                copied.get_or_insert(sample);
            }
        }
        copied.filter(|_| all_alike).cloned()
    }

    /// Both are there and look the same, as far as they can be looked at.
    async fn is_alike(&self, a: &VPath, b: &VPath) -> bool {
        let look = async |path: &VPath| match again(|| self.fs.stat(path, false)).await {
            Ok(meta) => Some(Some((meta.kind, meta.size, meta.modified))),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(_) => Some(None),
        };
        // (Mostly nothing is there yet.)
        let Some(b) = look(b).await else {
            return false;
        };
        let Some(a) = look(a).await else {
            return false;
        };
        a.is_none() || b.is_none() || a == b
    }

    /// Whether one of the two is on a disk of this machine and the other an
    /// rclone mount of something else. A remote that is a folder here has the
    /// size of the disk that is on.
    async fn is_elsewhere(&self, a: &VPath, b: &VPath) -> bool {
        let (Some(at_a), Some(at_b)) = (real_path(a).await, real_path(b).await) else {
            return false;
        };
        let is_cloud = |at| place_on_rclone(&self.mounts, at).is_some();
        let is_here =
            |at| mount_of(&self.mounts, at).is_some_and(|m| ON_THIS_MACHINE.contains(&&*m.fs_type));
        let cloud = if is_cloud(&at_a) && is_here(&at_b) {
            a
        } else if is_cloud(&at_b) && is_here(&at_a) {
            b
        } else {
            return false;
        };
        let size = async |of: &VPath| Some(self.fs.volume_stats(of).await.ok()?.total_bytes);
        let Some(cloud) = size(cloud).await else {
            return false;
        };
        // rclone says 1 PiB if it does not know.
        if cloud == 0 || cloud >= 1 << 50 {
            return false;
        }
        // By device. A disk that cannot be looked at (a container's) is not
        // the one: the file that is here can be.
        let mut disks: HashMap<_, Option<u64>> = HashMap::new();
        for mount in &*self.mounts {
            if !ON_THIS_MACHINE.contains(&&*mount.fs_type) {
                continue;
            }
            let disk = disks.entry((mount.dev_major, mount.dev_minor)).or_default();
            if disk.is_none()
                && let Some(point) = mount.mount_point.to_str()
                && let Ok(point) = UnixPathBuf::new(point)
            {
                *disk = size(&VPath::local(point)).await;
            }
            if mount.fs_type == "zfs" {
                // Changes with what is on it.
                return false;
            }
        }
        // (rclone counts in blocks of 4 KiB.)
        let mut disks = disks.into_values().flatten().peekable();
        disks.peek().is_some() && disks.all(|disk| disk.abs_diff(cloud) > 1 << 20)
    }

    /// `None`: there is no such folder. `Some(None)`: not known.
    async fn device(&self, folder: &VPath) -> Option<Option<u64>> {
        match again(|| self.fs.device_of(folder)).await {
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
        let _ = again(check).await;
        self.guard.halted().is_none()
    }

    async fn make(&self, mark: &VPath) -> Result<()> {
        let mode = Some(Mode::new(0o700));
        again(|| self.fs.create_dir(mark, mode)).await?;
        let inner = mark.join(INNER).expect("a plain name");
        again(|| self.fs.create_dir(&inner, mode)).await
    }

    /// Whether the mark is in `from` as well (module docs).
    async fn shows_up_in(&self, from: &VPath, dev: Option<u64>) -> Result<Answer> {
        let mark = from.join(&self.name).expect("a plain name");
        let inner = mark.join(INNER).expect("a plain name");
        let mut answer = Answer::Two;
        if self.exists(&inner).await? {
            answer = Answer::One;
        } else if self.is_move && self.may_miss(from, dev).await && self.is_mounted(from).await {
            let mode = Some(Mode::new(0o700));
            let made = again(|| self.fs.create_dir(&mark, mode)).await;
            // T-10.2.1 crash point: the mark is in the source's folder too.
            duet_vfs::failpoint::hit("one_folder.marked_source", 0);
            let shown = self.exists(&inner).await;
            answer = match (&shown, &made) {
                (Ok(true), _) => Answer::One,
                // Where nothing can be made, nothing can be removed.
                (Ok(false), Err(e)) if e.kind() == ErrorKind::Permission => Answer::Two,
                (Ok(false), Ok(())) => Answer::Two,
                _ => Answer::Unknown,
            };
            if made.is_ok() && answer != Answer::One {
                let _ = again(|| self.fs.remove(&mark, RemoveKind::EmptyDir)).await;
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
        match again(|| self.fs.entry_identity(path)).await {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Where `folder` is, without symlinks.
async fn real_path(folder: &VPath) -> Option<PathBuf> {
    let path = local_path(folder).ok()?;
    let real = {
        let path = path.clone();
        tokio::task::spawn_blocking(move || std::fs::canonicalize(path)).await
    };
    Some(real.ok().and_then(|real| real.ok()).unwrap_or(path))
}

fn says_one(from: &VPath, to: &VPath) -> String {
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
fn moved_folders_around(plan: &Plan, from: &[VPath], to: &VPath) -> Vec<VPath> {
    let moved = moved_folders(plan);
    if moved.is_empty() {
        return Vec::new();
    }
    let names: Vec<&str> = to.inner().components().collect();
    from.iter()
        .flat_map(|from| (0..names.len()).filter_map(|n| under(from, &names[n..])))
        .filter(|folder| moved.contains(folder))
        .collect()
}

/// The folders the job works in on both sides where, on one of them,
/// something else is mounted.
fn mounted_below(
    plan: &Plan,
    from: &[VPath],
    to: &VPath,
    mounts: &[MountEntry],
) -> Vec<(VPath, VPath)> {
    let points: Vec<VPath> = mounts
        .iter()
        .filter_map(|m| UnixPathBuf::new(m.mount_point.to_str()?).ok())
        .map(VPath::local)
        .collect();
    let mut pairs = Vec::new();
    for from in from {
        for point in &points {
            let Some(names) = relative(point, from).or_else(|| relative(point, to)) else {
                continue;
            };
            let (Some(a), Some(b)) = (under(from, &names), under(to, &names)) else {
                continue;
            };
            let works_there = |step: &Step| {
                step.written_path().is_some_and(|p| is_within(p, &b))
                    || matches!(step, Step::Remove { target, .. } if is_within(target, &a))
            };
            if !names.is_empty()
                && !pairs.contains(&(a.clone(), b.clone()))
                && plan.steps.iter().any(works_there)
            {
                pairs.push((a, b));
            }
        }
    }
    pairs
}

#[cfg(test)]
mod tests {
    use duet_platform::mounts::mountinfo::parse_mountinfo;
    use duet_vfs::LocalFs;

    use super::*;
    use crate::plan::PlanOptions;

    fn at(path: &str) -> VPath {
        VPath::local(UnixPathBuf::new(path).unwrap())
    }

    fn plan_of(dirs: &[&str]) -> Plan {
        let steps = dirs.iter().map(|dir| Step::CreateDir {
            dest: at(dir),
            mode: None,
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
        let plan = plan_of(&["/home/u/docs", "/home/u/docs/x"]);
        assert_eq!(
            mounted_below(&plan, &from, &to, &mounts),
            [(at("/all/docs"), at("/home/u/docs"))]
        );
        let elsewhere = plan_of(&["/home/u/pictures"]);
        assert_eq!(mounted_below(&elsewhere, &from, &to, &mounts), []);
        // The other way round.
        let plan = plan_of(&["/all/docs"]);
        assert_eq!(
            mounted_below(&plan, &[at("/home/u")], &at("/all"), &mounts),
            [(at("/home/u/docs"), at("/all/docs"))]
        );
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

    /// What decides without a mark, on two folders and every state a file can
    /// have in them.
    #[tokio::test]
    async fn what_the_job_removes_tells_one_folder_from_two() {
        use State::{Copied, Kept, MayBeReplaced};
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let time = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
            at(path.to_str().unwrap())
        };
        let look = Look {
            mounts: Arc::default(),
            fs: Arc::new(LocalFs),
            guard: Arc::new(DeviceGuard::new(&[])),
            is_move: true,
            name: "".into(),
            may_miss: Arc::default(),
        };
        let (one, same) = (file("one", "text"), file("same", "text"));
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
        ] {
            let context = format!("{samples:?}");
            let samples: Vec<Sample> = samples
                .into_iter()
                .map(|(state, there)| Sample {
                    state,
                    source: one.clone(),
                    there: there.clone(),
                })
                .collect();
            assert_eq!(look.suspect(&samples).await.is_some(), is_one, "{context}");
        }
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
            let file = std::fs::File::create(folder.join("f")).unwrap();
            let time = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
            file.set_modified(time).unwrap();
            at(folder.to_str().unwrap())
        });
        for (own, default, asks, stops) in [
            (None, Overwrite, false, true),
            (None, Skip, false, false),
            (None, AutoRename, false, false),
            (None, Skip, true, true),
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
                asks,
                look: Look {
                    mounts: Arc::default(),
                    fs: Arc::new(LocalFs),
                    guard: Arc::new(DeviceGuard::new(&[])),
                    is_move: true,
                    name: "".into(),
                    may_miss: Arc::default(),
                },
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
