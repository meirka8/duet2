// SPDX-License-Identifier: MIT
//! Copies out of an archive whose drive stops answering, or is slow while
//! somebody changes the archive: the thread that opens, reads, looks after or
//! closes the archive's file is blocked, as in a system call that does not
//! return. (Members that do not come although no thread is blocked:
//! `run_copy.rs`.)

mod common;
mod sevenz_support;
mod tar_util;
mod zip_support;

use std::future::Future;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use common::nested;
use duet_archive::{ArchiveLimits, register_builtin};
use duet_ops::{
    CancelToken, ConflictPrompt, ConflictResolution, ConflictResolver, ExecutionControl, JobId,
    JobKind, JobReport, Journal, PlanOptions, execute, plan_copy,
};
use duet_types::{Caps, MetaPatch, Metadata, MountId, Result, UnixPathBuf, VPath};
use duet_vfs::mount::{MountOptions, Vfs};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    LocalFs, Mode, MountTable, MountTableConfig, RemoveKind, RenameFlags, SyncHandle, VolumeStats,
    WriteOpts,
};
use futures_core::stream::BoxStream;
use sevenz_support::{B, E, sevenz};
use tar_util::{TarW, gz};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, ReadBuf};
use zip_support::{M, zip};

// ------------------------------------------------------------ the drive

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Open,
    Look,
    Read,
    Close,
}

type Act = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct State {
    /// How many calls of this kind, and bytes, still go through.
    until: Option<(Call, usize, usize)>,
    stuck: bool,
    /// Somebody does this before the call that comes after so many.
    act: Option<(usize, Act)>,
    waiting: usize,
}

/// What the archive's file is read through.
#[derive(Default)]
struct Drive {
    state: Mutex<State>,
    answers: Condvar,
    stuck: tokio::sync::Notify,
}

impl Drive {
    /// Before each call to the archive's file. Blocks its thread while the
    /// drive does not answer.
    fn call(&self, call: Call) {
        let mut state = self.state.lock().unwrap();
        match &mut state.act {
            Some((0, _)) => {
                let (_, act) = state.act.take().unwrap();
                // (It may panic.)
                drop(state);
                act();
                state = self.state.lock().unwrap();
            }
            Some((left, _)) => *left -= 1,
            None => {}
        }
        if let Some((kind, calls, bytes)) = &mut state.until
            && *kind == call
        {
            match calls {
                0 if *bytes == 0 => state.stuck = true,
                0 => {}
                _ => *calls -= 1,
            }
        }
        while state.stuck {
            state.waiting += 1;
            self.stuck.notify_one();
            state = self.answers.wait(state).unwrap();
            state.waiting -= 1;
        }
    }

    fn has_read(&self, n: usize) {
        if let Some((Call::Read, 0, bytes)) = &mut self.state.lock().unwrap().until {
            *bytes = bytes.saturating_sub(n);
        }
    }

    /// It stops answering at the call of this kind after `calls` more, and, for
    /// a read, `bytes` more. All calls hang from then on.
    fn sticks_at(&self, call: Call, calls: usize, bytes: usize) {
        self.state.lock().unwrap().until = Some((call, calls, bytes));
    }

    fn answers_again(&self) {
        let mut state = self.state.lock().unwrap();
        state.stuck = false;
        state.until = None;
        self.answers.notify_all();
    }

    fn waiting(&self) -> usize {
        self.state.lock().unwrap().waiting
    }
}

/// The threads are let go, or the end of a failed test would wait for them.
struct LetGo(Arc<Drive>);

impl Drop for LetGo {
    fn drop(&mut self) {
        self.0.answers_again();
    }
}

/// The disk, with the archive's file on the drive.
struct Disk {
    archive: VPath,
    drive: Arc<Drive>,
}

struct File {
    inner: Option<Box<dyn AsyncReadSeek>>,
    drive: Arc<Drive>,
}

impl File {
    fn inner(&mut self) -> Pin<&mut Box<dyn AsyncReadSeek>> {
        Pin::new(self.inner.as_mut().unwrap())
    }
}

impl Drop for File {
    fn drop(&mut self) {
        self.drive.call(Call::Close);
    }
}

impl AsyncRead for File {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.drive.call(Call::Read);
        // It gives little at a time.
        let n = buf.remaining().min(256 * 1024);
        let mut some = ReadBuf::new(buf.initialize_unfilled_to(n));
        let polled = self.inner().poll_read(cx, &mut some);
        let n = some.filled().len();
        buf.advance(n);
        self.drive.has_read(n);
        polled
    }
}

impl AsyncSeek for File {
    fn start_seek(mut self: Pin<&mut Self>, p: SeekFrom) -> std::io::Result<()> {
        self.inner().start_seek(p)
    }
    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
        self.inner().poll_complete(cx)
    }
}

impl Disk {
    fn call(&self, p: &VPath, call: Call) -> bool {
        let is_it = *p == self.archive;
        if is_it {
            self.drive.call(call);
        }
        is_it
    }

    fn file(&self, is_it: bool, inner: Box<dyn AsyncReadSeek>) -> Box<dyn AsyncReadSeek> {
        match is_it {
            true => Box::new(File {
                inner: Some(inner),
                drive: self.drive.clone(),
            }),
            false => inner,
        }
    }
}

#[async_trait]
impl FileSystem for Disk {
    fn scheme(&self) -> &'static str {
        "file"
    }
    fn caps(&self) -> Caps {
        LocalFs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, o: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        LocalFs.read_dir(p, o)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        self.call(p, Call::Look);
        LocalFs.stat(p, follow).await
    }
    async fn stat_fresh(&self, p: &VPath) -> Result<Metadata> {
        self.call(p, Call::Look);
        LocalFs.stat_fresh(p).await
    }
    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        let is_it = self.call(p, Call::Open);
        Ok(self.file(is_it, LocalFs.open_read(p).await?))
    }
    async fn open_regular(&self, p: &VPath) -> Result<Option<Box<dyn AsyncReadSeek>>> {
        let opened = self.open_regular_with_metadata(p).await?;
        Ok(opened.map(|(file, _)| file))
    }
    async fn open_regular_with_metadata(
        &self,
        p: &VPath,
    ) -> Result<Option<(Box<dyn AsyncReadSeek>, Metadata)>> {
        let is_it = self.call(p, Call::Open);
        let opened = LocalFs.open_regular_with_metadata(p).await?;
        Ok(opened.map(|(file, meta)| (self.file(is_it, file), meta)))
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        LocalFs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, m: Option<Mode>) -> Result<()> {
        LocalFs.create_dir(p, m).await
    }
    async fn remove(&self, p: &VPath, k: RemoveKind) -> Result<()> {
        LocalFs.remove(p, k).await
    }
    async fn rename(&self, a: &VPath, b: &VPath, f: RenameFlags) -> Result<()> {
        LocalFs.rename(a, b, f).await
    }
    async fn link(&self, a: &VPath, b: &VPath) -> Result<()> {
        LocalFs.link(a, b).await
    }
    async fn symlink(&self, t: &str, p: &VPath) -> Result<()> {
        LocalFs.symlink(t, p).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        LocalFs.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        LocalFs.watch(p)
    }
    async fn server_side_copy(
        &self,
        a: &VPath,
        b: &VPath,
        f: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        LocalFs.server_side_copy(a, b, f).await
    }
    async fn sync(&self, p: &VPath) -> Result<()> {
        LocalFs.sync(p).await
    }
    async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn SyncHandle>>> {
        LocalFs.sync_handle(p).await
    }
    fn sync_handles_supported(&self) -> bool {
        LocalFs.sync_handles_supported()
    }
}

// ----------------------------------------------------------- the archives

const NAMES: [&str; 4] = ["f0", "f1", "f2", "f3"];

/// The third is more than is read at once, on the drive as for the job, and
/// does not get smaller in any format.
fn content(name: &str, version: u64) -> Vec<u8> {
    let len = if name == "f2" { 3 << 19 } else { 3000 };
    let mut x = version * 1000 + name.bytes().map(u64::from).sum::<u64>();
    let words = std::iter::repeat_with(move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes()
    });
    words.flatten().take(len).collect()
}

struct Format {
    what: &'static str,
    scheme: &'static str,
    make: fn(u64) -> Vec<u8>,
    /// The scheme of an archive `inner` in it that has the files.
    inner: Option<&'static str>,
}

fn tar(version: u64) -> Vec<u8> {
    let mut t = TarW::new();
    for n in NAMES {
        t.file(n, &content(n, version));
    }
    t.finish()
}

fn files(version: u64) -> impl Iterator<Item = M> {
    NAMES
        .into_iter()
        .map(move |n| M::file(n, content(n, version)))
}

fn entries(version: u64) -> Vec<E> {
    let file = |n| E::file(n, content(n, version));
    NAMES.into_iter().map(file).collect()
}

const FORMATS: [Format; 8] = [
    Format {
        what: "tar",
        scheme: "tar",
        make: tar,
        inner: None,
    },
    Format {
        what: "zip, stored",
        scheme: "zip",
        make: |v| zip(&files(v).collect::<Vec<_>>()),
        inner: None,
    },
    Format {
        what: "zip, deflated",
        scheme: "zip",
        make: |v| zip(&files(v).map(M::deflated).collect::<Vec<_>>()),
        inner: None,
    },
    Format {
        what: "7z, stored",
        scheme: "sevenz",
        make: |v| sevenz(&[B::copy(entries(v))]),
        inner: None,
    },
    Format {
        what: "7z, LZMA2",
        scheme: "sevenz",
        make: |v| sevenz(&[B::lzma2(entries(v))]),
        inner: None,
    },
    Format {
        what: "tar.gz",
        scheme: "tar",
        make: |v| gz(&tar(v)),
        inner: None,
    },
    Format {
        what: "tar in a stored zip",
        scheme: "zip",
        make: |v| zip(&[M::file("inner", tar(v))]),
        inner: Some("tar"),
    },
    Format {
        what: "zip in a tar",
        scheme: "tar",
        make: |v| {
            TarW::new()
                .file("inner", &zip(&files(v).collect::<Vec<_>>()))
                .finish()
        },
        inner: Some("zip"),
    },
];

// -------------------------------------------------------------- the job

struct World {
    dir: tempfile::TempDir,
    drive: Arc<Drive>,
    table: MountTable,
    sources: Vec<VPath>,
    _let_go: LetGo,
}

struct Job {
    control: ExecutionControl,
    report: tokio::task::JoinHandle<JobReport>,
}

fn local(path: &Path) -> VPath {
    VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap())
}

impl World {
    fn new(format: &Format, bytes: &[u8]) -> World {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().canonicalize().unwrap();
        for folder in ["out", "state"] {
            std::fs::create_dir(at.join(folder)).unwrap();
        }
        std::fs::write(at.join("archive"), bytes).unwrap();
        let archive = local(&at.join("archive"));
        let drive = Arc::<Drive>::default();
        let table = MountTable::new(MountTableConfig {
            spill_root: Some(at.join("mounts")),
            ..MountTableConfig::default()
        });
        let disk = Disk {
            archive: archive.clone(),
            drive: drive.clone(),
        };
        table.register_root(MountId::local(), Arc::new(disk));
        register_builtin(&table, ArchiveLimits::DEFAULT).unwrap();
        let mut root = nested(format.scheme, archive);
        if let Some(inner) = format.inner {
            root = nested(inner, root.join("inner").unwrap());
        }
        World {
            sources: NAMES.iter().map(|n| root.join(n).unwrap()).collect(),
            _let_go: LetGo(drive.clone()),
            dir,
            drive,
            table,
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    /// Plans the copy, does `then` and runs it.
    async fn copy(&self, then: impl FnOnce(&Drive)) -> Job {
        self.copy_asking(None, then).await
    }

    async fn copy_asking(
        &self,
        resolver: Option<Arc<dyn ConflictResolver>>,
        then: impl FnOnce(&Drive),
    ) -> Job {
        let vfs = Vfs::new(self.table.clone());
        let mounts = self.sources.iter().map(VPath::mount);
        let pinned = vfs.pin(mounts, "job", MountOptions::default()).await;
        let pinned = Arc::new(pinned.unwrap());
        let (dest, cancel) = (local(&self.at("out")), CancelToken::new());
        let options = PlanOptions::default();
        let plan = plan_copy(&*pinned, &self.sources, &dest, options, &cancel).await;
        then(&self.drive);
        let control = ExecutionControl::new();
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let report = tokio::spawn(execute(
            pinned,
            JobId(1),
            JobKind::Copy,
            plan.unwrap(),
            Journal::create(JobId(1), &self.at("state")).unwrap(),
            4,
            events,
            control.clone(),
            resolver,
        ));
        Job { control, report }
    }

    fn copies(&self) -> Vec<String> {
        let entries = std::fs::read_dir(self.at("out")).unwrap();
        let mut names: Vec<String> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Every file that is there has its name and is whole.
    fn check_whole(&self, what: &str) -> usize {
        let copies = self.copies();
        for name in &copies {
            assert!(NAMES.contains(&name.as_str()), "{what}: left {name} behind");
            let copy = std::fs::read(self.at("out").join(name)).unwrap();
            assert!(copy == content(name, 1), "{what}: {name}");
        }
        copies.len()
    }

    /// Nothing holds the archive open any more.
    async fn closed(&self, what: &str) {
        until(what, || self.table.live().is_empty()).await;
    }
}

impl World {
    /// [`World::closed`], and the one thread that does everything was not lent to
    /// a call that hangs.
    async fn is_let_go(&self, what: &str) {
        self.closed(what).await;
        soon(what, tokio::spawn(async {})).await.unwrap();
    }
}

async fn soon<T>(what: &str, f: impl Future<Output = T>) -> T {
    match tokio::time::timeout(Duration::from_secs(30), f).await {
        Ok(done) => done,
        Err(_) => panic!("{what}: it waits for ever"),
    }
}

async fn until(what: &str, is_so: impl Fn() -> bool) {
    soon(what, async {
        while !is_so() {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

/// The calls a copy makes of each kind: at the first and at a later file, and
/// in the middle of the long one.
const STUCK: [(Call, usize, usize); 12] = [
    (Call::Open, 0, 0),
    (Call::Open, 1, 0),
    (Call::Read, 0, 0),
    (Call::Read, 0, 1 << 20),
    (Call::Look, 0, 0),
    (Call::Look, 1, 0),
    // (Of a file that is read, of those that are held open to the end.)
    (Call::Close, 0, 0),
    (Call::Close, 1, 0),
    (Call::Close, 2, 0),
    (Call::Close, 3, 0),
    (Call::Close, 4, 0),
    (Call::Close, 5, 0),
];

// ------------------------------------------------------------- the tests

/// However the drive hangs, a cancelled job ends, the archive is closed and
/// nothing half is left. One thread does everything here but the blocking calls:
/// if it did one of those, nothing would go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn data_safety_a_job_is_cancelled_while_the_archives_drive_hangs() {
    let mut hung = 0;
    for format in &FORMATS {
        let archive = (format.make)(1);
        for (call, calls, bytes) in STUCK {
            let what = format!("{}, {call:?} after {calls} and {bytes}", format.what);
            let w = World::new(format, &archive);
            let stick = |d: &Drive| d.sticks_at(call, calls, bytes);
            let mut job = w.copy(stick).await;
            // (Not every format makes every one of these calls, before the end.)
            tokio::select! {
                () = soon(&what, w.drive.stuck.notified()) => hung += 1,
                report = &mut job.report => {
                    assert_eq!(report.unwrap().errors, [], "{what}");
                    assert_eq!(w.check_whole(&what), NAMES.len());
                    w.is_let_go(&what).await;
                    continue;
                }
            }
            job.control.cancel();
            soon(&what, job.report).await.unwrap();
            w.is_let_go(&what).await;
            assert!(w.drive.waiting() > 0, "{what}");
            w.check_whole(&what);
        }
    }
    assert!(hung > FORMATS.len() * 5, "only {hung} hung");
}

/// A paused job lets go of it as well, and reads the file from its beginning
/// when it goes on and the drive is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn data_safety_a_job_is_paused_while_the_archives_drive_hangs() {
    for format in &FORMATS {
        let w = World::new(format, &(format.make)(1));
        let what = format.what;
        let job = w.copy(|d| d.sticks_at(Call::Read, 0, 1 << 20)).await;
        soon(what, w.drive.stuck.notified()).await;
        job.control.pause();
        let is_scratch = |n: &String| n.starts_with(".duet");
        until(what, || !w.copies().iter().any(is_scratch)).await;
        w.check_whole(what);
        assert!(w.drive.waiting() > 0, "{what}");
        w.drive.answers_again();
        job.control.resume();
        let report = soon(what, job.report).await.unwrap();
        assert_eq!(report.errors, [], "{what}");
        assert_eq!(w.check_whole(what), NAMES.len(), "{what}");
        w.closed(what).await;
    }
}

/// Whoever lets go of the archives last, of a job that is over, does not wait for
/// the drive: not on a thread of the runtime, and not on one of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn letting_go_of_the_archives_does_not_wait_for_their_drive() {
    for format in &FORMATS {
        for has_a_runtime in [true, false] {
            let what = format!("{}, {has_a_runtime}", format.what);
            let w = World::new(format, &(format.make)(1));
            let vfs = Vfs::new(w.table.clone());
            let mounts = w.sources.iter().map(VPath::mount);
            let pinned = vfs.pin(mounts, "job", MountOptions::default()).await;
            let pinned = pinned.unwrap();
            // (A decoder stays open for the next one.)
            let mut file = pinned.open_read(&w.sources[2]).await.unwrap();
            file.read_exact(&mut [0; 1000]).await.unwrap();
            drop(file);
            w.drive.sticks_at(Call::Close, 0, 0);
            let (done, is_done) = tokio::sync::oneshot::channel();
            let let_go = move || {
                drop(pinned);
                done.send(()).unwrap();
            };
            match has_a_runtime {
                true => drop(tokio::spawn(async { let_go() })),
                false => drop(std::thread::spawn(let_go)),
            }
            soon(&what, is_done).await.unwrap();
            w.is_let_go(&what).await;
            soon(&what, w.drive.stuck.notified()).await;
            assert!(!w.table.busy().is_empty(), "{what}: not closed yet");
        }
    }
}

/// Dropping a runtime waits for its blocking threads, for ever if need be: one
/// that hangs has to be left behind, which `duet_ui::run` does.
#[test]
fn a_program_can_end_while_the_archives_drive_hangs() {
    for format in &FORMATS {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let w = World::new(format, &(format.make)(1));
        runtime.block_on(async {
            let job = w.copy(|d| d.sticks_at(Call::Read, 0, 1 << 20)).await;
            soon(format.what, w.drive.stuck.notified()).await;
            job.control.cancel();
            soon(format.what, job.report).await.unwrap();
        });
        // Long enough for all but the threads that hang.
        runtime.shutdown_timeout(Duration::from_millis(100));
        assert!(w.drive.waiting() > 0, "{}", format.what);
    }
}

/// On a drive that is slow, the archive is replaced or written over before any
/// one of the calls of a copy: each file that is there is whole and of the
/// version that was planned, and the others are reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_safety_an_archive_changed_at_any_moment_gives_no_mixture() {
    for format in &FORMATS {
        let (first, other) = ((format.make)(1), (format.make)(2));
        for replaced in [false, true] {
            let (mut refused, mut whole) = (0, 0);
            for nth in 0.. {
                let what = format!("{}, replaced: {replaced}, call {nth}", format.what);
                let w = World::new(format, &first);
                let archive = w.at("archive");
                let other = other.clone();
                let act = Box::new(move || {
                    let to = match replaced {
                        true => archive.with_extension("new"),
                        false => archive.clone(),
                    };
                    std::fs::write(&to, other).unwrap();
                    // (Not the clock's: it may stand still for a moment.)
                    let file = std::fs::File::options().write(true).open(&to).unwrap();
                    let time = SystemTime::now() + Duration::from_secs(100);
                    file.set_modified(time).unwrap();
                    if replaced {
                        std::fs::rename(&to, &archive).unwrap();
                    }
                });
                let change = |d: &Drive| d.state.lock().unwrap().act = Some((nth, act));
                let job = w.copy(change).await;
                let report = soon(&what, job.report).await.unwrap();
                w.closed(&what).await;
                let there = w.check_whole(&what);
                assert_eq!(
                    there + report.errors.len(),
                    NAMES.len(),
                    "{what}: {report:?}"
                );
                whole += there;
                refused += report.errors.len();
                if report.errors.is_empty() {
                    let left = w.drive.state.lock().unwrap().act.is_some();
                    // Only the last calls can be too late to matter.
                    if left {
                        break;
                    }
                }
            }
            assert!(
                refused > 0 && whole > 0,
                "{}: {refused}, {whole}",
                format.what
            );
        }
    }
}

/// A mistake in what reads the archive, at any call: whatever is there is whole, the
/// job ends by itself and is not called broken, and what is missing is reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_safety_a_reader_that_panics_is_an_error_of_its_file() {
    for format in &FORMATS {
        let archive = (format.make)(1);
        let (mut failed, mut whole) = (0, 0);
        for nth in 0.. {
            let what = format!("{}, call {nth}", format.what);
            let w = World::new(format, &archive);
            let act = Box::new(|| panic!("the test asked for it"));
            let job = w
                .copy(|d| d.state.lock().unwrap().act = Some((nth, act)))
                .await;
            let report = soon(&what, job.report).await.unwrap();
            w.closed(&what).await;
            let there = w.check_whole(&what);
            assert_eq!(
                there + report.errors.len(),
                NAMES.len(),
                "{what}: {report:?}"
            );
            for e in &report.errors {
                assert!(!e.message.contains("stopped the job"), "{what}: {e:?}");
                assert!(!e.message.contains("asked for it"), "{what}: {e:?}");
            }
            let scanned = duet_ops::JournalReader::scan(&w.at("state")).unwrap();
            assert!(!scanned.iter().any(|r| r.was_interrupted()), "{what}");
            whole += there;
            failed += report.errors.len();
            if w.drive.state.lock().unwrap().act.is_some() {
                break;
            }
        }
        assert!(
            failed > 0 && whole > failed,
            "{}: {failed}, {whole}",
            format.what
        );
    }
}

/// Has a mistake in it, once the drive hangs.
struct Panics(Arc<Drive>);

impl ConflictResolver for Panics {
    fn resolve(&self, _: &ConflictPrompt) -> ConflictResolution {
        let begun = std::time::Instant::now();
        while self.0.waiting() == 0 && begun.elapsed() < Duration::from_secs(30) {
            std::thread::yield_now();
        }
        assert!(self.0.waiting() > 0, "nothing was read meanwhile");
        panic!("the test asked for it");
    }
}

/// A step that panics ends the job, also while another one waits for an archive
/// whose drive hangs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_safety_a_step_that_panics_ends_the_job_while_the_archives_drive_hangs() {
    for format in &FORMATS {
        let what = format.what;
        let w = World::new(format, &(format.make)(1));
        std::fs::write(w.at("out").join("f0"), b"old").unwrap();
        let asked = Arc::new(Panics(w.drive.clone()));
        let stick = |d: &Drive| d.sticks_at(Call::Read, 0, 1 << 20);
        let job = w.copy_asking(Some(asked), stick).await;
        let report = soon(what, job.report).await.unwrap();
        w.is_let_go(what).await;
        let said = |part: &str| report.errors.iter().any(|e| e.message.contains(part));
        assert!(said("the test asked for it"), "{what}: {report:?}");
        assert!(w.drive.waiting() > 0, "{what}");
        assert_eq!(std::fs::read(w.at("out").join("f0")).unwrap(), b"old");
        assert!(!w.copies().iter().any(|n| n == "f2"), "{what}");
        // Offered at the next start, as after a crash.
        let scanned = duet_ops::JournalReader::scan(&w.at("state")).unwrap();
        assert!(scanned.iter().any(|r| r.was_interrupted()), "{what}");
    }
}

/// What a job reads through goes ahead of it, and still is a file like any
/// other: to read, to seek in, to fail to, and to give up reading in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_jobs_reader_is_where_its_caller_is() {
    for format in &FORMATS {
        let w = World::new(format, &(format.make)(1));
        let vfs = Vfs::new(w.table.clone());
        let mounts = w.sources.iter().map(VPath::mount);
        let pinned = vfs.pin(mounts, "job", MountOptions::default()).await;
        let pinned = pinned.unwrap();
        for (source, name) in w.sources.iter().zip(NAMES).skip(1).take(2) {
            let bytes = content(name, 1);
            let size = bytes.len() as i64;
            let mut file = pinned.open_read(source).await.unwrap();
            let (mut at, mut x) = (0i64, 7u64);
            for step in 0..120 {
                let mut any = |below: i64| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x % below as u64) as i64
                };
                let what = format!("{}, {name}, {step}", format.what);
                let to = any(size + 100);
                let (seek, expected) = match any(8) {
                    0 => (Some(SeekFrom::Start(to as u64)), to),
                    1 => (Some(SeekFrom::End(to - size)), to),
                    2 => (Some(SeekFrom::Current(to - at)), to),
                    // Before the beginning: nothing changes.
                    3 => (Some(SeekFrom::End(-size - 1)), -1),
                    4 => (Some(SeekFrom::Current(-at - 1)), -1),
                    _ => (None, 0),
                };
                if let Some(seek) = seek {
                    let found = file.seek(seek).await;
                    assert_eq!(found.is_err(), expected < 0, "{what}: {found:?}");
                    if expected >= 0 {
                        assert_eq!(found.unwrap(), expected as u64, "{what}");
                        at = expected;
                    }
                }
                let mut buf = vec![0; 1 + any(400_000) as usize];
                if any(3) == 0 {
                    // Begun, and not waited for.
                    let mut reading = std::pin::pin!(file.read(&mut buf));
                    let polled = std::future::poll_fn(|cx| {
                        Poll::Ready(match reading.as_mut().poll(cx) {
                            Poll::Ready(n) => n.unwrap(),
                            Poll::Pending => 0,
                        })
                    });
                    at += polled.await as i64;
                    continue;
                }
                let n = file.read(&mut buf).await.unwrap();
                let rest = bytes.get(at as usize..).unwrap_or_default();
                assert_eq!(n == 0, rest.is_empty(), "{what}");
                assert!(rest.starts_with(&buf[..n]), "{what}: other bytes");
                at += n as i64;
                assert_eq!(file.stream_position().await.unwrap(), at as u64, "{what}");
            }
        }
    }
}
