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
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use duet_ops::{
    CancelToken, ConflictPolicy, JobId, JobKind, JobReport, Plan, PlanOptions, RecoveryReport,
    Step, plan_copy, plan_from_report, plan_move, prepare_resume,
};
use duet_types::{Caps, ErrorKind, MetaPatch, Metadata, Result as VfsResult, VPath, VfsError};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    LocalFs, Mode, RemoveKind, RenameFlags, VolumeStats, WriteOpts,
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

const BOTH: [Driver; 2] = [Driver::Asks, Driver::Remembers];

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
    /// Calls about marks.
    marks: Mutex<Vec<String>>,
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
            marks: Mutex::default(),
        }
    }

    fn at(&self, p: &VPath) -> VPath {
        let path = Path::new(p.inner().as_str());
        if p.inner().as_str().contains("-duet-one-folder") {
            self.marks.lock().unwrap().push(path.display().to_string());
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

    fn number(&self, p: &VPath, meta: &mut Metadata) {
        // (`World::root` is a folder of this name.)
        let mut names = p.inner().components().skip_while(|name| *name != "world");
        let mount_of = names.nth(1);
        for (mount, dev) in [("a", 0xa000), ("b", 0xb000)] {
            if mount_of == Some(mount) {
                meta.dev = Some(dev);
                // sshfs numbers files itself, in the order it meets them.
                meta.ino = meta.ino.map(|ino| ino ^ dev);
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
        let mut meta = LocalFs.stat(&self.look_up(p)?, follow).await?;
        self.number(p, &mut meta);
        Ok(meta)
    }
    async fn may_miss_new_names(&self, _: &VPath) -> bool {
        true
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        LocalFs.volume_stats(&self.at(p)).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        LocalFs.open_read(&self.look_up(p)?).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        LocalFs.open_write(&self.at(p), o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        let path = Path::new(p.inner().as_str());
        if self.no_mkdir.as_deref() == path.parent() {
            return Err(error(p, ErrorKind::Permission));
        }
        let hidden = self.hides(p);
        match LocalFs.create_dir(&self.at(p), mode).await {
            Err(e) if hidden && e.kind() == ErrorKind::Conflict => {}
            result => result?,
        }
        self.made(p);
        Ok(())
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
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
        LocalFs.link(&self.at(source), &self.at(dest)).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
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
}

/// Every entry below `dir` with what it holds.
fn tree(dir: &Path) -> BTreeMap<PathBuf, String> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let kind = std::fs::symlink_metadata(&path).unwrap().file_type();
        let what = if kind.is_symlink() {
            format!("-> {}", std::fs::read_link(&path).unwrap().display())
        } else if kind.is_dir() {
            found.extend(tree(&path));
            "folder".to_string()
        } else {
            String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned()
        };
        found.insert(path, what);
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
        set_mtime(&dir.join(file), 1_000_000_000);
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
            assert_eq!(marks.len(), 8, "{driver:?} {files}: {marks:#?}");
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
        unsuccessful_steps: Vec::new(),
        last_outcome: None,
    };
    block_on(prepare_resume(fs, &interrupted)).unwrap().plan
}

/// On two real mounts, `DUET_TEST_FROM` and `DUET_TEST_TO`, of one folder that
/// is at `DUET_TEST_STORE` as well (`scripts/data-safety-fuse.sh`).
/// `DUET_TEST_ITEMS=d` moves the folder only. `DUET_TEST_TWO=empty`: they are
/// two folders, the second one empty; `=alike`: with the same files in it.
/// Without mounts it fills that folder: a driver may never look again.
#[test]
#[ignore = "needs one folder mounted twice"]
fn on_the_given_mounts() {
    let at = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let store = at("DUET_TEST_STORE").expect("DUET_TEST_STORE");
    let Some((from, to)) = at("DUET_TEST_FROM").zip(at("DUET_TEST_TO")) else {
        return fill(&store);
    };
    let two = std::env::var("DUET_TEST_TWO").unwrap_or_default();
    let only_d = std::env::var("DUET_TEST_ITEMS").is_ok_and(|items| items == "d");
    // Both drivers list everything first, as the panels would.
    let entries = tree(&from).len();
    tree(&to);
    let before = tree(&store);
    let world = World::new();
    let fs = Arc::new(LocalFs);
    let ids = std::cell::Cell::new(0);
    let run = |kind, plan| {
        ids.set(ids.get() + 1);
        run_job(fs.clone(), &world.state, ids.get(), kind, plan, 4)
    };
    let planned = |kind, items: &[&str]| {
        let sources: Vec<PathBuf> = items.iter().map(|n| from.join(n)).collect();
        let options = options(ConflictPolicy::Overwrite, false);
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
            assert_refused(&report, &context);
        }
    }
}
