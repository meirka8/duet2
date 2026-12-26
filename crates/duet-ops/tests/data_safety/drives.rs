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
    Journal, JournalRecord, Plan, PlanOptions, plan_copy, plan_from_report, plan_move,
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
    Backend, ChildSpec, JOB, RESUME_JOB, World, block_on, crash_at, resume, run_job, run_to_end,
    vp, write_file,
};
use crate::model::{check_no_content_lost, read_journal, real};

/// Every path with a component that starts like this is on the drive.
pub const MARKER: &str = "duet-drive";

/// Linux gives out ids from here on once only (6.8); before, small ones, again
/// and again.
const UNIQUE: u64 = 1 << 31;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fails {
    Flush,
    /// To an open file, so that no copy is left to the kernel.
    Write,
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
    pub full: Option<Full>,
    /// Its volume ID, where it is asked for what names it (0: it has none).
    /// `None`: it does not count as a drive of this computer.
    pub id: Option<u64>,
    /// How often a device was plugged in.
    pub attached: Option<u64>,
    pub at_the_end: AtTheEnd,
    /// Folders on it have but a lent number (FAT, exFAT).
    pub lent: bool,
}

/// What it does when all of it is to be written out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AtTheEnd {
    Flush,
    Fail,
    /// Takes so many seconds for it.
    TakeLong(u64),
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
    pub fn new() -> Drive {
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
            full: None,
            id: None,
            attached: None,
            at_the_end: AtTheEnd::Flush,
            lent: false,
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
        Err(std::io::Error::from_raw_os_error(self.errno))
    }
}

pub type Happens = Box<dyn FnOnce() + Send>;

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
    /// After so many flushes of it.
    not_yet: AtomicU64,
    /// What happens once something has this name in the place of what was there.
    replaced: Mutex<Option<(std::path::PathBuf, Happens)>>,
    /// What happens when the first file is copied.
    copying: Mutex<Option<Happens>>,
    /// What happens when a flush window asks whether it needs the drive's turn.
    before_turn: Mutex<Option<Happens>>,
    /// The copy that gets this name panics then.
    panics_at: Option<&'static str>,
    /// Since then: how often it was mounted again, whether it is unmounted now, and
    /// whether another one is in its place.
    pub again: AtomicU64,
    /// It was plugged in somewhere else: that changes its device number.
    pub plug: AtomicU64,
    pub away: AtomicBool,
    pub another: AtomicBool,
    /// It does not say which one it is.
    pub nameless: AtomicBool,
    /// While set, it does not answer that at all.
    pub hangs: AtomicBool,
    /// It is mounted anew each time.
    pub restless: AtomicBool,
    /// So many ms it needs for that; how many ask it now, and did at most.
    pub slow: AtomicU64,
    pub asking: AtomicU64,
    pub asked_at_once: AtomicU64,
    /// What happens when somebody asks which drive it is.
    pub when_asked: Mutex<Option<Happens>>,
    /// Not the first so many times.
    pub not_when_asked: AtomicU64,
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
            not_yet: AtomicU64::new(0),
            copying: Mutex::default(),
            before_turn: Mutex::default(),
            replaced: Mutex::default(),
            panics_at: None,
            again: AtomicU64::new(0),
            plug: AtomicU64::new(0),
            away: AtomicBool::new(false),
            another: AtomicBool::new(false),
            nameless: AtomicBool::new(false),
            hangs: AtomicBool::new(false),
            restless: AtomicBool::new(false),
            slow: AtomicU64::new(0),
            asking: AtomicU64::new(0),
            asked_at_once: AtomicU64::new(0),
            when_asked: Mutex::default(),
            not_when_asked: AtomicU64::new(0),
        }
    }

    fn is_there(&self, p: &VPath) -> bool {
        on_drive(p) && !self.away.load(Ordering::SeqCst)
    }

    fn shift(&self, p: &VPath, meta: &mut Metadata) {
        if on_drive(p) {
            meta.dev = meta
                .dev
                .map(|dev| dev ^ 0x3c3c_0000_0000 ^ self.plug.load(Ordering::SeqCst));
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
        let less = |left: u64| left.checked_sub(1);
        let is_now = |of: &str| {
            p.to_string().contains(of)
                && self
                    .not_yet
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, less)
                    .is_err()
        };
        if let Some((_, happens)) = meanwhile.take_if(|(of, _)| is_now(of)) {
            happens();
        }
        drop(meanwhile);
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
        if self.drive.fails == Fails::Write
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
        self.flush(p)?;
        LocalFs.sync_fs(p).await?;
        let device = self.stat(p, true).await?.dev;
        Ok(SyncFsOutcome::Synced { device })
    }
    async fn flush_drive(&self, p: &VPath) -> VfsResult<()> {
        assert!(on_drive(p), "{p}: a drive with a journal needs none");
        match self.drive.at_the_end {
            AtTheEnd::Flush => self.sync(p).await,
            AtTheEnd::Fail => {
                let happens = self.meanwhile.lock().unwrap().take();
                if let Some((_, happens)) = happens {
                    happens();
                }
                let e = std::io::Error::from_raw_os_error(libc::EIO);
                Err(Box::new(VfsError::from_io(e)))
            }
            AtTheEnd::TakeLong(seconds) => {
                std::thread::sleep(std::time::Duration::from_secs(seconds));
                Ok(())
            }
        }
    }
    async fn entry_identity(&self, p: &VPath) -> VfsResult<duet_vfs::EntryIdentity> {
        let mut entry = LocalFs.entry_identity(p).await?;
        if on_drive(p) {
            entry.dev = entry
                .dev
                .map(|dev| dev ^ 0x3c3c_0000_0000 ^ self.plug.load(Ordering::SeqCst));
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
    async fn numbers_are_lent(&self, p: &VPath) -> bool {
        self.drive.lent && on_drive(p) || LocalFs.numbers_are_lent(p).await
    }
    async fn drive_of(&self, p: &VPath) -> VfsResult<duet_vfs::Drive> {
        let less = |left: u64| left.checked_sub(1);
        if on_drive(p)
            && self
                .not_when_asked
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, less)
                .is_err()
        {
            // (It can panic, not under the lock.)
            let happens = self.when_asked.lock().unwrap().take();
            if let Some(happens) = happens {
                happens();
            }
        }
        if on_drive(p) {
            if self.restless.load(Ordering::SeqCst) {
                self.again.fetch_add(1, Ordering::SeqCst);
            }
            let asking = self.asking.fetch_add(1, Ordering::SeqCst) + 1;
            self.asked_at_once.fetch_max(asking, Ordering::SeqCst);
            let ms = self.slow.load(Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            while self.hangs.load(Ordering::SeqCst) {
                // As the system calls of `LocalFs` do, which block the thread.
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            self.asking.fetch_sub(1, Ordering::SeqCst);
        }
        let mount = self.device_of(p).await?;
        let another = u64::from(self.another.load(Ordering::SeqCst));
        let again = self.again.load(Ordering::SeqCst);
        let id = self.drive.id.filter(|_| self.is_there(p));
        Ok(match id.map(|id| id + another) {
            None => duet_vfs::Drive::None,
            Some(id) => duet_vfs::Drive::Is(duet_vfs::OnDrive {
                mount,
                journal_is_certain: self.drive.journal,
                id: (id > 0 && !self.nameless.load(Ordering::SeqCst)).then(|| duet_vfs::DriveId {
                    uuid: format!("{id:08X}"),
                    size: 1 << 30,
                }),
                attached: self.drive.attached.map(|attached| attached + again),
            }),
        })
    }
    async fn device_of(&self, p: &VPath) -> VfsResult<DeviceIdentity> {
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
        let mounted = self.drive.mounted + self.again.load(Ordering::SeqCst);
        Ok(match self.is_there(p) {
            false => found,
            true => DeviceIdentity {
                dev: found
                    .dev
                    .map(|dev| dev ^ 0x3c3c_0000_0000 ^ self.plug.load(Ordering::SeqCst)),
                mount_id: Some(match self.drive.old_linux {
                    true => mounted,
                    false => UNIQUE + mounted,
                }),
            },
        })
    }
}

/// Files, one of them empty, folders, links: every way a source can go.
pub struct Moved {
    pub world: World,
    pub to: VPath,
}

pub const NAMES: [&str; 8] = [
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
    pub fn new() -> Moved {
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

    pub fn plan(&self, drive: Drive) -> Plan {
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
    pub fn run(&self, fs: DriveFs, job: u64, plan: &Plan, what: &str) -> (JobReport, bool, u64) {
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

    pub fn sources(&self) -> Vec<&'static str> {
        let there = |name: &&str| {
            let at = self.world.root.join("src").join(name);
            at.symlink_metadata().is_ok()
        };
        NAMES.into_iter().filter(there).collect()
    }

    pub fn all_arrived(&self) -> bool {
        let to = real(&self.to).join("src");
        NAMES
            .iter()
            .all(|name| to.join(name).symlink_metadata().is_ok())
    }

    pub fn spec(&self, drive: Drive) -> ChildSpec {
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
        .args(["--exact", name, "--nocapture", "--include-ignored"])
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
pub fn forget_the_drives(state: &Path) {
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
        // And the folder: something is missing on the drive, which can be its name.
        assert_eq!(report.errors.len(), 42, "{report:?}");
        let of_folders = |e: &&duet_ops::StepFailure| e.message.contains("failed meanwhile");
        let folders = report.errors.iter().filter(of_folders);
        let folders = folders.filter(|e| e.message.contains("was created but"));
        assert_eq!(folders.count(), 1, "{report:?}");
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
        // (In the order the folder lists them the first can be the one that replaces
        // nothing.)
        let first = into.join("a first").exists();
        assert!(first || (0..40).any(is_new), "step {step}");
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
/// job ends as it does anywhere else.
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
            let run = || run_job(Arc::new(fs), &state, JOB, JobKind::Copy, plan, 4);
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
            ended.send(run.is_err()).unwrap();
        });
        let panicked = has_ended.recv_timeout(std::time::Duration::from_secs(30));
        assert_eq!(panicked, Ok(true), "{name}");
        job.join().unwrap();
        assert_eq!(old_and_gone(&world).1, 0);
    }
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
            let (ends, ended) = std::sync::mpsc::channel();
            let fails = Box::new(move || {
                let drive = Drive {
                    failing: Some(1),
                    fails: Fails::Write,
                    ..Drive::sound(mounted)
                };
                let fs = Arc::new(DriveFs::new(drive));
                let faults = Arc::clone(&fs.faults);
                // (Its end waits for this very flush.)
                let other = std::thread::spawn(move || {
                    run_job(fs, &other_state, 771, JobKind::Copy, other, 1)
                });
                while !faults.failed.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
                ends.send(other).unwrap();
            });
            // (Not of its scratch file.)
            *fs.meanwhile.lock().unwrap() = Some(("src/n", fails));
            let fs = Arc::new(fs);
            let report = run_job(fs.clone(), &world.state, JOB, JobKind::Copy, plan, 1);
            assert!(fs.meanwhile.lock().unwrap().is_none(), "{what}");
            assert!(mentions(&report, "failed meanwhile"), "{what}: {report:?}");
            let others = ended.recv().unwrap().join().unwrap();
            assert!(!others.errors.is_empty(), "{what}: {others:?}");
            let fs = Arc::new(DriveFs::new(Drive::sound(mounted)));
            let report = run_job(fs, &world.state, 772, JobKind::Copy, later, 1);
            assert!(report.errors.is_empty(), "{what}: {report:?}");
        }
    }
}

/// Another job on the drive: its copy of one file. A flush of it takes a while
/// (`happens`) and is then told that a write failed: the one at the end of the job, or
/// that of the file; or of none.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Told {
    AtItsEnd,
    OfItsFile,
    Nothing,
}

fn another_job(
    moved: &Moved,
    drive: Drive,
    told: Told,
    happens: Happens,
) -> std::thread::JoinHandle<JobReport> {
    let state = moved.world.root.join("other state");
    std::fs::create_dir(&state).unwrap();
    write_file(&moved.world.root.join("another"), b"of the other job");
    let drive = Drive {
        id: (told == Told::AtItsEnd).then_some(0xABCD),
        at_the_end: AtTheEnd::Fail,
        failing: (told == Told::OfItsFile).then_some(1),
        ..drive
    };
    let options = PlanOptions {
        // (Then it waits for nobody before the flush at its end.)
        durability: match told {
            Told::AtItsEnd => Durability::None,
            _ => Durability::PerFile,
        },
        ..PlanOptions::default()
    };
    let from = [vp(&moved.world.root.join("another"))];
    let sound = DriveFs::new(Drive {
        failing: None,
        ..drive
    });
    let cancel = CancelToken::new();
    let plan = block_on(plan_copy(&sound, &from, &moved.to, options, &cancel)).unwrap();
    let fs = DriveFs::new(drive);
    let of = match told {
        Told::AtItsEnd => "nothing else",
        _ => "another",
    };
    *fs.meanwhile.lock().unwrap() = Some((of, happens));
    std::thread::spawn(move || run_job(Arc::new(fs), &state, 773, JobKind::Copy, plan, 1))
}

/// While a move is flushing, a flush of another job is told of a write that failed,
/// and needs a while before it says so. The move's own flushes say yes, and nothing
/// goes before the other has answered.
#[test]
fn a_move_waits_for_the_flushes_of_other_jobs_before_it_removes_anything() {
    let mut mounted = 780_000;
    for told in [Told::AtItsEnd, Told::OfItsFile, Told::Nothing] {
        for (only_links, concurrency) in [(false, 1), (false, 8), (true, 1)] {
            mounted += 1;
            let what = format!("{told:?}, only links: {only_links}, {concurrency} at once");
            let moved = Moved::new();
            if only_links {
                for name in ["a.bin", "d/b.bin", "d/empty.bin", "d/hard", "e"] {
                    let at = moved.world.root.join("src").join(name);
                    std::fs::remove_file(&at)
                        .or_else(|_| std::fs::remove_dir_all(&at))
                        .unwrap();
                }
            }
            let sources = moved.sources();
            let drive = Drive::sound(mounted);
            let plan = moved.plan(drive);
            let (begins, begun) = std::sync::mpsc::channel();
            let other = another_job(
                &moved,
                drive,
                told,
                Box::new(move || {
                    begins.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                }),
            );
            begun.recv().unwrap();
            let fs = Arc::new(DriveFs::new(drive));
            let state = &moved.world.state;
            let report = run_job(fs, state, JOB, JobKind::Move, plan, concurrency);
            let others = other.join().unwrap();
            assert_eq!(others.errors.len(), usize::from(told == Told::OfItsFile));
            if told == Told::Nothing {
                assert!(report.errors.is_empty(), "{what}: {report:?}");
                assert_eq!(moved.sources(), Vec::<&str>::new(), "{what}: {report:?}");
            } else {
                assert_eq!(moved.sources(), sources, "{what}: {report:?}");
                assert!(!report.errors.is_empty(), "{what}: {report:?}");
            }
        }
    }
}

/// The same where the copies were made by an earlier job, and are only compared:
/// the re-run removes no source.
#[test]
fn a_rerun_waits_for_the_flushes_of_other_jobs_before_it_removes_anything() {
    for (mounted, told) in [(785_001, Told::AtItsEnd), (785_002, Told::Nothing)] {
        let moved = Moved::new();
        let sources = moved.sources();
        let drive = Drive::sound(mounted);
        let plan = moved.plan(drive);
        let mut first = DriveFs::new(drive);
        first.sources_stuck = true;
        let state = &moved.world.state;
        let report = run_job(Arc::new(first), state, JOB, JobKind::Move, plan.clone(), 1);
        assert_eq!(moved.sources(), sources, "the premise");
        assert!(moved.all_arrived(), "the premise");
        let rerun = plan_from_report(&plan, &report);
        let (begins, begun) = std::sync::mpsc::channel();
        let happens = Box::new(move || {
            begins.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1500));
        });
        let other = another_job(&moved, drive, told, happens);
        begun.recv().unwrap();
        let fs = Arc::new(DriveFs::new(drive));
        let report = run_job(fs, state, RESUME_JOB, JobKind::Move, rerun, 1);
        other.join().unwrap();
        let left = match told {
            Told::Nothing => Vec::new(),
            _ => sources,
        };
        assert_eq!(moved.sources(), left, "{told:?}: {report:?}");
    }
}

/// Killed after a file was in its place and before the journal said so: a resume leaves
/// that copy out as done only if no other flush was told of a write that failed.
#[test]
fn a_resume_waits_for_the_flushes_of_other_jobs_before_it_calls_a_copy_done() {
    for (mounted, told) in [(787_001, Told::AtItsEnd), (787_002, Told::Nothing)] {
        let moved = Moved::new();
        let drive = Drive::sound(mounted);
        let plan = moved.plan(drive);
        let copies = |step: &duet_ops::Step| matches!(step, duet_ops::Step::CopyFile { .. });
        let copy = plan.steps.iter().position(copies).unwrap() as u32;
        let at = format!("step.after_effect@{copy}");
        crash_at(&moved.world, &moved.spec(drive), &at);
        let report = moved.world.scan(JOB).unwrap();
        assert!(report.incomplete_steps.contains(&copy), "the premise");
        let (begins, begun) = std::sync::mpsc::channel();
        let happens = Box::new(move || {
            begins.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1500));
        });
        let other = another_job(&moved, drive, told, happens);
        begun.recv().unwrap();
        let fs = DriveFs::new(drive);
        let resume = duet_ops::prepare_resume(&fs, &report, &moved.world.state);
        let resume = block_on(resume).unwrap();
        other.join().unwrap();
        let is_done = resume.already_applied.contains(&copy);
        assert_eq!(is_done, told == Told::Nothing, "{resume:?}");
    }
}

/// The flush that is told begins during any flush of a copy, also its last: that copy is
/// not believed, whether it was just made, is compared, or is looked at by a resume.
#[test]
fn a_flush_that_begins_during_that_of_a_copy_counts_for_it() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum By {
        Move,
        Rerun,
        Resume,
    }
    let mut mounted = 788_000;
    for by in [By::Move, By::Rerun, By::Resume] {
        for flushes in 0.. {
            mounted += 1;
            let what = format!("{by:?}, after {flushes} flushes");
            let moved = Arc::new(Moved::new());
            let drive = Drive::sound(mounted);
            let state = moved.world.state.clone();
            let mut plan = moved.plan(drive);
            let is_it = |step: &duet_ops::Step| {
                matches!(step, duet_ops::Step::CopyFile { dest, .. }
                    if dest.to_string().ends_with("src/a.bin"))
            };
            let copy = plan.steps.iter().position(is_it).unwrap() as u32;
            match by {
                By::Move => {}
                By::Rerun => {
                    let mut first = DriveFs::new(drive);
                    first.sources_stuck = true;
                    let first = Arc::new(first);
                    let report = run_job(first, &state, JOB, JobKind::Move, plan.clone(), 1);
                    plan = plan_from_report(&plan, &report);
                }
                By::Resume => {
                    let at = format!("step.after_effect@{copy}");
                    crash_at(&moved.world, &moved.spec(drive), &at);
                }
            }
            let fs = DriveFs::new(drive);
            fs.not_yet.store(flushes, Ordering::SeqCst);
            let (gives, given) = std::sync::mpsc::channel();
            let of = Arc::clone(&moved);
            let begins = Box::new(move || {
                let (begins, begun) = std::sync::mpsc::channel();
                let takes_a_while = Box::new(move || {
                    begins.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(400));
                });
                // (It plans, which this thread cannot: it is one of the runtime's.)
                let other = std::thread::spawn(move || {
                    another_job(&of, drive, Told::AtItsEnd, takes_a_while)
                });
                gives.send(other.join().unwrap()).unwrap();
                begun.recv().unwrap();
            });
            *fs.meanwhile.lock().unwrap() = Some(("src/a.bin", begins));
            let fs = Arc::new(fs);
            let is_believed = if by == By::Resume {
                let report = moved.world.scan(JOB).unwrap();
                let resume = duet_ops::prepare_resume(&*fs, &report, &state);
                let resume = block_on(resume).unwrap();
                resume.already_applied.contains(&copy)
            } else {
                run_job(fs.clone(), &state, RESUME_JOB, JobKind::Move, plan, 1);
                !moved.sources().contains(&"a.bin")
            };
            let Ok(other) = given.try_recv() else {
                assert!(flushes > 0, "{what}: the premise");
                assert!(is_believed, "{what}: there were no more");
                break;
            };
            other.join().unwrap();
            assert!(!is_believed, "{what}");
        }
    }
}

/// It does not wait for that once it is cancelled.
#[test]
fn a_cancelled_move_does_not_wait_for_the_flushes_of_other_jobs() {
    let moved = Moved::new();
    let sources = moved.sources();
    let drive = Drive::sound(790_000);
    let plan = moved.plan(drive);
    let (begins, begun) = std::sync::mpsc::channel();
    let (goes_on, may_go_on) = std::sync::mpsc::channel::<()>();
    let happens = Box::new(move || {
        begins.send(()).unwrap();
        let _ = may_go_on.recv_timeout(std::time::Duration::from_secs(30));
    });
    let other = another_job(&moved, drive, Told::Nothing, happens);
    begun.recv().unwrap();
    let journal = Journal::create(JobId(JOB), &moved.world.state).unwrap();
    let (events, _told) = tokio::sync::mpsc::unbounded_channel();
    let control = ExecutionControl::new();
    let took = block_on(async {
        let job = duet_ops::execute(
            Arc::new(DriveFs::new(drive)),
            JobId(JOB),
            JobKind::Move,
            plan,
            journal,
            1,
            events,
            control.clone(),
            None,
        );
        let cancel = async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            control.cancel();
            std::time::Instant::now()
        };
        let (_, cancelled) = tokio::join!(job, cancel);
        cancelled.elapsed()
    });
    goes_on.send(()).expect("the other still flushes");
    other.join().unwrap();
    assert!(took < std::time::Duration::from_secs(10), "{took:?}");
    assert_eq!(moved.sources(), sources);
}

/// What happens while a job is under way: another one fails to write to the same
/// drive, and is the only one that is told. (Its end can wait for what the first one is
/// doing at that moment.)
fn another_job_fails(
    world: &World,
    mounted: u64,
) -> (Happens, std::sync::mpsc::Receiver<JobReport>) {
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
    let (ends, ended) = std::sync::mpsc::channel();
    let fails = Box::new(move || {
        let fs = Arc::new(DriveFs::new(drive));
        let faults = Arc::clone(&fs.faults);
        std::thread::spawn(move || {
            let (options, cancel) = (PlanOptions::default(), CancelToken::new());
            let plan = block_on(plan_copy(&*fs, &from, &to, options, &cancel)).unwrap();
            let report = run_job(fs, &state, 771, JobKind::Copy, plan, 1);
            ends.send(report).unwrap();
        });
        while !faults.failed.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    });
    (fails, ended)
}

/// Its copy failed, and the folder it made is not believed either: something is missing
/// on the drive.
fn assert_only_its_copy_failed(ended: &std::sync::mpsc::Receiver<JobReport>) {
    let mut others = ended.recv().unwrap().errors;
    others.retain(|e| !e.message.contains("was created but could not be confirmed"));
    assert_eq!(others.len(), 1, "{others:?}");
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
        let (fails, ended) = another_job_fails(&world, mounted);
        // (Once the link is there: before, the old file stays.)
        let n = into.join("n");
        let fs = Arc::new(fs);
        *fs.replaced.lock().unwrap() = Some((n, fails));
        let report = run_job(fs.clone(), &world.state, JOB, JobKind::Copy, plan, 1);
        assert_only_its_copy_failed(&ended);
        assert!(fs.replaced.lock().unwrap().is_none(), "hard: {hard}");
        // (The folder is not believed either.)
        let folder = Some(vp(&into));
        let errors = report.errors.iter().filter(|e| e.path != folder);
        let errors: Vec<_> = errors.collect();
        let [error] = errors[..] else {
            panic!("hard: {hard}: {report:?}");
        };
        assert!(error.message.contains("failed meanwhile"), "{report:?}");
        assert_eq!(error.path, Some(vp(&into.join("n"))));
    }
}

/// Copies of one job that begin after a write failed are believed: only the one
/// that was under way is not. But for those in a folder this job had made before: that
/// can be what is missing, and they are lost with it.
#[test]
fn a_failed_write_counts_only_for_the_copies_that_had_begun() {
    for (mounted, in_a_new_folder) in [(776_000, false), (776_001, true)] {
        let world = World::with_second_device();
        let files = (0..5).map(|i| world.root.join(format!("src/n{i}")));
        let files: Vec<_> = files.collect();
        for file in &files {
            write_file(file, b"new");
        }
        let plan = match in_a_new_folder {
            true => overwriting(&world, mounted),
            false => {
                let to = vp(&world.far().join(MARKER));
                std::fs::create_dir_all(real(&to)).unwrap();
                let from: Vec<_> = files.iter().map(|file| vp(file)).collect();
                let sound = DriveFs::new(Drive::sound(mounted));
                let (options, cancel) = (PlanOptions::default(), CancelToken::new());
                block_on(plan_copy(&sound, &from, &to, options, &cancel)).unwrap()
            }
        };
        let fs = Arc::new(DriveFs::new(Drive::sound(mounted)));
        let (fails, ended) = another_job_fails(&world, mounted);
        *fs.copying.lock().unwrap() = Some(fails);
        let report = run_job(fs.clone(), &world.state, JOB, JobKind::Copy, plan, 1);
        assert_only_its_copy_failed(&ended);
        assert!(fs.copying.lock().unwrap().is_none());
        assert!(mentions(&report, "failed meanwhile"), "{report:?}");
        let (failed, copied) = if in_a_new_folder { (6, 0) } else { (1, 4) };
        assert_eq!(report.errors.len(), failed, "{report:?}");
        assert_eq!(report.files_completed, copied, "{report:?}");
    }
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
                let blamed = |e: &duet_ops::StepFailure| e.message.contains("check it for errors");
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
