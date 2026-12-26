// SPDX-License-Identifier: MIT
//! Copies out of archives, as `duet_ops` runs them (T-6.1.10): read in the
//! order of their data, flushed many at a time, given up at once, and stopped
//! when the archive is another one. (What is planned: `plan_copy.rs`.)

mod common;
mod sevenz_support;
mod tar_util;
mod zip_support;

use std::collections::{HashMap, VecDeque};
use std::fs::Permissions;
use std::io::SeekFrom;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use common::*;
use duet_ops::{
    CancelToken, ConflictPolicy, Durability, ExecutionControl, JobEvent, JobId, JobKind, JobReport,
    Journal, Plan, PlanOptions, Step, StepKind, execute, plan_copy,
};
use duet_types::{Caps, ErrorKind, MetaPatch, Metadata, Result, UnixPathBuf, VPath, VfsError};
use duet_vfs::mount::{MountLease, MountOptions, Vfs};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    Mode, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle, VolumeStats, WriteOpts,
};
use futures_core::stream::BoxStream;
use tar_util::{Comp, TarW, compress};
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use tokio::sync::mpsc::UnboundedReceiver;
use zip_support::{M, zip};

fn local(path: &Path) -> VPath {
    VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap())
}

fn name(p: &VPath) -> String {
    p.inner().file_name().unwrap().to_string()
}

// -------------------------------------------------------------- the job

/// What happens when a member is opened, instead of just that.
enum Trouble {
    /// All bytes come, and instead of the end an error.
    FailsAtEnd,
    Memory,
    /// No answer, ever.
    HangsOpening,
    /// Nothing comes after the first bytes.
    HangsReading,
    /// Somebody else does this first, or once the first bytes were read.
    Before(Box<dyn FnOnce() + Send>),
    AfterSome(Box<dyn FnOnce() + Send>),
}

#[derive(Default)]
struct Seen {
    /// Members, as they were opened.
    opened: Mutex<Vec<String>>,
    reading: AtomicUsize,
    most: AtomicUsize,
    /// `WriteOpts::flushed_later` of each file, and the files looked after.
    later: Mutex<Vec<bool>>,
    handles: AtomicUsize,
    trouble: Mutex<HashMap<String, VecDeque<Trouble>>>,
    hangs: tokio::sync::Notify,
    /// What hung is waited for no more.
    given_up: tokio::sync::Notify,
    /// The first file to be flushed waits until the second one is read.
    reads_on: AtomicBool,
    read_on: tokio::sync::Notify,
    /// Somebody does this once a file is read and before it gets its name.
    before_flush: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The drive lends its files their numbers, and this one has another by now.
    renumbered: Mutex<Option<PathBuf>>,
}

struct Hangs(Arc<Seen>);

impl Drop for Hangs {
    fn drop(&mut self) {
        self.0.given_up.notify_one();
    }
}

/// The pinned archives and the disk, watched.
struct Spy {
    fs: Vfs,
    seen: Arc<Seen>,
}

struct SpyReader {
    inner: Box<dyn AsyncReadSeek>,
    seen: Arc<Seen>,
    trouble: Option<Trouble>,
    some: bool,
}

impl Drop for SpyReader {
    fn drop(&mut self) {
        self.seen.reading.fetch_sub(1, Ordering::SeqCst);
        if matches!(self.trouble, Some(Trouble::HangsReading)) {
            self.seen.given_up.notify_one();
        }
    }
}

impl AsyncRead for SpyReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.some {
            match self.trouble.take() {
                Some(Trouble::HangsReading) => {
                    self.trouble = Some(Trouble::HangsReading);
                    self.seen.hangs.notify_one();
                    return Poll::Pending;
                }
                Some(Trouble::AfterSome(f)) => f(),
                other => self.trouble = other,
            }
        }
        let had = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        let at_end = matches!(polled, Poll::Ready(Ok(()))) && buf.filled().len() == had;
        if at_end && matches!(self.trouble, Some(Trouble::FailsAtEnd)) {
            return Poll::Ready(Err(std::io::Error::other("damaged")));
        }
        self.some |= !buf.filled().is_empty();
        polled
    }
}

impl AsyncSeek for SpyReader {
    fn start_seek(mut self: Pin<&mut Self>, p: SeekFrom) -> std::io::Result<()> {
        Pin::new(&mut self.inner).start_seek(p)
    }
    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
        Pin::new(&mut self.inner).poll_complete(cx)
    }
}

#[async_trait]
impl FileSystem for Spy {
    fn scheme(&self) -> &'static str {
        "vfs"
    }
    fn caps(&self) -> Caps {
        self.fs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        self.fs.caps_for(p)
    }
    fn content_traits(&self, p: &VPath) -> duet_vfs::ContentTraits {
        self.fs.content_traits(p)
    }
    fn read_locality(&self, p: &VPath) -> Option<u64> {
        self.fs.read_locality(p)
    }
    fn read_dir(&self, p: &VPath, o: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        self.fs.read_dir(p, o)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        let mut there = self.fs.stat(p, follow).await?;
        let renumbered = self.seen.renumbered.lock().unwrap();
        if renumbered.as_ref().is_some_and(|it| local(it) == *p) {
            there.ino = there.ino.map(|n| n + 1_000_000);
        }
        Ok(there)
    }
    async fn numbers_are_lent(&self, _: &VPath) -> bool {
        self.seen.renumbered.lock().unwrap().is_some()
    }
    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        self.fs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        if !p.is_nested() {
            return self.fs.open_read(p).await;
        }
        let nth = {
            let mut opened = self.seen.opened.lock().unwrap();
            opened.push(name(p));
            opened.len()
        };
        if nth == 2 {
            self.seen.read_on.notify_one();
        }
        let trouble = self
            .seen
            .trouble
            .lock()
            .unwrap()
            .get_mut(&name(p))
            .and_then(VecDeque::pop_front);
        let trouble = match trouble {
            Some(Trouble::Memory) => {
                let e = VfsError::new(ErrorKind::Memory, "close other archives");
                return Err(Box::new(e.with_path(p.clone())));
            }
            Some(Trouble::HangsOpening) => {
                let _hangs = Hangs(self.seen.clone());
                self.seen.hangs.notify_one();
                std::future::pending().await
            }
            Some(Trouble::Before(f)) => {
                f();
                None
            }
            other => other,
        };
        let inner = self.fs.open_read(p).await?;
        let now = 1 + self.seen.reading.fetch_add(1, Ordering::SeqCst);
        self.seen.most.fetch_max(now, Ordering::SeqCst);
        Ok(Box::new(SpyReader {
            inner,
            seen: self.seen.clone(),
            trouble,
            some: false,
        }))
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        self.seen.later.lock().unwrap().push(o.flushed_later);
        self.fs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, m: Option<Mode>) -> Result<()> {
        self.fs.create_dir(p, m).await
    }
    async fn remove(&self, p: &VPath, k: RemoveKind) -> Result<()> {
        self.fs.remove(p, k).await
    }
    async fn rename(&self, a: &VPath, b: &VPath, f: RenameFlags) -> Result<()> {
        self.fs.rename(a, b, f).await
    }
    async fn link(&self, a: &VPath, b: &VPath) -> Result<()> {
        self.fs.link(a, b).await
    }
    async fn symlink(&self, t: &str, p: &VPath) -> Result<()> {
        self.fs.symlink(t, p).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        self.fs.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        self.fs.watch(p)
    }
    async fn server_side_copy(
        &self,
        a: &VPath,
        b: &VPath,
        f: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        self.fs.server_side_copy(a, b, f).await
    }
    async fn sync(&self, p: &VPath) -> Result<()> {
        self.fs.sync(p).await
    }
    async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
        self.fs.sync_fs(p).await
    }
    async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn SyncHandle>>> {
        if self.seen.handles.fetch_add(1, Ordering::SeqCst) == 0
            && self.seen.reads_on.load(Ordering::SeqCst)
        {
            self.seen.read_on.notified().await;
        }
        let act = self.seen.before_flush.lock().unwrap().take();
        if let Some(act) = act {
            act();
        }
        self.fs.sync_handle(p).await
    }
    fn sync_handles_supported(&self) -> bool {
        self.fs.sync_handles_supported()
    }
}

/// A folder on the disk with archives in it, and `out` to copy to.
struct Disk {
    w: World,
    dir: PathBuf,
    out: PathBuf,
    seen: Arc<Seen>,
    /// Copies at a time.
    at_once: usize,
    /// Somebody does this between planning and running.
    meanwhile: Mutex<Option<Box<dyn FnOnce()>>>,
}

/// A job under way.
struct Job {
    plan: Plan,
    control: ExecutionControl,
    events: UnboundedReceiver<JobEvent>,
    report: tokio::task::JoinHandle<JobReport>,
}

impl Job {
    /// Until `done` says so of an event.
    async fn until(&mut self, mut done: impl FnMut(&JobEvent) -> bool) {
        while !done(&self.events.recv().await.expect("the job is over")) {}
    }

    /// Its end, which is soon.
    async fn end(self) -> JobReport {
        soon(self.report).await.unwrap()
    }
}

/// `f`, which would never end if a job waited for what never comes.
async fn soon<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), f)
        .await
        .expect("it waits for ever")
}

fn options() -> PlanOptions {
    PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    }
}

impl Disk {
    fn new() -> Disk {
        let w = World::plain();
        let dir = w.dir.path().canonicalize().unwrap().join("d");
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        Disk {
            w,
            dir,
            out,
            seen: Arc::default(),
            at_once: 4,
            meanwhile: Mutex::default(),
        }
    }

    /// The root of the archive `bytes`, written to `name`.
    fn put(&self, name: &str, scheme: &str, bytes: &[u8]) -> VPath {
        let file = self.dir.join(name);
        std::fs::write(&file, bytes).unwrap();
        nested(scheme, local(&file))
    }

    fn trouble(&self, name: &str, t: Vec<Trouble>) {
        let mut all = self.seen.trouble.lock().unwrap();
        all.insert(name.to_string(), t.into());
    }

    fn opened(&self) -> Vec<String> {
        self.seen.opened.lock().unwrap().clone()
    }

    /// Copies all `sources`.
    async fn start(&self, sources: Vec<VPath>, options: PlanOptions) -> Job {
        let vfs = Vfs::new(self.w.table.clone());
        let mounts = sources.iter().filter(|s| s.is_nested()).map(VPath::mount);
        let pinned = vfs
            .pin(mounts, "job", MountOptions::default())
            .await
            .unwrap();
        let fs = Arc::new(Spy {
            fs: pinned,
            seen: self.seen.clone(),
        });
        let (dest, cancel) = (local(&self.out), CancelToken::new());
        let plan = plan_copy(&*fs, &sources, &dest, options, &cancel);
        let stamps = fs.fs.pins().iter().filter_map(MountLease::container);
        let plan = plan.await.unwrap().with_containers(stamps);
        if let Some(act) = self.meanwhile.lock().unwrap().take() {
            act();
        }
        let (tell, events) = tokio::sync::mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let state = self.dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let journal = Journal::create(JobId(1), &state).unwrap();
        let (its_plan, its_control) = (plan.clone(), control.clone());
        let report = tokio::spawn(execute(
            fs,
            JobId(1),
            JobKind::Copy,
            its_plan,
            journal,
            self.at_once,
            tell,
            its_control,
            None,
        ));
        Job {
            plan,
            control,
            events,
            report,
        }
    }

    /// What is in `out`, which is never a file under a name for the time being.
    fn copies(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.out)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let left = names.iter().find(|n| n.starts_with(".duet"));
        assert_eq!(left, None, "left behind");
        names
    }
}

fn all_of(root: &VPath, names: &[String]) -> Vec<VPath> {
    names.iter().map(|n| root.join(n).unwrap()).collect()
}

/// `f00`, `f01` ...
fn numbered(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("f{i:02}")).collect()
}

/// What the archives here have in `name`: more than the copy reads at once.
fn content(name: &str) -> Vec<u8> {
    let len = if name == "f02" { 5 << 20 } else { 3000 };
    tar_util::pattern(len, name.bytes().map(u64::from).sum())
}

fn tar_of(names: &[String]) -> Vec<u8> {
    let mut t = TarW::new();
    for n in names {
        t.file(n, &content(n));
    }
    t.finish()
}

fn order(plan: &Plan) -> Vec<String> {
    let file = |s: &Step| match s {
        Step::CopyFile { source, .. } if source.is_nested() => Some(name(source)),
        _ => None,
    };
    plan.steps.iter().filter_map(file).collect()
}

fn not_attempted(report: &JobReport) -> usize {
    let not = |e: &&duet_ops::StepFailure| e.message.starts_with("not attempted: ");
    report.errors.iter().filter(not).count()
}

// -------------------------------------------------------------- order

/// A solid block is unpacked once by the copy, and once more to compare, however
/// many files are copied at a time -- also when each replaces one, which waits
/// for others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_solid_block_is_unpacked_once_and_once_more_to_compare() {
    let names: Vec<String> = (0..120)
        .map(|i| format!("f{:02}.t{}", i % 20, i / 20))
        .collect();
    let files = names
        .iter()
        .map(|n| sevenz_support::E::file(n, n.repeat(500)));
    let bytes = sevenz_support::sevenz(&[sevenz_support::B::lzma2(files.collect())]);
    let total: u64 = names.iter().map(|n| n.len() as u64 * 500).sum();
    for (at_once, verify, passes) in [(1, false, 1), (2, false, 1), (4, true, 2)] {
        let mut d = Disk::new();
        d.at_once = at_once;
        for n in &names {
            std::fs::write(d.out.join(n), "old").unwrap();
        }
        let mut sources = all_of(&d.put("t.7z", "sevenz", &bytes), &names);
        sources.sort_by_key(name);
        let options = PlanOptions {
            verify,
            ..options()
        };
        let job = d.start(sources, options).await;
        assert_eq!(order(&job.plan), names);
        let report = job.end().await;
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(d.seen.most.load(Ordering::SeqCst), 1, "one at a time");
        let opened = d.opened();
        assert_eq!(opened, vec![&names[..]; passes].concat());
        // The same archive, where the bytes are counted.
        let raw = sevenz_support::Raw::new(&bytes).await;
        for n in &opened {
            raw.read(n).await;
        }
        assert_eq!(raw.state.decoded_bytes(), total * passes as u64);
        for n in &names {
            assert_eq!(
                std::fs::read(d.out.join(n)).unwrap(),
                n.repeat(500).as_bytes()
            );
        }
    }
}

/// An archive that gives nothing holds up neither another one nor the files on
/// the disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_archive_has_its_own_order() {
    let d = Disk::new();
    let (one, two) = (numbered(9), ["g0", "g1", "g2"].map(String::from));
    let hung = d.put("1.tar", "tar", &tar_of(&one));
    let good = d.put("2.tar", "tar", &tar_of(&two));
    let mut sources = all_of(&hung, &one);
    sources.extend(all_of(&good, &two));
    for n in ["l0", "l1", "l2"] {
        std::fs::write(d.dir.join(n), n).unwrap();
        sources.push(local(&d.dir.join(n)));
    }
    d.trouble("f00", vec![Trouble::HangsOpening]);
    let mut job = d.start(sources, options()).await;
    let mut copied = 0;
    let six = job.until(|e| {
        copied += usize::from(matches!(e, JobEvent::StepCompleted { .. }));
        copied == 6
    });
    soon(six).await;
    assert_eq!(d.opened().iter().filter(|n| n.starts_with('f')).count(), 1);
    job.control.cancel();
    job.end().await;
    assert_eq!(d.copies(), ["g0", "g1", "g2", "l0", "l1", "l2"]);
}

/// The order is that of reading alone: were it kept until a copy has its name,
/// each file would be flushed by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_next_file_is_read_while_one_waits_for_its_flush() {
    let names = numbered(3);
    let d = Disk::new();
    d.seen.reads_on.store(true, Ordering::SeqCst);
    let root = d.put("t.tar", "tar", &tar_of(&names));
    let report = d.start(all_of(&root, &names), options()).await.end().await;
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(d.copies(), names);
}

// ------------------------------------------------------------ flushes

/// Files are flushed as the job's others are: together, or each on its own, or
/// not at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flushes_are_those_the_job_was_asked_for() {
    let names = numbered(30);
    for (durability, later, handles) in [
        (Durability::Batched, true, 30),
        (Durability::PerFile, false, 0),
        (Durability::None, true, 0),
    ] {
        let d = Disk::new();
        let root = d.put("t.tgz", "tar", &compress(Comp::Gz, &tar_of(&names)));
        let options = PlanOptions {
            durability,
            ..options()
        };
        let report = d.start(all_of(&root, &names), options).await.end().await;
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(*d.seen.later.lock().unwrap(), vec![later; 30]);
        let looked_after = d.seen.handles.load(Ordering::SeqCst);
        assert_eq!(looked_after, handles, "{durability:?}");
        assert_eq!(d.copies(), names);
        for n in &names {
            assert_eq!(std::fs::read(d.out.join(n)).unwrap(), content(n));
        }
    }
}

/// A drive that says only at the close that it could not keep what it took: what
/// came out of the archive is not there, and what was there stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_safety_a_copy_the_drive_did_not_keep_is_not_published() {
    let names = ["a", "lost-EIO", "z"].map(String::from);
    let bytes = tar_of(&names);
    for durability in [Durability::None, Durability::Batched, Durability::PerFile] {
        for is_there in [false, true] {
            let mut d = Disk::new();
            d.out = d.dir.join(duet_vfs::failpoint::LATE_ERRORS);
            std::fs::create_dir(&d.out).unwrap();
            if is_there {
                std::fs::write(d.out.join("lost-EIO"), "old").unwrap();
            }
            let root = d.put("t.tar", "tar", &bytes);
            let options = PlanOptions {
                durability,
                ..options()
            };
            let job = d.start(all_of(&root, &names), options).await;
            let job_plan = job.plan.clone();
            let report = job.end().await;
            let what = format!("{durability:?} {is_there} {report:?}");
            let later = durability != Durability::PerFile;
            assert_eq!(*d.seen.later.lock().unwrap(), [later; 3], "{what}");
            let failed =
                |n: &str| {
                    let of = |e: &duet_ops::StepFailure| job_plan.steps.get(e.step_index as usize);
                    report.errors.iter().filter_map(of).any(
                        |step| matches!(step, Step::CopyFile { source, .. } if name(source) == n),
                    )
                };
            assert!(failed("lost-EIO"), "{what}");
            let old = std::fs::read(d.out.join("lost-EIO")).ok();
            assert_eq!(old, is_there.then(|| b"old".to_vec()), "{what}");
            d.copies();
            // (Of this drive nothing is known: one flushed after the failure is not
            // believed to be kept, and says so.)
            for n in ["a", "z"] {
                let expected = (!failed(n)).then(|| content(n));
                assert_eq!(std::fs::read(d.out.join(n)).ok(), expected, "{what}");
            }
        }
    }
}

// ----------------------------------------------------------- giving up

/// A member far inside can take minutes to come, or never does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_that_does_not_come_is_given_up() {
    let names = numbered(5);
    let bytes = tar_of(&names);
    let hangs: [fn() -> Trouble; 2] = [|| Trouble::HangsOpening, || Trouble::HangsReading];
    for hang in hangs {
        // Cancelled.
        let d = Disk::new();
        let root = d.put("t.tar", "tar", &bytes);
        d.trouble("f02", vec![hang()]);
        let job = d.start(all_of(&root, &names), options()).await;
        soon(d.seen.hangs.notified()).await;
        job.control.cancel();
        job.end().await;
        let copies = d.copies();
        assert!(copies.iter().all(|n| ["f00", "f01"].contains(&n.as_str())));
        assert_eq!(d.opened(), names[..3]);

        // Paused, and it comes the next time.
        let d = Disk::new();
        let root = d.put("t.tar", "tar", &bytes);
        d.trouble("f02", vec![hang()]);
        let job = d.start(all_of(&root, &names), options()).await;
        soon(d.seen.hangs.notified()).await;
        job.control.pause();
        soon(d.seen.given_up.notified()).await;
        job.control.resume();
        let report = job.end().await;
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(d.opened(), ["f00", "f01", "f02", "f02", "f03", "f04"]);
        assert_eq!(d.copies(), names);
        assert_eq!(std::fs::read(d.out.join("f02")).unwrap(), content("f02"));
    }
}

/// The same while the copies are compared.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_comparison_that_does_not_come_to_an_end_is_given_up() {
    let names = numbered(3);
    for hang in [Trouble::HangsOpening, Trouble::HangsReading] {
        let d = Disk::new();
        let root = d.put("t.tar", "tar", &tar_of(&names));
        d.trouble("f02", vec![Trouble::Before(Box::new(|| {})), hang]);
        let options = PlanOptions {
            verify: true,
            ..options()
        };
        let job = d.start(all_of(&root, &names), options).await;
        soon(d.seen.hangs.notified()).await;
        job.control.cancel();
        job.end().await;
        assert_eq!(d.copies(), names);
    }
}

/// Memory that others use may be free a moment later. If it is not, the other
/// thousand files are not tried, each of which would wait for it as long.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lack_of_memory_is_waited_for_and_then_ends_the_job() {
    let names = numbered(6);
    let bytes = tar_of(&names);
    let d = Disk::new();
    let root = d.put("t.tar", "tar", &bytes);
    d.trouble("f01", vec![Trouble::Memory, Trouble::Memory]);
    let report = d.start(all_of(&root, &names), options()).await.end().await;
    assert!(report.errors.is_empty(), "{report:?}");
    let in_place = ["f00", "f01", "f01", "f01", "f02", "f03", "f04", "f05"];
    assert_eq!(d.opened(), in_place);
    assert_eq!(d.copies(), names);

    let d = Disk::new();
    let root = d.put("t.tar", "tar", &bytes);
    d.trouble("f01", (0..50).map(|_| Trouble::Memory).collect());
    let report = d.start(all_of(&root, &names), options()).await.end().await;
    assert_eq!(d.opened(), ["f00", "f01", "f01", "f01", "f01"]);
    let first = report.errors.iter().find(|e| e.kind == ErrorKind::Memory);
    let first = first.unwrap_or_else(|| panic!("{report:?}"));
    assert!(first.message.contains("close other archives"), "{first:?}");
    assert_eq!((not_attempted(&report), report.errors.len()), (4, 5));
    assert_eq!(d.copies(), ["f00"]);
}

// ------------------------------------------------- another archive there

/// Whenever another program changes the archive: no file is made of it, nothing
/// more is tried, and it is said once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_safety_a_changed_archive_ends_the_job_once() {
    type Change = fn(&Path);
    let replaced: Change = |p| {
        let other = p.with_extension("new");
        std::fs::write(&other, tar_of(&numbered(6)).repeat(2)).unwrap();
        std::fs::rename(&other, p).unwrap();
    };
    let written: Change = |p| std::fs::write(p, vec![7u8; 6 << 20]).unwrap();
    let gone: Change = |p| std::fs::remove_file(p).unwrap();
    // Which looks like a rewrite that kept the size and the time.
    let chmod: Change = |p| std::fs::set_permissions(p, Permissions::from_mode(0o600)).unwrap();
    for (what, change) in [
        ("replaced", replaced),
        ("written", written),
        ("gone", gone),
        ("chmod", chmod),
    ] {
        for while_read in [false, true] {
            let names = numbered(40);
            let d = Disk::new();
            let root = d.put("t.tar", "tar", &tar_of(&names));
            let file = d.dir.join("t.tar");
            let change = Box::new(move || change(&file));
            let trouble = match while_read {
                true => Trouble::AfterSome(change),
                false => Trouble::Before(change),
            };
            d.trouble("f02", vec![trouble]);
            let what = format!("{what}, while read: {while_read}");
            let job = d.start(all_of(&root, &names), options()).await;
            let report = job.end().await;
            assert_eq!(d.opened(), names[..3], "{what}");
            let said = |e: &&duet_ops::StepFailure| !e.message.starts_with("not attempted: ");
            let said: Vec<_> = report.errors.iter().filter(said).collect();
            assert_eq!(said.len(), 1, "{what}: {report:?}");
            assert_eq!(said[0].kind, ErrorKind::Fatal);
            let why = &report
                .errors
                .iter()
                .find(|e| e.step_index != said[0].step_index);
            assert!(why.unwrap().message.contains("t.tar"), "{what}: {why:?}");
            assert_eq!(not_attempted(&report), names.len() - 3, "{what}");
            // What was read before stays, whole and with its time.
            assert_eq!(d.copies(), names[..2], "{what}");
            for n in d.copies() {
                let copy = d.out.join(&n);
                assert_eq!(std::fs::read(&copy).unwrap(), content(&n));
                let time = std::fs::metadata(&copy).unwrap().mtime();
                assert_eq!(time, 0o14524770000, "{what}: {n}");
            }
        }
    }
}

// ------------------------------------------------------- the archive itself

/// The archive is moved to where one of its files, folders or links goes, after
/// that was planned: it is not replaced, on a drive that swaps two names and on
/// one that does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_safety_the_archive_itself_is_never_replaced() {
    let no_flags = duet_vfs::failpoint::NO_RENAME_FLAGS;
    for (folder, renumbers) in [("out", false), (no_flags, false), ("out", true)] {
        for onto in ["f", "d", "l"] {
            let mut d = Disk::new();
            d.out = d.dir.join(folder);
            std::fs::create_dir_all(&d.out).unwrap();
            let mut t = TarW::new();
            t.file("f", b"new").dir("d").symlink("l", "f");
            let bytes = t.finish();
            let root = d.put("t.tar", "tar", &bytes);
            let (from, to) = (d.dir.join("t.tar"), d.out.join(onto));
            if renumbers {
                *d.seen.renumbered.lock().unwrap() = Some(to.clone());
            }
            let there = to.clone();
            let moved = move || std::fs::rename(from, there).unwrap();
            match onto {
                // Read to its end, and about to get its name.
                "f" => *d.seen.before_flush.lock().unwrap() = Some(Box::new(moved)),
                _ => *d.meanwhile.lock().unwrap() = Some(Box::new(moved)),
            }
            let names = ["d", "f", "l"].map(String::from);
            let job = d.start(all_of(&root, &names), options()).await;
            let report = job.end().await;
            let what = format!("{folder}, {renumbers}, {onto}: {report:?}");
            assert_eq!(std::fs::read(&to).unwrap(), bytes, "{what}");
            let said = |e: &duet_ops::StepFailure| {
                e.path.as_ref() == Some(&local(&to)) && e.message.contains("being copied from")
            };
            assert!(report.errors.iter().any(said), "{what}");
            let left = d.copies();
            assert!(left.iter().all(|n| names.contains(n)), "{what}");
        }
    }
}

/// Any other file is, also one that looks like it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_of_the_archive_may_be_replaced() {
    let names = numbered(2);
    let d = Disk::new();
    let bytes = tar_of(&names);
    let root = d.put("t.tar", "tar", &bytes);
    std::fs::write(d.out.join("f00"), &bytes).unwrap();
    symlink(d.dir.join("t.tar"), d.out.join("f01")).unwrap();
    let report = d.start(all_of(&root, &names), options()).await.end().await;
    assert_eq!(report.errors, []);
    for n in &names {
        assert_eq!(std::fs::read(d.out.join(n)).unwrap(), content(n));
        assert!(std::fs::symlink_metadata(d.out.join(n)).unwrap().is_file());
    }
    assert_eq!(std::fs::read(d.dir.join("t.tar")).unwrap(), bytes);
}

// ------------------------------------------------------- hostile archives

/// The checksum is only known at the end: a damaged member leaves nothing, and
/// what was there before it stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_safety_a_damaged_member_leaves_nothing() {
    let names = numbered(4);
    let members: Vec<M> = names
        .iter()
        .map(|n| M::file(n, content(n)).deflated())
        .map(|m| match m.name == b"f02" {
            true => m.with(|m| m.crc = Some(1)),
            false => m,
        })
        .collect();
    for old in [false, true] {
        let d = Disk::new();
        let root = d.put("t.zip", "zip", &zip(&members));
        if old {
            std::fs::write(d.out.join("f02"), "old").unwrap();
        }
        let report = d.start(all_of(&root, &names), options()).await.end().await;
        // The file; its time and mode are then nothing to report.
        assert_eq!(report.errors.len(), 1, "{report:?}");
        match old {
            true => {
                assert_eq!(d.copies(), names);
                assert_eq!(std::fs::read(d.out.join("f02")).unwrap(), b"old");
            }
            false => assert_eq!(d.copies(), ["f00", "f01", "f03"]),
        }
    }
}

/// All bytes of a member are not yet the member: its end has to be read too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_safety_nothing_is_published_before_the_end_was_read() {
    let names = numbered(3);
    let d = Disk::new();
    let root = d.put("t.tar", "tar", &tar_of(&names));
    std::fs::write(d.out.join("f01"), "old").unwrap();
    d.trouble("f01", vec![Trouble::FailsAtEnd]);
    let report = d.start(all_of(&root, &names), options()).await.end().await;
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert_eq!(d.copies(), names);
    assert_eq!(std::fs::read(d.out.join("f01")).unwrap(), b"old");
}

/// Names from an archive never lead through a link: neither one that was there,
/// nor one from the archive itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_safety_nothing_is_written_through_a_link() {
    let mut t = TarW::new();
    t.file("a", b"new")
        .symlink("d", "../outside")
        .file("d/x", b"new")
        .file("sub/y", b"new");
    let bytes = t.finish();
    let d = Disk::new();
    let root = d.put("t.tar", "tar", &bytes);
    let outside = d.dir.join("outside");
    std::fs::create_dir(&outside).unwrap();
    for n in ["a", "x", "y"] {
        std::fs::write(outside.join(n), "mine").unwrap();
    }
    symlink(outside.join("a"), d.out.join("a")).unwrap();
    symlink(&outside, d.out.join("sub")).unwrap();
    let vfs = Vfs::new(d.w.table.clone());
    let pinned = vfs
        .pin([root.mount()], "job", MountOptions::default())
        .await
        .unwrap();
    // The router itself, which can confine the job to its folder.
    let sources: Vec<VPath> = ["a", "d", "sub"].map(|n| root.join(n).unwrap()).into();
    let (dest, cancel) = (local(&d.out), CancelToken::new());
    let plan = plan_copy(&pinned, &sources, &dest, options(), &cancel);
    let plan = plan.await.unwrap();
    assert!(plan.steps.iter().any(|s| s.kind() == StepKind::CopyFile));
    let (tell, _events) = tokio::sync::mpsc::unbounded_channel();
    let state = d.dir.join("state");
    std::fs::create_dir(&state).unwrap();
    execute(
        Arc::new(pinned),
        JobId(1),
        JobKind::Copy,
        plan,
        Journal::create(JobId(1), &state).unwrap(),
        4,
        tell,
        ExecutionControl::new(),
        None,
    )
    .await;
    for n in ["a", "x", "y"] {
        assert_eq!(std::fs::read(outside.join(n)).unwrap(), b"mine", "{n}");
    }
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 3);
}
