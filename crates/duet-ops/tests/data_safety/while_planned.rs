// SPDX-License-Identifier: MIT
//! The destination is another folder, or its drive gone, by the time a job is
//! planned. At whatever call that happens, the plan is refused or holds on to the
//! folder that was meant, and then the job's guard refuses what is there instead.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use duet_ops::{
    CancelToken, JobKind, Plan, PlanOptions, PlannerError, ShownFolder, Target, plan_copy,
    plan_move,
};
use duet_types::{MetaPatch, Metadata, Result as VfsResult, VPath};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DeviceIdentity, DirEntry,
    EntryIdentity, FileSystem, ListOpts, LocalFs, Mode, RemoveKind, RenameFlags, VolumeStats,
    WriteOpts,
};
use futures_util::stream::BoxStream;

use crate::destinations::shown;
use crate::enospc::in_namespace;
use crate::harness::{JOB, World, block_on, run_job, vp, write_file};

/// `LocalFs`, except that `act` is done before the call number `at`.
struct ActsAt<'a> {
    at: usize,
    act: &'a (dyn Fn() + Send + Sync),
    calls: AtomicUsize,
}

impl ActsAt<'_> {
    fn call(&self) {
        if self.calls.fetch_add(1, Ordering::SeqCst) == self.at {
            (self.act)();
        }
    }
}

#[async_trait]
impl FileSystem for ActsAt<'_> {
    fn scheme(&self) -> &'static str {
        LocalFs.scheme()
    }
    fn caps(&self) -> duet_types::Caps {
        LocalFs.caps()
    }
    fn caps_for(&self, p: &VPath) -> duet_types::Caps {
        LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, o: ListOpts) -> BoxStream<'_, VfsResult<Vec<DirEntry>>> {
        self.call();
        LocalFs.read_dir(p, o)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        self.call();
        LocalFs.stat(p, follow).await
    }
    async fn device_of(&self, p: &VPath) -> VfsResult<DeviceIdentity> {
        self.call();
        LocalFs.device_of(p).await
    }
    async fn entry_identity(&self, p: &VPath) -> VfsResult<EntryIdentity> {
        self.call();
        LocalFs.entry_identity(p).await
    }
    async fn numbers_are_lent(&self, p: &VPath) -> bool {
        self.call();
        LocalFs.numbers_are_lent(p).await
    }
    async fn is_in_memory(&self, p: &VPath) -> bool {
        self.call();
        LocalFs.is_in_memory(p).await
    }
    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        self.call();
        LocalFs.exchange_replace_supported(p).await
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        self.call();
        LocalFs.volume_stats(p).await
    }
    async fn mount_inside(&self, folders: &[VPath]) -> VfsResult<Option<(usize, String)>> {
        self.call();
        LocalFs.mount_inside(folders).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        LocalFs.open_read(p).await
    }
    // Planning writes nothing.
    async fn open_write(&self, _: &VPath, _: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        unreachable!()
    }
    async fn create_dir(&self, _: &VPath, _: Option<Mode>) -> VfsResult<()> {
        unreachable!()
    }
    async fn remove(&self, _: &VPath, _: RemoveKind) -> VfsResult<()> {
        unreachable!()
    }
    async fn rename(&self, _: &VPath, _: &VPath, _: RenameFlags) -> VfsResult<()> {
        unreachable!()
    }
    async fn link(&self, _: &VPath, _: &VPath) -> VfsResult<()> {
        unreachable!()
    }
    async fn symlink(&self, _: &str, _: &VPath) -> VfsResult<()> {
        unreachable!()
    }
    async fn set_meta(&self, _: &VPath, _: &MetaPatch) -> VfsResult<()> {
        unreachable!()
    }
    fn watch(&self, _: &VPath) -> VfsResult<BoxStream<'_, ChangeEvent>> {
        unreachable!()
    }
    async fn server_side_copy(
        &self,
        _: &VPath,
        _: &VPath,
        _: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> VfsResult<CopyOutcome> {
        unreachable!()
    }
    async fn sync(&self, _: &VPath) -> VfsResult<()> {
        unreachable!()
    }
}

/// Plans `from` into `to`, below `folder`, which is `which` until `act` is done
/// at call `at`. `None`: it was over before that.
pub fn planned(
    at: usize,
    act: &(dyn Fn() + Send + Sync),
    kind: JobKind,
    from: &Path,
    (folder, which): (&Path, ShownFolder),
    to: &Path,
) -> Option<Result<Plan, PlannerError>> {
    let calls = AtomicUsize::new(0);
    let fs = ActsAt { at, act, calls };
    let plan = plan_into(&fs, kind, from, (folder, which), to);
    (fs.calls.into_inner() > at).then_some(plan)
}

/// Plans `from` into `to`, below `folder`, which is to be `which`.
pub fn plan_into(
    fs: &dyn FileSystem,
    kind: JobKind,
    from: &Path,
    (folder, which): (&Path, ShownFolder),
    to: &Path,
) -> Result<Plan, PlannerError> {
    let (folder, path) = (vp(folder), vp(to));
    let target = Target::typed(&path, "/").starting_from(&folder, Some(which));
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let sources = [vp(from)];
    block_on(async {
        match kind {
            JobKind::Move => plan_move(fs, &sources, target, options, &cancel).await,
            _ => plan_copy(fs, &sources, target, options, &cancel).await,
        }
    })
}

/// `make` prepares a drive or folder and gives the folder and what `act` does to
/// it: from then on something else is at its path.
fn at_every_call(
    dir: &Path,
    to: &str,
    make: impl Fn(&Path) -> PathBuf,
    act: impl Fn(&Path) + Send + Sync,
) {
    for kind in [JobKind::Copy, JobKind::Move] {
        let (mut refused, mut planned_well) = (0, 0);
        for at in 0.. {
            let world = World::new();
            let from = world.root.join("a");
            write_file(&from.join("f"), b"the only copy");
            let folder = make(&dir.join(format!("{kind:?}{at}")));
            let which = shown(&folder);
            let to = folder.join(to);
            // What the job is confined to: `to`, or what of it is there.
            let there = to.ancestors().find(|at| at.exists()).unwrap();
            let meant = shown(there);
            let plan = planned(at, &|| act(&folder), kind, &from, (&folder, which), &to);
            let Some(plan) = plan else {
                break;
            };
            let context = format!("{kind:?} into {}, call {at}", to.display());
            match plan {
                Err(PlannerError::DestinationGone {
                    folder: gone,
                    replaced,
                    was,
                    now,
                    other_drive,
                }) => {
                    refused += 1;
                    let known = |which: ShownFolder| {
                        let born = duet_vfs::known_birth(which.created);
                        (which.dev, which.ino, born)
                    };
                    let is = replaced.then(|| known(shown(&crate::model::real(&gone))));
                    assert_eq!(now.map(|now| known(*now)), is, "{context}: {gone:?}");
                    let was = known(*was.expect("it was there"));
                    if *gone == vp(there) {
                        assert_eq!(was, known(meant), "{context}");
                    }
                    let moved = is.is_some_and(|is| is.0 != was.0);
                    assert_eq!(other_drive.is_some(), moved, "{context}");
                }
                // The drive was away in the middle of a look.
                Err(PlannerError::Vfs(_)) => refused += 1,
                Err(e) => panic!("{context}: {e:?}"),
                Ok(plan) => {
                    planned_well += 1;
                    let there = vp(there);
                    let mut roots = plan.roots.iter().filter(|root| root.path == there);
                    let root = roots.next().unwrap();
                    let is_it = root.identity == Some((meant.dev, meant.ino))
                        && root.born == duet_vfs::known_birth(meant.created);
                    assert!(is_it, "{context}: {root:?}, meant {meant:?}");
                    let report = run_job(Arc::new(LocalFs), &world.state, JOB, kind, plan, 1);
                    assert!(!report.errors.is_empty(), "{context}: {report:?}");
                }
            }
            let kept = std::fs::read(from.join("f")).unwrap();
            assert_eq!(kept, b"the only copy", "{context}");
            if folder.exists() {
                let there = std::fs::read_dir(&folder).unwrap().flatten();
                let left: Vec<_> = there.map(|entry| entry.file_name()).collect();
                assert!(left.iter().all(|name| name == "sub"), "{context}: {left:?}");
            }
        }
        // (After the last look there are a few calls more.)
        assert!(refused > 5, "{kind:?} {to}: {refused} {planned_well}");
    }
}

#[test]
fn a_folder_replaced_while_the_job_is_planned_is_not_filled() {
    let world = World::new();
    for (case, to) in ["", "new", "sub/new"].into_iter().enumerate() {
        at_every_call(
            &world.root.join(case.to_string()),
            to,
            |dir| {
                let folder = dir.join("photos");
                std::fs::create_dir_all(folder.join("sub")).unwrap();
                folder
            },
            |folder| {
                std::fs::rename(folder, folder.with_file_name("before")).unwrap();
                std::fs::create_dir_all(folder.join("sub")).unwrap();
            },
        );
    }
}

#[test]
fn a_drive_taken_out_while_the_job_is_planned_is_not_replaced() {
    in_namespace("a_drive_taken_out_while_the_job_is_planned_is_not_replaced");
}

fn run(command: &mut Command) {
    assert!(command.status().unwrap().success(), "{command:?}");
}

pub fn a_drive_taken_out(small: &Path) {
    for (case, to) in ["", "new", "sub/new"].into_iter().enumerate() {
        at_every_call(
            &small.join(case.to_string()),
            to,
            |dir| {
                let usb = dir.join("usb");
                // (Also where a folder of the same name is below it.)
                std::fs::create_dir_all(usb.join("sub")).unwrap();
                run(Command::new("mount")
                    .args(["-t", "tmpfs", "stick"])
                    .arg(&usb));
                std::fs::create_dir(usb.join("sub")).unwrap();
                usb
            },
            |usb| run(Command::new("umount").arg("--lazy").arg(usb)),
        );
    }
}

/// On overlayfs a folder of the lower layer has another time of birth once
/// something is written into it. It is the same folder.
#[test]
fn a_folder_of_an_overlay_is_still_itself_once_it_is_written_to() {
    in_namespace("a_folder_of_an_overlay_is_still_itself_once_it_is_written_to");
}

pub fn an_overlay(small: &Path) {
    let [lower, upper, work, merged] = ["lower", "upper", "work", "merged"].map(|name| {
        let dir = small.join(name);
        std::fs::create_dir(&dir).unwrap();
        dir
    });
    std::fs::create_dir(lower.join("photos")).unwrap();
    let options = format!(
        "userxattr,lowerdir={},upperdir={},workdir={}",
        lower.display(),
        upper.display(),
        work.display()
    );
    let mut mount = Command::new("mount");
    run(mount
        .args(["-t", "overlay", "overlay", "-o", &options])
        .arg(&merged));
    let photos = merged.join("photos");
    let which = shown(&photos);
    std::fs::write(photos.join("other"), b"theirs").unwrap();
    assert_ne!(shown(&photos).created, which.created, "it was copied up");
    let from = small.join("from");
    write_file(&from.join("f"), b"mine");
    // Another one there is told all the same.
    let other = merged.join("other");
    std::fs::create_dir(&other).unwrap();
    let before = shown(&other);
    std::fs::rename(&other, merged.join("away")).unwrap();
    std::fs::create_dir(&other).unwrap();
    let refused = plan_into(&LocalFs, JobKind::Copy, &from, (&other, before), &other);
    assert!(
        matches!(
            refused,
            Err(PlannerError::DestinationGone { replaced: true, .. })
        ),
        "{refused:?}"
    );
    let (dest, cancel) = (vp(&photos), CancelToken::new());
    let target = Target::from(&dest).starting_from(&dest, Some(which));
    let options = PlanOptions::default();
    let sources = [vp(&from)];
    let plan = plan_copy(&LocalFs, &sources, target, options, &cancel);
    let plan = block_on(plan).unwrap();
    let state = small.join("state");
    std::fs::create_dir(&state).unwrap();
    let report = run_job(Arc::new(LocalFs), &state, JOB, JobKind::Copy, plan, 1);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(std::fs::read(photos.join("from/f")).unwrap(), b"mine");
}
