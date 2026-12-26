// SPDX-License-Identifier: MIT
//! Copies out of archives that are killed and gone on with (T-6.1.10). A child
//! process runs the job on real archives and is sent a `SIGKILL` at a point of
//! `duet_vfs::failpoint`; then the job is resumed or discarded, as the recovery
//! dialog does it. (The table of `docs/crash-safety.md` is killed row by row in
//! `duet-ops`' own suite.)

mod common;
mod sevenz_support;
mod tar_util;
mod zip_support;

use std::collections::BTreeMap;
use std::fs::{FileTimes, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use duet_ops::{
    CancelToken, ConflictPolicy, ExecutionControl, HeldFor, Interrupted, JobEvent, JobId, JobKind,
    JobOutcome, JobReport, Journal, JournalReader, Plan, PlanOptions, QueueManager, ResumeError,
    Step, execute, pin_archives, plan_copy, plan_from_report,
};
use duet_types::{Caps, MetaPatch, Metadata, MountId, Result as VfsResult, UnixPathBuf, VPath};
use duet_vfs::mount::{MountLease, MountOptions, PasswordCache, Secret, Vfs};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DeviceIdentity, DirEntry, Drive,
    DriveId, FileSystem, ListOpts, Mode, OnDrive, RemoveKind, RenameFlags, VolumeStats, WriteOpts,
};
use futures_core::stream::BoxStream;
use sevenz_support::{E, encrypted, sevenz};
use tar_util::{Comp, TarW, compress, pattern};
use zip_support::{M, zip};

const CHILD: &str = "DUET_RESUME_CHILD";
/// For the child: its job's number, and the mount of the [`Stick`] it copies to.
const ON_A_STICK: &str = "DUET_RESUME_ON_A_STICK";

fn local(path: &Path) -> VPath {
    VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap())
}

/// `f00`, `f01` ... in three folders. One is more than is copied at once.
fn members() -> Vec<(String, Vec<u8>)> {
    (0..12)
        .map(|i| {
            let len = if i == 5 { 5 << 20 } else { 3000 + i };
            (format!("d{}/f{i:02}", i % 3), pattern(len, i as u64))
        })
        .collect()
}

fn tar_of(members: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut t = TarW::new();
    for d in 0..3 {
        t.dir(&format!("d{d}"));
    }
    for (name, data) in members {
        t.file(name, data);
    }
    t.finish()
}

/// A folder on the disk with the archives, `out` to copy to and `state` for the
/// journals. Killed processes leave theirs in it too.
struct Disk {
    /// Keeps the folder.
    _dir: tempfile::TempDir,
    dir: PathBuf,
    out: PathBuf,
    state: PathBuf,
    /// The three folders in each archive.
    sources: Vec<VPath>,
    /// What the job is told, if anything.
    password: Option<&'static str>,
}

/// What is where, with the mode and the time.
type Seen = BTreeMap<String, (Option<Vec<u8>>, u32, i64)>;

fn look(dir: &Path) -> Seen {
    let mut seen = Seen::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let content = match meta.is_dir() {
                true => None,
                false => Some(std::fs::read(&path).unwrap()),
            };
            if meta.is_dir() {
                folders.push(path.clone());
            }
            let name = path.strip_prefix(dir).unwrap().to_str().unwrap();
            // (The 7z here records none, and a folder still gets files.)
            let is_new = meta
                .modified()
                .unwrap()
                .elapsed()
                .unwrap_or_default()
                .as_secs()
                < 86400;
            let time = if is_new { 0 } else { meta.mtime() };
            seen.insert(name.to_string(), (content, meta.mode() & 0o777, time));
        }
    }
    seen
}

#[track_caller]
fn assert_same(seen: &Seen, expected: &Seen, what: &str) {
    assert!(seen.keys().eq(expected.keys()), "{what}: {:?}", seen.keys());
    for (name, (content, mode, time)) in seen {
        let (its_content, its_mode, its_time) = &expected[name];
        assert_eq!((mode, time), (its_mode, its_time), "{what}: {name}");
        assert!(content == its_content, "{what}: {name}");
    }
}

fn scratch(seen: &Seen) -> usize {
    seen.keys().filter(|n| n.contains(".duet-")).count()
}

/// A router over new mounts, as after a restart, that knows `password`.
fn router(world: &World, sources: &[VPath], password: Option<&str>) -> Vfs {
    let known = PasswordCache::new();
    if let Some(password) = password {
        for source in sources {
            let secret = Secret::from_slice(password.as_bytes());
            known.set(source.mount(), secret).unwrap();
        }
    }
    world.table.set_secret_source(Some(Arc::new(known)));
    Vfs::new(world.table.clone())
}

fn block_on<T>(f: impl Future<Output = T>) -> T {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(60), f)
            .await
            .expect("it waits for ever")
    })
}

async fn run(fs: Vfs, id: JobId, plan: Plan, state: &Path) -> JobReport {
    run_on(Arc::new(fs), id, plan, state).await
}

async fn run_on(fs: Arc<dyn FileSystem>, id: JobId, plan: Plan, state: &Path) -> JobReport {
    let journal = Journal::create(id, state).unwrap();
    let (tell, _told) = tokio::sync::mpsc::unbounded_channel();
    let control = ExecutionControl::new();
    execute(fs, id, JobKind::Copy, plan, journal, 4, tell, control, None).await
}

async fn plan(vfs: &Vfs, sources: &[VPath], out: &Path) -> (Vfs, Plan) {
    let mut mounts: Vec<&MountId> = sources.iter().map(VPath::mount).collect();
    mounts.dedup();
    let pinned = vfs.pin(mounts, "job", MountOptions::default()).await;
    let pinned = pinned.unwrap();
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let (dest, cancel) = (local(out), CancelToken::new());
    let plan = plan_copy(&pinned, sources, &dest, options, &cancel).await;
    let stamps = pinned.pins().iter().filter_map(MountLease::container);
    let plan = plan.unwrap().with_containers(stamps);
    (pinned, plan)
}

/// The process that is killed: not a test.
#[test]
fn child_process_entry() {
    let Some(dir) = std::env::var_os(CHILD) else {
        return;
    };
    let dir = PathBuf::from(dir);
    let text = std::fs::read_to_string(dir.join("job")).unwrap();
    let mut lines = text.lines();
    let password = lines.next().filter(|p| !p.is_empty());
    let sources: Vec<VPath> = lines.map(|l| l.parse().unwrap()).collect();
    block_on(async {
        let world = World::plain();
        let vfs = router(&world, &sources, password);
        let (pinned, plan) = plan(&vfs, &sources, &dir.join("out")).await;
        let (out, state) = (dir.join("out"), dir.join("state"));
        if let Ok(stick) = std::env::var(ON_A_STICK) {
            let (job, mounted) = stick.split_once(' ').unwrap();
            let fs = Stick::new(pinned, &out, mounted.parse().unwrap());
            run_on(fs, JobId(job.parse().unwrap()), plan, &state).await;
        } else {
            run(pinned, JobId(1), plan, &state).await;
        }
    });
}

impl Disk {
    fn new() -> Disk {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let (out, state) = (dir.join("out"), dir.join("state"));
        for folder in [&out, &state, &dir.join("tmp")] {
            std::fs::create_dir(folder).unwrap();
        }
        Disk {
            _dir: temp,
            dir,
            out,
            state,
            sources: Vec::new(),
            password: None,
        }
    }

    /// With the archive `bytes`, of `scheme`.
    fn with(scheme: &str, bytes: &[u8]) -> Disk {
        let mut d = Disk::new();
        d.put("t.bin", scheme, bytes);
        d
    }

    fn put(&mut self, name: &str, scheme: &str, bytes: &[u8]) {
        std::fs::write(self.dir.join(name), bytes).unwrap();
        self.add(nested(scheme, local(&self.dir.join(name))));
    }

    fn add(&mut self, root: VPath) {
        for d in 0..3 {
            self.sources.push(root.join(&format!("d{d}")).unwrap());
        }
    }

    fn archive(&self) -> PathBuf {
        self.dir.join("t.bin")
    }

    /// Runs the job in a process of its own until it dies at `point`.
    fn crash(&self, point: &str) {
        self.crash_on(None, point);
    }

    fn crash_on(&self, stick: Option<(u64, u64)>, point: &str) {
        let mut job = vec![self.password.unwrap_or("").to_string()];
        job.extend(self.sources.iter().map(VPath::to_string));
        std::fs::write(self.dir.join("job"), job.join("\n")).unwrap();
        let ended = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_process_entry", "--test-threads=1"])
            .env(CHILD, &self.dir)
            .envs(stick.map(|(job, mounted)| (ON_A_STICK, format!("{job} {mounted}"))))
            .env("DUET_FAILPOINT", point)
            .env("TMPDIR", self.dir.join("tmp"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&ended.stderr);
        assert_eq!(ended.status.signal(), Some(9), "{point} not met: {said}");
    }

    /// The archive's files, `at` in `out`, as they are to be.
    fn expected(&self) -> BTreeMap<String, Vec<u8>> {
        members().into_iter().collect()
    }

    /// Only whole files, or some under a name for the time being.
    fn check_whole(&self, seen: &Seen, what: &str) {
        let all = self.expected();
        for (name, (content, ..)) in seen {
            if let Some(content) = content
                && !name.contains(".duet-partial-")
            {
                assert!(all[name] == *content, "{what}: {name} is not whole");
            }
        }
    }

    fn is_finished(&self) -> bool {
        JournalReader::scan(&self.state)
            .unwrap()
            .iter()
            .all(|job| !job.needs_attention())
    }

    fn take(&self) -> Interrupted {
        Interrupted::take(JobId(1), &self.state).unwrap()
    }

    /// As the dialog does it: pinned, prepared, run, closed.
    fn resume(&self, password: Option<&str>) -> Result<Resumed, ResumeError> {
        let interrupted = self.take();
        block_on(async {
            let world = World::plain();
            let vfs = router(&world, &self.sources, password);
            let pinned = interrupted.pin(&vfs, MountOptions::default()).await?;
            let resume = interrupted.prepare_resume(&pinned).await?;
            let plan = resume.plan;
            let report = match plan.steps.is_empty() {
                true => None,
                false => Some(run(pinned, JobId(2), plan.clone(), &self.state).await),
            };
            interrupted.resolve("resumed").unwrap();
            Ok(Resumed { plan, report })
        })
    }

    fn discard(&self) {
        let interrupted = self.take();
        let left = block_on(async {
            let world = World::plain();
            let vfs = Vfs::new(world.table.clone());
            interrupted.discard_orphaned_partials(&vfs).await.unwrap()
        });
        assert_eq!(left, Default::default());
        interrupted.resolve("discarded").unwrap();
    }

    /// The resume is refused, and says why; nothing is touched.
    fn is_refused(&self, what: &str) -> bool {
        let before = (look(&self.out), look(&self.state));
        let refused = match self.resume(None) {
            Err(ResumeError::Archive { archive, gone }) => {
                assert_eq!(archive, local(&self.archive()), "{what}");
                gone
            }
            other => panic!("{what}: {other:?}"),
        };
        assert!(before == (look(&self.out), look(&self.state)), "{what}");
        assert!(!self.is_finished(), "{what}");
        refused
    }
}

#[derive(Debug)]
struct Resumed {
    plan: Plan,
    report: Option<JobReport>,
}

impl Resumed {
    fn assert_no_problem(&self, what: &str) {
        if let Some(report) = &self.report {
            assert_eq!(report.errors, [], "{what}");
            assert_eq!(report.skipped, [], "{what}");
        }
    }
}

/// Where a copy can be killed. Those without a key are met by the first file that
/// comes there, or by the third.
const POINTS: [&str; 13] = [
    "step.before_effect",
    "copy.mid_write",
    "vfs.write.before_publish",
    "vfs.write.before_publish#3",
    "copy.before_publish",
    "copy.before_publish#5",
    "copy.awaiting_data_sync",
    "copy.data_synced",
    "copy.data_synced#3",
    "copy.awaiting_entry_sync",
    "step.after_effect#4",
    "step.after_effect#9",
    "step.after_effect#20",
];

fn backends() -> Vec<(&'static str, Disk)> {
    let files = members();
    let tar = tar_of(&files);
    let entries = files.iter().map(|(n, d)| E::file(n, d.clone())).collect();
    let block = sevenz(&[sevenz_support::B::lzma2(entries)]);
    let mut within = Disk::new();
    let outer = zip(&[M::file("in/t.tar", &tar).deflated()]);
    std::fs::write(within.archive(), outer).unwrap();
    let zip = nested("zip", local(&within.archive()));
    within.add(nested(
        "tar",
        zip.join("in").unwrap().join("t.tar").unwrap(),
    ));
    vec![
        ("tar.gz", Disk::with("tar", &compress(Comp::Gz, &tar))),
        ("7z", Disk::with("sevenz", &block)),
        ("tar in zip", within),
    ]
}

/// Killed anywhere: what has its name is whole, and a resume makes the rest, so
/// that it is as if nothing had happened.
#[test]
fn data_safety_a_killed_copy_is_finished_by_a_resume() {
    for (kind, whole) in backends() {
        // What it looks like when nobody interferes.
        let world = World::plain();
        block_on(async {
            let vfs = Vfs::new(world.table.clone());
            let (pinned, plan) = plan(&vfs, &whole.sources, &whole.out).await;
            let report = run(pinned, JobId(1), plan, &whole.state).await;
            assert_eq!(report.errors, []);
        });
        let finished = look(&whole.out);
        assert_eq!(finished.len(), 15);
        whole.check_whole(&finished, kind);
        // (Unpacking a block takes long in a test build.)
        let few = |p: &&str| kind == "tar.gz" || p.contains("mid_write") || p.contains('#');
        for point in POINTS.into_iter().filter(few) {
            let what = format!("{kind}, {point}");
            std::fs::remove_dir_all(&whole.out).unwrap();
            std::fs::remove_dir_all(&whole.state).unwrap();
            std::fs::create_dir(&whole.out).unwrap();
            std::fs::create_dir(&whole.state).unwrap();
            whole.crash(point);
            whole.check_whole(&look(&whole.out), &what);
            whole.resume(None).expect(&what).assert_no_problem(&what);
            assert_same(&look(&whole.out), &finished, &what);
            assert!(whole.is_finished(), "{what}");
        }
    }
}

#[test]
fn data_safety_a_discard_leaves_whole_files_only() {
    for point in POINTS {
        for gone in [false, true] {
            let d = Disk::with("tar", &tar_of(&members()));
            d.crash(point);
            if gone {
                // It is not needed for this.
                std::fs::remove_file(d.archive()).unwrap();
            }
            d.discard();
            let seen = look(&d.out);
            assert_eq!(scratch(&seen), 0, "{point}");
            d.check_whole(&seen, point);
            assert!(d.is_finished(), "{point}");
        }
    }
}

/// Another archive has the name by now, or none: nothing of it is mixed with what
/// was copied, nothing is touched, and the job can still be discarded.
#[test]
fn data_safety_a_resume_reads_no_other_archive() {
    let other = || {
        let mut files = members();
        files[11].1[0] ^= 1;
        tar_of(&files)
    };
    // The same size, and the times put back: only its files tell.
    let hidden: &dyn Fn(&Disk) = &|d| {
        let was = std::fs::metadata(d.archive()).unwrap();
        let mut t = TarW::new();
        for folder in 0..3 {
            t.dir(&format!("d{folder}"));
        }
        for (name, data) in members() {
            // One name for another of the same length.
            t.file(&name.replace("f11", "g11"), &data);
        }
        let file = std::fs::File::options().write(true).open(d.archive());
        let file = file.unwrap();
        std::os::unix::fs::FileExt::write_all_at(&file, &t.finish(), 0).unwrap();
        let time = was.modified().unwrap();
        file.set_times(FileTimes::new().set_modified(time)).unwrap();
        assert_eq!(file.metadata().unwrap().size(), was.size());
    };
    type Change<'a> = (&'a str, bool, &'a dyn Fn(&Disk));
    let changes: [Change<'_>; 4] = [
        ("replaced", false, &|d| {
            let new = d.dir.join("new");
            std::fs::write(&new, other()).unwrap();
            std::fs::rename(&new, d.archive()).unwrap();
        }),
        ("written over", false, &|d| {
            std::fs::write(d.archive(), other()).unwrap()
        }),
        ("written over, times put back", false, hidden),
        ("gone", true, &|d| {
            std::fs::remove_file(d.archive()).unwrap()
        }),
    ];
    for (what, gone, change) in changes {
        for point in ["copy.mid_write", "copy.awaiting_entry_sync"] {
            let d = Disk::with("tar", &tar_of(&members()));
            d.crash(point);
            change(&d);
            assert_eq!(d.is_refused(what), gone, "{what}");
            d.discard();
            assert_eq!(scratch(&look(&d.out)), 0, "{what}");
        }
    }
}

/// It can change after it was looked at, too.
#[test]
fn data_safety_an_archive_changed_during_the_resume_is_noticed() {
    let d = Disk::with("tar", &tar_of(&members()));
    d.crash("copy.mid_write");
    let before = look(&d.out);
    block_on(async {
        let world = World::plain();
        let interrupted = d.take();
        let vfs = Vfs::new(world.table.clone());
        let pinned = interrupted.pin(&vfs, MountOptions::default()).await;
        let pinned = pinned.unwrap();
        std::fs::write(d.archive(), tar_of(&members()[1..])).unwrap();
        let refused = interrupted.prepare_resume(&pinned).await;
        assert!(matches!(
            refused,
            Err(ResumeError::Archive { gone: false, .. })
        ));
    });
    assert!(look(&d.out) == before);
}

/// Only the mode of the archive changed, which says nothing about its content.
#[test]
fn a_chmod_of_the_archive_does_not_stop_a_resume() {
    let d = Disk::with("tar", &tar_of(&members()));
    d.crash("copy.mid_write");
    std::fs::set_permissions(d.archive(), Permissions::from_mode(0o600)).unwrap();
    let resumed = d.resume(None).unwrap();
    resumed.assert_no_problem("chmod");
    d.check_whole(&look(&d.out), "chmod");
    // The next one compares with what it is now.
    let now = std::fs::metadata(d.archive()).unwrap();
    let changed = resumed.plan.containers[0].changed.unwrap();
    assert_eq!(changed.secs, now.ctime());
}

/// Every file is copied, and only a folder's time is missing.
#[test]
fn an_archive_that_is_not_needed_any_more_may_be_gone() {
    let d = Disk::with("tar", &tar_of(&members()));
    let steps = block_on(async {
        let world = World::plain();
        let vfs = Vfs::new(world.table.clone());
        plan(&vfs, &d.sources, &d.out).await.1.steps.len()
    });
    d.crash(&format!("step.before_effect@{}", steps - 1));
    std::fs::remove_file(d.archive()).unwrap();
    d.resume(None).unwrap().assert_no_problem("gone");
    assert_eq!(look(&d.out).len(), 15);
    assert!(d.is_finished());
}

// --------------------------------------------------------- passwords

/// The password was only in memory. Without it, its files are left out and
/// counted, and the others are copied; with it all are.
#[test]
fn a_resume_without_the_password_leaves_its_files_out() {
    let archive = || {
        let member = |(i, (n, data)): (usize, (String, Vec<u8>))| match i % 2 {
            0 => M::file(n, data).aes(2),
            _ => M::file(n, data),
        };
        let files: Vec<M> = members().into_iter().enumerate().map(member).collect();
        let mut d = Disk::with("zip", &zip(&files));
        d.password = Some(zip_support::PASSWORD);
        d
    };
    for (known, left_out) in [(None, 6), (Some("wrong"), 6), (Some("password"), 0)] {
        let d = archive();
        // Before any file has its name.
        d.crash("copy.before_publish");
        let resumed = d.resume(known).unwrap();
        assert_eq!(resumed.plan.password_protected(), left_out, "{known:?}");
        let report = resumed.report.unwrap();
        assert_eq!(report.errors, [], "{known:?}");
        // Each once, not again for its time.
        assert_eq!(report.skipped.len(), left_out, "{known:?}");
        for skip in &report.skipped {
            assert!(skip.reason.starts_with("password-protected"), "{skip:?}");
            assert_eq!(skip.path.mount(), d.sources[0].mount());
        }
        let seen = look(&d.out);
        assert_eq!((seen.len(), scratch(&seen)), (15 - left_out, 0));
        d.check_whole(&seen, "resumed");
        assert!(d.is_finished());
    }
}

/// Without the password not even the names can be read.
#[test]
fn a_resume_of_an_archive_with_hidden_names_needs_the_password() {
    let mut d = Disk::with("sevenz", &encrypted(&[("password", members())], true));
    d.password = Some("password");
    d.crash("copy.mid_write");
    let before = (look(&d.out), look(&d.state));
    for wrong in [None, Some("wrong")] {
        match d.resume(wrong) {
            Err(ResumeError::Unopened { archive, .. }) => assert_eq!(archive, local(&d.archive())),
            other => panic!("{other:?}"),
        }
        assert!(before == (look(&d.out), look(&d.state)));
    }
    let resumed = d.resume(d.password).unwrap();
    resumed.assert_no_problem("known");
    assert_eq!(look(&d.out).len(), 15);
}

// ------------------------------------------------------- run again

/// What failed is run again out of the same archive, or not at all.
#[test]
fn what_failed_is_run_again_out_of_the_same_archive_only() {
    let d = Disk::with("tar", &tar_of(&members()));
    // Nothing is copied over a folder.
    std::fs::create_dir_all(d.out.join("d1/f01/mine")).unwrap();
    block_on(async {
        let world = World::plain();
        let vfs = Vfs::new(world.table.clone());
        let (pinned, plan) = plan(&vfs, &d.sources, &d.out).await;
        let report = run(pinned, JobId(1), plan.clone(), &d.state).await;
        assert!(!report.errors.is_empty());
        std::fs::remove_dir_all(d.out.join("d1/f01")).unwrap();
        let again = plan_from_report(&plan, &report);
        let reads = |s: &&Step| matches!(s, Step::CopyFile { .. });
        assert_eq!(again.steps.iter().filter(reads).count(), 1);

        std::fs::set_permissions(d.archive(), Permissions::from_mode(0o600)).unwrap();
        let mut now = again.clone();
        let pinned = pin_archives(&vfs, &mut now, MountOptions::default()).await;
        assert_ne!(now.containers, again.containers);
        let report = run(pinned.unwrap(), JobId(2), now, &d.state).await;
        assert_eq!(report.errors, []);
        assert_eq!(look(&d.out).len(), 15);

        std::fs::write(d.archive(), tar_of(&members()[..11])).unwrap();
        let mut now = again.clone();
        let refused = pin_archives(&vfs, &mut now, MountOptions::default()).await;
        assert!(matches!(
            refused,
            Err(ResumeError::Archive { gone: false, .. })
        ));
        assert_eq!(now, again);
    });
}

/// The router, with the folder `out` on a drive without a journal, which is mounted for
/// the `mounted`th time.
struct Stick {
    fs: Vfs,
    out: VPath,
    mounted: u64,
}

impl Stick {
    fn new(fs: Vfs, out: &Path, mounted: u64) -> Arc<Stick> {
        let out = local(out);
        Arc::new(Stick { fs, out, mounted })
    }
}

#[async_trait::async_trait]
impl FileSystem for Stick {
    fn scheme(&self) -> &'static str {
        self.fs.scheme()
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
    async fn drive_of(&self, p: &VPath) -> VfsResult<Drive> {
        let is_on = p.mount() == self.out.mount()
            && p.inner().as_str().starts_with(self.out.inner().as_str());
        if !is_on {
            return Ok(Drive::None);
        }
        Ok(Drive::Is(OnDrive {
            mount: DeviceIdentity {
                dev: Some(0x3c3c_0001),
                mount_id: Some((1 << 40) + self.mounted),
            },
            journal_is_certain: false,
            id: Some(DriveId {
                uuid: "AAAA-0001".into(),
                size: 1 << 30,
            }),
            attached: Some(self.mounted),
        }))
    }
    async fn flush_drive(&self, _: &VPath) -> VfsResult<()> {
        Ok(())
    }
    fn read_dir(&self, p: &VPath, o: ListOpts) -> BoxStream<'_, VfsResult<Vec<DirEntry>>> {
        self.fs.read_dir(p, o)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        self.fs.stat(p, follow).await
    }
    async fn stat_fresh(&self, p: &VPath) -> VfsResult<Metadata> {
        self.fs.stat_fresh(p).await
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        self.fs.volume_stats(p).await
    }
    async fn device_of(&self, p: &VPath) -> VfsResult<DeviceIdentity> {
        self.fs.device_of(p).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        self.fs.open_read(p).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        self.fs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, m: Option<Mode>) -> VfsResult<()> {
        self.fs.create_dir(p, m).await
    }
    async fn remove(&self, p: &VPath, k: RemoveKind) -> VfsResult<()> {
        self.fs.remove(p, k).await
    }
    async fn rename(&self, a: &VPath, b: &VPath, f: RenameFlags) -> VfsResult<()> {
        self.fs.rename(a, b, f).await
    }
    async fn link(&self, a: &VPath, b: &VPath) -> VfsResult<()> {
        self.fs.link(a, b).await
    }
    async fn symlink(&self, t: &str, p: &VPath) -> VfsResult<()> {
        self.fs.symlink(t, p).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
        self.fs.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> VfsResult<BoxStream<'_, ChangeEvent>> {
        self.fs.watch(p)
    }
    async fn server_side_copy(
        &self,
        a: &VPath,
        b: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> VfsResult<CopyOutcome> {
        self.fs.server_side_copy(a, b, on_progress).await
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        self.fs.sync(p).await
    }
    async fn sync_published(&self, p: &VPath) -> VfsResult<()> {
        self.fs.sync_published(p).await
    }
    async fn confirm_flushed(&self, p: &VPath) -> VfsResult<()> {
        self.fs.confirm_flushed(p).await
    }
}

/// The stick it copies to is pulled out in the middle: nothing is gone on with before
/// that was answered. Another job is cut off from it while the resumed one waits for its
/// turn: then that is held by the queue, until this was answered too.
#[test]
fn a_resumed_copy_is_held_while_its_drive_was_not_checked() {
    let d = Disk::with("tar", &tar_of(&members()));
    let point = "step.after_effect@7";
    d.crash_on(Some((1, 1)), point);
    let interrupted = d.take();
    block_on(async {
        let world = World::plain();
        let vfs = router(&world, &d.sources, None);
        let pinned = interrupted.pin(&vfs, MountOptions::default()).await;
        let fs = Stick::new(pinned.unwrap(), &d.out, 2);
        let before = look(&d.out);
        let cut = match interrupted.prepare_resume(&*fs).await {
            Err(ResumeError::Unchecked(cut)) => cut,
            other => panic!("{other:?}"),
        };
        assert!(before == look(&d.out), "nothing was touched");
        duet_ops::drives_checked(&d.state, &cut).unwrap();
        let resume = interrupted.prepare_resume(&*fs).await.unwrap();
        assert!(!resume.plan.containers.is_empty() && !resume.plan.steps.is_empty());

        d.crash_on(Some((3, 2)), point);
        let pinned = interrupted.pin(&vfs, MountOptions::default()).await;
        let fs = Stick::new(pinned.unwrap(), &d.out, 3);
        let (tell, mut told) = tokio::sync::mpsc::unbounded_channel();
        let queue = QueueManager::new(1, tell);
        let state = d.state.clone();
        let (id, closed) = queue.enqueue_resumed(interrupted, resume.plan, 0, fs, state, 4, None);
        let cut = loop {
            match told.recv().await.unwrap() {
                JobEvent::Held { why, .. } => match why {
                    HeldFor::Check(cut) => break cut,
                    why => panic!("{why:?}"),
                },
                JobEvent::Finished { report, .. } => panic!("it was not held: {report:?}"),
                _ => {}
            }
        };
        queue.drives_checked(id, cut).await.unwrap().unwrap();
        loop {
            if let JobEvent::Finished {
                outcome, report, ..
            } = told.recv().await.unwrap()
            {
                assert_eq!(outcome, JobOutcome::Completed, "{report:?}");
                break;
            }
        }
        closed.await.unwrap().unwrap();
    });
    let seen = look(&d.out);
    d.check_whole(&seen, "resumed");
    for (name, _) in members() {
        assert!(seen.contains_key(&name), "{name}");
    }
}
