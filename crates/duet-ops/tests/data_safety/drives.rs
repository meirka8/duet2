// SPDX-License-Identifier: MIT
//! Drives a moved file is not entrusted to (`duet_ops`'s `drives` module).
//!
//! The kernel reports a failed write once. On a drive without a journal what
//! was lost with it can be a folder's list of names or the drive's list of used
//! blocks, and every later flush says that all is well. [`DriveFs`] plays such a
//! drive at [`World::far`]: one of its flushes, whichever call makes it, or one
//! write to it fails,
//! and from then on no removal of a source is acceptable until the drive was
//! mounted again. The real ones are in `privileged`.

use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_trait::async_trait;
use duet_ops::{
    CancelToken, ConflictPolicy, Durability, ExecutionControl, JobEvent, JobId, JobKind, JobReport,
    Journal, JournalRecord, Plan, PlanOptions, Step, plan_copy, plan_from_report, plan_move,
};
use duet_types::{Caps, MetaPatch, Metadata, Result as VfsResult, VPath, VfsError};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CommitOutcome, CopyOutcome, DeviceIdentity,
    DirEntry, FileSystem, ListOpts, LocalFs, Mode, RemoveKind, RenameFlags, SyncFsOutcome,
    SyncHandle, VolumeStats, WriteOpts,
};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWrite;

use crate::harness::{
    Backend, ChildSpec, JOB, RESUME_JOB, World, block_on, crash_at, resume, run_job,
    run_job_cancelled_when_full, run_to_end, vp, write_file,
};
use crate::model::{check_no_content_lost, read_journal, real};

/// Every path with a component that starts like this is on the drive.
const MARKER: &str = "duet-drive";

/// Linux gives out ids from here on once only (6.8); before, small ones, again
/// and again.
const UNIQUE: u64 = 1 << 31;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fails {
    Flush,
    /// To an open file, so that no copy is left to the kernel.
    Write,
    /// The end of such a file.
    Commit,
    Rename,
    CreateDir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drive {
    /// Its mount id is this and `UNIQUE`, or, on an older Linux, this alone.
    pub mounted: u64,
    pub old_linux: bool,
    /// The call of this kind that fails (the first is 1).
    pub failing: Option<u64>,
    pub fails: Fails,
    /// It has a flush for everything on it at once.
    pub whole_flush: bool,
    pub journal: bool,
    /// An entry on it is only a name (ext4, btrfs, XFS).
    pub only_names: bool,
    /// So often after the failure it cannot be told which drive it is.
    pub silent: u64,
    /// Asked which one it is so often, it has only this error for an answer.
    /// (It is then the one that is really there.)
    pub dead: Option<(i32, u64)>,
    /// The error of the call that fails.
    pub errno: i32,
    /// The call that fails panics, once the drive has answered.
    panics: bool,
    pub full: Option<Full>,
}

/// It says that it is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Full {
    /// To every call of this kind (`Write`: to every new file).
    pub to: To,
    /// Only once the failing call was made.
    pub since_the_failure: bool,
    /// What it shows as free.
    pub free: u64,
    pub inodes: Option<u64>,
    pub errno: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum To {
    Write,
    CreateDir,
    Rename,
    Link,
    Symlink,
    /// It only shows what it shows.
    Nothing,
}

impl Drive {
    fn new() -> Drive {
        Drive {
            mounted: 1,
            old_linux: false,
            failing: None,
            fails: Fails::Flush,
            whole_flush: false,
            journal: false,
            only_names: false,
            silent: 0,
            dead: None,
            errno: libc::EIO,
            panics: false,
            full: None,
        }
    }

    /// One without a journal and without a fault.
    pub fn sound(mounted: u64) -> Drive {
        Drive {
            mounted,
            ..Drive::new()
        }
    }

    fn mounted_again(self) -> Drive {
        Drive {
            mounted: self.mounted + 1,
            failing: None,
            ..self
        }
    }
}

struct Faults {
    failing: Option<u64>,
    fails: Fails,
    errno: i32,
    made: AtomicU64,
    failed: AtomicBool,
    panics: bool,
    silent: AtomicU64,
    asked: AtomicU64,
}

impl Faults {
    /// A call of the kind `call` is made.
    fn next(&self, call: Fails) -> std::io::Result<()> {
        if call != self.fails || Some(self.made.fetch_add(1, Ordering::SeqCst) + 1) != self.failing
        {
            return Ok(());
        }
        self.failed.store(true, Ordering::SeqCst);
        assert!(!self.panics, "a mistake after the drive's answer");
        Err(std::io::Error::from_raw_os_error(self.errno))
    }
}

type Happens = Box<dyn FnOnce() + Send>;

pub struct DriveFs {
    drive: Drive,
    faults: Arc<Faults>,
    /// Sources cannot be removed.
    sources_stuck: bool,
    /// Scratch files on the drive cannot either.
    partials_stuck: bool,
    /// Removed elsewhere after the drive had failed.
    gone_too_late: Mutex<Vec<String>>,
    /// What the flush that failed was of, unless a held descriptor's.
    failed_at: Mutex<Option<VPath>>,
    /// What happens when a file or folder with this in its path is flushed.
    meanwhile: Mutex<Option<(&'static str, Happens)>>,
    /// What happens once something has this name in the place of what was there.
    replaced: Mutex<Option<(std::path::PathBuf, Happens)>>,
    /// What happens when the first file is copied.
    copying: Mutex<Option<Happens>>,
    /// What happens when a flush window asks whether it needs the drive's turn.
    before_turn: Mutex<Option<Happens>>,
    /// The copy that gets this name panics then.
    panics_at: Option<&'static str>,
    /// Every flush of the whole drive panics; how often it did.
    whole_flush_panics: Option<Arc<AtomicU64>>,
    /// Once the drive has failed, every change of metadata on it is refused, as
    /// by FAT remounted read-only.
    meta_fails_after_failure: bool,
    /// Once the drive has failed, which drive a source is on cannot be told.
    sources_unknown_after_failure: bool,
}

fn on_drive(p: &VPath) -> bool {
    p.inner().components().any(|c| c.starts_with(MARKER))
}

impl DriveFs {
    pub fn new(drive: Drive) -> DriveFs {
        DriveFs {
            drive,
            faults: Arc::new(Faults {
                failing: drive.failing,
                fails: drive.fails,
                errno: drive.errno,
                panics: drive.panics,
                made: AtomicU64::new(0),
                failed: AtomicBool::new(false),
                silent: AtomicU64::new(drive.silent),
                asked: AtomicU64::new(0),
            }),
            sources_stuck: false,
            partials_stuck: false,
            gone_too_late: Mutex::default(),
            failed_at: Mutex::default(),
            meanwhile: Mutex::default(),
            copying: Mutex::default(),
            before_turn: Mutex::default(),
            replaced: Mutex::default(),
            panics_at: None,
            whole_flush_panics: None,
            meta_fails_after_failure: false,
            sources_unknown_after_failure: false,
        }
    }

    fn shift(&self, p: &VPath, meta: &mut Metadata) {
        if on_drive(p) {
            meta.dev = meta.dev.map(|dev| dev ^ 0x3c3c_0000_0000);
        }
    }

    fn room(&self, call: To, p: &VPath) -> VfsResult<()> {
        match self.drive.full {
            Some(full)
                if full.to == call
                    && on_drive(p)
                    && !p.to_string().contains("-duet-one-folder")
                    && (!full.since_the_failure || self.faults.failed.load(Ordering::SeqCst)) =>
            {
                let e = std::io::Error::from_raw_os_error(full.errno);
                Err(Box::new(VfsError::from_io(e).with_path(p.clone())))
            }
            _ => Ok(()),
        }
    }

    fn flush(&self, p: &VPath) -> VfsResult<()> {
        let mut meanwhile = self.meanwhile.lock().unwrap();
        let now = meanwhile.take_if(|(of, _)| p.to_string().contains(*of));
        // (It can panic.)
        drop(meanwhile);
        if let Some((_, happens)) = now {
            happens();
        }
        self.reached(Fails::Flush, p)
    }

    fn reached(&self, call: Fails, p: &VPath) -> VfsResult<()> {
        match on_drive(p) {
            true => self.faults.next(call).map_err(|e| {
                *self.failed_at.lock().unwrap() = Some(p.clone());
                Box::new(VfsError::from_io(e))
            }),
            false => Ok(()),
        }
    }
}

struct Handle {
    inner: Box<dyn SyncHandle>,
    faults: Arc<Faults>,
}

impl SyncHandle for Handle {
    fn start_writeback(&self) {
        self.inner.start_writeback();
    }
    fn sync_data(&self) -> VfsResult<()> {
        let flushed = self.faults.next(Fails::Flush);
        flushed.map_err(|e| Box::new(VfsError::from_io(e)))?;
        self.inner.sync_data()
    }
}

struct Writer {
    inner: Box<dyn AsyncWriteCommit>,
    faults: Arc<Faults>,
}

impl AsyncWrite for Writer {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if let Err(e) = self.faults.next(Fails::Write) {
            return Poll::Ready(Err(e));
        }
        Pin::new(&mut *self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

#[async_trait]
impl AsyncWriteCommit for Writer {
    async fn commit(self: Box<Self>) -> VfsResult<CommitOutcome> {
        let ended = self.faults.next(Fails::Commit);
        ended.map_err(|e| Box::new(VfsError::from_io(e)))?;
        self.inner.commit().await
    }
    async fn abort(self: Box<Self>) -> VfsResult<()> {
        self.inner.abort().await
    }
}

#[async_trait]
impl FileSystem for DriveFs {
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
                    self.shift(&dir, &mut entry.metadata);
                }
                entries
            })
        }))
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        let mut meta = LocalFs.stat(p, follow).await?;
        self.shift(p, &mut meta);
        Ok(meta)
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        let mut stats = LocalFs.volume_stats(p).await?;
        if let Some(full) = self.drive.full.filter(|_| on_drive(p)) {
            (stats.available_bytes, stats.free_inodes) = (full.free, full.inodes);
        }
        Ok(stats)
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        LocalFs.open_read(p).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        self.room(To::Write, p)?;
        let inner = LocalFs.open_write(p, o).await?;
        Ok(match on_drive(p) {
            false => inner,
            true => Box::new(Writer {
                inner,
                faults: Arc::clone(&self.faults),
            }),
        })
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        self.reached(Fails::CreateDir, p)?;
        self.room(To::CreateDir, p)?;
        LocalFs.create_dir(p, mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        if !on_drive(p) {
            if self.sources_stuck {
                let e = std::io::Error::from_raw_os_error(1);
                return Err(Box::new(VfsError::from_io(e).with_path(p.clone())));
            }
            // (A mark is an empty folder of the job's own.)
            let is_mark = p.to_string().contains("-duet-one-folder");
            if !self.drive.journal && !is_mark && self.faults.failed.load(Ordering::SeqCst) {
                self.gone_too_late.lock().unwrap().push(p.to_string());
            }
        } else if self.partials_stuck
            && p.to_string().contains(".duet-partial-")
            && !p.to_string().contains("-duet-one-folder")
        {
            let e = std::io::Error::from_raw_os_error(libc::EIO);
            return Err(Box::new(VfsError::from_io(e).with_path(p.clone())));
        }
        LocalFs.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        if let Some(name) = self.panics_at {
            assert!(!to.to_string().ends_with(name), "a test wants this");
        }
        self.reached(Fails::Rename, to)?;
        self.room(To::Rename, to)?;
        LocalFs.rename(from, to, flags).await?;
        let mut replaced = self.replaced.lock().unwrap();
        let happens = replaced.take_if(|(at, _)| vp(at) == *to);
        drop(replaced);
        if let Some((_, happens)) = happens {
            happens();
        }
        Ok(())
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        // (Like the kernel, which first looks whether the name is taken.)
        if LocalFs.stat(dest, false).await.is_err() {
            self.room(To::Link, dest)?;
        }
        LocalFs.link(source, dest).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        if LocalFs.stat(link_path, false).await.is_err() {
            self.room(To::Symlink, link_path)?;
        }
        LocalFs.symlink(target, link_path).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
        if self.meta_fails_after_failure && on_drive(p) && self.faults.failed.load(Ordering::SeqCst)
        {
            let e = std::io::Error::from_raw_os_error(libc::EROFS);
            return Err(Box::new(VfsError::from_io(e).with_path(p.clone())));
        }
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
        let copying = self.copying.lock().unwrap().take_if(|_| on_drive(to));
        if let Some(happens) = copying {
            happens();
        }
        if matches!(self.drive.fails, Fails::Write | Fails::Commit)
            || self.drive.full.is_some_and(|full| full.to == To::Write)
        {
            return Ok(CopyOutcome::Unsupported);
        }
        LocalFs.server_side_copy(from, to, on_progress).await
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        self.flush(p)?;
        LocalFs.sync(p).await
    }
    async fn sync_published(&self, p: &VPath) -> VfsResult<()> {
        // (Long enough for every other copy to do what it may do meanwhile.)
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
        self.flush(p)?;
        LocalFs.sync_published(p).await
    }
    async fn confirm_flushed(&self, p: &VPath) -> VfsResult<()> {
        self.flush(p)?;
        LocalFs.confirm_flushed(p).await
    }
    async fn sync_handle(&self, p: &VPath) -> VfsResult<Option<Box<dyn SyncHandle>>> {
        let inner = LocalFs.sync_handle(p).await?;
        Ok(inner.map(|inner| -> Box<dyn SyncHandle> {
            Box::new(Handle {
                inner,
                faults: Arc::clone(&self.faults),
            })
        }))
    }
    fn sync_handles_supported(&self) -> bool {
        true
    }
    async fn sync_fs(&self, p: &VPath) -> VfsResult<SyncFsOutcome> {
        if !self.drive.whole_flush {
            return Ok(SyncFsOutcome::Unsupported);
        }
        if let Some(panics) = &self.whole_flush_panics {
            panics.fetch_add(1, Ordering::SeqCst);
            panic!("the whole flush has a mistake in it");
        }
        self.flush(p)?;
        LocalFs.sync_fs(p).await?;
        let device = self.stat(p, true).await?.dev;
        Ok(SyncFsOutcome::Synced { device })
    }
    async fn entry_identity(&self, p: &VPath) -> VfsResult<duet_vfs::EntryIdentity> {
        let mut entry = LocalFs.entry_identity(p).await?;
        if on_drive(p) {
            entry.dev = entry.dev.map(|dev| dev ^ 0x3c3c_0000_0000);
        }
        Ok(entry)
    }
    /// (Like FAT, so that a job makes a mark there before its first step.)
    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        !on_drive(p) && LocalFs.exchange_replace_supported(p).await
    }
    async fn entry_is_only_a_name(&self, p: &VPath) -> bool {
        self.drive.only_names || !on_drive(p)
    }
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        if std::thread::current().name() == Some("duet-sync-window")
            && let Some(happens) = self.before_turn.lock().unwrap().take()
        {
            happens();
        }
        self.drive.journal || !on_drive(p)
    }
    async fn device_of(&self, p: &VPath) -> VfsResult<DeviceIdentity> {
        if self.sources_unknown_after_failure
            && !on_drive(p)
            && p.to_string().contains("/src")
            && self.faults.failed.load(Ordering::SeqCst)
        {
            let e = std::io::Error::from_raw_os_error(libc::EIO);
            return Err(Box::new(VfsError::from_io(e).with_path(p.clone())));
        }
        if on_drive(p)
            && let Some((errno, from)) = self.drive.dead
            && self.faults.asked.fetch_add(1, Ordering::SeqCst) + 1 >= from
        {
            let e = std::io::Error::from_raw_os_error(errno);
            return Err(Box::new(VfsError::from_io(e).with_path(p.clone())));
        }
        let silent = &self.faults.silent;
        let one_less = |left: u64| left.checked_sub(1);
        if on_drive(p)
            && self.faults.failed.load(Ordering::SeqCst)
            && silent
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, one_less)
                .is_ok()
        {
            let e = std::io::Error::from_raw_os_error(5);
            return Err(Box::new(VfsError::from_io(e).with_path(p.clone())));
        }
        let found = LocalFs.device_of(p).await?;
        Ok(match on_drive(p) {
            false => found,
            true => DeviceIdentity {
                dev: found.dev.map(|dev| dev ^ 0x3c3c_0000_0000),
                mount_id: Some(match self.drive.old_linux {
                    true => self.drive.mounted,
                    false => UNIQUE + self.drive.mounted,
                }),
            },
        })
    }
}

/// Files, one of them empty, folders, links: every way a source can go.
struct Moved {
    world: World,
    to: VPath,
}

const NAMES: [&str; 8] = [
    "a.bin",
    "d/b.bin",
    "d/empty.bin",
    "d/empty folder",
    "d/link",
    "d/hard",
    "e/c.bin",
    "e/hard too",
];

impl Moved {
    fn new() -> Moved {
        let world = World::with_second_device();
        let src = world.root.join("src");
        for (i, name) in ["a.bin", "d/b.bin", "e/c.bin"].iter().enumerate() {
            write_file(
                &src.join(name),
                &crate::harness::pattern(i as u64 + 1, 9000),
            );
        }
        write_file(&src.join("d/empty.bin"), b"");
        std::fs::create_dir(src.join("d/empty folder")).unwrap();
        std::os::unix::fs::symlink("nowhere", src.join("d/link")).unwrap();
        write_file(&src.join("d/hard"), b"one file, two names");
        std::fs::hard_link(src.join("d/hard"), src.join("e/hard too")).unwrap();
        let to = world.far().join(MARKER);
        std::fs::create_dir(&to).unwrap();
        let to = vp(&to);
        Moved { world, to }
    }

    fn plan(&self, drive: Drive) -> Plan {
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let from = [vp(&self.world.root.join("src"))];
        let cancel = CancelToken::new();
        let fs = DriveFs::new(Drive {
            failing: None,
            ..drive
        });
        block_on(plan_move(&fs, &from, &self.to, options, &cancel)).unwrap()
    }

    /// Runs `plan`; no source may go once the drive has failed.
    fn run(&self, fs: DriveFs, job: u64, plan: &Plan, what: &str) -> (JobReport, bool, u64) {
        let before = self.world.capture();
        let fs = Arc::new(fs);
        let shared = Arc::clone(&fs) as Arc<dyn FileSystem>;
        let report = run_job(
            shared,
            &self.world.state,
            job,
            JobKind::Move,
            plan.clone(),
            1,
        );
        let late = fs.gone_too_late.lock().unwrap();
        assert!(late.is_empty(), "{what}: removed all the same: {late:?}");
        check_no_content_lost(&before, &self.world.capture(), &[])
            .unwrap_or_else(|why| panic!("{what}: {why}"));
        let failed = fs.faults.failed.load(Ordering::SeqCst);
        (report, failed, fs.faults.made.load(Ordering::SeqCst))
    }

    fn sources(&self) -> Vec<&'static str> {
        let there = |name: &&str| {
            let at = self.world.root.join("src").join(name);
            at.symlink_metadata().is_ok()
        };
        NAMES.into_iter().filter(there).collect()
    }

    fn all_arrived(&self) -> bool {
        let to = real(&self.to).join("src");
        NAMES
            .iter()
            .all(|name| to.join(name).symlink_metadata().is_ok())
    }

    fn spec(&self, drive: Drive) -> ChildSpec {
        ChildSpec {
            plan: self.plan(drive),
            kind: JobKind::Move,
            job_id: JOB,
            state_dir: self.world.state.clone(),
            concurrency: 1,
            backend: Backend::Drive(drive),
            linger: false,
        }
    }

    fn drive_failed_is_recorded(&self, job: u64) -> bool {
        read_journal(&self.world.state, job)
            .iter()
            .any(|record| matches!(record, JournalRecord::DriveFailed { .. }))
    }
}

fn mentions(report: &JobReport, what: &str) -> bool {
    report.skipped.iter().any(|skip| skip.reason.contains(what))
}

/// Every flush of the job fails once, the failure is over at once, and the job
/// is run again on the same mount: from the failure on every source stays, in
/// both jobs, and the user is told what helps. After the drive was plugged in
/// again a new move takes them all.
#[test]
fn a_flush_that_failed_once_keeps_every_source_until_the_drive_is_mounted_again() {
    let whole_flush = Drive {
        whole_flush: true,
        ..Drive::new()
    };
    a_failure_keeps_every_source(&[(Drive::new(), 10), (whole_flush, 10)]);
}

/// The same for a failed write to an open file, and for a folder that could not
/// be made and a name that could not be given.
#[test]
fn a_write_that_failed_once_keeps_every_source_until_the_drive_is_mounted_again() {
    let of = |fails| Drive {
        fails,
        mounted: 100_000,
        ..Drive::new()
    };
    a_failure_keeps_every_source(&[
        (of(Fails::Write), 3),
        (of(Fails::CreateDir), 3),
        (of(Fails::Rename), 3),
    ]);
}

/// Of each drive every such call fails, one after the other: more than the
/// number beside it.
fn a_failure_keeps_every_source(drives: &[(Drive, u64)]) {
    for (nth, (good, at_least)) in drives.iter().enumerate() {
        let (good, at_least) = (*good, *at_least);
        let mut failing = 0;
        loop {
            failing += 1;
            let what = format!("{failing} fails, {good:?}");
            let moved = Moved::new();
            // A drive of its own each time: what failed is remembered.
            let drive = Drive {
                mounted: good.mounted + failing * 2 + nth as u64 * 10_000,
                failing: Some(failing),
                ..good
            };
            let plan = moved.plan(drive);
            let (report, failed, _) = moved.run(DriveFs::new(drive), JOB, &plan, &what);
            if !failed {
                assert!(failing > at_least, "{what}: {report:?}");
                assert!(moved.sources().is_empty(), "{what}: {report:?}");
                break;
            }
            assert!(moved.drive_failed_is_recorded(JOB), "{what}");
            let left = moved.sources();
            let healthy = Drive {
                failing: None,
                ..drive
            };
            let rerun = plan_from_report(&plan, &report);
            let (again, _, _) = moved.run(DriveFs::new(healthy), RESUME_JOB, &rerun, &what);
            assert_eq!(moved.sources(), left, "{what}, re-run: {again:?}");
            if !left.is_empty() {
                assert!(
                    mentions(&again, "delete anything there, check it for errors"),
                    "{what}: {again:?}"
                );
            }
            // By hand, too.
            let (again, _, _) = moved.run(DriveFs::new(healthy), 990, &moved.plan(healthy), &what);
            assert_eq!(moved.sources(), left, "{what}, by hand: {again:?}");
            assert!(moved.all_arrived(), "{what}: {again:?}");

            let new = drive.mounted_again();
            let (last, _, _) = moved.run(DriveFs::new(new), 991, &moved.plan(new), &what);
            assert!(moved.sources().is_empty(), "{what}, at last: {last:?}");
            assert!(moved.all_arrived(), "{what}");
        }
    }
}

/// The same if the drive does not even say which one it is for a moment after
/// the failure, or not again in that job.
#[test]
fn a_drive_that_does_not_answer_after_a_failure_is_known_all_the_same() {
    let of = |silent, fails| Drive {
        silent,
        fails,
        mounted: 200_000 + silent * 1000,
        ..Drive::new()
    };
    a_failure_keeps_every_source(&[
        (of(1, Fails::Flush), 10),
        (of(3, Fails::Flush), 10),
        (of(9_999, Fails::Flush), 10),
        (of(1, Fails::Write), 3),
        (of(1, Fails::CreateDir), 3),
        (of(1, Fails::Rename), 3),
    ]);
}

/// The same for a re-run that finds the copies there and only compares them
/// with the sources: the flush of what was compared fails.
#[test]
fn a_flush_that_fails_after_a_comparison_keeps_the_sources_as_well() {
    let mut failing = 0;
    loop {
        failing += 1;
        let what = format!("flush {failing} of the re-run fails");
        let moved = Moved::new();
        let good = Drive {
            mounted: 20_000 + failing,
            ..Drive::new()
        };
        let plan = moved.plan(good);
        let mut stuck = DriveFs::new(good);
        stuck.sources_stuck = true;
        let (report, _, _) = moved.run(stuck, JOB, &plan, &what);
        assert_eq!(moved.sources(), NAMES, "{what}: {report:?}");
        assert!(moved.all_arrived(), "{what}: {report:?}");

        let rerun = plan_from_report(&plan, &report);
        let bad = Drive {
            failing: Some(failing),
            ..good
        };
        let (again, failed, _) = moved.run(DriveFs::new(bad), RESUME_JOB, &rerun, &what);
        if !failed {
            assert!(failing > 5, "{failing} flushes");
            assert!(moved.sources().is_empty(), "{again:?}");
            break;
        }
        assert!(moved.drive_failed_is_recorded(RESUME_JOB), "{what}");
        let left = moved.sources();
        assert!(!left.is_empty(), "{what}: {again:?}");
        let third = plan_from_report(&rerun, &again);
        let (third, _, _) = moved.run(DriveFs::new(good), 990, &third, &what);
        assert_eq!(moved.sources(), left, "{what}: {third:?}");
    }
}

/// A plain copy flushes its files together, through descriptors it holds. What
/// fails there counts for the next move as well.
#[test]
fn a_flush_that_failed_in_a_copy_keeps_the_sources_of_a_later_move() {
    for whole_flush in [false, true] {
        for failing in 1.. {
            let what = format!("flush {failing} of the copy fails, whole flush: {whole_flush}");
            let moved = Moved::new();
            let drive = Drive {
                mounted: 60_000 + failing * 2 + u64::from(whole_flush) * 10_000,
                failing: Some(failing),
                whole_flush,
                ..Drive::new()
            };
            let healthy = Drive {
                failing: None,
                ..drive
            };
            let from = [vp(&moved.world.root.join("src"))];
            let options = PlanOptions::default();
            let cancel = CancelToken::new();
            let sound = DriveFs::new(healthy);
            let planned = block_on(plan_copy(&sound, &from, &moved.to, options, &cancel)).unwrap();
            let fs = Arc::new(DriveFs::new(drive));
            let shared = Arc::clone(&fs) as Arc<dyn FileSystem>;
            let state = &moved.world.state;
            let report = run_job(shared, state, JOB, JobKind::Copy, planned, 4);
            let failed = fs.faults.failed.load(Ordering::SeqCst);
            let plan = moved.plan(healthy);
            let (after, _, _) = moved.run(DriveFs::new(healthy), RESUME_JOB, &plan, &what);
            if !failed {
                assert!(failing > 3, "{failing} flushes: {report:?}");
                assert!(moved.sources().is_empty(), "{what}: {after:?}");
                break;
            }
            assert_eq!(moved.sources(), NAMES, "{what}: {after:?}");
            assert!(
                mentions(&after, "delete anything there, check it for errors"),
                "{what}: {after:?}"
            );
        }
    }
}

/// With a journal a failure says nothing about the rest. But a file whose own
/// content could not be written is only in memory, and the next flush of it
/// succeeds all the same: its source stays until there is another copy.
#[test]
fn a_file_that_could_not_be_written_is_no_copy_on_a_drive_with_a_journal_either() {
    let (mut files, mut others) = (0, 0);
    for failing in 1.. {
        let what = format!("flush {failing} of the re-run fails");
        let moved = Moved::new();
        let good = Drive {
            mounted: 80_000 + failing,
            journal: true,
            ..Drive::new()
        };
        let plan = moved.plan(good);
        let mut stuck = DriveFs::new(good);
        stuck.sources_stuck = true;
        let (report, _, _) = moved.run(stuck, JOB, &plan, &what);
        let rerun = plan_from_report(&plan, &report);
        let bad = Arc::new(DriveFs::new(Drive {
            failing: Some(failing),
            ..good
        }));
        let shared = Arc::clone(&bad) as Arc<dyn FileSystem>;
        let state = &moved.world.state;
        let again = run_job(shared, state, RESUME_JOB, JobKind::Move, rerun.clone(), 1);
        let Some(at) = bad.failed_at.lock().unwrap().clone() else {
            assert!(moved.sources().is_empty(), "{again:?}");
            break;
        };
        let third = plan_from_report(&rerun, &again);
        let (third, _, _) = moved.run(DriveFs::new(good), 990, &third, &what);
        if real(&at).is_file() {
            files += 1;
            assert!(!moved.sources().is_empty(), "{what}, {at}: {third:?}");
            assert!(
                mentions(&third, "Delete that copy"),
                "{what}, {at}: {third:?}"
            );
        } else {
            others += 1;
            assert!(moved.sources().is_empty(), "{what}, {at}: {third:?}");
        }
        // A new move makes that other copy.
        if !moved.sources().is_empty() {
            let plan = moved.plan(good);
            let (last, _, _) = moved.run(DriveFs::new(good), 991, &plan, &what);
            assert!(moved.sources().is_empty(), "{what}, at last: {last:?}");
        }
    }
    assert!(files > 2, "{files} files, {others} others");
}

/// What a job finished on a drive without a journal, before a write to it failed,
/// can be lost there all the same (NTFS rewrites a folder's index in place): its
/// report names each of them whose own step is not among its errors, with what to
/// compare it with, and asks for a check first. A move that had removed the source
/// says that this is the only copy. Also when every change of metadata fails
/// afterwards (FAT remounted read-only): that is no reason to leave a file out. On
/// a drive with a journal, or one that did not fail, nothing is named.
#[test]
fn what_a_job_had_finished_when_its_drive_failed_is_in_question() {
    let (mut cases, mut only_copies, mut meta_failed) = (0, 0, 0);
    for (n, kind) in [JobKind::Copy, JobKind::Move].into_iter().enumerate() {
        for (journal, meta_fails) in [(false, false), (false, true), (true, false)] {
            for failing in 1.. {
                let what = format!(
                    "{kind:?}, journal: {journal}, metadata fails: {meta_fails}, flush {failing} \
                     fails"
                );
                let moved = Moved::new();
                let drive = Drive {
                    mounted: 300_000
                        + failing * 2
                        + n as u64 * 10_000
                        + u64::from(journal) * 20_000
                        + u64::from(meta_fails) * 40_000,
                    failing: Some(failing),
                    journal,
                    ..Drive::new()
                };
                let plan = plan_of(&moved, kind, drive);
                let mut fs = DriveFs::new(drive);
                fs.meta_fails_after_failure = meta_fails;
                let fs = Arc::new(fs);
                let shared = Arc::clone(&fs) as Arc<dyn FileSystem>;
                let report = run_job(shared, &moved.world.state, JOB, kind, plan.clone(), 1);
                let failed = fs.faults.failed.load(Ordering::SeqCst);
                if !failed {
                    assert!(failing > 3, "{what}: {report:?}");
                    assert!(report.in_question.is_empty(), "{what}: {report:?}");
                    break;
                }
                cases += 1;
                if journal {
                    assert!(report.in_question.is_empty(), "{what}: {report:?}");
                    continue;
                }
                let of_meta = |e: &duet_ops::StepFailure| {
                    matches!(plan.steps[e.step_index as usize], Step::SetMeta { .. })
                };
                meta_failed += usize::from(meta_fails && report.errors.iter().any(of_meta));
                only_copies += is_named_in_question(&moved, kind, &plan, &report, &what);
            }
        }
    }
    assert!(cases > 9, "{cases}");
    assert!(
        only_copies > 0,
        "no move had removed a source before the failure"
    );
    assert!(
        meta_failed > 3,
        "{meta_failed} jobs whose metadata could not be set"
    );
}

fn plan_of(moved: &Moved, kind: JobKind, drive: Drive) -> Plan {
    let healthy = Drive {
        failing: None,
        ..drive
    };
    match kind {
        JobKind::Copy => {
            let from = [vp(&moved.world.root.join("src"))];
            let (options, cancel) = (PlanOptions::default(), CancelToken::new());
            let sound = DriveFs::new(healthy);
            block_on(plan_copy(&sound, &from, &moved.to, options, &cancel)).unwrap()
        }
        _ => moved.plan(healthy),
    }
}

/// Each file there that the job made is an error of the step that made it, or in
/// question. Returns how many are said to be the only copy.
fn is_named_in_question(
    moved: &Moved,
    kind: JobKind,
    plan: &Plan,
    report: &JobReport,
    what: &str,
) -> usize {
    let to = real(&moved.to).join("src");
    // Of the steps that make an entry, not of those that set its metadata.
    let errors: Vec<&VPath> = (report.errors.iter())
        .filter(|e| {
            let step = plan.steps.get(e.step_index as usize);
            step.is_some_and(|step| step.written_path().is_some())
        })
        .filter_map(|e| e.path.as_ref())
        .collect();
    let (mut named, mut only_copies) = (0, 0);
    for name in NAMES.into_iter().filter(|name| *name != "d/empty folder") {
        let at = vp(&to.join(name));
        if to.join(name).symlink_metadata().is_err() || errors.contains(&&at) {
            continue;
        }
        let entry = report.in_question.iter().find(|entry| entry.path == at);
        let entry = entry.unwrap_or_else(|| panic!("{what}: {at} is not named: {report:?}"));
        named += 1;
        let reason = report.reason_of(entry);
        assert!(
            duet_ops::DriveCheck::is_asked_for_in(reason),
            "{what}: {entry:?}"
        );
        let source = moved.world.root.join("src").join(name);
        let is_there = source.symlink_metadata().is_ok();
        match (&entry.source, name) {
            (None, "d/link") => assert!(reason.starts_with("Check that it is there once")),
            (None, _) => {
                assert_eq!(kind, JobKind::Move, "{what}: {entry:?}");
                assert!(!is_there, "{what}: {entry:?}");
                assert!(
                    reason.starts_with("Moved here: this is the only copy."),
                    "{reason}"
                );
                only_copies += 1;
            }
            (Some(from), _) => {
                assert_eq!(*from, vp(&source), "{what}: {entry:?}");
                assert!(is_there, "{what}: {entry:?}");
                assert!(
                    reason.starts_with("Compare with its source once"),
                    "{reason}"
                );
            }
        }
    }
    for entry in &report.in_question {
        assert!(!errors.contains(&&entry.path), "{what}: {entry:?}");
    }
    assert_eq!(named, report.in_question.len(), "{what}: {report:?}");
    // One check for the drive: one text for each way the sources went.
    assert!(report.in_question_reasons.len() <= 3, "{what}: {report:?}");
    only_copies
}

/// A job cancelled after the failure names what it had finished as well.
#[test]
fn a_job_cancelled_after_its_drive_failed_names_what_it_had_finished() {
    let mut told = 0;
    for failing in [8, 16, 24] {
        let what = format!("flush {failing} fails, then the drive says it is full");
        let moved = Moved::new();
        let many = moved.world.root.join("src/many");
        for i in 0..40 {
            write_file(&many.join(format!("f{i:02}")), &[i as u8; 3000]);
        }
        let drive = Drive {
            mounted: 360_000 + failing * 2,
            failing: Some(failing),
            full: Some(Full {
                to: To::Write,
                since_the_failure: true,
                free: 0,
                inodes: None,
                errno: libc::ENOSPC,
            }),
            ..Drive::new()
        };
        // One at a time, so that some are done before the failure.
        let from = [vp(&moved.world.root.join("src"))];
        let options = PlanOptions {
            durability: Durability::PerFile,
            ..PlanOptions::default()
        };
        let sound = DriveFs::new(Drive {
            failing: None,
            ..drive
        });
        let cancel = CancelToken::new();
        let plan = block_on(plan_copy(&sound, &from, &moved.to, options, &cancel)).unwrap();
        let fs = Arc::new(DriveFs::new(drive));
        let shared = Arc::clone(&fs) as Arc<dyn FileSystem>;
        let report = run_job_cancelled_when_full(shared, &moved.world.state, JobKind::Copy, plan);
        assert!(
            fs.faults.failed.load(Ordering::SeqCst),
            "{what}: {report:?}"
        );
        assert!(report.was_cancelled, "{what}: {report:?}");
        let errors: Vec<&VPath> = report
            .errors
            .iter()
            .filter_map(|e| e.path.as_ref())
            .collect();
        let to = real(&moved.to).join("src/many");
        for i in 0..40 {
            let at = vp(&to.join(format!("f{i:02}")));
            if real(&at).exists() && !errors.contains(&&at) {
                let named = report.in_question.iter().any(|entry| entry.path == at);
                assert!(named, "{what}: {at} is not named: {report:?}");
                told += 1;
            }
        }
    }
    assert!(told > 0, "no job was cancelled with files to check");
}

/// Files moved within the drive by a rename are in question as well, and each is
/// the only copy.
#[test]
fn what_a_rename_moved_on_a_drive_that_failed_is_in_question() {
    let world = World::with_second_device();
    let on = world.far().join(MARKER);
    let names = ["a", "b", "c", "d"];
    for name in names {
        write_file(&on.join("from").join(name), name.as_bytes());
    }
    std::fs::create_dir(on.join("to")).unwrap();
    let drive = Drive {
        mounted: 370_000,
        failing: Some(3),
        fails: Fails::Rename,
        ..Drive::new()
    };
    let sound = DriveFs::new(Drive {
        failing: None,
        ..drive
    });
    let from = names.map(|name| vp(&on.join("from").join(name)));
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let plan = block_on(plan_move(
        &sound,
        &from,
        &vp(&on.join("to")),
        options,
        &cancel,
    ))
    .unwrap();
    assert!(
        plan.steps
            .iter()
            .all(|step| matches!(step, Step::Rename { .. })),
        "{plan:?}"
    );
    let fs = Arc::new(DriveFs::new(drive));
    let shared = Arc::clone(&fs) as Arc<dyn FileSystem>;
    let report = run_job(shared, &world.state, JOB, JobKind::Move, plan, 1);
    assert!(fs.faults.failed.load(Ordering::SeqCst), "{report:?}");
    let moved: Vec<VPath> = (names.iter())
        .map(|name| vp(&on.join("to").join(name)))
        .filter(|at| real(at).exists())
        .collect();
    assert!(!moved.is_empty() && moved.len() < names.len(), "{report:?}");
    for at in &moved {
        let entry = report.in_question.iter().find(|entry| entry.path == *at);
        let entry = entry.unwrap_or_else(|| panic!("{at} is not named: {report:?}"));
        assert_eq!(entry.source, None, "{entry:?}");
        assert!(
            report
                .reason_of(entry)
                .starts_with("Moved here: this is the only copy.")
        );
    }
    assert_eq!(report.in_question.len(), moved.len(), "{report:?}");
}

/// A copy within the drive that failed: its source is no proof, since the drive
/// can have lost or damaged it as well.
#[test]
fn a_copy_within_a_drive_that_failed_does_not_offer_its_source_as_proof() {
    let mut named = 0;
    for failing in [6, 10, 14, 18, 22] {
        let world = World::with_second_device();
        let on = world.far().join(MARKER);
        for i in 0..8 {
            write_file(&on.join(format!("from/f{i}")), &[i as u8; 5000]);
        }
        std::fs::create_dir(on.join("to")).unwrap();
        let drive = Drive {
            mounted: 380_000 + failing,
            failing: Some(failing),
            ..Drive::new()
        };
        let sound = DriveFs::new(Drive {
            failing: None,
            ..drive
        });
        let options = PlanOptions {
            durability: Durability::PerFile,
            ..PlanOptions::default()
        };
        let (from, cancel) = ([vp(&on.join("from"))], CancelToken::new());
        let to = vp(&on.join("to"));
        let plan = block_on(plan_copy(&sound, &from, &to, options, &cancel)).unwrap();
        let fs = Arc::new(DriveFs::new(drive));
        let shared = Arc::clone(&fs) as Arc<dyn FileSystem>;
        let report = run_job(shared, &world.state, JOB, JobKind::Copy, plan, 1);
        if !fs.faults.failed.load(Ordering::SeqCst) {
            break;
        }
        for entry in &report.in_question {
            named += 1;
            assert!(entry.source.is_some(), "{entry:?}");
            let reason = report.reason_of(entry);
            assert!(
                reason.starts_with("Its source is on the same drive and can be lost or damaged"),
                "{reason}"
            );
        }
    }
    assert!(named > 0, "nothing was done before the failure");
}

/// A copy whose source's drive cannot be told after the failure: it may be on
/// the drive that failed, so it is no proof either.
#[test]
fn a_copy_whose_source_drive_cannot_be_told_does_not_offer_it_as_proof() {
    let mut named = 0;
    for failing in [6, 10, 14, 18, 22] {
        let moved = Moved::new();
        let drive = Drive {
            mounted: 390_000 + failing,
            failing: Some(failing),
            ..Drive::new()
        };
        let sound = DriveFs::new(Drive {
            failing: None,
            ..drive
        });
        let options = PlanOptions {
            durability: Durability::PerFile,
            ..PlanOptions::default()
        };
        let (from, cancel) = ([vp(&moved.world.root.join("src"))], CancelToken::new());
        let plan = block_on(plan_copy(&sound, &from, &moved.to, options, &cancel)).unwrap();
        let mut fs = DriveFs::new(drive);
        fs.sources_unknown_after_failure = true;
        let fs = Arc::new(fs);
        let shared = Arc::clone(&fs) as Arc<dyn FileSystem>;
        let report = run_job(shared, &moved.world.state, JOB, JobKind::Copy, plan, 1);
        if !fs.faults.failed.load(Ordering::SeqCst) {
            break;
        }
        for entry in report
            .in_question
            .iter()
            .filter(|entry| entry.source.is_some())
        {
            named += 1;
            let reason = report.reason_of(entry);
            assert!(
                reason.starts_with("Duet could not tell whether its source is on the same drive"),
                "{reason}"
            );
        }
    }
    assert!(named > 0, "nothing was done before the failure");
}

/// A drive that failed before the job, and was not mounted again since, puts
/// what the job finishes there in question as well, until it is mounted again:
/// also what lands under another name, by the name it got, and a second name of
/// a file, with the source of that name.
#[test]
fn what_a_job_finishes_on_a_drive_that_had_failed_is_in_question() {
    let moved = Moved::new();
    let drive = Drive {
        mounted: 340_000,
        failing: Some(1),
        ..Drive::new()
    };
    let from = [vp(&moved.world.root.join("src"))];
    let copy = |drive: Drive, job: u64, into: &str, conflict: ConflictPolicy| {
        let to = real(&moved.to).join(into);
        let _ = std::fs::create_dir(&to);
        let options = PlanOptions {
            default_conflict: conflict,
            ..PlanOptions::default()
        };
        let cancel = CancelToken::new();
        let sound = DriveFs::new(Drive {
            failing: None,
            ..drive
        });
        let plan = block_on(plan_copy(&sound, &from, &vp(&to), options, &cancel)).unwrap();
        let fs = Arc::new(DriveFs::new(drive));
        let shared = Arc::clone(&fs) as Arc<dyn FileSystem>;
        let report = run_job(shared, &moved.world.state, job, JobKind::Copy, plan, 1);
        (report, fs.faults.failed.load(Ordering::SeqCst))
    };
    let (first, failed) = copy(drive, JOB, "first", ConflictPolicy::Skip);
    assert!(failed, "{first:?}");
    let healthy = Drive {
        failing: None,
        ..drive
    };
    let (second, _) = copy(healthy, RESUME_JOB, "second", ConflictPolicy::Skip);
    assert!(second.errors.is_empty(), "{second:?}");
    // Every file, the link and the second name too.
    assert_eq!(second.in_question.len(), NAMES.len() - 1, "{second:?}");
    let second_name = real(&moved.to).join("second/src/e/hard too");
    let entry = second
        .in_question
        .iter()
        .find(|entry| real(&entry.path) == second_name);
    let entry = entry.unwrap_or_else(|| panic!("{second:?}"));
    let original = moved.world.root.join("src/e/hard too");
    assert_eq!(entry.source, Some(vp(&original)), "{entry:?}");

    // Once more into the same folder: each lands beside the first.
    let (again, _) = copy(healthy, 989, "second", ConflictPolicy::AutoRename);
    assert!(again.errors.is_empty(), "{again:?}");
    assert!(!again.landed.is_empty(), "{again:?}");
    assert_eq!(again.in_question.len(), NAMES.len() - 1, "{again:?}");
    for entry in &again.in_question {
        assert!(real(&entry.path).symlink_metadata().is_ok(), "{entry:?}");
        let earlier = second
            .in_question
            .iter()
            .any(|earlier| earlier.path == entry.path);
        assert!(
            !earlier,
            "{entry:?} is named by the name it was planned under"
        );
    }

    let (third, _) = copy(healthy.mounted_again(), 990, "third", ConflictPolicy::Skip);
    assert!(third.in_question.is_empty(), "{third:?}");
}

/// Duet was closed (killed, or crashed) in between: the journal knows.
#[test]
fn a_drive_that_failed_is_still_known_after_a_restart() {
    for old_linux in [false, true] {
        let moved = Moved::new();
        let drive = Drive {
            mounted: 30_000,
            failing: Some(1),
            old_linux,
            ..Drive::new()
        };
        crash_at(
            &moved.world,
            &moved.spec(drive),
            "journal.drive_failed.after_fsync@0",
        );
        let report = moved.world.scan(JOB).expect("a journal was written");
        let healthy = Drive {
            failing: None,
            ..drive
        };
        let resumed = resume(&moved.world, Backend::Drive(healthy), &report);
        let resumed = resumed.report.expect("work was left");
        assert_eq!(moved.sources(), NAMES, "{resumed:?}");
        assert!(
            mentions(&resumed, "delete anything there, check it for errors"),
            "{resumed:?}"
        );
        assert!(moved.all_arrived(), "{resumed:?}");
        // The resume's own journal passes it on.
        let passed_on = read_journal(&moved.world.state, RESUME_JOB);
        let JournalRecord::JobStarted { plan, .. } = &passed_on[0] else {
            panic!("{passed_on:?}");
        };
        let plan = serde_json::to_string(plan).unwrap();
        assert!(plan.contains("\"failed\""), "{plan}");
    }
}

/// Also for a new move, whatever becomes of the old one: the look at the
/// journals when Duet starts is enough.
#[test]
fn a_drive_that_failed_before_a_restart_keeps_the_sources_of_a_new_move() {
    let moved = Moved::new();
    let drive = Drive {
        mounted: 35_000,
        failing: Some(1),
        ..Drive::new()
    };
    run_to_end(&moved.world, &moved.spec(drive));
    let healthy = Drive {
        failing: None,
        ..drive
    };
    moved.world.scan(JOB).expect("its journal is kept");
    let plan = moved.plan(healthy);
    let (report, _, _) = moved.run(DriveFs::new(healthy), RESUME_JOB, &plan, "a new move");
    assert_eq!(moved.sources(), NAMES, "{report:?}");
    assert!(
        mentions(&report, "delete anything there, check it for errors"),
        "{report:?}"
    );
}

/// Runs the test `name` once more, in a process of its own that has `told` to
/// go by: Duet at another time, or one whose memory must not reach other tests.
pub fn in_a_process_of_its_own(name: &str, told: &str) {
    let exe = std::env::current_exe().unwrap();
    let ran = std::process::Command::new(exe)
        .args(["--exact", name, "--nocapture", "--include-ignored"])
        .env("DUET_DRIVES_ALONE", told)
        .output()
        .unwrap();
    let said = [ran.stdout, ran.stderr].map(|said| String::from_utf8_lossy(&said).into_owned());
    assert!(ran.status.success(), "{}{}", said[0], said[1]);
}

/// The same, killed at `failpoint`.
pub fn killed_in_a_process_of_its_own(name: &str, told: &str, failpoint: &str) {
    use std::os::unix::process::ExitStatusExt as _;
    let exe = std::env::current_exe().unwrap();
    let ran = std::process::Command::new(exe)
        .args(["--exact", name, "--nocapture"])
        .env("DUET_DRIVES_ALONE", told)
        .env(crate::harness::FAILPOINT_ENV, failpoint)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stderr);
    assert_eq!(ran.status.signal(), Some(9), "{failpoint}: {said}");
}

pub fn told() -> Option<String> {
    std::env::var("DUET_DRIVES_ALONE").ok()
}

/// A flush of preparing the resume fails, and Duet is closed before the job
/// that goes on has a journal: the interrupted job's own one knows, for the next
/// resume and for any new move.
#[test]
fn a_flush_that_failed_in_preparing_a_resume_is_still_known_after_a_restart() {
    if let Some(told) = told() {
        let (drive, state): (Drive, std::path::PathBuf) = serde_json::from_str(&told).unwrap();
        let report = duet_ops::JournalReader::scan(&state).unwrap().remove(0);
        let fs = DriveFs::new(drive);
        block_on(duet_ops::prepare_resume(&fs, &report, &state)).unwrap();
        let failed = fs.faults.failed.load(Ordering::SeqCst);
        std::fs::write(state.join("failed"), failed.to_string()).unwrap();
        return;
    }
    for failing in 1.. {
        let what = format!("flush {failing} fails");
        let moved = Moved::new();
        let drive = Drive {
            mounted: 300_000 + failing,
            ..Drive::new()
        };
        let spec = moved.spec(drive);
        let step = spec.plan.steps.len() / 2;
        crash_at(&moved.world, &spec, &format!("step.after_effect@{step}"));
        let left = moved.sources();
        assert!(!left.is_empty());
        let bad = Drive {
            failing: Some(failing),
            ..drive
        };
        let state = &moved.world.state;
        in_a_process_of_its_own(
            "drives::a_flush_that_failed_in_preparing_a_resume_is_still_known_after_a_restart",
            &serde_json::to_string(&(bad, state)).unwrap(),
        );
        let report = moved.world.scan(JOB).expect("its journal is kept");
        assert!(report.needs_attention(), "{what}");
        let failed = std::fs::read_to_string(state.join("failed")).unwrap() == "true";
        assert_eq!(moved.drive_failed_is_recorded(JOB), failed, "{what}");
        let resumed = resume(&moved.world, Backend::Drive(drive), &report);
        let resumed = resumed.report.expect("work was left");
        assert!(moved.all_arrived(), "{what}: {resumed:?}");
        if !failed {
            assert!(failing > 2, "{failing} flushes");
            assert!(moved.sources().is_empty(), "{what}: {resumed:?}");
            break;
        }
        assert_eq!(moved.sources(), left, "{what}: {resumed:?}");
        let (new, _, _) = moved.run(DriveFs::new(drive), 990, &moved.plan(drive), &what);
        assert_eq!(moved.sources(), left, "{what}: {new:?}");
    }
}

/// If it could not be told on which drive a write failed, it can have been any
/// without a journal; and mounting one again does not help.
#[test]
fn a_failure_on_an_unknown_drive_counts_for_every_drive_without_a_journal() {
    if told().is_none() {
        return in_a_process_of_its_own(
            "drives::a_failure_on_an_unknown_drive_counts_for_every_drive_without_a_journal",
            "",
        );
    }
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let old = Moved::new();
    let first = Drive {
        mounted: 310_000,
        ..Drive::new()
    };
    run_to_end(&old.world, &old.spec(first));
    let mut journal = Journal::open(JobId(JOB), &old.world.state).unwrap();
    let mount = duet_ops::Mount {
        dev: None,
        ids: Vec::new(),
        boot: boot.trim().to_string(),
    };
    journal
        .append(&JournalRecord::DriveFailed { mount })
        .unwrap();
    drop(journal);
    old.world.scan(JOB).expect("its journal is kept");

    let other = Drive {
        mounted: 320_000,
        ..Drive::new()
    };
    for (drive, stays) in [
        (other, true),
        (other.mounted_again(), true),
        (
            Drive {
                journal: true,
                ..other
            },
            false,
        ),
    ] {
        let moved = Moved::new();
        let (report, _, _) = moved.run(DriveFs::new(drive), 990, &moved.plan(drive), "a move");
        assert_eq!(moved.sources().is_empty(), !stays, "{report:?}");
        assert!(moved.all_arrived(), "{report:?}");
        assert_eq!(
            mentions(&report, "restart the computer and check"),
            stays,
            "{report:?}"
        );
    }
}

/// A drive that does not even say before a failed write which one it is (a dead
/// FUSE driver, `ntfs3` after an error) is known all the same: the others are
/// not in question, whether or not it keeps a journal.
#[test]
fn a_drive_that_never_says_which_one_it_is_puts_no_other_in_question() {
    const NAME: &str = "drives::a_drive_that_never_says_which_one_it_is_puts_no_other_in_question";
    let Some(told) = told() else {
        for errno in [libc::EINVAL, libc::ENOTCONN, libc::EIO] {
            for fails in [Fails::Flush, Fails::Write, Fails::Rename] {
                for journal in [false, true] {
                    let told = serde_json::to_string(&(errno, fails, journal)).unwrap();
                    in_a_process_of_its_own(NAME, &told);
                }
            }
        }
        return;
    };
    let (errno, fails, journal): (i32, Fails, bool) = serde_json::from_str(&told).unwrap();
    let mut by_the_kernel = 0;
    // From each question on, since a job stops where it cannot tell.
    for from in 1..40 {
        let bad = Drive {
            dead: Some((errno, from)),
            failing: Some(1),
            fails,
            journal,
            ..Drive::new()
        };
        let moved = Moved::new();
        let plan = moved.plan(Drive { dead: None, ..bad });
        moved.run(DriveFs::new(bad), JOB, &plan, &told);
        let there = block_on(LocalFs.device_of(&moved.to)).unwrap();
        for record in read_journal(&moved.world.state, JOB) {
            if let JournalRecord::DriveFailed { mount } = record {
                assert!(mount.dev.is_some(), "from {from}: {mount:?}");
                if mount.dev == there.dev {
                    assert!(mount.ids.contains(&there.mount_id.unwrap()), "{mount:?}");
                    by_the_kernel += 1;
                }
            }
        }
    }
    assert!(by_the_kernel > 0 || journal);
    // (Drives without a journal, like all of these.)
    let other = Moved::new();
    let healthy = Drive {
        mounted: 500_000,
        ..Drive::new()
    };
    let (report, _, _) = other.run(DriveFs::new(healthy), 990, &other.plan(healthy), &told);
    assert!(other.sources().is_empty(), "{report:?}");
}

/// A program that is killed at the end.
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The driver of a FUSE drive is killed, then what a job had left there is
/// tidied up: nothing was asked of the other drives, so a move to one of them
/// removes its source. Run by `scripts/data-safety-fuse.sh`, as root of a mount
/// namespace of its own.
#[test]
#[ignore = "needs a FUSE driver: scripts/data-safety-fuse.sh"]
fn a_dead_fuse_drive_puts_no_other_in_question() {
    const NAME: &str = "drives::a_dead_fuse_drive_puts_no_other_in_question";
    // (CI runs every ignored test of the suite.)
    let Ok(driver) = std::env::var("DUET_TEST_FUSE_DRIVER") else {
        eprintln!("skipped: DUET_TEST_FUSE_DRIVER is not set");
        return;
    };
    let Some(options) = told() else {
        in_a_process_of_its_own(NAME, "attr_timeout=1");
        in_a_process_of_its_own(NAME, "entry_timeout=0,attr_timeout=0");
        // The script looks for this line: a skipped test passes as well.
        println!("the dead driver was tried twice");
        return;
    };
    let world = World::new();
    let mount = |name: &str| {
        let (folder, at) = (
            world.root.join(format!("{name} folder")),
            world.root.join(name),
        );
        std::fs::create_dir(&folder).unwrap();
        std::fs::create_dir(&at).unwrap();
        let mut command = std::process::Command::new(&driver);
        command.arg("file").arg(&folder);
        let started = command.args(["-f", "-o", &options]).arg(&at).spawn();
        let mut driver = Killed(started.unwrap());
        let before = block_on(LocalFs.device_of(&vp(&world.root))).unwrap();
        while block_on(LocalFs.device_of(&vp(&at))).unwrap().dev == before.dev {
            assert!(driver.0.try_wait().unwrap().is_none(), "it ended");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        (driver, at)
    };
    let (bad, bad_at) = mount("bad");
    let (_good, good_at) = mount("good");
    let to = bad_at.join("a/b");
    std::fs::create_dir_all(&to).unwrap();
    let plan = |name: &str, to: &Path| {
        let from = world.root.join(name);
        write_file(&from.join("f"), &crate::harness::pattern(3, 50_000));
        let cancel = CancelToken::new();
        let options = PlanOptions::default();
        block_on(plan_move(&LocalFs, &[vp(&from)], &vp(to), options, &cancel)).unwrap()
    };
    let plan_of_first = plan("first", &to);
    let is_copy = |step: &duet_ops::Step| matches!(step, duet_ops::Step::CopyFile { .. });
    let copy = plan_of_first.steps.iter().position(is_copy).unwrap();
    let spec = ChildSpec {
        plan: plan_of_first,
        kind: JobKind::Move,
        job_id: JOB,
        state_dir: world.state.clone(),
        concurrency: 1,
        backend: Backend::Local,
        linger: false,
    };
    crash_at(&world, &spec, &format!("copy.before_publish@{copy}"));
    let dev = block_on(LocalFs.device_of(&vp(&bad_at))).unwrap().dev;
    drop(bad);
    let report = world.scan(JOB).expect("it was interrupted");
    assert!(!report.orphaned_partials.is_empty());
    // What was looked up before counts for a second.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let left = block_on(duet_ops::discard_orphaned_partials(
        &LocalFs,
        &report,
        &world.state,
    ));
    println!("{options}: {left:?}");
    let noted: Vec<_> = read_journal(&world.state, JOB)
        .into_iter()
        .filter_map(|record| match record {
            JournalRecord::DriveFailed { mount } => Some(mount),
            _ => None,
        })
        .collect();
    assert!(!noted.is_empty(), "the dead driver was not asked");
    assert!(noted.iter().all(|mount| mount.dev == dev), "{noted:?}");
    let fs = Arc::new(LocalFs);
    let next = run_job(
        fs,
        &world.state,
        990,
        JobKind::Move,
        plan("next", &good_at),
        1,
    );
    assert!(!world.root.join("next/f").exists(), "{next:?}");
    assert!(good_at.join("next/f").exists(), "{next:?}");
}

/// The number of a job is taken by another job's journal, so that its own has
/// the next one: crash, scan, resume and closing all go by that, and the other
/// job stays as it is.
#[test]
fn a_job_whose_number_is_taken_is_resumed_from_its_own_journal() {
    let drive = Drive {
        mounted: 330_000,
        ..Drive::new()
    };
    let moved = Moved::new();
    let spec = moved.spec(drive);
    let text = || std::fs::read(moved.world.state.join(format!("jobs/{JOB}.journal"))).unwrap();
    crash_at(&moved.world, &spec, "step.after_effect@2");
    let first = text();
    let other = Moved::new();
    let mut other_spec = other.spec(drive);
    other_spec.state_dir = moved.world.state.clone();
    crash_at(&other.world, &other_spec, "step.after_effect@5");
    assert_eq!(text(), first);

    let offered = || {
        let reports = duet_ops::JournalReader::scan(&moved.world.state).unwrap();
        let mut ids: Vec<_> = reports
            .into_iter()
            .filter(|report| report.needs_attention())
            .map(|report| report.job_id.0)
            .collect();
        ids.sort_unstable();
        ids
    };
    assert_eq!(offered(), [JOB, JOB + 1]);
    let report = moved.world.scan(JOB + 1).unwrap();
    assert_eq!(report.plan.steps, other_spec.plan.steps);
    // (The resume's own number is taken, too: by this very job.)
    assert_eq!(RESUME_JOB, JOB + 1);
    resume(&moved.world, Backend::Drive(drive), &report);
    assert_eq!(offered(), [JOB]);
    assert_eq!(text(), first);
    assert!(other.sources().is_empty() && other.all_arrived());
}

/// A resume after the drive was mounted again finishes the copies and keeps
/// every source; the same where it cannot be told (an older Linux, a journal
/// from before this was recorded). On the same mount, and on a drive that has
/// a journal, the move is finished.
#[test]
fn a_resume_on_a_drive_mounted_again_finishes_the_copies_and_keeps_the_sources() {
    let first = Drive {
        mounted: 40_000,
        ..Drive::new()
    };
    let old = Drive {
        old_linux: true,
        ..first
    };
    let sure = Drive {
        journal: true,
        ..first
    };
    for (began, resumed_on, forget, finishes) in [
        (first, first, false, true),
        (first, first.mounted_again(), false, false),
        (first, first, true, false),
        (old, old, false, false),
        (sure, sure.mounted_again(), false, true),
        (sure, sure, true, true),
    ] {
        let case = format!("{began:?}, {resumed_on:?}, older journal: {forget}");
        let moved = Moved::new();
        let spec = moved.spec(began);
        let step = spec.plan.steps.len() / 3;
        crash_at(&moved.world, &spec, &format!("step.after_effect@{step}"));
        if forget {
            forget_the_drives(&moved.world.state);
        }
        let left = moved.sources();
        assert!(!left.is_empty());
        let report = moved.world.scan(JOB).expect("a journal was written");
        let resumed = resume(&moved.world, Backend::Drive(resumed_on), &report);
        let resumed = resumed.report.expect("work was left");
        assert!(moved.all_arrived(), "{case}: {resumed:?}");
        if finishes {
            assert!(moved.sources().is_empty(), "{case}: {resumed:?}");
            continue;
        }
        assert_eq!(moved.sources(), left, "{case}: {resumed:?}");
        assert!(mentions(&resumed, "mounted again"), "{case}: {resumed:?}");
        // And what goes on after that does not know better.
        let rest = moved.world.scan(RESUME_JOB).expect("its journal is kept");
        let rest = plan_from_report(&rest.plan, &resumed);
        let (again, _, _) = moved.run(DriveFs::new(resumed_on), 990, &rest, &case);
        assert_eq!(moved.sources(), left, "{case}: {again:?}");
        // A new move does: it compares or copies all of it.
        let plan = moved.plan(resumed_on);
        let (last, _, _) = moved.run(DriveFs::new(resumed_on), 991, &plan, &case);
        assert!(moved.sources().is_empty(), "{case}: {last:?}");
    }
}

/// Makes the journals in `state` look as if from before `Plan::drives`.
fn forget_the_drives(state: &Path) {
    let mut found = false;
    for entry in std::fs::read_dir(state.join("jobs")).unwrap().flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let lines = text.lines().map(|line| {
            let mut record: serde_json::Value = serde_json::from_str(line).unwrap();
            found |= forget_in(&mut record);
            format!("{record}\n")
        });
        let text: String = lines.collect();
        std::fs::write(entry.path(), text).unwrap();
    }
    assert!(found, "no journal has them");
}

fn forget_in(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            let here = map.contains_key("steps") && map.remove("drives").is_some();
            map.values_mut().fold(here, |found, v| forget_in(v) | found)
        }
        serde_json::Value::Array(all) => {
            all.iter_mut().fold(false, |found, v| forget_in(v) | found)
        }
        _ => false,
    }
}

/// No journal alone is no reason to keep anything.
#[test]
fn a_move_on_a_healthy_drive_without_a_journal_is_not_held_up() {
    let moved = Moved::new();
    let drive = Drive {
        mounted: 50_000,
        ..Drive::new()
    };
    let report = run_to_end(&moved.world, &moved.spec(drive));
    assert!(report.skipped.is_empty(), "{report:?}");
    assert!(moved.sources().is_empty(), "{report:?}");
    assert!(moved.all_arrived());
}

/// Runs a job on `fs` that is given up when it waits for space: its report, and
/// then what the drive showed as free (`Some(None)`: not enough).
fn wait_or_fail(
    fs: Arc<dyn FileSystem>,
    state: &Path,
    job: u64,
    plan: Plan,
    kind: JobKind,
    resume_first: bool,
) -> (JobReport, Vec<Option<u64>>) {
    let journal = Journal::create(JobId(job), state).unwrap();
    block_on(async {
        let (events, mut told) = tokio::sync::mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let id = JobId(job);
        let run = duet_ops::execute(
            fs,
            id,
            kind,
            plan,
            journal,
            1,
            events,
            control.clone(),
            None,
        );
        let run = tokio::spawn(run);
        let mut waited = Vec::new();
        while let Some(event) = told.recv().await {
            if let JobEvent::QueuePausedForSpace { shows_free, .. } = event {
                waited.push(shows_free);
                match resume_first && waited.len() == 1 {
                    true => control.resume(),
                    false => control.cancel(),
                }
            }
        }
        (run.await.unwrap(), waited)
    })
}

const ALL: [To; 5] = [To::Write, To::CreateDir, To::Rename, To::Link, To::Symlink];

const PLENTY: Full = Full {
    to: To::Write,
    since_the_failure: false,
    free: 40 << 20,
    inodes: Some(1000),
    errno: libc::ENOSPC,
};

impl Moved {
    /// A job with a step of the kind that `to` is about.
    fn plan_with(&self, to: To, drive: Drive) -> Plan {
        if to != To::Rename {
            return self.plan(Drive {
                full: None,
                ..drive
            });
        }
        let here = real(&self.to).join("here");
        write_file(&here.join("old name"), b"kept");
        let there = real(&self.to).join("there");
        std::fs::create_dir_all(&there).unwrap();
        let from = [vp(&here.join("old name"))];
        let (options, cancel) = (PlanOptions::default(), CancelToken::new());
        let fs = DriveFs::new(Drive {
            full: None,
            failing: None,
            ..drive
        });
        block_on(plan_move(&fs, &from, &vp(&there), options, &cancel)).unwrap()
    }

    /// Runs it, and nothing may be lost or left lying around.
    fn try_on(&self, drive: Drive, job: u64, to: To, again: bool) -> (JobReport, Vec<Option<u64>>) {
        if to == To::Link {
            // Nothing in the way: what an earlier job left there would not be
            // replaced, and so no link be tried.
            std::fs::remove_dir_all(real(&self.to).join("src")).unwrap();
        }
        let plan = self.plan_with(to, drive);
        let before = self.world.capture();
        let fs = Arc::new(DriveFs::new(drive));
        let ran = wait_or_fail(fs, &self.world.state, job, plan, JobKind::Move, again);
        let after = self.world.capture();
        assert!(after.partials().is_empty(), "{:?}", after.partials());
        check_no_content_lost(&before, &after, &[]).unwrap_or_else(|why| panic!("{to:?}: {why}"));
        ran
    }
}

#[track_caller]
fn failed_as_a_broken_drive(to: To, (report, waited): &(JobReport, Vec<Option<u64>>)) {
    assert!(waited.is_empty(), "{to:?}: {waited:?}");
    let told = |failure: &&duet_ops::StepFailure| {
        failure.message.contains("shows 40.0 MB free")
            && failure.message.contains("check it for errors")
            || failure.message.starts_with(NOT_REPLACED)
    };
    assert!(report.errors.iter().any(|e| told(&e)), "{to:?}: {report:?}");
}

/// A drive without a journal on which a write failed says that it is full, and
/// shows room: no space that is freed would help, so nothing waits for any.
/// (Seen on ext2, ext4 without a journal and ntfs3.)
#[test]
fn a_broken_drive_that_says_it_is_full_fails_the_step_and_nothing_waits() {
    for (nth, to) in ALL.into_iter().enumerate() {
        let moved = Moved::new();
        let drive = Drive {
            mounted: 600_000 + 10 * nth as u64,
            failing: Some(1),
            // (Any that the plan has before the one that finds no room.)
            fails: match to {
                To::Rename => Fails::Rename,
                _ => Fails::CreateDir,
            },
            ..Drive::new()
        };
        // Another job found out.
        let plan = moved.plan_with(to, drive);
        let fs = Arc::new(DriveFs::new(drive));
        run_job(fs, &moved.world.state, JOB, JobKind::Move, plan, 1);
        assert!(moved.drive_failed_is_recorded(JOB), "{to:?}");
        let full = |full| Drive {
            failing: None,
            full: Some(Full { to, ..full }),
            ..drive
        };
        let ran = moved.try_on(full(PLENTY), 700, to, false);
        failed_as_a_broken_drive(to, &ran);
        if to == To::Symlink {
            assert!(moved.sources().contains(&"d/link"), "{ran:?}");
        }
        // Such a drive can show no room for a single file (ext2 does).
        let no_inodes = Full {
            inodes: Some(0),
            ..PLENTY
        };
        let ran = moved.try_on(full(no_inodes), 701, to, false);
        failed_as_a_broken_drive(to, &ran);
        // It is really full.
        let no_space = Full {
            free: 5000,
            ..PLENTY
        };
        let (report, waited) = moved.try_on(full(no_space), 702, to, false);
        assert_eq!(waited, [None], "{to:?}: {report:?}");
        // A quota is not the drive's word.
        let quota = Full {
            errno: libc::EDQUOT,
            ..PLENTY
        };
        let (report, waited) = moved.try_on(full(quota), 703, to, false);
        assert_eq!(waited, [Some(PLENTY.free)], "{to:?}: {report:?}");
        // Mounted again it is believed.
        let again = full(PLENTY).mounted_again();
        let (report, waited) = moved.try_on(again, 704, to, false);
        assert_eq!(waited, [Some(PLENTY.free)], "{to:?}: {report:?}");
        let no_inodes = full(no_inodes).mounted_again();
        let (report, waited) = moved.try_on(no_inodes, 705, to, false);
        assert_eq!(waited, [None], "{to:?}: {report:?}");
    }
}

/// The same within the job that finds out.
#[test]
fn a_drive_that_breaks_and_then_says_it_is_full_does_not_make_the_job_wait() {
    let moved = Moved::new();
    let drive = Drive {
        mounted: 610_000,
        failing: Some(2),
        full: Some(Full {
            to: To::Symlink,
            since_the_failure: true,
            ..PLENTY
        }),
        ..Drive::new()
    };
    let ran = moved.try_on(drive, JOB, To::Symlink, false);
    failed_as_a_broken_drive(To::Symlink, &ran);
}

/// Links and symlinks over ten files of the user's, on a drive that makes none, or
/// that makes them and cannot rename them: every file stays, whether the drive
/// was known to have failed or not, and whether the job waits or goes on.
#[test]
fn files_that_links_cannot_replace_stay() {
    let mut mounted = 680_000;
    for to in [To::Symlink, To::Link, To::Rename] {
        for (errno, known) in [libc::ENOSPC, libc::EIO]
            .into_iter()
            .flat_map(|errno| [(errno, false), (errno, true)])
        {
            mounted += 1;
            if known {
                let moved = Moved::new();
                let broken = Drive {
                    failing: Some(1),
                    fails: Fails::CreateDir,
                    ..Drive::sound(mounted)
                };
                let fs = Arc::new(DriveFs::new(broken));
                let state = &moved.world.state;
                run_job(fs, state, 710, JobKind::Move, moved.plan(broken), 1);
            }
            let world = World::with_second_device();
            let src = world.root.join("src");
            let into = world.far().join(MARKER);
            write_file(&src.join("a first"), b"one content");
            for i in 0..10 {
                let name = src.join(format!("n{i}"));
                if to == To::Symlink || (to == To::Rename && i % 2 == 0) {
                    std::os::unix::fs::symlink("x", &name).unwrap();
                } else {
                    std::fs::hard_link(src.join("a first"), &name).unwrap();
                }
                let old = format!("the user's file {i}");
                write_file(&into.join(format!("src/n{i}")), old.as_bytes());
            }
            let drive = Drive {
                full: Some(Full {
                    to,
                    errno,
                    ..PLENTY
                }),
                ..Drive::sound(mounted)
            };
            let options = PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            };
            let sound = DriveFs::new(Drive::sound(mounted));
            let (from, to_folder, cancel) = ([vp(&src)], vp(&into), CancelToken::new());
            let plan = plan_copy(&sound, &from, &to_folder, options, &cancel);
            let plan = block_on(plan).unwrap();
            // Of the names of one file the first is copied, not linked. (Not to a
            // drive that is known to have failed.)
            let copied = |name: &Path| {
                to == To::Link
                    && !known
                    && plan.steps.iter().any(
                        |step| matches!(step, duet_ops::Step::CopyFile { dest, .. } if *dest == vp(name)),
                    )
            };
            let copied: Vec<bool> = (0..10)
                .map(|i| copied(&into.join(format!("src/n{i}"))))
                .collect();
            let fs = Arc::new(DriveFs::new(drive));
            let (report, waited) = wait_or_fail(fs, &world.state, JOB, plan, JobKind::Copy, false);
            let what = format!("{to:?} {errno} {known}: {report:?}");
            assert_eq!(waited.is_empty(), errno == libc::EIO || known, "{what}");
            for (i, copied) in copied.into_iter().enumerate() {
                let now = std::fs::read(into.join(format!("src/n{i}"))).expect(&what);
                let old = match copied {
                    true => "one content".to_string(),
                    false => format!("the user's file {i}"),
                };
                assert_eq!(now, old.as_bytes(), "{what}");
            }
            assert!(world.capture().partials().is_empty(), "{what}");
            // The user's files are named, not those of Duet.
            let scratch = report.errors.iter().any(|e| e.message.contains(".duet-"));
            assert!(to == To::Rename || !scratch, "{what}");
        }
    }
}

/// Forty files of the user's below `into` that a job of `kind` replaces with
/// what is in `src`.
fn forty_replaced(world: &World, kind: &str, mounted: u64, options: PlanOptions) -> Plan {
    let src = world.root.join("src");
    let into = world.far().join(MARKER);
    write_file(&src.join("a first"), b"one content");
    for i in 0..40u64 {
        let name = src.join(format!("n{i:02}"));
        match (kind.ends_with("links"), i % 2) {
            (true, 0) => std::os::unix::fs::symlink("x", &name).unwrap(),
            (true, _) => std::fs::hard_link(src.join("a first"), &name).unwrap(),
            _ => write_file(&name, &crate::harness::pattern(i, 30_000)),
        }
        let old = format!("the user's file {i}");
        write_file(&into.join(format!("src/n{i:02}")), old.as_bytes());
    }
    let sound = DriveFs::new(Drive::sound(mounted));
    let (from, to, cancel) = ([vp(&src)], vp(&into), CancelToken::new());
    let plan = match kind.starts_with("move") {
        true => block_on(plan_move(&sound, &from, &to, options, &cancel)),
        false => block_on(plan_copy(&sound, &from, &to, options, &cancel)),
    };
    plan.unwrap()
}

/// How many of the forty old files are there, and how many are gone with
/// nothing in their place.
fn old_and_gone(world: &World) -> (usize, usize) {
    let (mut old, mut gone) = (0, 0);
    for i in 0..40 {
        let at = world.far().join(MARKER).join(format!("src/n{i:02}"));
        match std::fs::read(&at) {
            Ok(now) if now == format!("the user's file {i}").as_bytes() => old += 1,
            _ if at.symlink_metadata().is_err() => gone += 1,
            _ => {}
        }
    }
    (old, gone)
}

/// How many of them were replaced by something the report does not call done.
fn given_up_for_nothing(world: &World, report: &JobReport) -> usize {
    let is_lost = |i: &usize| {
        let at = world.far().join(MARKER).join(format!("src/n{i:02}"));
        let old = format!("the user's file {i}");
        report.errors.iter().any(|e| e.path == Some(vp(&at)))
            && std::fs::read(&at).ok() != Some(old.into_bytes())
    };
    (0..40).filter(is_lost).count()
}

const NOT_REPLACED: &str = "not replaced, and what was there is still there";

/// The steps refused because a write failed before; all in the same words.
fn refused(report: &JobReport) -> usize {
    let refused = report
        .errors
        .iter()
        .filter(|e| e.message.starts_with(NOT_REPLACED));
    let words: Vec<&str> = refused.map(|e| e.message.as_str()).collect();
    assert!(words.windows(2).all(|two| two[0] == two[1]), "{words:?}");
    // A drive that failed a write is not mounted again and used as if nothing had
    // been; and here it is this computer's own, which does not repair that itself.
    for said in &words {
        // (It can be the one the system runs from.)
        let check = said
            .find("check it for errors: unmount the drive")
            .or(said.find("check it for errors: first copy what you can't replace"));
        assert!(
            check.is_some() && check < said.find("Then try again"),
            "{said}"
        );
    }
    words.len()
}

/// One flush of the drive fails while files are being replaced: from then on
/// none is given up any more. What is gone is what had been replaced already
/// and was still to be flushed: at most one per copy made at once if each is
/// flushed on its own, and eight if they are flushed many at once, as they are by
/// default (new files by the thousand). Links are made one after another.
#[test]
fn after_a_failed_flush_nothing_more_is_replaced() {
    let mut mounted = 700_000;
    let mut worst = std::collections::BTreeMap::new();
    for (kind, durability) in [
        ("copy", Durability::PerFile),
        ("copy", Durability::Batched),
        ("move", Durability::Batched),
        ("copied links", Durability::Batched),
        ("move links", Durability::Batched),
    ] {
        for at_once in [1, 4] {
            // (By name: after the flushes of the content.)
            let in_groups = kind == "copy" && durability == Durability::Batched;
            let later = if in_groups { 40..62 } else { 41..45 };
            for failing in [1, 2, 5, 8, 20].into_iter().chain(later) {
                mounted += 1;
                let world = World::with_second_device();
                let options = PlanOptions {
                    default_conflict: ConflictPolicy::Overwrite,
                    durability,
                    ..PlanOptions::default()
                };
                let plan = forty_replaced(&world, kind, mounted, options);
                let drive = Drive {
                    failing: Some(failing),
                    ..Drive::sound(mounted)
                };
                let fs = Arc::new(DriveFs::new(drive));
                let job = match kind.starts_with("move") {
                    true => JobKind::Move,
                    false => JobKind::Copy,
                };
                let report = run_job(fs.clone(), &world.state, JOB, job, plan, at_once);
                let failed = fs.faults.failed.load(Ordering::SeqCst);
                let (old, gone) = old_and_gone(&world);
                let what =
                    format!("{kind} {durability:?} {at_once} {failing}: {old} {gone} {report:?}");
                assert!(failed || failing > 40, "{what}");
                // (A link that is not known to be on the drive stays there.)
                let lost = given_up_for_nothing(&world, &report);
                assert!(gone <= lost, "{what}");
                // The next group had not begun.
                if in_groups && lost > 0 {
                    assert_eq!(refused(&report), old, "{what}");
                }
                let most = worst.entry((kind, durability == Durability::PerFile, at_once));
                let most = most.or_insert(0);
                *most = lost.max(*most);
                assert!(refused(&report) <= old, "{what}");
                assert!(old >= 10 || failing > 8, "{what}");
                if durability == Durability::PerFile || kind == "move" {
                    assert!(refused(&report) + at_once >= old, "{what}");
                }
                assert!(world.capture().partials().is_empty(), "{what}");
                assert!(fs.gone_too_late.lock().unwrap().is_empty(), "{what}");
            }
        }
    }
    for ((kind, per_file, at_once), most) in worst {
        let allowed = match kind {
            // (Exactly eight, if the machine is not too busy to fill a group.)
            "copy" if !per_file => 1..=8,
            "copy" | "move" => 1..=at_once,
            _ => 1..=1,
        };
        assert!(allowed.contains(&most), "{kind} {at_once}: {most}");
    }
}

/// The same for copies that are flushed many at once, as they are by default:
/// if their content cannot be flushed, none has replaced anything.
#[test]
fn a_window_whose_content_was_not_flushed_replaces_nothing() {
    for (failing, at_once) in [(1, 1), (5, 1), (20, 4), (40, 4)] {
        let world = World::with_second_device();
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let plan = forty_replaced(&world, "copy", 710_000 + failing, options);
        let drive = Drive {
            failing: Some(failing),
            ..Drive::sound(710_000 + failing)
        };
        let fs = Arc::new(DriveFs::new(drive));
        let report = run_job(fs, &world.state, JOB, JobKind::Copy, plan, at_once);
        assert_eq!(old_and_gone(&world), (40, 0), "{report:?}");
        // All forty and the first. (Those flushed with it are not believed either.)
        assert_eq!(report.errors.len(), 41, "{report:?}");
        assert!(world.capture().partials().is_empty(), "{report:?}");
    }
}

/// A copy to a drive somebody mounted read-only fails, and says nothing about the
/// drive: files on it are replaced as soon as it can be written to, or at once
/// where it is mounted a second time.
#[test]
fn a_drive_mounted_read_only_on_purpose_has_not_failed() {
    crate::enospc::in_namespace("a_drive_mounted_read_only_on_purpose_has_not_failed");
}

/// The half in the namespace: `drive` is a mount of its own there.
pub fn read_only_on_purpose(drive: &Path) {
    let mount = |args: &[&str]| {
        let done = std::process::Command::new("mount").args(args).status();
        assert!(done.unwrap().success(), "{args:?}");
    };
    let world = World::new();
    let src = world.root.join("src");
    write_file(&src.join("n"), b"new");
    let there = drive.join(MARKER);
    write_file(&there.join("src/n"), b"old");
    let second = drive.with_file_name("second");
    std::fs::create_dir(&second).unwrap();
    let (at, second_at) = (drive.to_str().unwrap(), second.to_str().unwrap());
    let copy = |mounted: u64, into: &Path| {
        let fs = Arc::new(DriveFs::new(Drive::sound(mounted)));
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let cancel = CancelToken::new();
        let (from, to) = ([vp(&src)], vp(into));
        let plan = block_on(plan_copy(&*fs, &from, &to, options, &cancel)).unwrap();
        run_job(fs, &world.state, JOB, JobKind::Copy, plan, 1)
    };

    mount(&["--bind", at, second_at]);
    mount(&["-o", "remount,bind,ro", second_at]);
    let report = copy(1, &second.join(MARKER));
    assert!(mentions(&report, "Read-only"), "{report:?}");
    let report = copy(1, &there);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(std::fs::read(there.join("src/n")).unwrap(), b"new");

    mount(&["-o", "remount,bind,ro", at]);
    let report = copy(2, &there);
    assert!(mentions(&report, "Read-only"), "{report:?}");
    mount(&["-o", "remount,bind,rw", at]);
    let report = copy(2, &there);
    assert!(report.errors.is_empty(), "{report:?}");
}

/// Files that replace one and new ones in the same job, whichever flush fails:
/// no more is lost than without the new ones, and every file the report does not
/// name is whole.
#[test]
fn new_files_between_those_that_replace_one_change_nothing() {
    let mut mounted = 740_000;
    for at_once in [1, 4] {
        let mut most = 0;
        for failing in (1..80).step_by(7).chain(81..130) {
            mounted += 1;
            let world = World::with_second_device();
            let options = PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            };
            for i in 0..40u64 {
                let name = format!("src/n{i:02} is new");
                write_file(&world.root.join(name), &crate::harness::pattern(99, 30_000));
            }
            let plan = forty_replaced(&world, "copy", mounted, options);
            let drive = Drive {
                failing: Some(failing),
                ..Drive::sound(mounted)
            };
            let fs = Arc::new(DriveFs::new(drive));
            let report = run_job(fs.clone(), &world.state, JOB, JobKind::Copy, plan, at_once);
            let what = format!("{at_once} {failing}: {report:?}");
            let failed = fs.faults.failed.load(Ordering::SeqCst);
            assert_eq!(failed, !report.errors.is_empty(), "{what}");
            most = most.max(given_up_for_nothing(&world, &report));
            for entry in std::fs::read_dir(world.root.join("src")).unwrap() {
                let name = entry.unwrap().file_name();
                let at = world.far().join(MARKER).join("src").join(&name);
                assert!(
                    report.errors.iter().any(|e| e.path == Some(vp(&at)))
                        || std::fs::read(&at).ok()
                            == std::fs::read(world.root.join("src").join(&name)).ok(),
                    "{name:?} {what}"
                );
            }
            assert!(world.capture().partials().is_empty(), "{what}");
        }
        assert!((1..=8).contains(&most), "{at_once} at once: {most}");
    }
}

/// Killed while a group waits for its flush: every file is the old or the new
/// one. A resume cannot tell an old one from a damaged copy there: it leaves it
/// and says so.
#[test]
fn a_job_killed_while_a_group_is_flushed_is_gone_on_with() {
    for step in [1, 7, 20, 40] {
        let world = World::with_second_device();
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let mounted = 770_000 + step;
        let plan = forty_replaced(&world, "copy", mounted, options);
        let backend = Backend::Drive(Drive::sound(mounted));
        let spec = ChildSpec {
            plan,
            kind: JobKind::Copy,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 4,
            backend,
            linger: false,
        };
        crash_at(&world, &spec, &format!("copy.awaiting_entry_sync@{step}"));
        let into = world.far().join(MARKER).join("src");
        let is_new = |i: u64| {
            let now = std::fs::read(into.join(format!("n{i:02}"))).unwrap();
            let new = now == crate::harness::pattern(i, 30_000);
            assert!(new || now == format!("the user's file {i}").as_bytes());
            new
        };
        assert!((0..40).filter(|i| is_new(*i)).count() > 0, "step {step}");
        let report = world.scan(JOB).expect("a journal was written");
        let resumed = resume(&world, backend, &report).report;
        let resumed = resumed.expect("work was left");
        for i in 0..40 {
            let at = Some(vp(&into.join(format!("n{i:02}"))));
            let is_named = resumed.skipped.iter().any(|s| Some(&s.path) == at.as_ref());
            assert!(is_new(i) != is_named, "{i}: {resumed:?}");
        }
        assert!(resumed.errors.is_empty(), "{resumed:?}");
        assert!(world.capture().partials().is_empty(), "{resumed:?}");
    }
}

/// On ext4, btrfs and XFS one flush that fails says nothing about the next: files
/// are replaced as before, and what the report does not name is the new one.
#[test]
fn a_failed_flush_stops_no_replace_where_an_entry_is_only_a_name() {
    for at_once in [1, 4] {
        for failing in 1..60 {
            let world = World::with_second_device();
            let options = PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            };
            let mounted = 780_000 + 100 * at_once as u64 + failing;
            let mut plan = forty_replaced(&world, "copy", mounted, options);
            // Ten at a time, or all would be replaced before the first answer.
            let copies = plan.steps.iter().filter(|s| s.planned_bytes() == 30_000);
            let copies: Vec<_> = copies.cloned().collect();
            assert_eq!(copies.len(), 40);
            let into = world.far().join(MARKER).join("src");
            plan.steps.clear();
            for (i, ten) in copies.chunks(10).enumerate() {
                plan.steps.extend_from_slice(ten);
                plan.steps.push(duet_ops::Step::CreateDir {
                    dest: vp(&into.join(format!("made {i}"))),
                    mode: None,
                });
            }
            let drive = Drive {
                failing: Some(failing),
                whole_flush: true,
                journal: true,
                only_names: true,
                ..Drive::sound(mounted)
            };
            let fs = Arc::new(DriveFs::new(drive));
            let report = run_job(fs, &world.state, JOB, JobKind::Copy, plan, at_once);
            let what = format!("{at_once} {failing}: {report:?}");
            assert_eq!(refused(&report), 0, "{what}");
            let copied = report.files_completed;
            assert!(copied >= 30, "{what}");
            for i in 0..40u64 {
                let at = world.far().join(MARKER).join(format!("src/n{i:02}"));
                let now = std::fs::read(&at).unwrap();
                let is_named = report.errors.iter().any(|e| e.path == Some(vp(&at)));
                let is_old = now == format!("the user's file {i}").as_bytes();
                let is_new = now == crate::harness::pattern(i, 30_000);
                assert!(is_new || is_old && is_named, "{i} {what}");
            }
            assert!(world.capture().partials().is_empty(), "{what}");
        }
    }
}

/// A copy panics with a place in a group: the others do not wait for it, and the
/// job ends and names it.
#[test]
fn a_panic_in_a_group_does_not_hang_the_job() {
    for name in ["src/n05", "src/n20"] {
        let world = World::with_second_device();
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let plan = forty_replaced(&world, "copy", 790_000, options);
        let mut fs = DriveFs::new(Drive::sound(790_000));
        fs.panics_at = Some(name);
        let state = world.state.clone();
        let (ended, has_ended) = std::sync::mpsc::channel();
        let job = std::thread::spawn(move || {
            let report = run_job(Arc::new(fs), &state, JOB, JobKind::Copy, plan, 4);
            ended.send(report).unwrap();
        });
        let report = has_ended.recv_timeout(std::time::Duration::from_secs(30));
        let report = report.unwrap_or_else(|e| panic!("{name}: {e}"));
        job.join().unwrap();
        let its_own = |e: &&duet_ops::StepFailure| e.message.starts_with("a mistake in Duet");
        let named: Vec<_> = report.errors.iter().filter(its_own).collect();
        assert_eq!(named.len(), 1, "{name}: {report:?}");
        let path = named[0].path.as_ref().unwrap().to_string();
        assert!(path.ends_with(name), "{name}: {path}");
        assert_eq!(old_and_gone(&world).1, 0);
    }
}

/// That thread is nobody's to wait for: the files are flushed one by one.
#[test]
fn a_panic_in_the_flush_of_the_whole_drive_costs_nothing() {
    let world = World::with_second_device();
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let plan = forty_replaced(&world, "copy", 791_000, options);
    // (On a drive without a journal a flush that fails puts all in question.)
    let mut fs = DriveFs::new(Drive {
        whole_flush: true,
        journal: true,
        only_names: true,
        ..Drive::sound(791_000)
    });
    let panics = Arc::new(AtomicU64::new(0));
    fs.whole_flush_panics = Some(Arc::clone(&panics));
    let report = run_job(Arc::new(fs), &world.state, JOB, JobKind::Copy, plan, 4);
    assert!(panics.load(Ordering::SeqCst) > 0, "never asked");
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.left_open, None);
    assert_eq!(old_and_gone(&world), (0, 0));
}

/// A cancel just before a flush panics or a moment after: no source goes without
/// its copy, and "Re-run failed" and the next start agree on what is left.
#[test]
fn a_cancel_beside_a_panic_loses_nothing() {
    for (n, late) in [None, Some(0), Some(1), Some(3)].into_iter().enumerate() {
        for (m, at) in ["src/n02", "src/n19", "src/n38"].into_iter().enumerate() {
            let world = World::with_second_device();
            let options = PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            };
            // (Its flush fails: another drive for each.)
            let mounted = 792_000 + (10 * n + m) as u64;
            let plan = forty_replaced(&world, "move", mounted, options);
            let fs = DriveFs::new(Drive::sound(mounted));
            let control = ExecutionControl::new();
            let cancels = control.clone();
            let happens = move || {
                match late {
                    None => cancels.cancel(),
                    Some(ms) => drop(std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(ms));
                        cancels.cancel();
                    })),
                }
                panic!("the flush has a mistake in it");
            };
            *fs.meanwhile.lock().unwrap() = Some((at, Box::new(happens)));
            let journal = Journal::create(JobId(JOB), &world.state).unwrap();
            let (events, _told) = tokio::sync::mpsc::unbounded_channel();
            let report = block_on(duet_ops::execute(
                Arc::new(fs),
                JobId(JOB),
                JobKind::Move,
                plan.clone(),
                journal,
                4,
                events,
                control,
                None,
            ));
            let what = format!("{at}, {late:?}");
            let whole = |i: u64| {
                let read = |at: std::path::PathBuf| std::fs::read(at).ok();
                let new = Some(crate::harness::pattern(i, 30_000));
                read(world.root.join(format!("src/n{i:02}"))) == new
                    || read(world.far().join(MARKER).join(format!("src/n{i:02}"))) == new
            };
            assert!((0..40).all(whole), "{what}: {report:?}");
            // As after a flush that fails: at most what was being replaced just then.
            let gone = old_and_gone(&world).1;
            assert!(
                gone <= 4.min(given_up_for_nothing(&world, &report)),
                "{what}"
            );
            let offered = world.scan(JOB).unwrap().needs_attention();
            let open = offered.then_some(JobId(JOB));
            assert_eq!(report.left_open, open, "{what}: {report:?}");
            assert!(late.is_some() || report.was_cancelled, "{what}: {report:?}");
            let sound = DriveFs::new(Drive::sound(mounted));
            let again = block_on(duet_ops::run_again(&sound, &plan, &report, &world.state));
            if report.was_cancelled
                && let Ok(again) = &again
            {
                // Only what the report names. (Its removal and its times with it.)
                let name = |path: &VPath| path.inner().file_name().map(str::to_string);
                let named = report.errors.iter().filter_map(|e| e.path.as_ref());
                let named: Vec<_> = named
                    .chain(report.skipped.iter().map(|s| &s.path))
                    .map(name)
                    .collect();
                for step in &again.plan.steps {
                    let of = step.written_path().cloned().or_else(|| match step {
                        duet_ops::Step::Remove { target: at, .. }
                        | duet_ops::Step::Skip { path: at, .. } => Some(at.clone()),
                        _ => None,
                    });
                    let of = of.as_ref().map(name);
                    assert!(of.is_none_or(|of| named.contains(&of)), "{what}: {step:?}");
                }
            }
            if offered {
                let taken = again
                    .as_ref()
                    .is_ok_and(|again| again.goes_on_with.is_some())
                    || matches!(
                        again,
                        Err(duet_ops::NotAgain::AllDone | duet_ops::NotAgain::Cancelled)
                    );
                assert!(taken, "{what}: {again:?}");
            }
            assert!((0..40).all(whole), "{what}: {report:?}");
        }
    }
}

/// A flush that is told of a failed write and panics then: the kernel tells that
/// once, so the re-run's own flush is no answer, and no source goes. Found by the
/// audit.
#[test]
fn a_flush_that_panics_counts_as_one_that_failed() {
    let mut on_files = 0;
    for failing in [1, 5, 20, 41, 60, 90] {
        let world = World::with_second_device();
        let mounted = 793_000 + failing;
        let plan = forty_replaced(
            &world,
            "move",
            mounted,
            PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            },
        );
        let fs = DriveFs::new(Drive {
            failing: Some(failing),
            panics: true,
            ..Drive::sound(mounted)
        });
        let fs = Arc::new(fs);
        let report = run_job(
            fs.clone(),
            &world.state,
            JOB,
            JobKind::Move,
            plan.clone(),
            4,
        );
        if !fs.faults.failed.load(Ordering::SeqCst) {
            break;
        }
        on_files += 1;
        let left = || {
            (0..40)
                .filter(|i| world.root.join(format!("src/n{i:02}")).exists())
                .count()
        };
        let before = left();
        assert!(report.left_open.is_some(), "{failing}: {report:?}");
        let again = block_on(duet_ops::run_again(&*fs, &plan, &report, &world.state)).unwrap();
        run_job(fs, &world.state, RESUME_JOB, JobKind::Move, again.plan, 4);
        assert_eq!(left(), before, "{failing}: {report:?}");
    }
    assert!(on_files > 3);
}

/// The same where a file is written: in a write, at its end, and where the backend
/// makes the copy. The drive is on record, also for the next start.
#[test]
fn a_write_that_panics_counts_as_one_that_failed() {
    let cases = [
        (Fails::Write, 1),
        (Fails::Write, 20),
        (Fails::Commit, 1),
        (Fails::Commit, 20),
        // (No fault of the drive's: the copy itself panics.)
        (Fails::Rename, 0),
    ];
    for (nth, (fails, failing)) in cases.into_iter().enumerate() {
        let what = format!("{fails:?} {failing}");
        let world = World::with_second_device();
        let mounted = 797_000 + nth as u64;
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let plan = forty_replaced(&world, "move", mounted, options);
        let fs = DriveFs::new(Drive {
            fails,
            failing: Some(failing),
            panics: true,
            ..Drive::sound(mounted)
        });
        if failing == 0 {
            *fs.copying.lock().unwrap() = Some(Box::new(|| panic!("a mistake in a copy")));
        }
        let fs = Arc::new(fs);
        let kind = JobKind::Move;
        let report = run_job(fs.clone(), &world.state, JOB, kind, plan.clone(), 4);
        assert!(report.left_open.is_some(), "{what}: {report:?}");
        let on_record = serde_json::to_string(&world.scan(JOB).unwrap().plan.drives).unwrap();
        assert!(on_record.contains("\"failed\""), "{what}: {on_record}");
        let left = || {
            let at = |i: &u64| world.root.join(format!("src/n{i:02}")).exists();
            (0..40).filter(at).count()
        };
        let before = left();
        assert!(before > 0, "{what}");
        let again = block_on(duet_ops::run_again(&*fs, &plan, &report, &world.state)).unwrap();
        run_job(fs, &world.state, RESUME_JOB, kind, again.plan, 4);
        assert_eq!(left(), before, "{what}: {report:?}");
    }
}

/// The same in a window, which flushes what it holds open: the drive is on record.
#[test]
fn a_window_that_panics_puts_the_drive_on_record() {
    let mut inside = 0;
    for failing in [1, 5, 20] {
        let world = World::with_second_device();
        let mounted = 794_000 + failing;
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let plan = forty_replaced(&world, "copy", mounted, options);
        let fs = DriveFs::new(Drive {
            failing: Some(failing),
            panics: true,
            ..Drive::sound(mounted)
        });
        let fs = Arc::new(fs);
        let report = run_job(fs.clone(), &world.state, JOB, JobKind::Copy, plan, 4);
        assert!(fs.faults.failed.load(Ordering::SeqCst), "{failing}");
        inside += usize::from(fs.failed_at.lock().unwrap().is_none());
        assert!(report.left_open.is_some(), "{failing}: {report:?}");
        let drives = world.scan(JOB).unwrap().plan.drives;
        let drives = serde_json::to_string(&drives).unwrap();
        assert!(drives.contains("\"failed\""), "{failing}: {drives}");
    }
    assert!(inside > 0, "never a descriptor held by the window");
}

/// Folders take the place of forty files; a flush fails.
#[test]
fn a_failed_flush_costs_one_file_that_a_folder_replaced() {
    for failing in [1, 2, 3, 10, 40] {
        let world = World::with_second_device();
        let mut steps = Vec::new();
        for i in 0..40 {
            let at = world.far().join(MARKER).join(format!("src/n{i:02}"));
            write_file(&at, format!("the user's file {i}").as_bytes());
            steps.push(duet_ops::Step::CreateDir {
                dest: vp(&at),
                mode: None,
            });
        }
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let drive = Drive {
            failing: Some(failing),
            ..Drive::sound(750_000 + failing)
        };
        let fs = Arc::new(DriveFs::new(drive));
        let plan = Plan::new(steps, options);
        let report = run_job(fs, &world.state, JOB, JobKind::Copy, plan, 1);
        assert_eq!(given_up_for_nothing(&world, &report), 1, "{report:?}");
        assert_eq!(refused(&report), old_and_gone(&world).0, "{report:?}");
        assert!(refused(&report) >= 40 - failing as usize, "{report:?}");
    }
}

/// Forty copies are staged and replace their files eight at a time. A cancel
/// during the first flush leaves the others alone, and so does a pause until it ends.
#[test]
fn a_cancel_or_pause_does_not_wait_for_everything_that_is_staged() {
    for cancels in [true, false] {
        let world = World::with_second_device();
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let mounted = 760_000 + u64::from(cancels);
        let plan = forty_replaced(&world, "copy", mounted, options);
        let fs = DriveFs::new(Drive::sound(mounted));
        let control = ExecutionControl::new();
        let stops = control.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let has_stopped = Arc::clone(&stopped);
        // (Not of its scratch file.)
        let first = Box::new(move || {
            match cancels {
                true => stops.cancel(),
                false => stops.pause(),
            }
            has_stopped.store(true, Ordering::SeqCst);
        });
        *fs.meanwhile.lock().unwrap() = Some(("src/n", first));
        let journal = Journal::create(JobId(JOB), &world.state).unwrap();
        let (events, _told) = tokio::sync::mpsc::unbounded_channel();
        let report = block_on(async {
            let job = duet_ops::execute(
                Arc::new(fs),
                JobId(JOB),
                JobKind::Copy,
                plan,
                journal,
                2,
                events,
                control.clone(),
                None,
            );
            let looks = async {
                while !stopped.load(Ordering::SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let (old, gone) = old_and_gone(&world);
                control.resume();
                (old, gone)
            };
            let (report, (old, gone)) = tokio::join!(job, looks);
            // Those that had a place in the first group.
            assert!(
                (32..40).contains(&old) && gone == 0,
                "{old} {gone} {report:?}"
            );
            report
        });
        let (old, gone) = old_and_gone(&world);
        assert_eq!((old >= 32, gone), (cancels, 0), "{report:?}");
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(world.capture().partials().is_empty(), "{report:?}");
    }
}

/// While a copy is flushed, a write of another job to the same drive fails, and
/// only that job is told. The copy's own flushes say yes, and are not believed. One
/// that begins after that is.
#[test]
fn a_failed_write_another_job_was_told_of_counts_for_a_copy_under_way() {
    let mut mounted = 770_000;
    for durability in [Durability::Batched, Durability::PerFile] {
        for replaces in [false, true] {
            mounted += 1;
            let what = format!("{durability:?}, replaces: {replaces}");
            let world = World::with_second_device();
            let into = world.far().join(MARKER);
            std::fs::create_dir_all(into.join("src")).unwrap();
            let other_state = world.root.join("other state");
            std::fs::create_dir(&other_state).unwrap();
            let copy = |from: &str| {
                let options = PlanOptions {
                    default_conflict: ConflictPolicy::Overwrite,
                    durability,
                    ..PlanOptions::default()
                };
                let from = world.root.join(from);
                write_file(&from.join("n"), b"new");
                let (from, to, cancel) = ([vp(&from)], vp(&into), CancelToken::new());
                let sound = DriveFs::new(Drive::sound(mounted));
                block_on(plan_copy(&sound, &from, &to, options, &cancel)).unwrap()
            };
            let (plan, other, later) = (copy("src"), copy("other"), copy("later"));
            if replaces {
                write_file(&into.join("src/n"), b"old");
            }
            let fs = DriveFs::new(Drive::sound(mounted));
            let fails = Box::new(move || {
                let drive = Drive {
                    failing: Some(1),
                    fails: Fails::Write,
                    ..Drive::sound(mounted)
                };
                let other = std::thread::spawn(move || {
                    let fs = Arc::new(DriveFs::new(drive));
                    run_job(fs, &other_state, 771, JobKind::Copy, other, 1)
                });
                assert_eq!(other.join().unwrap().errors.len(), 1);
            });
            // (Not of its scratch file.)
            *fs.meanwhile.lock().unwrap() = Some(("src/n", fails));
            let fs = Arc::new(fs);
            let report = run_job(fs.clone(), &world.state, JOB, JobKind::Copy, plan, 1);
            assert!(fs.meanwhile.lock().unwrap().is_none(), "{what}");
            assert!(mentions(&report, "failed meanwhile"), "{what}: {report:?}");
            let fs = Arc::new(DriveFs::new(Drive::sound(mounted)));
            let report = run_job(fs, &world.state, 772, JobKind::Copy, later, 1);
            assert!(report.errors.is_empty(), "{what}: {report:?}");
        }
    }
}

/// What happens while a job is under way: another one fails to write to the same
/// drive, and is the only one that is told.
fn another_job_fails(world: &World, mounted: u64) -> Happens {
    let from = world.root.join("other");
    write_file(&from.join("n"), b"other");
    let state = world.root.join("other state");
    std::fs::create_dir(&state).unwrap();
    let drive = Drive {
        failing: Some(1),
        fails: Fails::Write,
        ..Drive::sound(mounted)
    };
    let (from, to) = ([vp(&from)], vp(&world.far().join(MARKER)));
    Box::new(move || {
        let other = std::thread::spawn(move || {
            let (options, cancel) = (PlanOptions::default(), CancelToken::new());
            let fs = Arc::new(DriveFs::new(drive));
            let plan = block_on(plan_copy(&*fs, &from, &to, options, &cancel)).unwrap();
            run_job(fs, &state, 771, JobKind::Copy, plan, 1)
        });
        assert_eq!(other.join().unwrap().errors.len(), 1);
    })
}

/// A plan for what is in `<root>/src`, onto the drive.
fn overwriting(world: &World, mounted: u64) -> Plan {
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let (from, to) = ([vp(&world.root.join("src"))], vp(&world.far().join(MARKER)));
    std::fs::create_dir_all(real(&to)).unwrap();
    let sound = DriveFs::new(Drive::sound(mounted));
    block_on(plan_copy(&sound, &from, &to, options, &CancelToken::new())).unwrap()
}

/// So it does for a link that took the place of a file.
#[test]
fn a_link_that_replaced_a_file_is_not_believed_after_a_failed_write_either() {
    for (mounted, hard) in [(775_000, false), (775_001, true)] {
        let world = World::with_second_device();
        let src = world.root.join("src");
        write_file(&src.join("a"), b"content");
        match hard {
            true => std::fs::hard_link(src.join("a"), src.join("n")).unwrap(),
            false => std::os::unix::fs::symlink("a", src.join("n")).unwrap(),
        }
        let into = world.far().join(MARKER).join("src");
        write_file(&into.join("n"), b"old");
        let plan = overwriting(&world, mounted);
        let fs = DriveFs::new(Drive::sound(mounted));
        let fails = another_job_fails(&world, mounted);
        // (Once the link is there: before, the old file stays.)
        let n = into.join("n");
        let fs = Arc::new(fs);
        *fs.replaced.lock().unwrap() = Some((n, fails));
        let report = run_job(fs.clone(), &world.state, JOB, JobKind::Copy, plan, 1);
        assert!(fs.replaced.lock().unwrap().is_none(), "hard: {hard}");
        let [error] = &report.errors[..] else {
            panic!("hard: {hard}: {report:?}");
        };
        assert!(error.message.contains("failed meanwhile"), "{report:?}");
        assert_eq!(error.path, Some(vp(&into.join("n"))));
    }
}

/// Copies of one job that begin after a write failed are believed: only the one
/// that was under way is not.
#[test]
fn a_failed_write_counts_only_for_the_copies_that_had_begun() {
    let world = World::with_second_device();
    let mounted = 776_000;
    for i in 0..5 {
        write_file(&world.root.join(format!("src/n{i}")), b"new");
    }
    let plan = overwriting(&world, mounted);
    let fs = Arc::new(DriveFs::new(Drive::sound(mounted)));
    *fs.copying.lock().unwrap() = Some(another_job_fails(&world, mounted));
    let report = run_job(fs.clone(), &world.state, JOB, JobKind::Copy, plan, 1);
    assert!(fs.copying.lock().unwrap().is_none());
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(mentions(&report, "failed meanwhile"), "{report:?}");
    assert_eq!(report.files_completed, 4, "{report:?}");
}

/// A drive hangs while one job flushes it. Another one that waits for its turn
/// can be cancelled all the same.
#[test]
fn a_job_that_waits_for_another_ones_flush_can_be_cancelled() {
    let world = World::with_second_device();
    let mounted = 777_000;
    write_file(&world.root.join("src/n"), b"new");
    let plan = overwriting(&world, mounted);
    let (other, other_state) = (plan.clone(), world.root.join("other state"));
    std::fs::create_dir(&other_state).unwrap();
    let (hangs, is_hanging) = std::sync::mpsc::channel();
    let (goes_on, waits) = std::sync::mpsc::channel::<()>();
    let fs = DriveFs::new(Drive::sound(mounted));
    let hang = Box::new(move || {
        hangs.send(()).unwrap();
        waits.recv().unwrap();
    });
    *fs.meanwhile.lock().unwrap() = Some(("src/n", hang));
    std::thread::scope(|threads| {
        let state = &world.state;
        let first = threads.spawn(|| run_job(Arc::new(fs), state, JOB, JobKind::Copy, plan, 1));
        is_hanging.recv().unwrap();
        let (ended, end) = std::sync::mpsc::channel();
        let (asks, is_next) = tokio::sync::oneshot::channel();
        let second = DriveFs::new(Drive::sound(mounted));
        *second.before_turn.lock().unwrap() = Some(Box::new(move || asks.send(()).unwrap()));
        threads.spawn(move || {
            let journal = Journal::create(JobId(771), &other_state).unwrap();
            let (events, _told) = tokio::sync::mpsc::unbounded_channel();
            let control = ExecutionControl::new();
            let report = block_on(async {
                let job = duet_ops::execute(
                    Arc::new(second),
                    JobId(771),
                    JobKind::Copy,
                    other,
                    journal,
                    1,
                    events,
                    control.clone(),
                    None,
                );
                let cancels = async {
                    // (All it does after that is wait.)
                    is_next.await.unwrap();
                    control.cancel();
                };
                tokio::join!(job, cancels).0
            });
            ended.send(report).unwrap();
        });
        let report = end.recv_timeout(std::time::Duration::from_secs(20));
        goes_on.send(()).unwrap();
        let report = report.expect("it ends while the first one hangs");
        assert_eq!(report.files_completed, 0, "{report:?}");
        assert!(report.errors.is_empty(), "{report:?}");
        let first = first.join().unwrap();
        assert!(first.errors.is_empty(), "{first:?}");
    });
    assert!(world.capture().partials().is_empty());
}

/// Nor is a file given up for a folder.
#[test]
fn a_file_stays_where_a_folder_should_go_after_a_failed_write() {
    let moved = Moved::new();
    let sound = Drive::sound(730_000);
    let broken = Drive {
        failing: Some(1),
        ..sound
    };
    let fs = Arc::new(DriveFs::new(broken));
    let state = &moved.world.state;
    run_job(fs, state, 710, JobKind::Move, moved.plan(broken), 1);

    let world = World::with_second_device();
    let at = world.far().join(MARKER).join("a folder");
    write_file(&at, b"the user's");
    let made = duet_ops::Step::CreateDir {
        dest: vp(&at),
        mode: None,
    };
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let plan = Plan::new(vec![made], options);
    let fs = Arc::new(DriveFs::new(sound));
    let report = run_job(fs, &world.state, JOB, JobKind::Copy, plan, 1);
    assert_eq!(refused(&report), 1, "{report:?}");
    assert_eq!(std::fs::read(&at).unwrap(), b"the user's");
}

/// A job after the one whose write failed gives nothing up either, until the
/// drive was mounted again. What is new is copied all the same.
#[test]
fn a_later_job_replaces_nothing_until_the_drive_is_mounted_again() {
    let world = World::with_second_device();
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let plan = forty_replaced(&world, "copy", 720_000, options);
    let sound = Drive::sound(720_000);
    let moved = Moved::new();
    let broken = Drive {
        failing: Some(1),
        ..sound
    };
    let fs = Arc::new(DriveFs::new(broken));
    run_job(
        fs,
        &moved.world.state,
        710,
        JobKind::Move,
        moved.plan(broken),
        1,
    );

    let run = |job, drive, plan: &Plan| {
        let fs = Arc::new(DriveFs::new(drive));
        run_job(fs, &world.state, job, JobKind::Copy, plan.clone(), 4)
    };
    let report = run(JOB, sound, &plan);
    assert_eq!(old_and_gone(&world), (40, 0), "{report:?}");
    assert_eq!(refused(&report), 40, "{report:?}");
    assert_eq!(report.errors.len(), 40, "{report:?}");
    assert!(report.skipped.is_empty(), "{report:?}");
    let new = world.far().join(MARKER).join("src/a first");
    assert_eq!(std::fs::read(new).unwrap(), b"one content");

    let options = plan.options;
    let again = forty_replaced(&world, "copy", 720_001, options);
    let report = run(RESUME_JOB, sound.mounted_again(), &again);
    assert_eq!(old_and_gone(&world), (0, 0), "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
}

/// Such a drive may not let go of what was staged on it: nothing waits, and what
/// the job gives up on there it names.
#[test]
fn a_copy_that_a_broken_drive_keeps_is_named_by_the_job_that_does_not_wait() {
    let mut named = 0;
    for failing in 1..=12 {
        let moved = Moved::new();
        let broken = Drive {
            mounted: 660_000 + failing,
            failing: Some(1),
            fails: Fails::CreateDir,
            ..Drive::new()
        };
        let state = &moved.world.state;
        let fs = Arc::new(DriveFs::new(broken));
        run_job(fs, state, 710, JobKind::Move, moved.plan(broken), 1);
        let full = Drive {
            failing: Some(failing),
            fails: Fails::Flush,
            errno: libc::ENOSPC,
            full: Some(Full {
                to: To::Nothing,
                ..PLENTY
            }),
            ..broken
        };
        let plan = moved.plan(full);
        let mut fs = DriveFs::new(full);
        fs.partials_stuck = true;
        let (report, waited) = wait_or_fail(Arc::new(fs), state, JOB, plan, JobKind::Move, false);
        let what = format!("flush {failing}: {report:?}");
        assert!(waited.is_empty(), "{what}");
        for partial in moved.world.capture().partials() {
            let partial = partial.file_name().unwrap().to_string_lossy();
            let partial = partial.replace(' ', "%20");
            let says = |e: &&duet_ops::StepFailure| e.message.contains(&partial);
            let says = &report.errors.iter().find(says).expect(&what).message;
            // (One that had its real name already is looked at by the user.)
            if !says.contains("What was under that name is now called") {
                assert!(says.contains("still there"), "{what}");
                let is_refused = says.starts_with(NOT_REPLACED);
                assert!(is_refused || says.contains("check it for errors"), "{what}");
                named += 1;
            }
        }
    }
    assert!(named > 0);
}

/// A drive that did nothing but run out of space, if only when it was flushed,
/// is believed, whatever it shows.
#[test]
fn a_drive_that_is_only_full_is_waited_for() {
    let moved = Moved::new();
    let drive = Drive {
        mounted: 620_000,
        failing: Some(1),
        errno: libc::ENOSPC,
        full: Some(Full {
            to: To::Symlink,
            since_the_failure: true,
            ..PLENTY
        }),
        ..Drive::new()
    };
    let (report, waited) = moved.try_on(drive, JOB, To::Symlink, true);
    assert!(moved.drive_failed_is_recorded(JOB), "{report:?}");
    assert_eq!(waited, [Some(PLENTY.free); 2], "{report:?}");
}

/// The flush of a window's copies, or of a folder, names a quota: the job waits,
/// also on a drive that failed before.
#[test]
fn a_quota_that_a_flush_reports_is_waited_for_on_a_broken_drive_too() {
    let (mut waits, mut others) = (0, 0);
    for (nth, whole_flush) in [false, true].into_iter().enumerate() {
        for kind in [JobKind::Copy, JobKind::Move] {
            for failing in 1..=12 {
                let moved = Moved::new();
                let broken = Drive {
                    mounted: 640_000
                        + 1000 * nth as u64
                        + 100 * u64::from(kind == JobKind::Move)
                        + failing,
                    failing: Some(1),
                    fails: Fails::CreateDir,
                    whole_flush,
                    ..Drive::new()
                };
                let state = &moved.world.state;
                let fs = Arc::new(DriveFs::new(broken));
                run_job(fs, state, 710, JobKind::Move, moved.plan(broken), 1);
                assert!(moved.drive_failed_is_recorded(710));
                let quota = Drive {
                    failing: Some(failing),
                    fails: Fails::Flush,
                    errno: libc::EDQUOT,
                    // (For what it shows.)
                    full: Some(Full {
                        to: To::Nothing,
                        ..PLENTY
                    }),
                    ..broken
                };
                let from = [vp(&moved.world.root.join("src"))];
                let options = PlanOptions {
                    default_conflict: ConflictPolicy::Overwrite,
                    ..PlanOptions::default()
                };
                let cancel = CancelToken::new();
                let plan = match kind {
                    JobKind::Copy => {
                        let sound = DriveFs::new(Drive {
                            failing: None,
                            ..quota
                        });
                        block_on(plan_copy(&sound, &from, &moved.to, options, &cancel)).unwrap()
                    }
                    _ => moved.plan(quota),
                };
                let fs = Arc::new(DriveFs::new(quota));
                let (report, waited) = wait_or_fail(fs, state, JOB, plan, kind, true);
                let what = format!("{kind:?}, {whole_flush}, flush {failing}: {report:?}");
                // (What is not replaced is so for the failure before.)
                let blamed = |e: &duet_ops::StepFailure| {
                    e.message.contains("check it for errors")
                        && !e.message.starts_with(NOT_REPLACED)
                };
                assert!(!report.errors.iter().any(blamed), "{what}");
                match waited.first() {
                    Some(first) => {
                        assert_eq!(*first, Some(PLENTY.free), "{what}");
                        waits += 1;
                    }
                    None => others += 1,
                }
            }
        }
    }
    assert!(waits > 5, "{waits} waited, {others} did not");
}

/// Duet was killed in between; the resume knows from the journal.
#[test]
fn a_resume_on_a_broken_drive_that_says_it_is_full_does_not_wait() {
    let moved = Moved::new();
    let drive = Drive {
        mounted: 630_000,
        failing: Some(1),
        ..Drive::new()
    };
    crash_at(
        &moved.world,
        &moved.spec(drive),
        "journal.drive_failed.after_fsync@0",
    );
    let report = moved.world.scan(JOB).expect("a journal was written");
    let to = To::Symlink;
    let full = Drive {
        failing: None,
        full: Some(Full { to, ..PLENTY }),
        ..drive
    };
    let resumed = resume(&moved.world, Backend::Drive(full), &report);
    let resumed = resumed.report.expect("work was left");
    failed_as_a_broken_drive(to, &(resumed, Vec::new()));
    assert_eq!(moved.sources(), NAMES);
}
