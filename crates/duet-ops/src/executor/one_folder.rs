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
//! An rclone mount of a bucket has no empty folders. For rclone, the remote
//! that the mount table names is compared too, and where two remotes have two
//! names the first file that is to be copied decides, as where no mark can be
//! made.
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
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duet_platform::mounts::mountinfo::{MountEntry, read_mountinfo};
use duet_types::{ErrorKind, Result, UnixPathBuf, VPath};
use duet_vfs::local::local_path;
use duet_vfs::{FileSystem, Mode, RemoveKind};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;

use crate::anchor::{AnchorRole, DeviceGuard, Freshness};
use crate::job::JobId;
use crate::plan::{Plan, is_within};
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
pub(super) async fn find(
    fs: &Arc<dyn FileSystem>,
    plan: &Plan,
    guard: &Arc<DeviceGuard>,
    is_move: bool,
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
    let mounts = read_mountinfo(Path::new("/proc/self/mountinfo")).unwrap_or_default();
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
        mounts: &mounts,
        look: Look {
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
    mounts: &'a [MountEntry],
    look: Look,
}

/// What it takes to look at one folder, in a task of its own.
#[derive(Clone)]
struct Look {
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
        if look.is_move
            && let Some((from, _)) = open.iter().find(|(from, _)| self.one_remote(from, to))
        {
            return Some(says_one(from, to));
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
        for (from, answer) in answers {
            // One bucket can have two names in rclone's configuration, and the
            // mark does not show up in a bucket (module docs).
            let no_proof = self.on_rclone(&from).is_some() && self.on_rclone(to).is_some();
            if (answer == Answer::Unknown || no_proof)
                && let Some(reason) = self.looks_like_one(&from, to).await
            {
                return Some(reason);
            }
        }
        None
    }

    /// Where the mark says nothing (a destination in which only the folders
    /// below can be written to, say): in one folder every file is there twice
    /// and looks the same, so the first one that is to be copied decides.
    async fn looks_like_one(&self, from: &VPath, to: &VPath) -> Option<String> {
        let (source, dest) = self.plan.steps.iter().find_map(|step| match step {
            Step::CopyFile { source, dest, .. } | Step::Reflink { source, dest, .. }
                if is_within(source, from) && is_within(dest, to) =>
            {
                Some((source, dest))
            }
            _ => None,
        })?;
        let look = async |path: &VPath| match again(|| self.look.fs.stat(path, false)).await {
            Ok(meta) => Some(Some((meta.kind, meta.size, meta.modified))),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(_) => Some(None),
        };
        let (a, b) = (look(source).await?, look(dest).await?);
        (a.is_none() || b.is_none() || a == b).then(|| {
            format!(
                "it cannot be told whether {source} and {dest} are one file, seen through two \
                 mounts of the same storage, so the job was stopped before its first step. \
                 Remove or rename one of the two first"
            )
        })
    }

    /// Whether both are the same folder of the same rclone remote.
    fn one_remote(&self, from: &VPath, to: &VPath) -> bool {
        let at = self.on_rclone(from);
        at.is_some() && at == self.on_rclone(to)
    }

    /// `remote:path` of what is at `path`, if rclone has mounted it.
    fn on_rclone(&self, path: &VPath) -> Option<String> {
        let path = local_path(path).ok()?;
        let mount = self
            .mounts
            .iter()
            .filter(|m| path.starts_with(&m.mount_point))
            .max_by_key(|m| m.mount_point.components().count())
            .filter(|m| m.fs_type == "fuse.rclone")?;
        let mut at = mount.source.to_str()?.trim_end_matches('/').to_string();
        for name in path.strip_prefix(&mount.mount_point).ok()?.components() {
            if !at.ends_with(':') {
                at.push('/');
            }
            at.push_str(name.as_os_str().to_str()?);
        }
        Some(at)
    }
}

impl Look {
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

/// The folders being moved in which `to` may be, by name: below one of
/// `from`, the end of `to`'s own path.
fn moved_folders_around(plan: &Plan, from: &[VPath], to: &VPath) -> Vec<VPath> {
    let moved: HashSet<&VPath> = plan
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::Remove {
                target,
                mode: RemoveMode::EmptyDir,
                ..
            } => Some(target),
            _ => None,
        })
        .collect();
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
              4 1 0:4 / /other rw - fuse.rclone s: rw\n\
              5 1 0:5 / /same rw - fuse.encfs encfs rw\n\
              6 1 0:6 / /same2 rw - fuse.encfs encfs rw\n",
        );
        let plan = plan_of(&[]);
        let ask = Ask {
            plan: &plan,
            mounts: &mounts,
            look: Look {
                fs: Arc::new(LocalFs),
                guard: Arc::new(DeviceGuard::new(&[])),
                is_move: true,
                name: "".into(),
                may_miss: Arc::default(),
            },
        };
        let one = |a: &str, b: &str| ask.one_remote(&at(a), &at(b));
        assert!(one("/drive/bucket/sub", "/sub"));
        assert!(one("/sub/x", "/drive/bucket/sub/x"));
        assert!(!one("/drive/bucket", "/sub"));
        assert!(!one("/drive/bucket/sub", "/other/bucket/sub"));
        // Other drivers name nothing of the kind.
        assert!(!one("/same/x", "/same2/x"));
        assert!(!one("/home", "/home"));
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
