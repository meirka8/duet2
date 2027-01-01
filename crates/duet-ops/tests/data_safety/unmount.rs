// SPDX-License-Identifier: MIT
//! A drive unmounted underneath a job (the device guard, `duet_ops`'s
//! `anchor` module).
//!
//! A job that is paused, waiting at a prompt, or between steps holds no
//! descriptor on its destination, so the destination's drive can be
//! unmounted under it. When the mount point is a directory the user can
//! write to, the rest of the job would land on the parent filesystem and
//! report success, and a move would unlink the sources of those copies.
//! The executor compares each anchored folder's device with the one the
//! planner recorded and stops the job when it differs.
//!
//! [`DeviceFs`] wraps the real `LocalFs` and plays the drive: every path
//! with a component named [`MOUNT_MARKER`] is "on the drive", and its
//! `stat` reports the drive's device while the drive is mounted. Unmounted,
//! the marker folder reports its parent's device -- exactly what an empty
//! mount point does -- and remounted, yet another number, as a re-plugged
//! drive may. The files stay where they are (the filesystem underneath is
//! the same), so what the tests check is what the job *did* after the
//! unmount: every mutating call `DeviceFs` saw while unmounted is
//! recorded, and none but the handling of a staging file may be there.
//!
//! The root-only counterpart, a real bind mount taken away, is
//! `privileged::bind_mount_unmounted_under_a_paused_copy_*`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use duet_ops::{
    AnchorRole, CancelToken, ConflictPolicy, ConflictPrompt, ConflictResolution, ConflictResolver,
    ExecutionControl, JobEvent, JobId, JobKind, JobReport, Journal, Plan, PlanOptions, execute,
    plan_copy, plan_from_report, plan_move,
};
use duet_types::{Caps, MetaPatch, Metadata, Result as VfsResult, VPath};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DeviceIdentity, DirEntry,
    FileSystem, ListOpts, LocalFs, Mode, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle,
    VolumeStats, WriteOpts,
};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};

use crate::harness::{
    Backend, JOB, RESUME_JOB, World, block_on, build_runtime, crash_at, pattern, resume, run_job,
    vp, write_file,
};
use crate::model::{Node, Tree, check_finished, check_no_content_lost, is_partial};
use crate::scenarios::Scenario;
use crate::scenarios::build_source_tree;

/// The name of the folder that is the drive's mount point.
pub const MOUNT_MARKER: &str = "duet-mnt";

/// What the drive does, for a [`DeviceFs`] built in another process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Device {
    /// Mounted throughout.
    Mounted,
    /// Mounted, and unmounted right after the job publishes its `n`-th
    /// copy (anywhere).
    UnmountAfterPublishes(u64),
    /// Mounted again since, under another device number.
    Remounted,
    /// Not mounted: the folder is an empty mount point.
    Unmounted,
}

const MOUNTED: u8 = 0;
const UNMOUNTED: u8 = 1;
const REMOUNTED: u8 = 2;

/// One mutating call made while the drive was unmounted.
#[derive(Debug, Clone)]
pub struct Effect {
    pub op: &'static str,
    pub path: PathBuf,
}

/// `LocalFs`, with a drive at every [`MOUNT_MARKER`] folder.
pub struct DeviceFs {
    state: AtomicU8,
    unmount_after: Option<u64>,
    publishes: AtomicU64,
    effects: Mutex<Vec<Effect>>,
    staging: Mutex<Vec<Effect>>,
    /// Run (once) at the start of the next [`FileSystem::device_of`] --
    /// the device guard's probe -- so a test can take the drive away at
    /// exactly the moment the job next looks, with no timing involved.
    before_next_probe: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    unmount_at_next_probe: std::sync::atomic::AtomicBool,
    pub at_call: Option<AtCall>,
    /// There is a view confined to folders (which this one is not really).
    pub confines: bool,
}

/// Run at the start of every call that writes or flushes, with its name and path.
/// The error the call then fails with, without having done anything.
type AtCall = Arc<dyn Fn(&str, &Path) -> Option<i32> + Send + Sync>;

impl DeviceFs {
    pub fn new(device: Device) -> DeviceFs {
        let (state, unmount_after) = match device {
            Device::Mounted => (MOUNTED, None),
            Device::UnmountAfterPublishes(n) => (MOUNTED, Some(n)),
            Device::Remounted => (REMOUNTED, None),
            Device::Unmounted => (UNMOUNTED, None),
        };
        DeviceFs {
            state: AtomicU8::new(state),
            unmount_after,
            publishes: AtomicU64::new(0),
            effects: Mutex::new(Vec::new()),
            staging: Mutex::new(Vec::new()),
            before_next_probe: Mutex::new(None),
            unmount_at_next_probe: std::sync::atomic::AtomicBool::new(false),
            at_call: None,
            confines: false,
        }
    }

    pub fn unmount(&self) {
        self.state.store(UNMOUNTED, Ordering::SeqCst);
    }

    pub fn remount(&self) {
        self.state.store(REMOUNTED, Ordering::SeqCst);
    }

    pub fn is_unmounted(&self) -> bool {
        self.state.load(Ordering::SeqCst) == UNMOUNTED
    }

    /// Every mutating call made while the drive was unmounted, apart from
    /// creating, syncing and removing staging (`.duet-partial-*`) files.
    pub fn effects_while_unmounted(&self) -> Vec<Effect> {
        self.effects.lock().unwrap().clone()
    }

    /// Unmounts the drive at the start of the next probe of the device
    /// guard (see `before_next_probe`).
    pub fn unmount_at_next_probe(&self) {
        self.unmount_at_next_probe.store(true, Ordering::SeqCst);
    }

    /// Runs `action` at the start of the next probe of the device guard.
    pub fn at_next_probe(&self, action: impl FnOnce() + Send + 'static) {
        *self.before_next_probe.lock().unwrap() = Some(Box::new(action));
    }

    fn on_drive(p: &VPath) -> bool {
        p.inner().components().any(|c| c == MOUNT_MARKER)
    }

    /// The device `stat` reports for an entry on the drive.
    fn shift(&self, p: &VPath, meta: &mut Metadata) {
        meta.dev = meta.dev.map(|dev| self.shift_dev(p, dev));
    }

    fn shift_dev(&self, p: &VPath, dev: u64) -> u64 {
        if !Self::on_drive(p) {
            return dev;
        }
        match self.state.load(Ordering::SeqCst) {
            MOUNTED => dev ^ 0x5a5a_0000_0000,
            REMOUNTED => dev ^ 0x7c7c_0000_0000,
            _ => dev,
        }
    }

    fn record(&self, op: &'static str, p: &VPath) -> VfsResult<()> {
        let path = PathBuf::from(p.inner().as_str());
        self.called(op, &path)?;
        if !self.is_unmounted() {
            return Ok(());
        }
        if is_partial(&path) {
            self.staging.lock().unwrap().push(Effect { op, path });
        } else {
            self.effects.lock().unwrap().push(Effect { op, path });
        }
        Ok(())
    }

    fn called(&self, op: &str, path: &Path) -> VfsResult<()> {
        match self.at_call.as_ref().and_then(|at_call| at_call(op, path)) {
            None => Ok(()),
            Some(errno) => {
                let error = std::io::Error::from_raw_os_error(errno);
                Err(Box::new(duet_types::VfsError::from_io(error)))
            }
        }
    }

    /// The staging-file calls (`.duet-partial-*`) made while unmounted.
    pub fn staging_while_unmounted(&self) -> Vec<Effect> {
        self.staging.lock().unwrap().clone()
    }
}

#[async_trait]
impl FileSystem for DeviceFs {
    fn confined(&self, _: &[duet_vfs::ConfineRoot]) -> Option<Arc<dyn FileSystem>> {
        self.confines.then(|| {
            let at_call = self.at_call.clone();
            let fs = DeviceFs::new(Device::Mounted);
            Arc::new(DeviceFs { at_call, ..fs }) as _
        })
    }
    fn scheme(&self) -> &'static str {
        LocalFs.scheme()
    }
    fn caps(&self) -> Caps {
        LocalFs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, VfsResult<Vec<DirEntry>>> {
        let dir = p.clone();
        Box::pin(LocalFs.read_dir(p, opts).map(move |chunk| {
            chunk.map(|mut entries| {
                for entry in &mut entries {
                    if let Ok(path) = dir.join(&entry.name) {
                        self.shift(&path, &mut entry.metadata);
                    }
                }
                entries
            })
        }))
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        self.called("stat", Path::new(p.inner().as_str()))?;
        let mut meta = LocalFs.stat(p, follow).await?;
        self.shift(p, &mut meta);
        Ok(meta)
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        LocalFs.open_read(p).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        self.record("open_write", p)?;
        LocalFs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        self.record("create_dir", p)?;
        LocalFs.create_dir(p, mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        self.record("remove", p)?;
        LocalFs.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        self.record("rename", to)?;
        LocalFs.rename(from, to, flags).await?;
        let publish = from
            .inner()
            .file_name()
            .is_some_and(|name| is_partial(Path::new(name)));
        if publish {
            let n = self.publishes.fetch_add(1, Ordering::SeqCst) + 1;
            if self.unmount_after == Some(n) {
                self.unmount();
            }
        }
        Ok(())
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        self.record("link", dest)?;
        LocalFs.link(source, dest).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        self.record("symlink", link_path)?;
        LocalFs.symlink(target, link_path).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
        self.record("set_meta", p)?;
        LocalFs.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> VfsResult<BoxStream<'_, ChangeEvent>> {
        LocalFs.watch(p)
    }
    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> VfsResult<CopyOutcome> {
        self.record("server_side_copy", to)?;
        LocalFs.server_side_copy(from, to, on_progress).await
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        self.called("sync", Path::new(p.inner().as_str()))?;
        LocalFs.sync(p).await
    }
    async fn sync_fs(&self, p: &VPath) -> VfsResult<SyncFsOutcome> {
        self.called("sync_fs", Path::new(p.inner().as_str()))?;
        LocalFs.sync_fs(p).await
    }
    async fn sync_handle(&self, p: &VPath) -> VfsResult<Option<Box<dyn SyncHandle>>> {
        LocalFs.sync_handle(p).await
    }
    fn sync_handles_supported(&self) -> bool {
        LocalFs.sync_handles_supported()
    }
    /// The drive has no mount id of its own here (it is a folder of the
    /// test's filesystem), so none is reported for it: only the device
    /// tells.
    async fn device_of(&self, p: &VPath) -> VfsResult<DeviceIdentity> {
        let action = self.before_next_probe.lock().unwrap().take();
        if let Some(action) = action {
            action();
        }
        if self.unmount_at_next_probe.swap(false, Ordering::SeqCst) {
            self.unmount();
        }
        let identity = LocalFs.device_of(p).await?;
        Ok(DeviceIdentity {
            dev: identity.dev.map(|dev| self.shift_dev(p, dev)),
            mount_id: if Self::on_drive(p) {
                None
            } else {
                identity.mount_id
            },
        })
    }
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        LocalFs.journal_is_certain(p).await
    }
    /// So a job makes its mark (`executor::one_folder`) in the destination only.
    async fn may_miss_new_names(&self, p: &VPath) -> bool {
        LocalFs.may_miss_new_names(p).await
    }
}

/// The source tree of `scenarios::build_source_tree`, at `src`, planned for
/// a copy (or a move) into `dest` through `fs`.
fn plan(fs: &DeviceFs, kind: JobKind, src: &Path, dest: &Path) -> Plan {
    build_source_tree(src);
    std::fs::create_dir_all(dest).unwrap();
    let cancel = CancelToken::new();
    let options = PlanOptions::default();
    let plan = match kind {
        JobKind::Move => block_on(plan_move(fs, &[vp(src)], &vp(dest), options, &cancel)),
        _ => block_on(plan_copy(fs, &[vp(src)], &vp(dest), options, &cancel)),
    }
    .expect("plan");
    // The drive's folder is anchored as a mount root.
    let drive = if DeviceFs::on_drive(&vp(dest)) {
        dest
    } else {
        src.parent().unwrap()
    };
    assert!(
        plan.anchors
            .iter()
            .any(|anchor| anchor.path == vp(drive) && anchor.mount_root && anchor.dev.is_some()),
        "the planner must anchor {} as a mount root: {:?}",
        drive.display(),
        plan.anchors
    );
    plan
}

#[track_caller]
fn assert_stopped(report: &JobReport, wording: &str) {
    assert!(
        report
            .errors
            .iter()
            .any(|failure| failure.message.contains(wording)),
        "the job must stop saying {wording:?}: {:#?}",
        report.errors
    );
}

#[track_caller]
fn assert_nothing_done_while_unmounted(fs: &DeviceFs) {
    let effects: Vec<String> = fs
        .effects_while_unmounted()
        .iter()
        .map(|effect| format!("{} {}", effect.op, effect.path.display()))
        .collect();
    assert!(
        effects.is_empty(),
        "nothing may be written, renamed or removed once the drive is gone: {effects:#?}"
    );
}

/// No scratch file anywhere, and nothing that existed before is gone.
#[track_caller]
fn assert_clean(world: &World, before: &Tree) {
    let after = world.capture();
    assert!(
        after.partials().is_empty(),
        "scratch files left behind: {:?}",
        after.partials()
    );
    if let Err(why) = check_no_content_lost(before, &after, &[]) {
        panic!("{why}");
    }
}

/// A finished job's journal asks for nothing.
#[track_caller]
fn assert_nothing_to_recover(world: &World, job: u64) {
    if let Some(report) = world.scan(job) {
        assert!(
            !report.needs_attention(),
            "a job the guard stopped is finished, not interrupted: {report:?}"
        );
    }
}

#[test]
fn a_copy_whose_destination_is_unmounted_mid_job_stops_and_writes_nothing_more() {
    let world = World::new();
    let src = world.root.join("src");
    let dest = world.root.join(MOUNT_MARKER);
    let fs = Arc::new(DeviceFs::new(Device::UnmountAfterPublishes(2)));
    let plan = plan(&fs, JobKind::Copy, &src, &dest);
    let before = world.capture();

    let report = run_job(
        fs.clone(),
        &world.state,
        JOB,
        JobKind::Copy,
        plan.clone(),
        1,
    );
    assert!(fs.is_unmounted(), "the fixture never unmounted the drive");
    assert_stopped(&report, "is no longer on the drive it was on");
    assert_stopped(&report, "not attempted: the destination folder");
    assert_eq!(report.files_completed, 2, "{report:?}");
    assert_nothing_done_while_unmounted(&fs);
    assert_clean(&world, &before);
    assert_nothing_to_recover(&world, JOB);

    // Re-run while the drive is still away: a rebuilt plan records the
    // devices afresh, and an empty mount point is not a drive.
    let rerun = plan_from_report(&plan, &report);
    assert!(rerun.anchors.iter().all(|anchor| anchor.dev.is_none()));
    let refused = run_job(fs.clone(), &world.state, 3, JobKind::Copy, rerun.clone(), 1);
    assert_stopped(&refused, "is no longer one (is the drive mounted?)");
    assert_nothing_done_while_unmounted(&fs);

    // The drive is back, under another device number: the re-run
    // finishes the job.
    fs.remount();
    let rerun = plan_from_report(&plan, &report);
    let finished = run_job(
        fs.clone(),
        &world.state,
        RESUME_JOB,
        JobKind::Copy,
        rerun,
        1,
    );
    assert!(finished.errors.is_empty(), "{finished:?}");
    if let Err(why) = check_finished(&before, &plan, &world.capture()) {
        panic!("after the re-run the copy is not complete:\n{why}");
    }
}

#[test]
fn a_cross_device_move_whose_destination_is_unmounted_mid_job_removes_no_source() {
    let world = World::with_second_device();
    let src = world.root.join("src");
    let dest = world.far().join(MOUNT_MARKER);
    let fs = Arc::new(DeviceFs::new(Device::UnmountAfterPublishes(2)));
    let plan = plan(&fs, JobKind::Move, &src, &dest);
    assert!(
        plan.anchors
            .iter()
            .any(|anchor| anchor.role == AnchorRole::Source),
        "{:?}",
        plan.anchors
    );
    let before = world.capture();

    let report = run_job(
        fs.clone(),
        &world.state,
        JOB,
        JobKind::Move,
        plan.clone(),
        1,
    );
    assert!(fs.is_unmounted());
    assert_stopped(&report, "the destination folder");
    assert_nothing_done_while_unmounted(&fs);
    assert_clean(&world, &before);
    // Every source is still where it was: the removals come after every
    // copy, and none ran.
    let after = world.capture();
    for (path, node) in &before.nodes {
        if path.starts_with(&src) {
            assert_eq!(
                after.get(path),
                Some(node),
                "{} must be untouched",
                path.display()
            );
        }
    }
    assert_nothing_to_recover(&world, JOB);

    fs.remount();
    let finished = run_job(
        fs.clone(),
        &world.state,
        RESUME_JOB,
        JobKind::Move,
        plan_from_report(&plan, &report),
        1,
    );
    assert!(finished.errors.is_empty(), "{finished:?}");
    if let Err(why) = check_finished(&before, &plan, &world.capture()) {
        panic!("after the re-run the move is not complete:\n{why}");
    }
}

#[test]
fn a_cross_device_move_whose_source_drive_is_unmounted_mid_job_removes_nothing() {
    let world = World::with_second_device();
    let src = world.root.join(MOUNT_MARKER).join("src");
    let dest = world.far().join("dst");
    let fs = Arc::new(DeviceFs::new(Device::UnmountAfterPublishes(2)));
    let plan = plan(&fs, JobKind::Move, &src, &dest);
    let before = world.capture();

    let report = run_job(
        fs.clone(),
        &world.state,
        JOB,
        JobKind::Move,
        plan.clone(),
        1,
    );
    assert!(fs.is_unmounted());
    assert_stopped(&report, "the source folder");
    // The destination is still there, so a directory or a link may yet be
    // made in it (a step that names no source); but nothing is published
    // from a source that is gone, and nothing at all is done on its drive.
    let effects: Vec<String> = fs
        .effects_while_unmounted()
        .iter()
        .filter(|effect| {
            matches!(effect.op, "rename" | "remove" | "link")
                || effect
                    .path
                    .components()
                    .any(|c| c.as_os_str() == MOUNT_MARKER)
        })
        .map(|effect| format!("{} {}", effect.op, effect.path.display()))
        .collect();
    assert!(effects.is_empty(), "{effects:#?}");
    assert_clean(&world, &before);
    assert_nothing_to_recover(&world, JOB);

    fs.remount();
    let finished = run_job(
        fs.clone(),
        &world.state,
        RESUME_JOB,
        JobKind::Move,
        plan_from_report(&plan, &report),
        1,
    );
    assert!(finished.errors.is_empty(), "{finished:?}");
    if let Err(why) = check_finished(&before, &plan, &world.capture()) {
        panic!("after the re-run the move is not complete:\n{why}");
    }
}

/// The drive goes away after the last copy of a move and before the first
/// source is removed: each removal is checked against the destination of
/// the copy it is gated on, not only against its own folder, so no source
/// goes.
#[test]
fn a_cross_device_move_removes_no_source_once_its_destination_is_gone() {
    let world = World::with_second_device();
    let src = world.root.join("src");
    for (i, name) in ["a.bin", "b.bin", "c.bin"].iter().enumerate() {
        write_file(&src.join(name), &pattern(80 + i as u64, 10_000));
    }
    let dest = world.far().join(MOUNT_MARKER);
    std::fs::create_dir_all(&dest).unwrap();
    let fs = Arc::new(DeviceFs::new(Device::UnmountAfterPublishes(3)));
    let plan = block_on(plan_move(
        &*fs,
        &[vp(&src)],
        &vp(&dest),
        PlanOptions::default(),
        &CancelToken::new(),
    ))
    .unwrap();
    let before = world.capture();

    let report = run_job(
        fs.clone(),
        &world.state,
        JOB,
        JobKind::Move,
        plan.clone(),
        1,
    );
    assert!(fs.is_unmounted());
    assert_eq!(report.files_completed, 3, "{report:?}");
    assert_stopped(&report, "the destination folder");
    assert_nothing_done_while_unmounted(&fs);
    for name in ["a.bin", "b.bin", "c.bin"] {
        assert_eq!(
            world.capture().get(&src.join(name)),
            before.get(&src.join(name)),
            "{name} must stay at its source"
        );
    }
    assert_nothing_to_recover(&world, JOB);

    fs.remount();
    let finished = run_job(
        fs.clone(),
        &world.state,
        RESUME_JOB,
        JobKind::Move,
        plan_from_report(&plan, &report),
        1,
    );
    assert!(finished.errors.is_empty(), "{finished:?}");
    if let Err(why) = check_finished(&before, &plan, &world.capture()) {
        panic!("after the re-run the move is not complete:\n{why}");
    }
}

/// Three files moved onto a drive that goes away right after the third
/// copy is published -- after every copy, before the first source removal.
fn flat_move_onto_a_drive(world: &World, fs: &DeviceFs) -> (Plan, PathBuf) {
    let src = world.root.join("src");
    for (i, name) in ["a.bin", "b.bin", "c.bin"].iter().enumerate() {
        write_file(&src.join(name), &pattern(90 + i as u64, 10_000));
    }
    let dest = world.far().join(MOUNT_MARKER);
    std::fs::create_dir_all(&dest).unwrap();
    let plan = block_on(plan_move(
        fs,
        &[vp(&src)],
        &vp(&dest),
        PlanOptions::default(),
        &CancelToken::new(),
    ))
    .unwrap();
    (plan, src)
}

#[track_caller]
fn assert_sources_intact(world: &World, before: &Tree, src: &Path) {
    let now = world.capture();
    for name in ["a.bin", "b.bin", "c.bin"] {
        assert_eq!(
            now.get(&src.join(name)),
            before.get(&src.join(name)),
            "{name} must stay at its source"
        );
    }
}

/// The stopped move is re-run ("re-run failed") while the drive is still
/// away. Every copy had succeeded, so the rebuilt plan's removals wait for a
/// comparison and for the folder to be made again. Also one that waits for
/// nothing (as every folder's once did) is held back by the destination's anchor,
/// and no source goes.
#[test]
fn a_rerun_of_a_stopped_move_removes_no_source_while_the_drive_is_still_away() {
    let world = World::with_second_device();
    let fs = Arc::new(DeviceFs::new(Device::UnmountAfterPublishes(3)));
    let (plan, src) = flat_move_onto_a_drive(&world, &fs);
    let before = world.capture();

    let report = run_job(
        fs.clone(),
        &world.state,
        JOB,
        JobKind::Move,
        plan.clone(),
        1,
    );
    assert!(fs.is_unmounted());
    assert_stopped(&report, "the destination folder");
    let rerun = plan_from_report(&plan, &report);
    let mut ungated = rerun.clone();
    let mut gates = ungated.steps.iter_mut().filter_map(|step| match step {
        duet_ops::Step::Remove { depends_on, .. } => Some(depends_on),
        _ => None,
    });
    assert!(gates.all(|gate| gate.take().is_some()), "{rerun:?}");
    for (job, plan) in [(3, rerun), (4, ungated)] {
        let refused = run_job(fs.clone(), &world.state, job, JobKind::Move, plan, 1);
        assert_stopped(&refused, "is no longer one (is the drive mounted?)");
        assert_nothing_done_while_unmounted(&fs);
        assert_sources_intact(&world, &before, &src);
    }

    fs.remount();
    let finished = run_job(
        fs.clone(),
        &world.state,
        RESUME_JOB,
        JobKind::Move,
        plan_from_report(&plan, &report),
        1,
    );
    assert!(finished.errors.is_empty(), "{finished:?}");
    if let Err(why) = check_finished(&before, &plan, &world.capture()) {
        panic!("after the re-run the move is not complete:\n{why}");
    }
}

/// The same, through the startup recovery's resume: the stopped move is
/// killed before `JobFinished`, and resumed with the drive still away, then
/// with it back.
#[test]
fn a_resume_of_a_stopped_move_removes_no_source_while_the_drive_is_still_away() {
    let world = World::with_second_device();
    let (plan, src) = flat_move_onto_a_drive(&world, &DeviceFs::new(Device::Mounted));
    let before = world.capture();
    let mut spec = Scenario::planned(JobKind::Move, plan.clone())
        .spec(&world, Backend::Device(Device::UnmountAfterPublishes(3)));
    spec.concurrency = 1;
    crash_at(&world, &spec, "journal.job_finished.before_write");
    let crashed = world.scan(JOB).expect("the journal holds the job");
    assert!(crashed.was_interrupted());
    assert_sources_intact(&world, &before, &src);

    // Refused before anything is decided: the journal stays as it is.
    let away = DeviceFs::new(Device::Unmounted);
    let refused = block_on(duet_ops::prepare_resume(&away, &crashed, &world.state)).unwrap_err();
    assert!(
        matches!(
            refused,
            duet_ops::ResumeError::Away {
                role: AnchorRole::Destination,
                ..
            }
        ),
        "{refused:?}"
    );
    assert!(refused.to_string().contains("is not mounted"), "{refused}");
    assert_sources_intact(&world, &before, &src);
    assert!(world.scan(JOB).expect("still there").was_interrupted());

    // Back: the resume finishes the move.
    let resumed = resume(&world, Backend::Device(Device::Remounted), &crashed);
    let report = resumed.report.expect("the removals are still owed");
    assert!(report.errors.is_empty(), "{report:?}");
    if let Err(why) = check_finished(&before, &plan, &world.capture()) {
        panic!("after the resume the move is not complete:\n{why}");
    }
}

/// A large copy does not lean on a check made a moment ago: right after
/// the drive goes away it would stream all of itself onto the filesystem
/// underneath before its publish check removed it.
#[test]
fn a_large_copy_does_not_start_on_a_drive_that_just_went_away() {
    let world = World::new();
    let src = world.root.join("src");
    write_file(&src.join("small.bin"), &pattern(60, 4096));
    write_file(&src.join("large.bin"), &pattern(61, 2 * 1024 * 1024));
    let dest = world.root.join(MOUNT_MARKER);
    std::fs::create_dir_all(&dest).unwrap();
    let fs = Arc::new(DeviceFs::new(Device::UnmountAfterPublishes(1)));
    // By hand, so the order is the test's, not the scheduler's.
    let copy = |name: &str, size| duet_ops::Step::CopyFile {
        source: vp(&src.join(name)),
        dest: vp(&dest.join(name)),
        size,
        conflict: None,
    };
    let identity = block_on(fs.device_of(&vp(&dest))).unwrap();
    // One file after the other: a `Skip` between them (a barrier step that
    // names no anchored path, so the guard does not look at it) puts each
    // copy in a batch of its own, so the small one is certainly published
    // -- and the drive taken away -- before the large one starts; and
    // `PerFile`, so no sync window lets one stage while the other waits.
    let plan = Plan::new(
        vec![
            copy("small.bin", 4096),
            duet_ops::Step::Skip {
                path: vp(&src.join("between")),
                reason: "test barrier".into(),
            },
            copy("large.bin", 2 * 1024 * 1024),
        ],
        PlanOptions {
            durability: duet_ops::Durability::PerFile,
            ..PlanOptions::default()
        },
    )
    .with_anchors(vec![duet_ops::DeviceAnchor {
        path: vp(&dest),
        role: AnchorRole::Destination,
        dev: identity.dev,
        mount_id: identity.mount_id,
        mount_root: true,
    }]);
    let report = run_job(fs.clone(), &world.state, JOB, JobKind::Copy, plan, 1);
    assert!(fs.is_unmounted());
    assert_eq!(report.files_completed, 1, "{report:?}");
    assert_stopped(&report, "is no longer on the drive it was on");
    let staged = fs.staging_while_unmounted();
    assert!(
        staged.iter().all(|effect| effect.op == "remove"),
        "the large copy must not have started: {staged:#?}"
    );
}

/// A move between two folders of one drive is a plain rename: the guard
/// leaves it alone while the drive stays, and a move across drives whose
/// drives both stay finishes as before.
#[test]
fn moves_whose_drives_stay_mounted_are_not_stopped() {
    let world = World::with_second_device();
    let fs = Arc::new(DeviceFs::new(Device::Mounted));
    let plan = plan(
        &fs,
        JobKind::Move,
        &world.root.join("src"),
        &world.far().join(MOUNT_MARKER),
    );
    let before = world.capture();
    let report = run_job(
        fs.clone(),
        &world.state,
        JOB,
        JobKind::Move,
        plan.clone(),
        4,
    );
    assert!(report.errors.is_empty(), "{report:?}");
    if let Err(why) = check_finished(&before, &plan, &world.capture()) {
        panic!("{why}");
    }
}

/// Runs `plan` (one copy at a time) with a control the test holds,
/// handing every event to `on_event` as it arrives, on the test's thread.
pub fn run_controlled(
    fs: Arc<dyn FileSystem>,
    world: &World,
    kind: JobKind,
    plan: Plan,
    control: ExecutionControl,
    mut on_event: impl FnMut(&JobEvent),
) -> JobReport {
    let journal = Journal::open(JobId(JOB), &world.state).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let job = std::thread::spawn(move || {
        build_runtime().block_on(execute(
            fs,
            JobId(JOB),
            kind,
            plan,
            journal,
            1,
            tx,
            control,
            None,
        ))
    });
    while let Some(event) = rx.blocking_recv() {
        on_event(&event);
    }
    job.join().unwrap()
}

#[test]
fn a_paused_copy_whose_destination_is_unmounted_writes_nothing_after_resuming() {
    let world = World::new();
    let src = world.root.join("src");
    let dest = world.root.join(MOUNT_MARKER);
    let fs = Arc::new(DeviceFs::new(Device::Mounted));
    let plan = plan(&fs, JobKind::Copy, &src, &dest);
    let before = world.capture();

    let control = ExecutionControl::new();
    let mut completed = 0;
    let mut paused = false;
    let report = run_controlled(
        fs.clone(),
        &world,
        JobKind::Copy,
        plan,
        control.clone(),
        |event| match event {
            JobEvent::StepCompleted { .. } if !paused => {
                completed += 1;
                if completed == 6 {
                    control.pause();
                }
            }
            JobEvent::Paused { .. } if !paused => {
                paused = true;
                // The drive goes away at the job's next look at it -- the
                // first check after the pause -- whenever that is: no
                // sleeping on the hope that the job has gone quiet.
                fs.unmount_at_next_probe();
                control.resume();
            }
            _ => {}
        },
    );
    assert!(
        paused,
        "the job finished before it could be paused: {report:?}"
    );
    assert!(fs.is_unmounted(), "the job never looked at the drive again");
    assert_stopped(&report, "is no longer on the drive it was on");
    assert_nothing_done_while_unmounted(&fs);
    assert_clean(&world, &before);
    assert_nothing_to_recover(&world, JOB);
}

/// Answers a conflict prompt -- "overwrite" -- after the drive was taken
/// away while the prompt was open.
struct UnmountWhileAsking(Arc<DeviceFs>);

impl ConflictResolver for UnmountWhileAsking {
    fn resolve(&self, _prompt: &ConflictPrompt) -> ConflictResolution {
        self.0.unmount();
        ConflictResolution::once(ConflictPolicy::Overwrite)
    }
}

#[test]
fn an_overwrite_answered_after_the_destination_was_unmounted_replaces_nothing() {
    let world = World::new();
    let src = world.root.join("a.bin");
    let dest = world.root.join(MOUNT_MARKER);
    write_file(&src, &pattern(70, 30_000));
    write_file(&dest.join("a.bin"), &pattern(71, 500));
    let fs = Arc::new(DeviceFs::new(Device::Mounted));
    let plan = block_on(plan_copy(
        &*fs,
        &[vp(&src)],
        &vp(&dest),
        PlanOptions::default(),
        &CancelToken::new(),
    ))
    .unwrap();
    let before = world.capture();

    let journal = Journal::open(JobId(JOB), &world.state).unwrap();
    let resolver: Arc<dyn ConflictResolver> = Arc::new(UnmountWhileAsking(fs.clone()));
    let report = build_runtime().block_on(async {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        execute(
            fs.clone(),
            JobId(JOB),
            JobKind::Copy,
            plan,
            journal,
            1,
            tx,
            ExecutionControl::new(),
            Some(resolver),
        )
        .await
    });
    assert!(fs.is_unmounted(), "the conflict was never asked about");
    assert_stopped(&report, "is no longer on the drive it was on");
    assert_nothing_done_while_unmounted(&fs);
    assert_clean(&world, &before);
    assert_eq!(
        world.capture().get(&dest.join("a.bin")),
        before.get(&dest.join("a.bin")),
        "the file at the destination must be the one that was there"
    );
    assert!(matches!(
        world.capture().get(&dest.join("a.bin")),
        Some(Node::File { len: 500, .. })
    ));
}

/// The same with real mounts, and at the worst moments: the drive is taken away
/// (`umount -l`) after a call that writes was asked for and before it is made,
/// for every such call of a move. What the call then meets is the folder below,
/// or another drive in the same place, or an error.
#[test]
fn a_drive_that_vanishes_under_a_call_of_a_move_loses_nothing() {
    crate::enospc::in_namespace("a_drive_that_vanishes_under_a_call_of_a_move_loses_nothing");
}

/// (In a namespace of its own.)
pub fn vanishes(small: &Path) {
    let base = small.parent().unwrap();
    let run = |args: &[&dyn AsRef<std::ffi::OsStr>]| {
        let mut command = std::process::Command::new(args[0]);
        let ran = command.args(&args[1..]).output().unwrap();
        let said = String::from_utf8_lossy(&ran.stderr).into_owned();
        assert!(ran.status.success(), "{command:?}: {said}");
    };
    let names = ["d/a", "d/b", "d/sub/c", "e"];
    let content = |name: &str| pattern(name.len() as u64, 3000);
    let mut round = 0;
    for replaced in [false, true] {
        for errno in [None, Some(5)] {
            for at in 1.. {
                let context = format!("replaced {replaced}, {errno:?}, call {at}");
                round += 1;
                let here = base.join(round.to_string());
                let [store, other, mnt, src, state] =
                    ["store", "other", "mnt", "src", "state"].map(|name| here.join(name));
                for dir in [&store, &other, &mnt, &state] {
                    std::fs::create_dir_all(dir).unwrap();
                }
                for name in names {
                    write_file(&src.join(name), &content(name));
                }
                for drive in [&store, &other] {
                    run(&[
                        &"mount", &"-t", &"tmpfs", &"-o", &"size=4m", &"tmpfs", drive,
                    ]);
                }
                run(&[&"mount", &"--bind", &store, &mnt]);

                let mut fs = DeviceFs::new(Device::Mounted);
                let sources = [vp(&src.join("d")), vp(&src.join("e"))];
                let (options, cancel) = (PlanOptions::default(), CancelToken::new());
                let into = vp(&mnt);
                let plan = plan_move(&fs, &sources, &into, options, &cancel);
                let plan = block_on(plan).unwrap();
                let calls = Arc::new(AtomicU64::new(0));
                let counted = Arc::clone(&calls);
                let (on, new) = (mnt.clone(), other.clone());
                fs.at_call = Some(Arc::new(move |_, path| {
                    if !path.starts_with(&on) || counted.fetch_add(1, Ordering::SeqCst) + 1 != at {
                        return None;
                    }
                    run(&[&"umount", &"-l", &on]);
                    if replaced {
                        run(&[&"mount", &"--bind", &new, &on]);
                    }
                    errno
                }));
                let report = run_job(Arc::new(fs), &state, JOB, JobKind::Move, plan, 2);
                let vanished = calls.load(Ordering::SeqCst) >= at;

                for name in names {
                    let is_at = |dir: &Path| {
                        std::fs::read(dir.join(name)).is_ok_and(|found| found == content(name))
                    };
                    assert!(
                        is_at(&src) || is_at(&store),
                        "{context}: {name}, below {}, on the other drive {}: {report:?}",
                        is_at(&mnt),
                        is_at(&other)
                    );
                }
                for record in crate::model::read_journal(&state, JOB) {
                    if let duet_ops::JournalRecord::DriveFailed { mount } = record {
                        assert!(mount.dev.is_some(), "{context}: any drive");
                    }
                }
                if !vanished || replaced {
                    run(&[&"umount", &"-l", &mnt]);
                }
                for drive in [&store, &other] {
                    run(&[&"umount", &"-l", drive]);
                }
                std::fs::remove_dir_all(&here).unwrap();
                if !vanished {
                    assert!(report.errors.is_empty(), "{context}: {report:?}");
                    assert!(at > 10, "{context}: {at}");
                    break;
                }
            }
        }
    }
}
