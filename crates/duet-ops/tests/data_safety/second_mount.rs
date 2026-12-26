// SPDX-License-Identifier: MIT
//! One storage mounted twice: `a` and `b` in the world are two mounts whose
//! device numbers differ. A job that takes from a folder and writes into the
//! same one through the other mount must leave everything as it is
//! (`duet_ops`' `executor::one_folder`); one between two folders must not
//! notice anything.
//!
//! [`TwoMounts`] simulates the mounts. Real ones: `scripts/data-safety-fuse.sh`
//! (two instances of a libfuse driver, two rclone mounts, overlayfs) runs the
//! `#[ignore]`d test at the end on what it mounted.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use duet_ops::{
    CancelToken, ConflictPolicy, ConflictPrompt, ConflictResolution, ConflictResolver,
    ControlState, ExecutionControl, JobEvent, JobId, JobKind, JobOutcome, JobReport, Journal,
    JournalRecord, Plan, PlanOptions, RecoveryReport, Step, execute, plan_copy, plan_from_report,
    plan_move, prepare_resume,
};
use duet_types::{Caps, ErrorKind, MetaPatch, Metadata, Result as VfsResult, VPath, VfsError};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DeviceIdentity, DirEntry,
    FileSystem, ListOpts, LocalFs, Mode, RemoveKind, RenameFlags, VolumeStats, WriteOpts,
};
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::harness::{
    Backend, ChildSpec, JOB, RESUME_JOB, World, block_on, crash_at, discard, resume, run_job,
    set_mtime, vp, write_file,
};

/// What a driver does with a folder it has listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Driver {
    /// Asks the server every time (sshfs, NFS).
    Asks,
    /// Knows of no name that was made elsewhere since, and says a folder was
    /// made that is there already (rclone).
    Remembers,
}

/// The two storages are drives without a journal, and one fails calls about
/// marks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Drives {
    driver: Driver,
    /// The mount ids are made of it: another one after a remount.
    mounted: u64,
    /// The mount, by its letter.
    fails_in: char,
    /// The first call that fails (from 1; 0: none), and how many do.
    from: usize,
    times: usize,
}

impl Drives {
    /// Drives nothing in this process knows of yet.
    fn new(driver: Driver) -> Drives {
        static MOUNTED: AtomicU64 = AtomicU64::new(1);
        Drives {
            driver,
            mounted: MOUNTED.fetch_add(1, Ordering::SeqCst),
            fails_in: 'b',
            from: 0,
            times: 0,
        }
    }

    fn healthy(self) -> Drives {
        Drives { from: 0, ..self }
    }

    fn mounted_again(self) -> Drives {
        Drives {
            mounted: Drives::new(self.driver).mounted,
            ..self.healthy()
        }
    }

    /// (Unique ids, as Linux gives them out since 6.8.)
    fn mount_id(self, mount: char) -> u64 {
        (1 << 32) + self.mounted * 2 + u64::from(mount == 'b')
    }
}

/// `a` or `b`. (`World::root` is a folder named `world`.)
fn mount_of(p: &VPath) -> Option<char> {
    let mut names = p.inner().components().skip_while(|name| *name != "world");
    match names.nth(1) {
        Some("a") => Some('a'),
        Some("b") => Some('b'),
        _ => None,
    }
}

const BOTH: [Driver; 2] = [Driver::Asks, Driver::Remembers];

type AtCall = Box<dyn Fn(&str, &Path) + Send + Sync>;

/// `LocalFs` with two mounts, `<root>/a` and `<root>/b`: of one storage
/// (what is there is in `a`), or of two.
pub struct TwoMounts {
    root: PathBuf,
    one_storage: bool,
    driver: Driver,
    /// In mount `a`: the folders it has listed, and what it saw there.
    remembered: Mutex<HashMap<PathBuf, HashSet<String>>>,
    /// Folder in which nothing can be made.
    no_mkdir: Option<PathBuf>,
    /// The mount, `a` or `b`, that knows no fractions of a second.
    whole_seconds: Option<&'static str>,
    /// Mount `b` shows other times: of when a file was uploaded (S3), or the
    /// ones the folder had when each was looked at.
    other_times: bool,
    /// Called at each reading of a file through mount `b`, before it.
    at_read: Option<Box<dyn Fn() + Send + Sync>>,
    /// Called at each `stat`, `open_read`, `link` and `symlink`, before it,
    /// with its name and path.
    at_call: Option<AtCall>,
    /// No file can be read through mount `b`.
    unreadable: bool,
    /// Mount `b` was unmounted: its folder is one of the drive below.
    unmounted: Arc<AtomicBool>,
    /// What mount `b` was asked about already, if it shows every entry as it
    /// was before (longer) the first time.
    shown_old: Option<Mutex<HashSet<PathBuf>>>,
    /// Makes the outer folder of a mark in this folder, but the answer to the
    /// first call gets lost.
    loses_answer: Option<PathBuf>,
    /// Calls about marks.
    marks: Mutex<Vec<String>>,
    /// Called at each, before it does anything, with how many there were.
    at_mark: Option<Box<dyn Fn(usize) + Send + Sync>>,
    /// Without: one with a journal, that never fails.
    drives: Option<Drives>,
    /// Calls about marks in the mount that fails, and how many of them did.
    asked: AtomicUsize,
    failed: AtomicUsize,
}

impl TwoMounts {
    pub fn new(root: &Path, one_storage: bool, driver: Driver) -> TwoMounts {
        let mut remembered = HashMap::new();
        let mut folders = vec![root.join("a")];
        while let Some(folder) = folders.pop() {
            let mut names = HashSet::new();
            for entry in std::fs::read_dir(&folder).unwrap() {
                let entry = entry.unwrap();
                names.insert(entry.file_name().into_string().unwrap());
                if entry.file_type().unwrap().is_dir() {
                    folders.push(entry.path());
                }
            }
            remembered.insert(folder, names);
        }
        TwoMounts {
            root: root.to_path_buf(),
            one_storage,
            remembered: Mutex::new(remembered),
            ..TwoMounts::of_two(driver)
        }
    }

    /// Mounts of two storages in whatever world, for a child process. Nothing
    /// was listed yet.
    pub fn of_two(driver: Driver) -> TwoMounts {
        TwoMounts {
            root: PathBuf::new(),
            one_storage: false,
            driver,
            remembered: Mutex::default(),
            no_mkdir: None,
            whole_seconds: None,
            other_times: false,
            at_read: None,
            at_call: None,
            unreadable: false,
            unmounted: Arc::default(),
            shown_old: None,
            loses_answer: None,
            marks: Mutex::default(),
            at_mark: None,
            drives: None,
            asked: AtomicUsize::new(0),
            failed: AtomicUsize::new(0),
        }
    }

    pub fn on_drives(drives: Drives) -> TwoMounts {
        TwoMounts {
            drives: Some(drives),
            ..TwoMounts::of_two(drives.driver)
        }
    }

    /// Whether a call that writes fails at `p`, whether that is there or not: a
    /// connection can break before the drive has looked.
    fn may_fail(&self, p: &VPath) -> VfsResult<()> {
        let Some(drives) = self.drives.filter(|drives| {
            drives.from > 0
                && mount_of(p) == Some(drives.fails_in)
                && p.inner().as_str().contains("-duet-one-folder")
        }) else {
            return Ok(());
        };
        let nth = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        if nth < drives.from || nth - drives.from >= drives.times {
            return Ok(());
        }
        self.at(p); // (Can hang before.)
        self.failed.fetch_add(1, Ordering::SeqCst);
        let eio = std::io::Error::from_raw_os_error(5);
        Err(Box::new(VfsError::from_io(eio).with_path(p.clone())))
    }

    fn at(&self, p: &VPath) -> VPath {
        let path = Path::new(p.inner().as_str());
        if p.inner().as_str().contains("-duet-one-folder") {
            let count = {
                let mut marks = self.marks.lock().unwrap();
                marks.push(path.display().to_string());
                marks.len()
            };
            if let Some(at_mark) = &self.at_mark {
                at_mark(count);
            }
        }
        match path.strip_prefix(self.root.join("b")) {
            Ok(below) if self.one_storage => vp(&self.root.join("a").join(below)),
            _ => p.clone(),
        }
    }

    /// What mount `a` remembers of the folder `p` is in.
    fn with_names<T>(
        &self,
        p: &VPath,
        f: impl FnOnce(&mut HashSet<String>, &str) -> T,
    ) -> Option<T> {
        let path = Path::new(p.inner().as_str());
        let mut remembered = self.remembered.lock().unwrap();
        let names = remembered.get_mut(path.parent()?)?;
        Some(f(names, p.inner().file_name()?))
    }

    fn hides(&self, p: &VPath) -> bool {
        self.driver == Driver::Remembers
            && self.with_names(p, |names, name| !names.contains(name)) == Some(true)
    }

    /// Seen by the kernel as one folder up as well.
    fn look_up(&self, p: &VPath) -> VfsResult<VPath> {
        let mut above = Some(p.clone());
        while let Some(at) = above {
            if self.hides(&at) {
                self.at(p);
                return Err(error(p, ErrorKind::NotFound));
            }
            above = at.parent();
        }
        Ok(self.at(p))
    }

    fn made(&self, p: &VPath) {
        self.with_names(p, |names, name| names.insert(name.to_string()));
    }

    fn called(&self, name: &str, p: &VPath) {
        if let Some(at_call) = &self.at_call {
            at_call(name, Path::new(p.inner().as_str()));
        }
    }

    fn number(&self, p: &VPath, meta: &mut Metadata) {
        // (`World::root` is a folder of this name.)
        let mut names = p.inner().components().skip_while(|name| *name != "world");
        let mount_of = names.nth(1);
        for (mount, dev) in [("a", 0xa000), ("b", 0xb000)] {
            let is_mounted = mount == "a" || !self.unmounted.load(Ordering::SeqCst);
            if mount_of == Some(mount) && is_mounted {
                meta.dev = Some(dev);
                // sshfs numbers files itself, in the order it meets them.
                meta.ino = meta.ino.map(|ino| ino ^ dev);
                if self.whole_seconds == Some(mount)
                    && let Some(modified) = &mut meta.modified
                {
                    modified.nanos = 0;
                }
                if self.other_times
                    && mount == "b"
                    && let Some(modified) = &mut meta.modified
                {
                    // Each another one, all long ago.
                    let name = p.inner().file_name().unwrap_or_default();
                    let days = 3 + name.bytes().map(i64::from).sum::<i64>() % 7;
                    modified.secs -= days * 24 * 60 * 60;
                }
            }
        }
    }
}

fn error(p: &VPath, kind: ErrorKind) -> Box<VfsError> {
    Box::new(VfsError::new(kind, "simulated").with_path(p.clone()))
}

#[async_trait]
impl FileSystem for TwoMounts {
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
        let folder = p.clone();
        let real = self.at(p);
        // (`LocalFs` is `'static`.)
        Box::pin(LocalFs.read_dir(&real, opts).map(move |chunk| {
            chunk.map(|mut entries| {
                entries.retain(|e| !self.hides(&folder.join(&e.name).unwrap()));
                for entry in &mut entries {
                    self.number(&folder, &mut entry.metadata);
                }
                entries
            })
        }))
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        self.called("stat", p);
        let mut meta = LocalFs.stat(&self.look_up(p)?, follow).await?;
        self.number(p, &mut meta);
        let path = Path::new(p.inner().as_str());
        if let Some(shown) = &self.shown_old
            && path.starts_with(self.root.join("b"))
            && shown.lock().unwrap().insert(path.to_path_buf())
        {
            meta.size += 1;
        }
        Ok(meta)
    }
    async fn may_miss_new_names(&self, _: &VPath) -> bool {
        true
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        LocalFs.volume_stats(&self.at(p)).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        self.called("open_read", p);
        if let Some(at_read) = &self.at_read
            && Path::new(p.inner().as_str()).starts_with(self.root.join("b"))
        {
            at_read();
        }
        if self.unreadable && Path::new(p.inner().as_str()).starts_with(self.root.join("b")) {
            return Err(error(p, ErrorKind::Permission));
        }
        let file = LocalFs.open_read(&self.look_up(p)?).await;
        self.called("is open", p);
        file
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        LocalFs.open_write(&self.at(p), o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        // No list shows a mark while a job works with it.
        let name = p.inner().file_name().unwrap_or_default();
        if name.ends_with("-duet-one-folder") {
            assert!(duet_vfs::unfinished::is_in_use(name), "{name}");
        }
        self.may_fail(p)?;
        let path = Path::new(p.inner().as_str());
        let hidden = self.hides(p);
        if self.no_mkdir.as_deref() == path.parent()
            && (hidden || !Path::new(self.at(p).inner().as_str()).exists())
        {
            return Err(error(p, ErrorKind::Permission));
        }
        if self.loses_answer.is_some()
            && self.loses_answer.as_deref() == path.parent()
            && p.inner().as_str().ends_with("-duet-one-folder")
            && !Path::new(self.at(p).inner().as_str()).exists()
        {
            LocalFs.create_dir(&self.at(p), mode).await?;
            self.made(p);
            return Err(error(p, ErrorKind::Fatal));
        }
        match LocalFs.create_dir(&self.at(p), mode).await {
            Err(e) if hidden && e.kind() == ErrorKind::Conflict => {}
            result => result?,
        }
        self.made(p);
        Ok(())
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        self.may_fail(p)?;
        LocalFs.remove(&self.look_up(p)?, kind).await?;
        self.with_names(p, |names, name| names.remove(name));
        Ok(())
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        LocalFs.rename(&self.at(from), &self.at(to), flags).await?;
        self.made(to);
        Ok(())
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        self.called("link", dest);
        LocalFs.link(&self.at(source), &self.at(dest)).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        self.called("symlink", link_path);
        LocalFs.symlink(target, &self.at(link_path)).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
        LocalFs.set_meta(&self.at(p), m).await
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
        let (from, to) = (self.look_up(from)?, self.at(to));
        LocalFs.server_side_copy(&from, &to, on_progress).await
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        LocalFs.sync(&self.at(p)).await
    }
    /// (Else a resume would leave every source because of the drive: here only
    /// the two mounts are to be a reason.)
    async fn journal_is_certain(&self, _: &VPath) -> bool {
        self.drives.is_none()
    }
    async fn device_of(&self, p: &VPath) -> VfsResult<DeviceIdentity> {
        let dev = self.stat(p, true).await?.dev;
        let mount_id = self.drives.zip(mount_of(p)).map(|(d, m)| d.mount_id(m));
        Ok(DeviceIdentity { dev, mount_id })
    }
}

/// Every entry below `dir` with what it holds. What goes away meanwhile (a
/// search left behind cleans up) is not there.
fn tree(dir: &Path) -> BTreeMap<PathBuf, String> {
    fn there<T>(result: std::io::Result<T>) -> Option<T> {
        match result {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            result => Some(result.unwrap()),
        }
    }
    let mut found = BTreeMap::new();
    for entry in there(std::fs::read_dir(dir)).into_iter().flatten() {
        let path = entry.unwrap().path();
        let Some(meta) = there(std::fs::symlink_metadata(&path)) else {
            continue;
        };
        let kind = meta.file_type();
        let what = if kind.is_symlink() {
            there(std::fs::read_link(&path)).map(|to| format!("-> {}", to.display()))
        } else if kind.is_dir() {
            found.extend(tree(&path));
            Some("folder".to_string())
        } else {
            there(std::fs::read(&path)).map(|data| String::from_utf8_lossy(&data).into_owned())
        };
        if let Some(what) = what {
            found.insert(path, what);
        }
    }
    found
}

/// A file, and a folder with everything in it that is carried over in a way
/// of its own.
fn fill(dir: &Path) {
    write_file(&dir.join("f"), b"the file");
    write_file(&dir.join("d/g"), b"in the folder");
    write_file(&dir.join("d/sub/h"), b"deeper");
    std::fs::create_dir_all(dir.join("d/empty/empty")).unwrap();
    write_file(&dir.join("d/l1"), b"linked");
    std::fs::hard_link(dir.join("d/l1"), dir.join("d/l2")).unwrap();
    std::os::unix::fs::symlink("g", dir.join("d/s")).unwrap();
    for file in ["f", "d/g", "d/sub/h", "d/l1"] {
        let file = std::fs::File::open(dir.join(file)).unwrap();
        let time = std::time::Duration::new(1_000_000_000, 123_456_789);
        file.set_modified(std::time::UNIX_EPOCH + time).unwrap();
    }
}

fn options(policy: ConflictPolicy, verify: bool) -> PlanOptions {
    PlanOptions {
        default_conflict: policy,
        verify,
        ..PlanOptions::default()
    }
}

fn plan(
    fs: &dyn FileSystem,
    kind: JobKind,
    sources: &[PathBuf],
    dest: &Path,
    options: PlanOptions,
) -> Plan {
    let sources: Vec<VPath> = sources.iter().map(|p| vp(p)).collect();
    let (dest, cancel) = (vp(dest), CancelToken::new());
    block_on(async {
        match kind {
            JobKind::Move => plan_move(fs, &sources, &dest, options, &cancel).await,
            _ => plan_copy(fs, &sources, &dest, options, &cancel).await,
        }
    })
    .expect("plan")
}

fn one_storage(driver: Driver) -> (World, Arc<TwoMounts>) {
    let world = World::new();
    fill(&world.root.join("a"));
    std::fs::create_dir(world.root.join("b")).unwrap();
    let fs = Arc::new(TwoMounts::new(&world.root, true, driver));
    (world, fs)
}

#[track_caller]
fn assert_refused(report: &JobReport, context: &str) {
    let first = report.errors.first();
    assert!(
        first.is_some_and(|e| {
            e.message.contains("is the same folder as") || e.message.contains("it cannot be told")
        }),
        "{context}: {report:?}"
    );
    assert_eq!(report.files_completed, 0, "{context}");
}

#[test]
fn a_move_onto_itself_changes_nothing() {
    for driver in BOTH {
        for policy in [
            ConflictPolicy::Overwrite,
            ConflictPolicy::OverwriteIfOlder,
            ConflictPolicy::AutoRename,
        ] {
            for verify in [false, true] {
                for items in [&["f"][..], &["d"], &["f", "d"]] {
                    let context = format!("{driver:?} {policy:?} verify {verify} {items:?}");
                    let (world, fs) = one_storage(driver);
                    let a = world.root.join("a");
                    let before = tree(&a);
                    let sources: Vec<PathBuf> = items.iter().map(|n| a.join(n)).collect();
                    let to = world.root.join("b");
                    let options = options(policy, verify);
                    let plan = plan(&*fs, JobKind::Move, &sources, &to, options);
                    let report = run_job(fs, &world.state, JOB, JobKind::Move, plan, 4);
                    assert_eq!(tree(&a), before, "{context}: {report:?}");
                    assert_refused(&report, &context);
                }
            }
        }
    }
}

/// A folder of nothing but links and empty folders: there is no file whose
/// copy could tell.
#[test]
fn a_folder_without_files_moved_onto_itself_stays() {
    for driver in BOTH {
        let world = World::new();
        let a = world.root.join("a");
        std::fs::create_dir_all(a.join("d/empty")).unwrap();
        std::os::unix::fs::symlink("nowhere", a.join("d/s")).unwrap();
        let before = tree(&a);
        let fs = Arc::new(TwoMounts::new(&world.root, true, driver));
        let to = world.root.join("b");
        let options = options(ConflictPolicy::Overwrite, false);
        let plan = plan(&*fs, JobKind::Move, &[a.join("d")], &to, options);
        let report = run_job(fs, &world.state, JOB, JobKind::Move, plan, 4);
        assert_eq!(tree(&a), before, "{driver:?}: {report:?}");
        assert_refused(&report, &format!("{driver:?}"));
    }
}

#[test]
fn a_folder_moved_into_its_own_subfolder_stays() {
    for driver in BOTH {
        for to in ["d", "d/sub", "d/empty/empty"] {
            let context = format!("{driver:?} into {to}");
            let (world, fs) = one_storage(driver);
            let a = world.root.join("a");
            let before = tree(&a);
            let to = world.root.join("b").join(to);
            let options = options(ConflictPolicy::Overwrite, false);
            let plan = plan(&*fs, JobKind::Move, &[a.join("d")], &to, options);
            let report = run_job(fs, &world.state, JOB, JobKind::Move, plan, 4);
            assert_eq!(tree(&a), before, "{context}: {report:?}");
            assert_refused(&report, &context);
        }
    }
}

/// Items from several folders, one of them the destination.
#[test]
fn one_folder_of_many_stops_the_job() {
    for driver in BOTH {
        let (world, fs) = one_storage(driver);
        let a = world.root.join("a");
        let before = tree(&a);
        let sources = [a.join("d/sub/h"), a.join("d/g"), a.join("f")];
        let to = world.root.join("b/d");
        let options = options(ConflictPolicy::Overwrite, false);
        let plan = plan(&*fs, JobKind::Move, &sources, &to, options);
        let report = run_job(fs, &world.state, JOB, JobKind::Move, plan, 4);
        assert_eq!(tree(&a), before, "{driver:?}: {report:?}");
        assert_refused(&report, &format!("{driver:?}"));
    }
}

/// A job killed by an older version after it had replaced the file: only the
/// removal is left, and what it would remove is the copy.
#[test]
fn a_resume_does_not_remove_the_file_that_replaced_itself() {
    for driver in BOTH {
        for verify in [false, true] {
            let context = format!("{driver:?} verify {verify}");
            let (world, fs) = one_storage(driver);
            let f = world.root.join("a/f");
            let to = world.root.join("b");
            let options = options(ConflictPolicy::Overwrite, verify);
            let plan = plan(&*fs, JobKind::Move, std::slice::from_ref(&f), &to, options);
            assert!(matches!(plan.steps[0], Step::CopyFile { .. }));
            let copy = world.root.join("a/copy");
            write_file(&copy, b"the file");
            std::fs::rename(&copy, &f).unwrap();
            let left = only_removals(&*fs, plan);
            let removes = |step: &Step| matches!(step, Step::Remove { .. });
            assert!(left.steps.iter().any(removes), "{context}: {left:?}");
            let report = run_job(fs, &world.state, RESUME_JOB, JobKind::Move, left, 4);
            assert_eq!(std::fs::read(&f).unwrap(), b"the file", "{context}");
            assert_refused(&report, &context);
        }
    }
}

/// Neither does "Re-run failed", of the refused job or of one that got as far
/// as the removal.
#[test]
fn a_rerun_is_refused_again() {
    for driver in BOTH {
        let (world, fs) = one_storage(driver);
        let a = world.root.join("a");
        let before = tree(&a);
        let to = world.root.join("b");
        let options = options(ConflictPolicy::Overwrite, false);
        let plan = plan(&*fs, JobKind::Move, &[a.join("f")], &to, options);
        let report = run_job(
            fs.clone(),
            &world.state,
            JOB,
            JobKind::Move,
            plan.clone(),
            4,
        );
        let whole = plan_from_report(&plan, &report);
        let mut only_removal = report.clone();
        only_removal
            .errors
            .retain(|e| matches!(plan.steps[e.step_index as usize], Step::Remove { .. }));
        assert_eq!(only_removal.errors.len(), 1);
        let removal = plan_from_report(&plan, &only_removal);
        for (id, again) in [(RESUME_JOB, whole), (RESUME_JOB + 1, removal)] {
            assert!(!again.steps.is_empty());
            let report = run_job(fs.clone(), &world.state, id, JobKind::Move, again, 4);
            assert_eq!(tree(&a), before, "{driver:?} {id}: {report:?}");
            assert_refused(&report, &format!("{driver:?} {id}"));
        }
    }
}

/// A copy removes nothing. Where it is noticed it is refused like within one
/// mount; where not, the content is there all the time.
#[test]
fn a_copy_onto_itself_loses_nothing() {
    for driver in BOTH {
        let (world, fs) = one_storage(driver);
        let a = world.root.join("a");
        let before = tree(&a);
        let to = world.root.join("b");
        let options = options(ConflictPolicy::Overwrite, false);
        let sources = [a.join("f"), a.join("d")];
        let plan = plan(&*fs, JobKind::Copy, &sources, &to, options);
        let report = run_job(fs, &world.state, JOB, JobKind::Copy, plan, 4);
        assert_eq!(tree(&a), before, "{driver:?}: {report:?}");
        if driver == Driver::Asks {
            assert_refused(&report, "copy");
        } else {
            assert!(report.errors.is_empty(), "{report:?}");
        }
    }
}

/// Two drives with the same files on them: moved, whatever they are called
/// and hold, with a cost that does not grow with their number.
#[test]
fn a_move_between_two_folders_is_not_stopped() {
    for driver in BOTH {
        for files in [1, 200] {
            let world = World::new();
            let (a, b) = (world.root.join("a"), world.root.join("b"));
            for dir in [&a, &b] {
                fill(dir);
                for n in 0..files {
                    write_file(&dir.join(format!("d/many/{n}")), b"alike");
                    set_mtime(&dir.join(format!("d/many/{n}")), 1_000_000_000);
                }
            }
            let before = tree(&b);
            let fs = Arc::new(TwoMounts::new(&world.root, false, driver));
            let options = options(ConflictPolicy::Overwrite, false);
            let plan = plan(
                &*fs,
                JobKind::Move,
                &[a.join("f"), a.join("d")],
                &b,
                options,
            );
            let report = run_job(fs.clone(), &world.state, JOB, JobKind::Move, plan, 4);
            assert!(report.errors.is_empty(), "{driver:?}: {report:?}");
            assert!(report.skipped.is_empty(), "{driver:?}: {report:?}");
            assert_eq!(tree(&a), BTreeMap::new(), "{driver:?}");
            assert_eq!(tree(&b), before, "{driver:?}");
            let marks = fs.marks.lock().unwrap();
            // (Two of them ask which drive the inner folder is made on, and
            // removed from: `drives::Watched`.)
            assert_eq!(marks.len(), 10, "{driver:?} {files}: {marks:#?}");
        }
    }
}

/// A destination in which only the folders below can be written to.
#[test]
fn without_a_mark_the_first_file_decides() {
    for (one_storage, alike) in [(true, true), (false, false)] {
        let world = World::new();
        let (a, b) = (world.root.join("a"), world.root.join("b"));
        fill(&a);
        if !one_storage {
            write_file(&b.join("d/g"), b"older");
        }
        std::fs::create_dir_all(&b).unwrap();
        let before = tree(&a);
        let mut fs = TwoMounts::new(&world.root, one_storage, Driver::Asks);
        fs.no_mkdir = Some(b.clone());
        let fs = Arc::new(fs);
        let options = options(ConflictPolicy::Overwrite, false);
        let plan = plan(&*fs, JobKind::Move, &[a.join("d")], &b, options);
        let report = run_job(fs, &world.state, JOB, JobKind::Move, plan, 4);
        if alike {
            assert_eq!(tree(&a), before, "{report:?}");
            let told = &report.errors[0].message;
            assert!(told.contains("cannot be told"), "{told}");
        } else {
            assert_eq!(std::fs::read(b.join("d/g")).unwrap(), b"in the folder");
            assert!(!a.join("d/g").exists(), "{report:?}");
        }
    }
}

/// One folder where no mark can be made, and one of the mounts rounds times.
fn rounded(whole_seconds: &'static str) -> (World, Arc<TwoMounts>) {
    let (world, _) = one_storage(Driver::Asks);
    let mut fs = TwoMounts::new(&world.root, true, Driver::Asks);
    fs.no_mkdir = Some(world.root.join("b"));
    fs.whole_seconds = Some(whole_seconds);
    (world, Arc::new(fs))
}

/// A server that counts in whole seconds, and a disk that does not: no file
/// has quite the time that it has itself.
#[test]
fn a_file_is_known_by_a_rounded_time() {
    use ConflictPolicy::{Overwrite, OverwriteIfDifferentSize, OverwriteIfOlder, Skip};
    for whole_seconds in ["a", "b"] {
        for policy in [Overwrite, OverwriteIfOlder, OverwriteIfDifferentSize, Skip] {
            for item in ["f", "d"] {
                let context = format!("{whole_seconds} {policy:?} {item}");
                let (world, fs) = rounded(whole_seconds);
                let a = world.root.join("a");
                let before = tree(&a);
                let to = world.root.join("b");
                let options = options(policy, false);
                let plan = plan(&*fs, JobKind::Move, &[a.join(item)], &to, options);
                let report = run_job(fs, &world.state, JOB, JobKind::Move, plan, 4);
                assert_eq!(tree(&a), before, "{context}: {report:?}");
                // (The other policies leave what is there.)
                if policy == Overwrite || (policy == OverwriteIfOlder && whole_seconds == "b") {
                    assert_refused(&report, &context);
                }
            }
        }
    }
}

/// Neither mount rounds, and still no file has the time that it has itself.
/// `files` in `d`, all alike but the time and the content.
fn with_other_times(one_storage: bool, files: usize) -> (World, TwoMounts) {
    let world = World::new();
    let (a, b) = (world.root.join("a"), world.root.join("b"));
    for (dir, what) in [(&a, "text"), (&b, "TEXT")] {
        for n in 0..files {
            let file = dir.join(format!("d/{n:02}"));
            if one_storage && dir == &b {
                continue;
            }
            // Different only at the end, which is read, too.
            write_file(&file, format!("{n:060000}{n:060000} {what}").as_bytes());
            set_mtime(&file, 1_000_000_000 + 86_400 * n as u64);
        }
    }
    for dir in [&a, &b] {
        std::fs::create_dir_all(dir.join("d")).unwrap();
    }
    if one_storage {
        std::fs::remove_dir(b.join("d")).unwrap();
    }
    let mut fs = TwoMounts::new(&world.root, one_storage, Driver::Asks);
    fs.no_mkdir = Some(b);
    fs.other_times = true;
    (world, fs)
}

/// As two remotes for one bucket can be, or one that shows the folder's time.
#[test]
fn files_with_other_times_are_not_moved_onto_themselves() {
    use ConflictPolicy::{Overwrite, OverwriteIfOlder, Skip};
    for policy in [Overwrite, OverwriteIfOlder, Skip] {
        for (killed, asks) in [(false, false), (false, true), (true, false)] {
            let context = format!("{policy:?}, only removals {killed}, asks {asks}");
            let (world, fs) = with_other_times(true, 20);
            let a = world.root.join("a");
            let before = tree(&a);
            let to = world.root.join("b");
            let options = options(policy, false);
            let mut plan = plan(&fs, JobKind::Move, &[a.join("d")], &to, options);
            if killed {
                plan = only_removals(&fs, plan);
            }
            let resolver =
                asks.then(|| Arc::new(Always(policy, false, Mutex::default())) as Arc<_>);
            let control = ExecutionControl::new();
            let (report, _) = run_with(Arc::new(fs), &world, plan, control, resolver);
            assert_eq!(tree(&a), before, "{context}: {report:?}");
            if policy != Skip && !asks {
                assert_refused(&report, &context);
                let told = &report.errors[0].message;
                assert!(!told.contains("if older"), "{told}");
            }
            if policy != Skip && asks {
                let refused = report.errors.iter();
                let refused = refused.filter(|e| e.message.contains("it was not replaced"));
                assert_eq!(refused.count(), 20, "{context}: {report:?}");
            }
        }
    }
}

/// Other files of the same names and lengths are replaced, whatever their
/// times; each is read at both ends once before the job, if at all, and once
/// in it.
#[test]
fn files_of_the_same_length_are_moved_onto_other_ones() {
    use ConflictPolicy::{Overwrite, OverwriteIfOlder};
    for policy in [Overwrite, OverwriteIfOlder] {
        let (world, mut fs) = with_other_times(false, 20);
        let (a, b) = (world.root.join("a"), world.root.join("b"));
        let reads = Arc::new(Mutex::new(0));
        let count = Arc::clone(&reads);
        fs.at_read = Some(Box::new(move || *count.lock().unwrap() += 1));
        let expected: Vec<String> = tree(&a).into_values().collect();
        let options = options(policy, false);
        let plan = plan(&fs, JobKind::Move, &[a.join("d")], &b, options);
        let control = ExecutionControl::new();
        let (report, _) = run_with(Arc::new(fs), &world, plan, control, None);
        assert!(report.errors.is_empty(), "{policy:?}: {report:?}");
        assert!(report.skipped.is_empty(), "{policy:?}: {report:?}");
        assert_eq!(tree(&a), BTreeMap::new(), "{policy:?}");
        let now: Vec<String> = tree(&b).into_values().collect();
        assert!(now == expected, "{policy:?}: {:?}", tree(&b).keys());
        assert_eq!(*reads.lock().unwrap(), 2 * (8 + 20), "{policy:?}");
    }
}

/// Files that stay, and those that differ by their length, are not read.
#[test]
fn only_files_that_would_be_replaced_are_read() {
    for policy in [ConflictPolicy::Skip, ConflictPolicy::Overwrite] {
        let (world, mut fs) = with_other_times(false, 20);
        let (a, b) = (world.root.join("a"), world.root.join("b"));
        if policy == ConflictPolicy::Overwrite {
            for n in 0..20 {
                write_file(&b.join(format!("d/{n:02}")), b"short");
            }
        }
        let reads = Arc::new(Mutex::new(0));
        let count = Arc::clone(&reads);
        fs.at_read = Some(Box::new(move || *count.lock().unwrap() += 1));
        let options = options(policy, false);
        let plan = plan(&fs, JobKind::Move, &[a.join("d")], &b, options);
        let control = ExecutionControl::new();
        let (report, _) = run_with(Arc::new(fs), &world, plan, control, None);
        assert!(report.errors.is_empty(), "{policy:?}: {report:?}");
        assert_eq!(*reads.lock().unwrap(), 0, "{policy:?}");
    }
}

/// Two accounts with an empty file in both, last changed at another time:
/// everything else is moved, and that one stays and is reported. In one
/// folder every file stays.
#[test]
fn an_empty_file_does_not_stop_the_others() {
    for (one_storage, only_empty) in [(false, false), (true, false), (true, true)] {
        for policy in [ConflictPolicy::Overwrite, ConflictPolicy::OverwriteIfOlder] {
            let context = format!("{one_storage} {only_empty} {policy:?}");
            let files = if only_empty { 0 } else { 20 };
            let (world, fs) = with_other_times(one_storage, files);
            let (a, b) = (world.root.join("a"), world.root.join("b"));
            // (More than are compared before the job.)
            let empty: Vec<String> = (0..12).map(|n| format!("d/.empty{n:02}")).collect();
            for dir in if one_storage { vec![&a] } else { vec![&a, &b] } {
                for name in &empty {
                    write_file(&dir.join(name), b"");
                    set_mtime(&dir.join(name), 1_000_000_000);
                }
            }
            let before = tree(&a);
            let options = options(policy, false);
            let plan = plan(&fs, JobKind::Move, &[a.join("d")], &b, options);
            let control = ExecutionControl::new();
            let (report, _) = run_with(Arc::new(fs), &world, plan, control, None);
            if one_storage {
                assert_eq!(tree(&a), before, "{context}: {report:?}");
            } else {
                let kept = empty.iter().map(|name| (a.join(name), String::new()));
                let mut kept: BTreeMap<PathBuf, String> = kept.collect();
                kept.insert(a.join("d"), "folder".to_string());
                assert_eq!(tree(&a), kept, "{context}: {report:?}");
                for n in 0..files {
                    let text = std::fs::read(b.join(format!("d/{n:02}"))).unwrap();
                    assert!(text.ends_with(b" text"), "{context} {n}");
                }
            }
            if !one_storage || only_empty {
                let of = |name: &String| {
                    let path = b.join(name).display().to_string();
                    let errors = report.errors.iter();
                    let mut told = errors.filter(|e| e.message.contains(&path));
                    told.any(|e| e.message.contains("it was not replaced"))
                };
                assert!(empty.iter().all(of), "{context}: {report:?}");
            }
        }
    }
}

/// A file that cannot be read is not replaced, and the message says why.
#[test]
fn a_file_that_cannot_be_read_is_named() {
    for asks in [false, true] {
        let (world, mut fs) = with_other_times(false, 3);
        let (a, b) = (world.root.join("a"), world.root.join("b"));
        let before = tree(&world.root);
        fs.unreadable = true;
        let options = options(ConflictPolicy::Overwrite, false);
        let plan = plan(&fs, JobKind::Move, &[a.join("d")], &b, options);
        let policy = ConflictPolicy::Overwrite;
        let resolver = asks.then(|| Arc::new(Always(policy, false, Mutex::default())) as Arc<_>);
        let control = ExecutionControl::new();
        let (report, _) = run_with(Arc::new(fs), &world, plan, control, resolver);
        assert_eq!(tree(&world.root), before, "asks {asks}: {report:?}");
        let told = &report.errors[0].message;
        let unread = format!("{}/d/", b.display());
        assert!(told.contains("could not be read (simulated)"), "{told}");
        assert!(told.contains(&unread), "{told}");
    }
}

/// A connection on which the first reading takes longer than Duet waits for
/// other answers.
#[test]
fn slow_files_are_compared_all_the_same() {
    let (world, mut fs) = with_other_times(false, 1);
    let (a, b) = (world.root.join("a"), world.root.join("b"));
    let slow = std::time::Duration::from_millis(2500);
    let first = std::sync::Once::new();
    fs.at_read = Some(Box::new(move || {
        first.call_once(|| std::thread::sleep(slow))
    }));
    let options = options(ConflictPolicy::Overwrite, false);
    let plan = plan(&fs, JobKind::Move, &[a.join("d")], &b, options);
    let control = ExecutionControl::new();
    let (report, _) = run_with(Arc::new(fs), &world, plan, control, None);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(tree(&a), BTreeMap::new());
}

/// Cancelled while a file is read that takes for ever, before the job and in
/// it: the job ends all the same, and nothing is replaced or left.
#[test]
fn a_cancel_does_not_wait_for_a_file_that_is_compared() {
    for asks in [false, true] {
        let (world, mut fs) = with_other_times(false, 20);
        let before = tree(&world.root);
        let control = ExecutionControl::new();
        let (cancels, answers) = (control.clone(), Arc::new(AtomicBool::new(false)));
        let waits = Arc::clone(&answers);
        fs.at_read = Some(Box::new(move || {
            cancels.cancel();
            while !waits.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }));
        let (a, b) = (world.root.join("a"), world.root.join("b"));
        let options = options(ConflictPolicy::Overwrite, false);
        let plan = plan(&fs, JobKind::Move, &[a.join("d")], &b, options);
        let resolver = asks.then(|| {
            Arc::new(Always(ConflictPolicy::Overwrite, false, Mutex::default())) as Arc<_>
        });
        let journal = Journal::open(JobId(JOB), &world.state).unwrap();
        let (events, _kept) = tokio::sync::mpsc::unbounded_channel();
        let kind = JobKind::Move;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let limit = std::time::Duration::from_secs(20);
        let job = execute(
            Arc::new(fs),
            JobId(JOB),
            kind,
            plan,
            journal,
            4,
            events,
            control,
            resolver,
        );
        let ended = runtime.block_on(async { tokio::time::timeout(limit, job).await });
        answers.store(true, Ordering::SeqCst); // Or the runtime waits for it.
        let report = ended.expect("the job ends");
        assert!(report.errors.is_empty(), "asks {asks}: {report:?}");
        assert_eq!(tree(&world.root), before, "asks {asks}");
    }
}

/// More files than are compared before the job, and only the last one is
/// older for being rounded.
#[test]
fn a_file_that_was_not_compared_is_not_replaced_by_itself() {
    let (world, fs) = rounded("b");
    let a = world.root.join("a");
    for n in 0..40 {
        write_file(&a.join(format!("d/{n:02}")), b"alike");
        set_mtime(&a.join(format!("d/{n:02}")), 1_000_000_000);
    }
    for file in ["d/g", "d/sub/h", "d/l1", "d/l2"] {
        std::fs::remove_file(a.join(file)).unwrap();
    }
    std::fs::remove_dir_all(a.join("d/empty")).unwrap();
    std::fs::remove_file(a.join("d/s")).unwrap();
    std::fs::remove_dir(a.join("d/sub")).unwrap();
    write_file(&a.join("d/last"), b"with a time of its own");
    let before = tree(&a);
    let to = world.root.join("b");
    let options = options(ConflictPolicy::OverwriteIfOlder, false);
    let mut plan = plan(&*fs, JobKind::Move, &[a.join("d")], &to, options);
    // Compared are the first ones that would be removed.
    let of_last = |step: &Step| matches!(step, Step::Remove { target, .. } if target.to_string().ends_with("/last"));
    let first = |step: &Step| matches!(step, Step::Remove { .. });
    let (at, from) = (
        plan.steps.iter().position(of_last).unwrap(),
        plan.steps.iter().position(first).unwrap(),
    );
    let to = plan.steps.len() - 2;
    assert!(at >= from);
    plan.steps.swap(at, to);
    let report = run_job(fs, &world.state, JOB, JobKind::Move, plan, 4);
    assert_eq!(tree(&a), before, "{report:?}");
    let first = report.errors.first();
    assert!(
        first.is_some_and(|e| e.message.contains("it was not replaced")),
        "{:?}",
        report.errors
    );
    assert!(report.skipped.len() >= 40, "{report:?}");
}

/// Links go other ways than files. The driver shows all that is compared
/// before the job as it was before.
#[test]
fn a_link_is_not_replaced_by_itself() {
    for item in ["symlink", "hard link"] {
        let (world, _) = one_storage(Driver::Asks);
        let a = world.root.join("a");
        std::fs::remove_dir_all(a.join("d")).unwrap();
        std::fs::create_dir(a.join("d")).unwrap();
        for n in 0..12 {
            let link = a.join(format!("d/{n:02}"));
            match item {
                "symlink" => std::os::unix::fs::symlink("../f", link).unwrap(),
                _ if n == 0 => write_file(&link, b"linked"),
                _ => std::fs::hard_link(a.join("d/00"), link).unwrap(),
            }
        }
        let mut fs = TwoMounts::new(&world.root, true, Driver::Asks);
        fs.no_mkdir = Some(world.root.join("b"));
        fs.shown_old = Some(Mutex::default());
        let options = options(ConflictPolicy::Overwrite, false);
        let to = world.root.join("b");
        let plan = plan(&fs, JobKind::Move, &[a.join("d")], &to, options);
        let shown = fs.shown_old.as_ref().unwrap();
        shown.lock().unwrap().clear();
        let before = tree(&a);
        // The first name gets out of the way, so that there is something to
        // link the others to.
        let resolver =
            (item == "hard link").then(|| Arc::new(FirstRenamed(Mutex::new(true))) as Arc<_>);
        let control = ExecutionControl::new();
        let (report, _) = run_with(Arc::new(fs), &world, plan, control, resolver);
        let now = tree(&a);
        let gone = before.keys().filter(|path| !now.contains_key(*path));
        let renamed = usize::from(item == "hard link");
        assert_eq!(gone.count(), renamed, "{item}: {report:?}");
        assert_eq!(now.len(), before.len(), "{report:?}");
        let refused = report.errors.iter();
        let refused = refused.filter(|e| e.message.contains("it was not replaced"));
        assert_eq!(refused.count(), 12 - renamed, "{item}: {report:?}");
    }
}

/// The destination is unmounted while a link is compared with what it would
/// replace: what has the same name under the mount point stays.
#[test]
fn a_link_replaces_nothing_under_a_mount_point() {
    // (Of a symlink nothing is read; looking can take long, too.)
    for (item, during) in [("link", "open_read"), ("symlink", "stat")] {
        let world = World::new();
        let (a, b) = (world.root.join("a"), world.root.join("b"));
        let symlink = |to: &str, at: PathBuf| std::os::unix::fs::symlink(to, at).unwrap();
        std::fs::create_dir_all(b.join("d")).unwrap();
        write_file(&a.join("d/first"), b"text");
        if item == "link" {
            std::fs::hard_link(a.join("d/first"), a.join("d/link")).unwrap();
        } else {
            symlink("here", a.join("d/link"));
        }
        let mut fs = TwoMounts::new(&world.root, false, Driver::Asks);
        fs.no_mkdir = Some(b.clone());
        fs.other_times = true;
        let options = options(ConflictPolicy::Overwrite, false);
        let plan = plan(&fs, JobKind::Move, &[a.join("d")], &b, options);
        // (Of two names of a file either can be the one that is linked.)
        let name = plan.steps.iter().find_map(|step| match step {
            Step::Link { dest, .. } => dest.inner().file_name(),
            Step::Symlink { link_path, .. } => link_path.inner().file_name(),
            _ => None,
        });
        let link = Path::new("d").join(name.expect("a link"));
        match item {
            "link" => write_file(&b.join(&link), b"TEXT"),
            _ => symlink("gone", b.join(&link)),
        }
        let before = tree(&a);
        // Compared is after the first try to make the link has failed.
        let (tried, unmounted) = (AtomicBool::new(false), Arc::clone(&fs.unmounted));
        let (source, dest, drive) = (a.join(&link), b.clone(), world.root.join("drive"));
        let (at, is_open) = (link.clone(), AtomicBool::new(false));
        let pulled = drive.clone();
        fs.at_call = Some(Box::new(move |call, path| {
            if call == item && path == dest.join(&at) {
                tried.store(true, Ordering::SeqCst);
            }
            // (Both are read at the same time.)
            if call == "is open" && path == dest.join(&at) && tried.load(Ordering::SeqCst) {
                is_open.store(true, Ordering::SeqCst);
            }
            if call == during
                && path == source
                && tried.load(Ordering::SeqCst)
                && !unmounted.swap(true, Ordering::SeqCst)
            {
                while item == "link" && !is_open.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                std::fs::rename(&dest, &pulled).unwrap();
                write_file(&dest.join(&at), b"below the mount point");
            }
        }));
        let gone = Arc::clone(&fs.unmounted);
        let control = ExecutionControl::new();
        let (report, _) = run_with(Arc::new(fs), &world, plan, control, None);
        assert!(gone.load(Ordering::SeqCst), "{item}: {report:?}");
        assert_eq!(tree(&a), before, "{item}: {report:?}");
        let below = tree(&b).remove(&b.join(&link));
        assert_eq!(below.as_deref(), Some("below the mount point"), "{item}");
        assert_eq!(tree(&b).len(), 2, "{item}: {:?}", tree(&b));
        assert!(tree(&drive).contains_key(&drive.join(&link)), "{item}");
        let first = &report.errors.first().expect("an error").message;
        assert!(first.contains("is no longer on the drive"), "{first}");
    }
}

/// Until it was asked once.
struct FirstRenamed(Mutex<bool>);

impl ConflictResolver for FirstRenamed {
    fn resolve(&self, _: &ConflictPrompt) -> ConflictResolution {
        let is_first = std::mem::take(&mut *self.0.lock().unwrap());
        ConflictResolution::once(match is_first {
            true => ConflictPolicy::AutoRename,
            false => ConflictPolicy::Overwrite,
        })
    }
}

/// Answers every conflict alike.
struct Always(ConflictPolicy, bool, Mutex<usize>);

impl ConflictResolver for Always {
    fn resolve(&self, _: &ConflictPrompt) -> ConflictResolution {
        *self.2.lock().unwrap() += 1;
        if self.1 {
            ConflictResolution::apply_to_all(self.0)
        } else {
            ConflictResolution::once(self.0)
        }
    }
}

/// A job that asks does ask first. Then no answer loses anything.
#[test]
fn a_job_that_asks_is_not_stopped_before() {
    use ConflictPolicy::{AutoRename, Overwrite, OverwriteIfOlder, Skip};
    for whole_seconds in ["a", "b"] {
        for policy in [Overwrite, OverwriteIfOlder, Skip, AutoRename] {
            for to_all in [false, true] {
                let context = format!("{whole_seconds} {policy:?} {to_all}");
                let (world, fs) = rounded(whole_seconds);
                let a = world.root.join("a");
                std::fs::remove_dir_all(a.join("d/empty")).unwrap();
                std::fs::remove_file(a.join("d/s")).unwrap();
                std::fs::remove_file(a.join("d/l2")).unwrap();
                let content: Vec<String> = tree(&a).into_values().collect();
                let to = world.root.join("b");
                let options = options(Overwrite, false);
                let sources = [a.join("f"), a.join("d")];
                let plan = plan(&*fs, JobKind::Move, &sources, &to, options);
                let answers = Arc::new(Always(policy, to_all, Mutex::default()));
                let resolver = Some(Arc::clone(&answers) as Arc<dyn ConflictResolver>);
                let control = ExecutionControl::new();
                let (report, _) = run_with(fs, &world, plan, control, resolver);
                let mut now: Vec<String> = tree(&a).into_values().collect();
                let mut then = content;
                now.sort();
                then.sort();
                // (Also where it got another name.)
                assert_eq!(now, then, "{context}: {report:?}");
                assert!(*answers.2.lock().unwrap() > 0, "{context}");
                let refused = report.errors.iter();
                let refused = refused.filter(|e| e.message.contains("it was not replaced"));
                let expected = match policy {
                    Overwrite => 4,
                    OverwriteIfOlder if whole_seconds == "b" => 4,
                    _ => 0,
                };
                assert_eq!(refused.count(), expected, "{context}: {report:?}");
            }
        }
    }
}

/// Folders without a file in them that the destination has too: removed as
/// the source's, they would be gone. Between two storages they are moved if
/// anything is different.
#[test]
fn folders_without_files_are_not_removed_for_themselves() {
    use ConflictPolicy::{Overwrite, Skip};
    for policy in [Overwrite, Skip] {
        for one_storage in [true, false] {
            let world = World::new();
            let (a, b) = (world.root.join("a"), world.root.join("b"));
            std::fs::create_dir_all(a.join("d/x/y")).unwrap();
            std::fs::create_dir_all(a.join("d/z")).unwrap();
            std::fs::create_dir_all(b.join("d/x")).unwrap();
            let before = tree(&a);
            let mut fs = TwoMounts::new(&world.root, one_storage, Driver::Asks);
            fs.no_mkdir = Some(b.clone());
            let fs = Arc::new(fs);
            let plan = plan(
                &*fs,
                JobKind::Move,
                &[a.join("d")],
                &b,
                options(policy, false),
            );
            let report = run_job(fs, &world.state, JOB, JobKind::Move, plan, 4);
            if one_storage {
                assert_eq!(tree(&a), before, "{policy:?}: {report:?}");
                assert_refused(&report, "folders");
            } else {
                assert_eq!(tree(&a), BTreeMap::new(), "{policy:?}: {report:?}");
                assert!(b.join("d/x/y").is_dir() && b.join("d/z").is_dir());
            }
        }
    }
}

/// Nothing can be made in the source's own folder, but in the one below it,
/// and its driver knows of no new name.
#[test]
fn a_source_that_takes_no_mark_is_not_another_folder() {
    let (world, _) = one_storage(Driver::Remembers);
    let a = world.root.join("a");
    let before = tree(&a);
    let mut fs = TwoMounts::new(&world.root, true, Driver::Remembers);
    fs.no_mkdir = Some(a.clone());
    let fs = Arc::new(fs);
    let to = world.root.join("b");
    let options = options(ConflictPolicy::Overwrite, false);
    let plan = plan(&*fs, JobKind::Move, &[a.join("d")], &to, options);
    let report = run_job(fs, &world.state, JOB, JobKind::Move, plan, 4);
    assert_eq!(tree(&a), before, "{report:?}");
    assert_refused(&report, "no mark");
}

/// Somebody cleans up while the job looks: that the mark is not in the
/// source's folder says nothing then.
#[test]
fn a_mark_that_somebody_removed_proves_nothing() {
    for driver in BOTH {
        let world = World::new();
        let a = world.root.join("a");
        fill(&a);
        std::fs::create_dir(world.root.join("b")).unwrap();
        let before = tree(&a);
        let mut fs = TwoMounts::new(&world.root, true, driver);
        let folder = a.clone();
        fs.at_mark = Some(Box::new(move |count| {
            // (Made by the first two calls.)
            for entry in std::fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                if count == 3 && path.to_str().unwrap().ends_with("-duet-one-folder") {
                    std::fs::remove_dir_all(path).unwrap();
                }
            }
        }));
        let fs = Arc::new(fs);
        let options = options(ConflictPolicy::Overwrite, false);
        let to = world.root.join("b");
        let plan = plan(&*fs, JobKind::Move, &[a.join("d")], &to, options);
        let report = run_job(fs, &world.state, JOB, JobKind::Move, plan, 4);
        assert_eq!(tree(&a), before, "{driver:?}: {report:?}");
        assert_refused(&report, &format!("{driver:?}"));
    }
}

/// A move of one file out of each of 60 folders to another storage.
fn from_many_folders(world: &World) -> (TwoMounts, Plan) {
    let (a, b) = (world.root.join("a"), world.root.join("b"));
    let files: Vec<PathBuf> = (0..60).map(|n| a.join(format!("{n}/f{n}"))).collect();
    for file in &files {
        write_file(file, b"a file");
    }
    std::fs::create_dir(&b).unwrap();
    let fs = TwoMounts::new(&world.root, false, Driver::Asks);
    let options = options(ConflictPolicy::Overwrite, false);
    let plan = plan(&fs, JobKind::Move, &files, &b, options);
    (fs, plan)
}

fn run_with(
    fs: Arc<TwoMounts>,
    world: &World,
    plan: Plan,
    control: ExecutionControl,
    resolver: Option<Arc<dyn ConflictResolver>>,
) -> (JobReport, Vec<JobEvent>) {
    let journal = Journal::open(JobId(JOB), &world.state).expect("open journal");
    block_on(async move {
        let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let (id, kind) = (JobId(JOB), JobKind::Move);
        let report = execute(fs, id, kind, plan, journal, 4, events, control, resolver).await;
        let mut events = Vec::new();
        while let Ok(event) = seen.try_recv() {
            events.push(event);
        }
        (report, events)
    })
}

/// Cancelled at every moment of the search, also before it: it ends soon, and
/// no mark is left.
#[test]
fn a_cancelled_job_leaves_no_mark() {
    for at in [0, 1, 2, 3, 4, 7, 20] {
        let world = World::new();
        let (mut fs, plan) = from_many_folders(&world);
        let before = tree(&world.root);
        let control = ExecutionControl::new();
        if at == 0 {
            control.cancel();
        }
        let cancels = control.clone();
        fs.at_mark = Some(Box::new(move |count| {
            if count == at {
                cancels.cancel();
            }
        }));
        let fs = Arc::new(fs);
        let (report, events) = run_with(Arc::clone(&fs), &world, plan, control, None);
        assert_eq!(tree(&world.root), before, "{at}: {report:?}");
        assert!(report.errors.is_empty(), "{at}: {report:?}");
        assert!(
            events.iter().any(|event| matches!(
                event,
                JobEvent::Finished {
                    outcome: JobOutcome::Cancelled,
                    ..
                }
            )),
            "{at}: {events:?}"
        );
        // What was being asked at the time, and the removals.
        let calls = fs.marks.lock().unwrap().len();
        assert!(calls <= if at == 0 { 0 } else { at + 25 }, "{at}: {calls}");
    }
}

/// A job that is cancelled at a drive that does not answer, and ends. What is
/// left of its search waits, in the runtime, until the flag is set.
fn left_behind(world: &World, hangs_at: usize) -> (tokio::runtime::Runtime, Arc<AtomicBool>) {
    let (mut fs, plan) = from_many_folders(world);
    let control = ExecutionControl::new();
    let (cancels, answers) = (control.clone(), Arc::new(AtomicBool::new(false)));
    let waits = Arc::clone(&answers);
    fs.at_mark = Some(Box::new(move |count| {
        if count >= hangs_at {
            cancels.cancel();
            while !waits.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let ended = run_on(&runtime, fs, world, JOB, plan, control);
    if ended.is_none() {
        answers.store(true, Ordering::SeqCst); // Or the runtime waits for it.
    }
    let (report, outcome) = ended.expect("the job ends");
    assert!(report.errors.is_empty(), "{hangs_at}: {report:?}");
    assert_eq!(outcome, Some(JobOutcome::Cancelled), "{hangs_at}");
    (runtime, answers)
}

/// `None` if it does not end.
fn run_on(
    runtime: &tokio::runtime::Runtime,
    fs: TwoMounts,
    world: &World,
    id: u64,
    plan: Plan,
    control: ExecutionControl,
) -> Option<(JobReport, Option<JobOutcome>)> {
    let journal = Journal::open(JobId(id), &world.state).expect("open journal");
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let (fs, id, kind) = (Arc::new(fs), JobId(id), JobKind::Move);
    let job = execute(fs, id, kind, plan, journal, 4, events, control, None);
    let limit = std::time::Duration::from_secs(20);
    let ended = runtime.block_on(async { tokio::time::timeout(limit, tokio::spawn(job)).await });
    let report = ended.ok()?.unwrap();
    let mut outcome = None;
    while let Ok(event) = seen.try_recv() {
        if let JobEvent::Finished { outcome: found, .. } = event {
            outcome = Some(found);
        }
    }
    Some((report, outcome))
}

/// Until what is left of a search has cleaned up.
#[track_caller]
fn wait_for(world: &World, then: &BTreeMap<PathBuf, String>, context: &str) {
    let since = std::time::Instant::now();
    while tree(&world.root) != *then {
        let waited = since.elapsed().as_secs();
        assert!(waited < 20, "{context}: {:?}", tree(&world.root));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A drive that does not answer, on a runtime with one worker: a cancel ends
/// the job, and once the drive is back no mark stays.
#[test]
fn a_drive_that_hangs_does_not_hold_a_cancelled_job() {
    // While the first mark is made, while it is looked for, while it is removed.
    for hangs_at in [1, 5, 1 + 60 * 3] {
        let world = World::new();
        let (_runtime, answers) = left_behind(&world, hangs_at);
        let mut before = tree(&world.root);
        before.retain(|path, _| !path.to_string_lossy().contains("-duet-one-folder"));
        assert_eq!(before.len(), 60 * 2 + 2, "{hangs_at}");
        // The journal is not kept by what waits.
        let scanned = duet_ops::JournalReader::scan_each(&world.state).unwrap();
        let opened = Journal::open(JobId(JOB), &world.state).map(drop);
        answers.store(true, Ordering::SeqCst);
        assert!(scanned.running.is_empty(), "{:?}", scanned.running);
        opened.unwrap();
        wait_for(&world, &before, &hangs_at.to_string());
    }
}

/// The same move again, and what was left of the first search wakes up while
/// the second one makes, looks for and removes its marks, or later.
#[test]
fn a_search_left_behind_does_not_disturb_the_next_job() {
    // (Each cancel takes 2 seconds.)
    std::thread::scope(|threads| {
        for hangs_at in [1, 5, 1 + 60 * 3] {
            for wakes_at in [1, 3, 8, 60, 1 + 60 * 3, usize::MAX] {
                threads.spawn(move || next_to_one_left_behind(hangs_at, wakes_at));
            }
        }
    });
}

fn next_to_one_left_behind(hangs_at: usize, wakes_at: usize) {
    let context = format!("{hangs_at} {wakes_at}");
    let world = World::new();
    let (runtime, answers) = left_behind(&world, hangs_at);
    let (a, b) = (world.root.join("a"), world.root.join("b"));
    let files: Vec<PathBuf> = (0..60).map(|n| a.join(format!("{n}/f{n}"))).collect();
    let mut then = tree(&world.root);
    then.retain(|path, _| !path.to_string_lossy().contains("-duet-one-folder"));
    for file in &files {
        let content = then.remove(file).unwrap();
        then.insert(b.join(file.file_name().unwrap()), content);
    }
    let mut fs = TwoMounts::new(&world.root, false, Driver::Asks);
    let options = options(ConflictPolicy::Overwrite, false);
    let plan = plan(&fs, JobKind::Move, &files, &b, options);
    let wakes = Arc::clone(&answers);
    fs.at_mark = Some(Box::new(move |count| {
        if count == wakes_at {
            wakes.store(true, Ordering::SeqCst);
        }
    }));
    let control = ExecutionControl::new();
    let ended = run_on(&runtime, fs, &world, RESUME_JOB, plan, control);
    let was_woken = answers.swap(true, Ordering::SeqCst);
    assert_eq!(was_woken, wakes_at != usize::MAX, "{context}");
    let (report, outcome) = ended.expect(&context);
    assert!(report.errors.is_empty(), "{context}: {report:?}");
    assert!(report.skipped.is_empty(), "{context}: {report:?}");
    assert_eq!(report.files_completed, 60, "{context}");
    assert_eq!(outcome, Some(JobOutcome::Completed), "{context}");
    wait_for(&world, &then, &context);
}

/// The folder is made, the answer does not arrive, and asked again the server
/// says that it is there already.
#[test]
fn a_mark_whose_answer_got_lost_does_not_stay() {
    for driver in BOTH {
        for in_folder in ["a", "b"] {
            for one_storage in [true, false] {
                let context = format!("{driver:?} {in_folder} {one_storage}");
                let world = World::new();
                let (a, b) = (world.root.join("a"), world.root.join("b"));
                fill(&a);
                std::fs::create_dir(&b).unwrap();
                let before = tree(&a);
                let mut fs = TwoMounts::new(&world.root, one_storage, driver);
                fs.loses_answer = Some(world.root.join(in_folder));
                let fs = Arc::new(fs);
                let options = options(ConflictPolicy::Overwrite, false);
                let plan = plan(&*fs, JobKind::Move, &[a.join("d")], &b, options);
                let report = run_job(fs, &world.state, JOB, JobKind::Move, plan, 4);
                if one_storage {
                    assert_eq!(tree(&a), before, "{context}: {report:?}");
                    assert_refused(&report, &context);
                } else {
                    assert!(report.errors.is_empty(), "{context}: {report:?}");
                    let left: Vec<PathBuf> = tree(&a).into_keys().collect();
                    assert_eq!(left, [a.join("f")], "{context}");
                    assert_eq!(tree(&b).len(), before.len() - 1, "{context}");
                }
            }
        }
    }
}

/// Paused while it searches: nothing is asked until it goes on. One pause is
/// told once, however many folders are being looked at.
#[test]
fn a_paused_job_looks_no_further() {
    let world = World::new();
    let (mut fs, plan) = from_many_folders(&world);
    let control = ExecutionControl::new();
    let pauses = control.clone();
    fs.at_mark = Some(Box::new(move |count| {
        if count == 7 {
            pauses.pause();
        }
    }));
    let fs = Arc::new(fs);
    let watched = (Arc::clone(&fs), control.clone());
    let watcher = std::thread::spawn(move || {
        let (fs, control) = watched;
        while control.state() != ControlState::Paused {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // What was being asked at the time may still come.
        let count = || fs.marks.lock().unwrap().len();
        let (mut then, mut same) = (count(), 0);
        for _ in 0..1000 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let now = count();
            same = if now == then { same + 1 } else { 0 };
            then = now;
            if same == 15 {
                break;
            }
        }
        control.resume();
        (then, same)
    });
    let (report, events) = run_with(Arc::clone(&fs), &world, plan, control, None);
    let (asked, same) = watcher.join().unwrap();
    assert_eq!(same, 15, "it went on: {asked}");
    assert!(asked < 40, "{asked}");
    assert!(report.errors.is_empty(), "{report:?}");
    let count = |of: fn(&JobEvent) -> bool| events.iter().filter(|e| of(e)).count();
    assert_eq!(count(|e| matches!(e, JobEvent::Paused { .. })), 1);
    assert_eq!(count(|e| matches!(e, JobEvent::Resumed { .. })), 1);
    assert_eq!(tree(&world.root.join("b")).len(), 60);
}

/// Killed while the mark is there (`docs/crash-safety.md`): nothing has
/// happened to any file, and recovery takes the mark away.
pub fn killed_at(failpoint: &str, in_source: bool) {
    for by_resume in [true, false] {
        let world = World::new();
        let (a, b) = (world.root.join("a"), world.root.join("b"));
        fill(&a);
        std::fs::create_dir(&b).unwrap();
        let before = tree(&a);
        let backend = Backend::TwoMounts(Driver::Remembers);
        let fs = TwoMounts::new(&world.root, false, Driver::Remembers);
        let options = options(ConflictPolicy::Overwrite, false);
        let spec = ChildSpec {
            plan: plan(&fs, JobKind::Move, &[a.join("d")], &b, options),
            kind: JobKind::Move,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 4,
            backend,
            linger: false,
        };
        crash_at(&world, &spec, failpoint);
        let marked = |dir: &Path| {
            let is_mark = |p: &PathBuf| p.to_str().unwrap().ends_with("-duet-one-folder");
            tree(dir).keys().filter(|p| is_mark(p)).count()
        };
        assert_eq!(marked(&b), 1);
        assert_eq!(marked(&a), usize::from(in_source));
        let mut now = tree(&a);
        now.retain(|p, _| before.contains_key(p));
        assert_eq!(now, before);
        let interrupted = world.scan(JOB).expect("an interrupted job");
        if by_resume {
            let resumed = resume(&world, backend, &interrupted).report.unwrap();
            assert!(resumed.errors.is_empty(), "{resumed:?}");
            assert_eq!(tree(&a).len(), 1, "{:?}", tree(&a));
            assert_eq!(std::fs::read(b.join("d/sub/h")).unwrap(), b"deeper");
        } else {
            discard(&world, backend, &interrupted);
            assert_eq!(tree(&a), before);
            assert_eq!(tree(&b), BTreeMap::new());
        }
        assert_eq!((marked(&a), marked(&b)), (0, 0));
    }
}

/// A file and a folder in `a`, to be moved to `b`, on `drives`.
fn on_drives(one_storage: bool, drives: Drives) -> (World, TwoMounts, Plan) {
    let world = World::new();
    let (a, b) = (world.root.join("a"), world.root.join("b"));
    fill(&a);
    std::fs::create_dir(&b).unwrap();
    let fs = TwoMounts {
        drives: Some(drives),
        ..TwoMounts::new(&world.root, one_storage, drives.driver)
    };
    let options = options(ConflictPolicy::Overwrite, false);
    let plan = plan(&fs, JobKind::Move, &[a.join("f"), a.join("d")], &b, options);
    // (Planning asks as well, but writes nothing.)
    fs.asked.store(0, Ordering::SeqCst);
    (world, fs, plan)
}

/// Another move to `drives`: whether it left all of its sources there, or
/// removed them all.
#[track_caller]
fn leaves_its_sources(drives: Drives, context: &str) -> bool {
    let (world, fs, plan) = on_drives(false, drives);
    let a = world.root.join("a");
    let before = tree(&a);
    let report = run_job(Arc::new(fs), &world.state, JOB, JobKind::Move, plan, 4);
    let left = tree(&a);
    assert!(
        left == before || left.is_empty(),
        "{context}: {left:?} {report:?}"
    );
    !left.is_empty()
}

fn is_no_mark(path: &Path) -> bool {
    !path.to_string_lossy().contains("-duet-one-folder")
}

/// The mounts that `job`'s journal says have failed.
fn failed_in_the_journal(world: &World, job: u64) -> Vec<duet_ops::Mount> {
    let records = crate::model::read_journal(&world.state, job).into_iter();
    let mounts = records.filter_map(|record| match record {
        JournalRecord::DriveFailed { mount } => Some(mount),
        _ => None,
    });
    mounts.collect()
}

/// Any of the calls that make and remove marks fails, once, a few times or from
/// then on: a drive that failed is in the journal under its own name, never as
/// one that could be any, and only that one is not trusted, by this job and the
/// next ones, until it is mounted again.
#[test]
fn a_mark_that_fails_is_a_failure_of_its_drive_alone() {
    let mut counted = Vec::new();
    // (One after the other: all are the same `st_dev`, and a write that fails
    // counts for every copy to it that is under way.)
    for driver in BOTH {
        for one_storage in [true, false] {
            for fails_in in ['a', 'b'] {
                counted.push(marks_fail(driver, one_storage, fails_in));
            }
        }
    }
    let kept: usize = counted.iter().map(|(kept, _)| kept).sum();
    let moved: usize = counted.iter().map(|(_, moved)| moved).sum();
    assert!(kept >= 12 && moved >= 12, "{kept} {moved}");
}

/// How many times the sources were kept, and how many times moved.
fn marks_fail(driver: Driver, one_storage: bool, fails_in: char) -> (usize, usize) {
    let mut counted = (0, 0);
    for from in 1..=8 {
        for times in [1, usize::MAX] {
            let drives = Drives {
                fails_in,
                from,
                times,
                ..Drives::new(driver)
            };
            let context = format!("{drives:?}, one storage: {one_storage}");
            let (world, fs, plan) = on_drives(one_storage, drives);
            let (a, b) = (world.root.join("a"), world.root.join("b"));
            let before = tree(&a);
            let fs = Arc::new(fs);
            let on = Arc::clone(&fs);
            let report = run_job(on, &world.state, JOB, JobKind::Move, plan, 4);
            let mut left = tree(&a);
            left.retain(|path, _| is_no_mark(path));
            let failed = fs.failed.load(Ordering::SeqCst) > 0;
            let ids: Vec<u64> = failed_in_the_journal(&world, JOB)
                .into_iter()
                .flat_map(|mount| {
                    assert!(mount.dev.is_some(), "{context}: any drive");
                    mount.ids
                })
                .collect();
            let its_own = failed.then(|| drives.mount_id(fails_in));
            assert_eq!(ids, Vec::from_iter(its_own), "{context}: {report:?}");
            if one_storage {
                assert_eq!(left, before, "{context}: {report:?}");
                continue;
            }
            let from_a = |path: &Path| b.join(path.strip_prefix(&a).unwrap());
            for (path, content) in &before {
                let there = tree(&b).remove(&from_a(path));
                let is_somewhere = left.contains_key(path) || there.is_some();
                assert!(is_somewhere, "{context}: {path:?} {content}");
            }
            let next = leaves_its_sources(drives.healthy(), &context);
            if failed && fails_in == 'b' {
                assert_eq!(left, before, "{context}: {report:?}");
                assert!(next, "{context}: the next job removed its sources");
                let again = drives.mounted_again();
                assert!(!leaves_its_sources(again, &context), "{context}");
                counted.0 += 1;
            } else {
                assert!(!next, "{context}: a drive that is well is not trusted");
                counted.1 += 1;
            }
        }
    }
    counted
}

/// Killed at a mark, or while a failure at one is written to the journal, and
/// resumed on the same mounts, which answer again, or on new ones.
#[test]
fn a_job_killed_at_a_failing_mark_loses_nothing() {
    for driver in BOTH {
        for (point, from, times, is_known) in [
            ("one_folder.marked", 0, 0, false),
            ("one_folder.marked", 1, 1, true),
            ("one_folder.marked_source", 2, 1, true),
            ("journal.drive_failed.before_write", 1, 1, false),
            ("journal.drive_failed.before_write", 3, usize::MAX, false),
            ("journal.drive_failed.after_fsync", 1, 1, true),
            ("journal.drive_failed.after_fsync", 3, usize::MAX, true),
        ] {
            for remounted in [false, true] {
                let drives = Drives {
                    from,
                    times,
                    ..Drives::new(driver)
                };
                let context = format!("{point} {drives:?}, mounted again: {remounted}");
                let (world, _, plan) = on_drives(false, drives.healthy());
                let (a, b) = (world.root.join("a"), world.root.join("b"));
                let before = tree(&a);
                let spec = ChildSpec {
                    plan,
                    kind: JobKind::Move,
                    job_id: JOB,
                    state_dir: world.state.clone(),
                    concurrency: 4,
                    backend: Backend::FailingMounts(drives),
                    linger: false,
                };
                crash_at(&world, &spec, point);
                let mut now = tree(&a);
                now.retain(|path, _| is_no_mark(path));
                assert_eq!(now, before, "{context}");
                let is_written = !failed_in_the_journal(&world, JOB).is_empty();
                assert_eq!(is_written, is_known, "{context}");
                let interrupted = world.scan(JOB).expect("an interrupted job");
                let on = if remounted {
                    drives.mounted_again()
                } else {
                    drives.healthy()
                };
                let resumed = resume(&world, Backend::FailingMounts(on), &interrupted);
                let left = tree(&a);
                if is_known && !remounted {
                    assert_eq!(left, before, "{context}: {:?}", resumed.report);
                }
                for (path, content) in before {
                    let copy = b.join(path.strip_prefix(&a).unwrap());
                    let there = tree(&b).remove(&copy);
                    let kept = left.get(&path) == Some(&content);
                    assert!(kept || there.is_some(), "{context}: {path:?} {content}");
                }
                let marks = tree(&world.root).into_keys().filter(|p| !is_no_mark(p));
                assert_eq!(marks.count(), 0, "{context}");
            }
        }
    }
}

/// A call about a mark hangs, the job is cancelled and has ended, and only then
/// the call fails: that is written down all the same, for the next job, and
/// the journal is free again.
#[test]
fn a_mark_that_fails_after_the_end_of_its_job_counts_for_the_next() {
    for driver in BOTH {
        // While the first mark is made, while it is removed.
        for hangs_at in [1, 4] {
            let drives = Drives {
                from: 1,
                times: usize::MAX,
                ..Drives::new(driver)
            };
            let context = format!("{driver:?} {hangs_at}");
            let (world, mut fs, plan) = on_drives(false, drives);
            let before = tree(&world.root);
            let control = ExecutionControl::new();
            let answers = Arc::new(AtomicBool::new(false));
            let (cancels, waits) = (control.clone(), Arc::clone(&answers));
            fs.marks.lock().unwrap().clear();
            fs.at_mark = Some(Box::new(move |count| {
                if count >= hangs_at {
                    cancels.cancel();
                    while !waits.load(Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
            }));
            let runtime = crate::harness::build_runtime();
            let ended = run_on(&runtime, fs, &world, JOB, plan, control);
            let at_the_end = crate::model::read_journal(&world.state, JOB);
            answers.store(true, Ordering::SeqCst); // Or the runtime waits for it.
            let (report, outcome) = ended.expect(&context);
            assert_eq!(outcome, Some(JobOutcome::Cancelled), "{context} {report:?}");
            let last = at_the_end.last();
            let has_finished = matches!(last, Some(JournalRecord::JobFinished { .. }));
            assert!(has_finished, "{context}: {last:?}");
            let since = std::time::Instant::now();
            let id = drives.mount_id('b');
            let is_told = || {
                let mounts = failed_in_the_journal(&world, JOB);
                mounts.iter().any(|mount| mount.ids == [id])
            };
            while !is_told() {
                assert!(since.elapsed().as_secs() < 20, "{context}: not written");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(leaves_its_sources(drives.healthy(), &context), "{context}");
            drop(runtime); // (Waits for what is left of the search.)
            drop(Journal::open(JobId(JOB), &world.state).expect(&context));
            let interrupted = world.scan(JOB).map(|job| job.was_interrupted());
            assert_ne!(interrupted, Some(true), "{context}");
            let mut now = tree(&world.root);
            now.retain(|path, _| is_no_mark(path));
            assert_eq!(now, before, "{context}");
        }
    }
}

/// What a resume does of `plan`, a move that was killed when everything was
/// copied and nothing removed.
fn only_removals(fs: &dyn FileSystem, plan: Plan) -> Plan {
    let removes =
        |(index, step): (usize, &Step)| matches!(step, Step::Remove { .. }).then_some(index as u32);
    let interrupted = RecoveryReport {
        job_id: JobId(JOB),
        kind: JobKind::Move,
        not_started_steps: plan.steps.iter().enumerate().filter_map(removes).collect(),
        plan,
        incomplete_steps: Vec::new(),
        orphaned_partials: Vec::new(),
        withdrawn: Vec::new(),
        unsuccessful_steps: Vec::new(),
        last_outcome: None,
    };
    let state = tempfile::TempDir::new().unwrap();
    let resume = prepare_resume(fs, &interrupted, state.path());
    block_on(resume).unwrap().plan
}

/// On two real mounts, `DUET_TEST_FROM` and `DUET_TEST_TO`, of one folder that
/// is at `DUET_TEST_STORE` as well (`scripts/data-safety-fuse.sh`).
/// `DUET_TEST_ITEMS=d` moves the folder only. `DUET_TEST_TWO=empty`: they are
/// two folders, the second one empty; `=alike`: with the same files in it.
/// `DUET_TEST_POLICY=older` does not overwrite newer files, which need not be
/// refused. Without mounts it fills that folder: a driver may never look again.
#[test]
#[ignore = "needs one folder mounted twice"]
fn on_the_given_mounts() {
    let at = |name: &str| std::env::var_os(name).map(PathBuf::from);
    // CI's privileged job runs every ignored test, and has no such mounts.
    let Some(store) = at("DUET_TEST_STORE") else {
        eprintln!("skipped: DUET_TEST_STORE is not set");
        return;
    };
    let Some((from, to)) = at("DUET_TEST_FROM").zip(at("DUET_TEST_TO")) else {
        fill(&store);
        // More than are compared before a job.
        let many = std::env::var("DUET_TEST_MANY").map_or(0, |n| n.parse().unwrap());
        for n in 0..many {
            let file = store.join(format!("d/m{n:02}"));
            write_file(&file, format!("one of many: {n:02}").as_bytes());
            set_mtime(&file, 1_000_000_000 + 86_400 * n);
        }
        return;
    };
    let two = std::env::var("DUET_TEST_TWO").unwrap_or_default();
    let only_d = std::env::var("DUET_TEST_ITEMS").is_ok_and(|items| items == "d");
    // Both drivers list everything first, as the panels would.
    let entries = tree(&from).len();
    tree(&to);
    let before = tree(&store);
    let world = World::new();
    let fs = Arc::new(LocalFs);
    let policy = std::env::var("DUET_TEST_POLICY").unwrap_or_default();
    let (if_older, asks) = (policy == "older", policy == "ask");
    let ids = std::cell::Cell::new(0);
    let run = |kind, plan| {
        ids.set(ids.get() + 1);
        let resolver = asks.then(|| {
            Arc::new(Always(ConflictPolicy::Overwrite, false, Mutex::default())) as Arc<_>
        });
        let id = JobId(ids.get());
        let journal = Journal::open(id, &world.state).unwrap();
        block_on(async {
            let (events, _kept) = tokio::sync::mpsc::unbounded_channel();
            let control = ExecutionControl::new();
            execute(
                fs.clone(),
                id,
                kind,
                plan,
                journal,
                4,
                events,
                control,
                resolver,
            )
            .await
        })
    };
    let planned = |kind, items: &[&str]| {
        let sources: Vec<PathBuf> = items.iter().map(|n| from.join(n)).collect();
        let options = options(
            match if_older {
                true => ConflictPolicy::OverwriteIfOlder,
                false => ConflictPolicy::Overwrite,
            },
            false,
        );
        plan(&*fs, kind, &sources, &to, options)
    };
    if !two.is_empty() {
        let moves = |plan: Plan| {
            let report = run(JobKind::Move, plan);
            assert!(report.errors.is_empty(), "{report:?}");
            assert!(report.skipped.is_empty(), "{report:?}");
        };
        if two == "alike" {
            let copied = run(JobKind::Copy, planned(JobKind::Copy, &["f", "d"]));
            assert!(copied.errors.is_empty(), "{copied:?}");
            moves(only_removals(&*fs, planned(JobKind::Move, &["f"])));
            assert!(!store.join("f").exists());
            moves(planned(JobKind::Move, &["d"]));
        } else {
            moves(planned(JobKind::Move, &["f", "d"]));
        }
        assert_eq!(tree(&to).len(), entries);
        assert_eq!(tree(&store).len(), 0);
        return;
    }
    let mut sets = vec![&["f", "d"][..], &["f"], &["d"]];
    if only_d {
        sets.drain(..2);
    }
    for items in sets {
        for killed in [false, true] {
            let mut plan = planned(JobKind::Move, items);
            if killed {
                plan = only_removals(&*fs, plan);
            }
            let report = run(JobKind::Move, plan);
            let context = format!("{items:?}, only removals: {killed}");
            assert_eq!(tree(&store), before, "{context}: {report:?}");
            // (If it asks, file by file.)
            let refused = report.errors.iter();
            let one_by_one = refused.filter(|e| e.message.contains("it was not replaced"));
            if asks && !killed {
                assert!(one_by_one.count() > 0, "{context}: {report:?}");
                assert_eq!(report.files_completed, 0, "{context}: {report:?}");
            } else if !if_older {
                assert_refused(&report, &context);
            }
        }
    }
}
