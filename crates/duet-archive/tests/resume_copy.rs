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
    CancelToken, ConflictPolicy, ExecutionControl, Interrupted, JobId, JobKind, JobReport, Journal,
    JournalReader, JournalRecord, NotAgain, Plan, PlanOptions, ResumeError, Step, execute,
    pin_archives, plan_copy, plan_from_report, run_again, run_again_from_archives,
};
use duet_types::{MountId, UnixPathBuf, VPath};
use duet_vfs::mount::{MountLease, MountOptions, PasswordCache, Secret, Vfs};
use sevenz_support::{E, encrypted, sevenz};
use tar_util::{Comp, TarW, compress, pattern};
use zip_support::{M, zip};

const CHILD: &str = "DUET_RESUME_CHILD";
/// Set for one that goes on with job 1, as job 2.
const RESUMING: &str = "DUET_RESUME_CHILD_RESUMES";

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
    let journal = Journal::create(id, state).unwrap();
    let (tell, _told) = tokio::sync::mpsc::unbounded_channel();
    let control = ExecutionControl::new();
    execute(
        Arc::new(fs),
        id,
        JobKind::Copy,
        plan,
        journal,
        4,
        tell,
        control,
        None,
    )
    .await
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
        let state = dir.join("state");
        let (id, pinned, plan) = match std::env::var_os(RESUMING) {
            None => {
                let (pinned, plan) = plan(&vfs, &sources, &dir.join("out")).await;
                (1, pinned, plan)
            }
            Some(_) => {
                let interrupted = Interrupted::take(JobId(1), &state).unwrap();
                let pinned = interrupted.pin(&vfs, MountOptions::default()).await;
                let pinned = pinned.unwrap();
                let resume = interrupted.prepare_resume(&pinned).await.unwrap();
                (2, pinned, resume.plan)
            }
        };
        let report = run(pinned, JobId(id), plan, &state).await;
        // (For the test that did not expect that.)
        std::fs::write(dir.join("said"), format!("{report:?}")).unwrap();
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
        let ended = self.child(point, false);
        let said = String::from_utf8_lossy(&ended.stderr);
        assert_eq!(ended.status.signal(), Some(9), "{point} not met: {said}");
    }

    fn child(&self, point: &str, resuming: bool) -> std::process::Output {
        let mut job = vec![self.password.unwrap_or("").to_string()];
        job.extend(self.sources.iter().map(VPath::to_string));
        std::fs::write(self.dir.join("job"), job.join("\n")).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        if resuming {
            child.env(RESUMING, "1");
        }
        child
            .args(["--exact", "child_process_entry", "--test-threads=1"])
            .env(CHILD, &self.dir)
            .env("DUET_FAILPOINT", point)
            .env("TMPDIR", self.dir.join("tmp"))
            .stdin(Stdio::null())
            .output()
            .unwrap()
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
        self.take_job(1)
    }

    fn take_job(&self, id: u64) -> Interrupted {
        Interrupted::take(JobId(id), &self.state).unwrap()
    }

    /// As the dialog does it: pinned, prepared, run, closed.
    fn resume(&self, password: Option<&str>) -> Result<Resumed, ResumeError> {
        self.go_on_with(1, password)
    }

    fn go_on_with(&self, id: u64, password: Option<&str>) -> Result<Resumed, ResumeError> {
        let interrupted = self.take_job(id);
        block_on(async {
            let world = World::plain();
            let vfs = router(&world, &self.sources, password);
            let pinned = interrupted.pin(&vfs, MountOptions::default()).await?;
            let resume = interrupted.prepare_resume(&pinned).await?;
            let plan = resume.plan;
            let report = match plan.steps.is_empty() {
                true => None,
                false => Some(run(pinned, JobId(id + 1), plan.clone(), &self.state).await),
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

/// The resume is killed as well.
#[test]
fn data_safety_a_killed_resume_is_finished_by_another() {
    for (first, second) in [
        ("copy.mid_write", "copy.before_publish"),
        ("copy.awaiting_entry_sync", "copy.mid_write"),
        ("copy.data_synced", "vfs.set_meta.phase_done"),
        ("copy.before_publish#5", "step.after_effect#9"),
    ] {
        let what = format!("{first}, {second}");
        let d = Disk::with("tar", &compress(Comp::Gz, &tar_of(&members())));
        d.crash(first);
        d.check_whole(&look(&d.out), &what);
        let ended = d.child(second, true);
        assert_eq!(
            ended.status.signal(),
            Some(9),
            "{what}: {:?}",
            std::fs::read_to_string(d.dir.join("said"))
        );
        d.check_whole(&look(&d.out), &what);
        // (The queue has the new journal say which job it goes on with.)
        d.take().resolve("resumed").unwrap();
        d.go_on_with(2, None).expect(&what).assert_no_problem(&what);
        let seen = look(&d.out);
        assert_eq!((seen.len(), scratch(&seen)), (15, 0), "{what}");
        d.check_whole(&seen, &what);
        assert!(d.is_finished(), "{what}");
    }
}

/// A journal that does not say all of the archive that this version writes: what is
/// known has to do, or the resume is refused; never a file that is not whole.
#[test]
fn a_journal_that_says_less_of_the_archive_harms_nothing() {
    for field in [
        "containers",
        "ino",
        "dev",
        "created",
        "changed",
        "modified",
        "size",
    ] {
        let d = Disk::with("tar", &tar_of(&members()));
        d.crash("copy.mid_write");
        let journal = d.state.join("jobs/1.journal");
        let text = std::fs::read_to_string(&journal).unwrap();
        // (Only in the stamp of the archive: it is the last field with these.)
        let (before, stamp) = text.split_once("\"containers\":").expect("a stamp");
        let (key, unknown) = (format!("\"{field}\":"), format!("\"no_{field}\":"));
        let text = match field {
            "containers" => format!("{before}{unknown}{stamp}"),
            _ => {
                assert!(stamp.contains(&key), "{field}: {stamp:.400}");
                format!(
                    "{before}\"containers\":{}",
                    stamp.replacen(&key, &unknown, 1)
                )
            }
        };
        std::fs::write(&journal, text).unwrap();
        let before = look(&d.out);
        let taken = Interrupted::take(JobId(1), &d.state);
        let resumed = match taken {
            Err(e) => Err(e.to_string()),
            Ok(taken) => {
                drop(taken);
                d.resume(None).map_err(|e| e.to_string())
            }
        };
        match resumed {
            Ok(resumed) => {
                resumed.assert_no_problem(field);
                assert_eq!(look(&d.out).len(), 15, "{field}");
            }
            Err(e) => assert!(before == look(&d.out), "{field}: {e}"),
        }
        d.check_whole(&look(&d.out), field);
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

/// A copy that has its name, but of which the job had not noted that yet: without
/// the password it cannot be compared, but it gets its mode and time, and the user
/// hears that it is there. What was there before the job is not touched.
#[test]
fn a_copy_that_cannot_be_checked_gets_its_mode_and_time() {
    let old = FileTimes::new().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1 << 30));
    for (point, is_there) in [
        ("copy.awaiting_entry_sync", true),
        ("copy.before_publish", false),
    ] {
        for mode in [0o600, 0o640] {
            let what = format!("{point} {mode:o}");
            let member = |(name, data): (String, Vec<u8>)| {
                M::file(name, data).aes(2).with(|m| {
                    m.made_by = 3 << 8 | 20;
                    m.external_attr = (0o100000 | mode) << 16;
                })
            };
            let files: Vec<M> = members().into_iter().map(member).collect();
            let mut d = Disk::with("zip", &zip(&files));
            for folder in ["d0", "d1", "d2"] {
                std::fs::create_dir(d.out.join(folder)).unwrap();
            }
            // Of the same size, to be replaced.
            for (name, data) in members() {
                let at = d.out.join(name);
                std::fs::write(&at, vec![b'o'; data.len()]).unwrap();
                std::fs::set_permissions(&at, Permissions::from_mode(0o604)).unwrap();
                let file = std::fs::File::options().write(true).open(&at).unwrap();
                file.set_times(old).unwrap();
            }
            d.password = Some(zip_support::PASSWORD);
            d.crash(point);
            let all = d.expected();
            let copied = |seen: &Seen| -> Vec<String> {
                let its = seen.iter().filter(|(name, (content, ..))| {
                    content.is_some() && content.as_ref() == all.get(*name)
                });
                its.map(|(name, _)| name.clone()).collect()
            };
            let before = copied(&look(&d.out));
            assert_eq!(!before.is_empty(), is_there, "{what}");

            let resumed = d.resume(None).unwrap();
            assert_eq!(resumed.plan.password_protected(), 12, "{what}");
            let report = resumed.report.unwrap();
            assert_eq!(report.errors, [], "{what}");
            assert_eq!(report.skipped.len(), 12, "{what}");
            let seen = look(&d.out);
            assert_eq!((copied(&seen), scratch(&seen)), (before.clone(), 0));
            for skip in &report.skipped {
                let name = skip.path.inner().as_str().trim_start_matches('/');
                let (_, its_mode, its_time) = &seen[name];
                let says_so = skip
                    .reason
                    .contains("is there, but it could not be checked");
                if before.iter().any(|copy| copy == name) {
                    assert!(says_so, "{what}: {skip:?}");
                    assert_eq!(*its_mode, mode, "{what}: {name}");
                    assert!(
                        ![0, 1 << 30].contains(its_time),
                        "{what}: {name}: {its_time}"
                    );
                } else {
                    assert!(!says_so, "{what}: {skip:?}");
                    assert_eq!((*its_mode, *its_time), (0o604, 1 << 30), "{what}: {name}");
                }
            }
            assert!(d.is_finished());
        }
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

/// The report's "re-run", of a job that ended and of one that a mistake in Duet
/// left open. On the local disk alone neither is, and nothing is touched.
#[test]
fn a_re_run_holds_the_archives_open() {
    for left_open in [false, true] {
        let d = Disk::with("tar", &tar_of(&members()));
        std::fs::create_dir_all(d.out.join("d1/f01/mine")).unwrap();
        block_on(async {
            let world = World::plain();
            let vfs = Vfs::new(world.table.clone());
            let (pinned, plan) = plan(&vfs, &d.sources, &d.out).await;
            let mut report = run(pinned, JobId(1), plan.clone(), &d.state).await;
            std::fs::remove_dir_all(d.out.join("d1/f01")).unwrap();
            if left_open {
                let mut journal = Journal::create(JobId(7), &d.state).unwrap();
                let started = JournalRecord::JobStarted {
                    job_id: JobId(7),
                    started_at: duet_types::Timestamp::new(1, 0),
                    plan: plan.clone(),
                    kind: JobKind::Copy,
                };
                journal.append(&started).unwrap();
                report.left_open = Some(JobId(7));
                report.was_cancelled = false;
            }
            let before = look(&d.out);
            if left_open {
                let refused = run_again(&duet_vfs::LocalFs, &plan, &report, &d.state).await;
                assert!(
                    matches!(
                        refused,
                        Err(NotAgain::NotResumed(ResumeError::Unopened { .. }))
                    ),
                    "{refused:?}"
                );
                assert_same(&look(&d.out), &before, "refused");
            }

            let bytes = std::fs::read(d.archive()).unwrap();
            std::fs::rename(d.archive(), d.dir.join("away")).unwrap();
            for gone in [true, false] {
                if !gone {
                    std::fs::write(d.archive(), tar_of(&members()[..11])).unwrap();
                }
                let options = MountOptions::default();
                let refused =
                    run_again_from_archives(&vfs, options, &plan, &report, &d.state).await;
                let Err(NotAgain::NotResumed(ResumeError::Archive { gone: is, .. })) = refused
                else {
                    panic!("{gone} {refused:?}");
                };
                assert_eq!(is, gone);
                assert_same(&look(&d.out), &before, "another archive");
            }
            std::fs::rename(d.dir.join("away"), d.archive()).unwrap();
            assert_eq!(std::fs::read(d.archive()).unwrap(), bytes);

            let options = MountOptions::default();
            let again = run_again_from_archives(&vfs, options, &plan, &report, &d.state).await;
            let (pinned, again) = again.unwrap();
            assert_eq!(pinned.pins().len(), 1);
            assert_eq!(again.goes_on_with.is_some(), left_open);
            let report = run(pinned, JobId(9), again.plan, &d.state).await;
            assert_eq!(report.errors, []);
            assert_eq!(look(&d.out).len(), 15);
        });
    }
}
