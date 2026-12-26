// SPDX-License-Identifier: MIT
//! Destinations that cannot be: a folder into itself, by whatever name, and
//! below a file. The whole job is refused then, before anything is touched. And
//! a new name for a copy that is taken as well: the user is asked again, and
//! nothing staged stays behind.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use duet_ops::{
    CancelToken, ConflictPolicy, ConflictPrompt, ConflictResolution, ConflictResolver,
    ExecutionControl, JobId, JobKind, JobReport, Journal, OtherDrive, Plan, PlanOptions,
    PlannerError, RecoveryReport, ShownFolder, Step, Target, execute, plan_copy, plan_from_report,
    plan_move, prepare_resume,
};
use duet_vfs::{FileSystem, LocalFs};

use crate::enospc::in_namespace;
use crate::harness::{
    Backend, Child, ChildSpec, JOB, World, block_on, crash_at, resume, run_job, vp, write_file,
};
use crate::model::Tree;
use crate::same_name::{FoldCaseFs, NOCASE};

const KINDS: [JobKind; 2] = [JobKind::Copy, JobKind::Move];

fn plan(
    fs: &dyn FileSystem,
    kind: JobKind,
    sources: &[PathBuf],
    dest: &Path,
) -> Result<Plan, PlannerError> {
    let dest = vp(dest);
    plan_to(fs, kind, sources, Target::typed(&dest, "/"))
}

fn plan_to(
    fs: &dyn FileSystem,
    kind: JobKind,
    sources: &[PathBuf],
    dest: Target<'_>,
) -> Result<Plan, PlannerError> {
    let sources: Vec<_> = sources.iter().map(|p| vp(p)).collect();
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    block_on(async {
        match kind {
            JobKind::Move => plan_move(fs, &sources, dest, options, &cancel).await,
            _ => plan_copy(fs, &sources, dest, options, &cancel).await,
        }
    })
}

/// Of `dir`: the files `one` and `two`, and `a`, a folder with folders in it.
fn sources(dir: &Path) -> [PathBuf; 3] {
    write_file(&dir.join("one"), b"one");
    write_file(&dir.join("a/f"), b"in a");
    write_file(&dir.join("a/sub/g"), b"in sub");
    write_file(&dir.join("two"), b"two");
    ["one", "a", "two"].map(|name| dir.join(name))
}

#[track_caller]
fn refused_as_into_itself(fs: &dyn FileSystem, sources: &[PathBuf], a: &Path, dest: &Path) {
    for kind in KINDS {
        let planned = plan(fs, kind, sources, dest);
        let Err(PlannerError::IntoItself { folder, dest: to }) = planned else {
            panic!("{kind:?} to {}: {planned:?}", dest.display());
        };
        assert_eq!((*folder, *to), (vp(a), vp(dest)));
    }
}

#[test]
fn a_folder_is_not_carried_into_itself() {
    let world = World::new();
    let from = sources(&world.root);
    let a = world.root.join("a");
    let link = world.root.join("link");
    symlink("a/sub", &link).unwrap();
    let round = world.root.join("round");
    symlink(".", &round).unwrap();
    let before = world.capture();
    for dest in [
        a.clone(),
        a.join("sub"),
        a.join("new/deeper"),
        link.clone(),
        link.join("new"),
        round.join("a/sub"),
    ] {
        refused_as_into_itself(&LocalFs, &from, &a, &dest);
    }
    // Reached through a link itself.
    let through = round.join("a");
    refused_as_into_itself(&LocalFs, std::slice::from_ref(&through), &through, &a);
    assert_eq!(world.capture(), before);

    // A name that begins alike, and a link into where it points.
    std::fs::create_dir(world.root.join("ab")).unwrap();
    for kind in KINDS {
        plan(&LocalFs, kind, &from, &world.root.join("ab")).unwrap();
        let only = std::slice::from_ref(&link);
        plan(&LocalFs, kind, only, &a.join("sub")).unwrap();
    }
}

/// On a drive that ignores case.
#[test]
fn a_folder_is_not_carried_into_itself_by_another_spelling() {
    let world = World::new();
    let dir = world.root.join(NOCASE);
    let from = sources(&dir);
    let fs = FoldCaseFs::default();
    refused_as_into_itself(&fs, &from, &from[1], &dir.join("A/SUB"));
}

/// The same while the drive gives a folder another number at every look, as FAT
/// can. (That it is not found is a matter of when the numbers change.)
#[test]
fn a_folder_is_not_carried_into_itself_while_its_number_changes() {
    let world = World::new();
    let dir = world.root.join(NOCASE);
    let from = sources(&dir);
    for evictions in 0..40 {
        let fs = || {
            let mut fs = FoldCaseFs::default();
            fs.evictions = evictions;
            fs.no_exchange = true;
            fs
        };
        for dest in ["A/SUB", "a", "a/new"] {
            for kind in KINDS {
                let planned = plan(&fs(), kind, &from, &dir.join(dest));
                let refused = matches!(planned, Err(PlannerError::IntoItself { .. }));
                assert!(refused, "{evictions} {kind:?} {dest}: {planned:?}");
            }
        }
        // Beside it is another matter.
        std::fs::create_dir_all(dir.join("ab")).unwrap();
        plan(&fs(), JobKind::Move, &from, &dir.join("ab")).unwrap();
    }
}

/// The destination is a folder of `a` that is mounted elsewhere too; and the
/// other way round.
#[test]
fn a_folder_is_not_carried_into_itself_through_another_mount() {
    in_namespace("a_folder_is_not_carried_into_itself_through_another_mount");
}

pub fn into_itself_through_another_mount(small: &Path) {
    let from = sources(&small.join("drive"));
    let bind = |from: &Path, to: &Path| {
        std::fs::create_dir_all(to).unwrap();
        let mut mount = Command::new("mount");
        assert!(
            mount
                .arg("--bind")
                .args([from, to])
                .status()
                .unwrap()
                .success()
        );
    };
    let (sub, whole) = (small.join("sub"), small.join("whole"));
    bind(&from[1].join("sub"), &sub);
    bind(&from[1], &whole);
    let a = &from[1];
    refused_as_into_itself(&LocalFs, &from, a, &sub);
    refused_as_into_itself(&LocalFs, &from, a, &sub.join("new"));
    refused_as_into_itself(&LocalFs, &from, a, &whole);
    let only = std::slice::from_ref(&whole);
    refused_as_into_itself(&LocalFs, only, &whole, &a.join("sub"));
    refused_as_into_itself(&LocalFs, only, &whole, &sub);
    // Beside it, by the other mount.
    let beside = small.join("beside");
    std::fs::create_dir(from[0].with_file_name("b")).unwrap();
    bind(&from[0].with_file_name("b"), &beside);
    for kind in KINDS {
        plan(&LocalFs, kind, &from, &beside).unwrap();
    }
}

#[test]
fn nothing_is_carried_below_a_file() {
    let world = World::new();
    let from = sources(&world.root);
    let file = world.root.join("file");
    write_file(&file, b"a file");
    let link = world.root.join("link");
    symlink("file", &link).unwrap();
    let before = world.capture();
    for kind in KINDS {
        for (dest, named) in [
            (file.clone(), &file),
            (file.join("sub"), &file),
            (file.join("sub/deeper"), &file),
            (link.clone(), &link),
            (link.join("sub"), &link),
        ] {
            let Err(PlannerError::Vfs(e)) = plan(&LocalFs, kind, &from, &dest) else {
                panic!("{kind:?} to {}", dest.display());
            };
            let says = format!("{} is a file, not a folder", vp(named));
            assert!(e.to_string().contains(&says), "{e}");
        }
    }
    assert_eq!(world.capture(), before);
}

/// The destination becomes a file once the job is planned: the job fails and says
/// so, by the kernel's copy, through a buffer and by a rename.
#[test]
fn a_destination_that_becomes_a_file_is_a_failure() {
    for backend in [Backend::Local, Backend::Buffered] {
        for kind in KINDS {
            for policy in [ConflictPolicy::Skip, ConflictPolicy::Overwrite] {
                let context = format!("{backend:?} {kind:?} {policy:?}");
                let world = World::new();
                let from = sources(&world.root.join("from"));
                let dest = world.root.join("dest");
                std::fs::create_dir(&dest).unwrap();
                let mut plan = plan(&LocalFs, kind, &from, &dest).unwrap();
                plan.options.default_conflict = policy;
                std::fs::remove_dir(&dest).unwrap();
                write_file(&dest, b"a file by now");
                let before = world.capture();
                let report = run_job(backend.fs(), &world.state, JOB, kind, plan, 2);
                assert_eq!(world.capture(), before, "{context}");
                assert!(!report.errors.is_empty(), "{context}: {report:?}");
                let says = format!("{} is a file, not a folder", vp(&dest));
                for error in &report.errors {
                    assert!(error.message.contains(&says), "{context}: {report:?}");
                }
                let no_reason = |reason: &str| reason.contains("already exists");
                let mut skipped = report.skipped.iter();
                assert!(
                    !skipped.any(|s| no_reason(&s.reason)),
                    "{context}: {report:?}"
                );
            }
        }
    }
}

/// [`sources`], with empty folders in `a`.
fn with_empty_folders(dir: &Path) -> [PathBuf; 3] {
    let from = sources(dir);
    std::fs::create_dir_all(from[1].join("empty/deep")).unwrap();
    from
}

/// A file is where a folder of the job is to go, and the answer is to skip: what
/// was to go into the folder is skipped with it, for that reason, and a move
/// removes none of it, no empty folder either. A re-run once the file is gone
/// does the rest.
#[test]
fn what_was_to_go_into_a_folder_that_was_skipped_is_skipped() {
    for backend in [Backend::Local, Backend::Buffered] {
        for kind in KINDS {
            let context = format!("{backend:?} {kind:?}");
            let world = World::with_second_device();
            let from = with_empty_folders(&world.root.join("from"));
            let dest = world.far().join("dest");
            write_file(&dest.join("a"), b"a file");
            let plan = plan(&LocalFs, kind, &from, &dest).unwrap();
            let report = run_job(backend.fs(), &world.state, JOB, kind, plan.clone(), 2);
            assert!(report.errors.is_empty(), "{context}: {report:?}");
            let kept = report
                .skipped
                .iter()
                .filter(|s| s.reason.contains("was kept"));
            assert_eq!(kept.count(), 5, "f, sub, g, empty, deep: {report:?}");
            assert_eq!(std::fs::read(dest.join("a")).unwrap(), b"a file");
            assert_eq!(std::fs::read(dest.join("two")).unwrap(), b"two");
            for left in ["empty/deep", "sub/g", "f"] {
                assert!(from[1].join(left).exists(), "{context}: {left}");
            }

            std::fs::remove_file(dest.join("a")).unwrap();
            let again = plan_from_report(&plan, &report);
            let report = run_job(backend.fs(), &world.state, JOB + 1, kind, again, 2);
            assert!(report.errors.is_empty(), "{context}: {report:?}");
            all_there(&world, &dest, kind, &context);
            assert!(dest.join("a/empty/deep").is_dir(), "{context}");
        }
    }
}

/// The same, killed at every step and resumed.
#[test]
fn a_resumed_move_removes_no_empty_folder_that_was_not_made() {
    let world = World::with_second_device();
    let from = with_empty_folders(&world.root.join("from"));
    let steps = plan(&LocalFs, JobKind::Move, &from[1..2], &world.far().join("d"));
    // (Without the one that makes `d`, which is there below.)
    for step in 0..steps.unwrap().steps.len() - 1 {
        let world = World::with_second_device();
        let from = with_empty_folders(&world.root.join("from"));
        let dest = world.far().join("dest");
        write_file(&dest.join("a"), b"a file");
        let spec = ChildSpec {
            state_dir: world.state.clone(),
            job_id: JOB,
            kind: JobKind::Move,
            plan: plan(&LocalFs, JobKind::Move, &from[1..2], &dest).unwrap(),
            concurrency: 1,
            backend: Backend::Local,
            linger: false,
        };
        // (A step that is held back is never reached.)
        let point = format!("step.before_effect@{step}");
        Child::spawn(&world, &spec, Some(&point)).wait();
        if let Some(report) = world.scan(JOB).filter(RecoveryReport::was_interrupted) {
            resume(&world, Backend::Local, &report);
        }
        for left in ["empty/deep", "sub/g", "f"] {
            assert!(from[1].join(left).exists(), "{step}: {left}");
        }
        assert_eq!(std::fs::read(dest.join("a")).unwrap(), b"a file");
    }
}

/// An empty folder that cannot be made stays where it is: one error, and a
/// re-run moves it. One that is there already is as good as made.
#[test]
fn an_empty_folder_goes_only_once_there_is_another() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::with_second_device();
    let from = world.root.join("from");
    let empty = from.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let dest = world.far().join(NOCASE);
    std::fs::create_dir(&dest).unwrap();
    let mode = |at: &Path, mode| {
        std::fs::set_permissions(at, PermissionsExt::from_mode(mode)).unwrap();
    };
    let run = |job, plan| {
        let fs = Arc::new(LocalFs);
        run_job(fs, &world.state, JOB + job, JobKind::Move, plan, 1)
    };
    let only = std::slice::from_ref(&empty);
    let first = plan(&LocalFs, JobKind::Move, only, &dest).unwrap();
    mode(&dest, 0o555);
    let report = run(0, first.clone());
    mode(&dest, 0o755);
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(empty.is_dir());

    // Now the removal alone fails; and what was made is gone by the next time.
    mode(&from, 0o555);
    let again = plan_from_report(&first, &report);
    let report = run(1, again.clone());
    mode(&from, 0o755);
    assert_eq!(report.errors.len(), 1, "{report:?}");
    std::fs::remove_dir(dest.join("empty")).unwrap();
    // Made again, but not known to be on the drive.
    let again = plan_from_report(&again, &report);
    let mut fs = FoldCaseFs::default();
    fs.fail_folder_sync = true;
    let state = &world.state;
    let report = run_job(
        Arc::new(fs),
        state,
        JOB + 4,
        JobKind::Move,
        again.clone(),
        1,
    );
    assert!(!report.errors.is_empty(), "{report:?}");
    assert!(empty.is_dir(), "{report:?}");
    let report = run(2, plan_from_report(&again, &report));
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(dest.join("empty").is_dir() && !empty.exists());

    std::fs::create_dir(&empty).unwrap();
    let report = run(3, plan(&LocalFs, JobKind::Move, only, &dest).unwrap());
    assert!(
        report.errors.is_empty() && report.skipped.is_empty(),
        "{report:?}"
    );
    assert!(dest.join("empty").is_dir() && !empty.exists());
}

/// A link to a folder in `a` whose own name no `VPath` can have.
#[test]
fn a_folder_is_not_carried_into_itself_below_a_name_that_is_not_text() {
    use std::os::unix::ffi::OsStrExt;
    let world = World::new();
    let from = sources(&world.root);
    let odd = from[1].join(std::ffi::OsStr::from_bytes(b"\xff"));
    std::fs::create_dir_all(odd.join("in")).unwrap();
    for (name, to) in [("odd", odd.clone()), ("deeper", odd.join("in"))] {
        let link = world.root.join(name);
        symlink(to, &link).unwrap();
        refused_as_into_itself(&LocalFs, &from, &from[1], &link);
    }
}

/// Gives its answers in turn, and the last one again and again.
struct Answers {
    left: Mutex<Vec<ConflictResolution>>,
    asked: Mutex<Vec<ConflictPrompt>>,
    /// Not by an answer but by `SIGKILL`, the so-manieth time.
    killed_when_asked: Option<usize>,
}

impl ConflictResolver for Answers {
    fn resolve(&self, prompt: &ConflictPrompt) -> ConflictResolution {
        let mut asked = self.asked.lock().unwrap();
        asked.push(prompt.clone());
        if self.killed_when_asked == Some(asked.len()) {
            let me = std::process::id().to_string();
            let _ = Command::new("kill").args(["-KILL", &me]).status();
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
        let mut left = self.left.lock().unwrap();
        if left.len() > 1 {
            left.remove(0)
        } else {
            left[0].clone()
        }
    }
}

fn long_ago() -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000)
}

fn at(world: &World) -> (&Path, &Path) {
    (&world.root, &world.state)
}

/// `one` meets a file of that name in `dest`, where `x` and `y` are too. What the
/// user was asked about, by name.
fn run_with_answers(
    (root, state): (&Path, &Path),
    backend: Backend,
    kind: JobKind,
    answers: Vec<ConflictResolution>,
    killed_when_asked: Option<usize>,
) -> (JobReport, Vec<String>) {
    let from = sources(&root.join("from"));
    let dest = root.join("dest");
    for name in ["one", "x", "y"] {
        write_file(&dest.join(name), format!("old {name}").as_bytes());
    }
    let one = std::fs::File::options().append(true).open(&from[0]);
    one.unwrap().set_modified(long_ago()).unwrap();
    let plan = plan(&LocalFs, kind, &from[..1], &dest).unwrap();
    let answers = Arc::new(Answers {
        left: Mutex::new(answers),
        asked: Mutex::default(),
        killed_when_asked,
    });
    let resolver: Arc<dyn ConflictResolver> = answers.clone();
    let journal = Journal::open(JobId(JOB), state).unwrap();
    let report = block_on(async move {
        let (events, _keep) = tokio::sync::mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        let (fs, resolver) = (backend.fs(), Some(resolver));
        execute(
            fs,
            JobId(JOB),
            kind,
            plan,
            journal,
            1,
            events,
            control,
            resolver,
        )
        .await
    });
    let asked = answers.asked.lock().unwrap();
    let names = asked.iter().map(|p| p.dest.inner().file_name().unwrap());
    (report, names.map(str::to_string).collect())
}

/// By the kernel's copy, through a buffer, and by a rename; what is there stays,
/// and no staged copy does.
#[test]
fn a_new_name_that_is_taken_as_well_is_asked_about() {
    for backend in [Backend::Local, Backend::Buffered] {
        for kind in KINDS {
            let to = |world: &World, name: &str| {
                ConflictResolution::rename_to(vp(&world.root.join("dest").join(name)))
            };
            let check = |world: &World, changed: &[(&str, &str)], context: &str| {
                let dest = world.root.join("dest");
                let mut expected = std::collections::BTreeMap::new();
                for name in ["one", "x", "y"] {
                    expected.insert(name.to_string(), format!("old {name}"));
                }
                for (name, content) in changed {
                    expected.insert(name.to_string(), content.to_string());
                }
                let found = std::fs::read_dir(&dest).unwrap().map(|entry| {
                    let entry = entry.unwrap();
                    let content = std::fs::read_to_string(entry.path()).unwrap();
                    (entry.file_name().into_string().unwrap(), content)
                });
                let found: std::collections::BTreeMap<_, _> = found.collect();
                assert_eq!(found, expected, "{context}");
                // The time of the source goes to its copy, and to nothing else.
                for (name, content) in &found {
                    let time = std::fs::metadata(dest.join(name)).unwrap().modified();
                    let is_old = time.unwrap() == long_ago();
                    assert_eq!(is_old, content == "one", "{name}: {context}");
                }
                let partials = Tree::capture(&[dest]).partials();
                assert!(partials.is_empty(), "{context}: {partials:?}");
                let source = world.root.join("from/one").exists();
                let gone = kind == JobKind::Move && !changed.is_empty();
                assert_eq!(source, !gone, "{context}");
            };

            // Two that are taken, and a free one.
            let world = World::new();
            let answers = ["x", "y", "free"].map(|name| to(&world, name));
            let (report, asked) = run_with_answers(at(&world), backend, kind, answers.into(), None);
            let context = format!("{backend:?} {kind:?}: {report:?}");
            assert!(
                report.errors.is_empty() && report.skipped.is_empty(),
                "{context}"
            );
            assert_eq!(asked, ["one", "x", "y"], "{context}");
            check(&world, &[("free", "one")], &context);

            // What is under the second name may go.
            let world = World::new();
            let overwrite = ConflictResolution::once(ConflictPolicy::Overwrite);
            let answers = vec![to(&world, "x"), overwrite];
            let (report, asked) = run_with_answers(at(&world), backend, kind, answers, None);
            let context = format!("{backend:?} {kind:?}: {report:?}");
            assert!(
                report.errors.is_empty() && report.skipped.is_empty(),
                "{context}"
            );
            assert_eq!(asked, ["one", "x"], "{context}");
            check(&world, &[("x", "one")], &context);

            // After all not.
            let world = World::new();
            let skip = ConflictResolution::once(ConflictPolicy::Skip);
            let answers = vec![to(&world, "x"), skip];
            let (report, asked) = run_with_answers(at(&world), backend, kind, answers, None);
            let context = format!("{backend:?} {kind:?}: {report:?}");
            assert_eq!(asked, ["one", "x"], "{context}");
            assert!(report.errors.is_empty(), "{context}");
            assert!(!report.skipped.is_empty(), "{context}");
            check(&world, &[], &context);

            // A folder, which no file replaces.
            let world = World::new();
            std::fs::create_dir_all(world.root.join("dest/dir")).unwrap();
            let overwrite = ConflictResolution::once(ConflictPolicy::Overwrite);
            let answers = vec![to(&world, "dir"), overwrite];
            let (report, asked) = run_with_answers(at(&world), backend, kind, answers, None);
            assert_eq!(asked, ["one", "dir"], "{report:?}");
            assert_eq!(report.errors.len(), 1, "{report:?}");
            let says = format!("{} is a folder", vp(&world.root.join("dest/dir")));
            let said = &report.errors[0].message;
            assert!(said.contains(&says) && !said.contains("partial"), "{said}");
            assert!(world.root.join("from/one").exists());
            let left = Tree::capture(&[world.root.join("dest")]).partials();
            assert!(left.is_empty(), "{left:?}");

            // The same one for ever.
            let world = World::new();
            let answers = vec![to(&world, "x")];
            let (report, asked) = run_with_answers(at(&world), backend, kind, answers, None);
            let context = format!("{backend:?} {kind:?}: {report:?}");
            assert_eq!(asked, ["one", "x"], "{context}");
            assert_eq!(report.errors.len(), 1, "{context}");
            let says = "x also already exists";
            assert!(report.errors[0].message.contains(says), "{context}");
            check(&world, &[], &context);
        }
    }
}

const KILLED: &str = "DUET_KILLED_WHEN_ASKED_AGAIN";

/// Killed while the user is asked about the second name: the resume replaces
/// nothing, leaves nothing staged, and carries the file over under a free name or
/// says that it did not.
#[test]
fn a_job_killed_when_it_asks_again_is_resumed_without_loss() {
    if let Ok(base) = std::env::var(KILLED) {
        let base = Path::new(&base);
        let kind = KINDS[usize::from(base.join("state/moves").exists())];
        let (root, state) = (base.join("world"), base.join("state"));
        let answers = vec![ConflictResolution::rename_to(vp(&root.join("dest/x")))];
        run_with_answers((&root, &state), Backend::Local, kind, answers, Some(2));
        unreachable!("killed before");
    }
    for kind in KINDS {
        let world = World::new();
        if kind == JobKind::Move {
            write_file(&world.state.join("moves"), b"");
        }
        let ended = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("destinations::a_job_killed_when_it_asks_again_is_resumed_without_loss")
            .env(KILLED, world.root.parent().unwrap())
            .status()
            .unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(ended.signal(), Some(9), "{ended}");
        let report = world.scan(JOB).expect("it was interrupted");
        let resumed = resume(&world, Backend::Local, &report).report;
        let dest = world.root.join("dest");
        for name in ["one", "x", "y"] {
            let content = std::fs::read_to_string(dest.join(name)).unwrap();
            assert_eq!(content, format!("old {name}"), "{kind:?}");
        }
        let mut carried = std::fs::read_dir(&dest).unwrap();
        let carried = carried.any(|e| std::fs::read(e.unwrap().path()).unwrap() == b"one");
        let source = world.root.join("from/one").exists();
        // A rename that cannot be told from a finished one may stay undone, but
        // is reported.
        let skipped = resumed.as_ref().is_some_and(|r| !r.skipped.is_empty());
        let is_kept = kind == JobKind::Move && source && skipped;
        assert!(carried || is_kept, "{kind:?}: {resumed:?}");
        assert_eq!(source, kind == JobKind::Copy || is_kept, "{resumed:?}");
        let partials = Tree::capture(&[dest]).partials();
        assert!(partials.is_empty(), "{kind:?}: {partials:?}");
    }
}

fn overwriting(mut plan: Plan) -> Plan {
    plan.options.default_conflict = ConflictPolicy::Overwrite;
    plan
}

#[track_caller]
fn all_there(world: &World, dest: &Path, kind: JobKind, context: &str) {
    let content = |name: &str| std::fs::read(dest.join(name)).unwrap();
    assert_eq!(content("one"), b"one", "{context}");
    assert_eq!(content("a/f"), b"in a", "{context}");
    assert_eq!(content("a/sub/g"), b"in sub", "{context}");
    assert_eq!(content("two"), b"two", "{context}");
    let left = world.root.join("from/a").exists();
    assert_eq!(left, kind == JobKind::Copy, "{context}");
    let partials = Tree::capture(&[dest.to_path_buf()]).partials();
    assert!(partials.is_empty(), "{context}: {partials:?}");
}

/// On one drive, to another, and by a link to a folder that is there.
#[test]
fn a_destination_that_is_not_there_is_made() {
    for backend in [Backend::Local, Backend::Buffered] {
        for kind in KINDS {
            let world = World::with_second_device();
            let link = world.root.join("link");
            symlink(world.far(), &link).unwrap();
            for (case, dest) in [
                world.root.join("new/deeper"),
                world.far().join("new/deeper"),
                link.join("new too"),
            ]
            .into_iter()
            .enumerate()
            {
                let context = format!("{backend:?} {kind:?} {}", dest.display());
                let from = sources(&world.root.join("from"));
                let plan = plan(&LocalFs, kind, &from, &dest).unwrap();
                let job = JOB + case as u64;
                let report = run_job(backend.fs(), &world.state, job, kind, plan, 2);
                assert!(report.errors.is_empty(), "{context}: {report:?}");
                assert!(report.skipped.is_empty(), "{context}: {report:?}");
                all_there(&world, &dest, kind, &context);
            }
        }
    }
}

/// One error, nothing else is tried, and a re-run does all of it.
#[test]
fn a_destination_that_cannot_be_made_is_one_error() {
    use std::os::unix::fs::PermissionsExt;
    for kind in KINDS {
        let world = World::new();
        let from = sources(&world.root.join("from"));
        let closed = world.root.join("closed");
        std::fs::create_dir(&closed).unwrap();
        let dest = closed.join("new/deeper");
        let first = plan(&LocalFs, kind, &from, &dest).unwrap();
        let mode = |mode| std::fs::set_permissions(&closed, PermissionsExt::from_mode(mode));
        mode(0o555).unwrap();
        let before = world.capture();
        let run = |job, plan| run_job(Arc::new(LocalFs), &world.state, job, kind, plan, 2);
        let report = run(JOB, first.clone());
        assert_eq!(world.capture(), before);
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");
        let says = &report.errors[0].message;
        assert!(
            says.contains("the destination folder could not be made"),
            "{says}"
        );
        mode(0o755).unwrap();
        let again = plan_from_report(&first, &report);
        let report = run(JOB + 1, again);
        assert!(report.errors.is_empty(), "{report:?}");
        all_there(&world, &dest, kind, "re-run");
    }
}

/// The folder is made, everything is moved into it, and only the flush of the
/// folder fails. Run again, or resumed after a kill, only the folder is confirmed:
/// what is at an old name by now is another file.
#[test]
fn what_was_moved_into_an_unconfirmed_destination_is_not_moved_again() {
    let policies = [
        ConflictPolicy::Overwrite,
        ConflictPolicy::Skip,
        ConflictPolicy::AutoRename,
    ];
    for policy in policies {
        for killed in [false, true] {
            let context = format!("{policy:?}, killed: {killed}");
            let world = World::new();
            let from = ["one", "two", "three"].map(|name| world.root.join("from").join(name));
            for path in &from {
                write_file(path, path.to_str().unwrap().as_bytes());
            }
            let dest = world.root.join("new").join(NOCASE);
            let failing = || {
                let mut fs = FoldCaseFs::default();
                fs.fail_folder_sync = true;
                fs
            };
            let mut first = plan(&LocalFs, JobKind::Move, &from, &dest).unwrap();
            first.options.default_conflict = policy;
            let again = if killed {
                let spec = ChildSpec {
                    state_dir: world.state.clone(),
                    job_id: JOB,
                    kind: JobKind::Move,
                    plan: first,
                    concurrency: 1,
                    backend: Backend::Local,
                    linger: false,
                };
                // (Two folders, two files.)
                crash_at(&world, &spec, "step.after_effect@3");
                write_file(&from[0], b"another");
                let report = world.scan(JOB).expect("it was interrupted");
                block_on(prepare_resume(&failing(), &report, &world.state))
                    .unwrap()
                    .plan
            } else {
                let fs = Arc::new(failing());
                let report = run_job(fs, &world.state, JOB, JobKind::Move, first.clone(), 1);
                assert!(!report.errors.is_empty(), "{context}: {report:?}");
                assert!(!report.no_destination, "{context}");
                write_file(&from[0], b"another");
                let again = plan_from_report(&first, &report);
                let is_folder = |step| matches!(step, &Step::CreateDir { .. });
                assert!(again.steps.iter().all(is_folder), "{context}: {again:?}");
                again
            };
            for step in &again.steps {
                let moves = matches!(step, Step::Rename { source, .. } if *source == vp(&from[0]));
                let left = matches!(step, Step::Skip { .. });
                assert!(!moves && !left, "{context}: {again:?}");
            }
            let fs = Arc::new(LocalFs);
            let report = run_job(fs, &world.state, JOB + 1, JobKind::Move, again, 1);
            assert!(report.errors.is_empty(), "{context}: {report:?}");
            assert_eq!(std::fs::read(&from[0]).unwrap(), b"another", "{context}");
            for path in &from {
                let there = std::fs::read(dest.join(path.file_name().unwrap())).unwrap();
                assert_eq!(there, path.to_str().unwrap().as_bytes(), "{context}");
            }
        }
    }
}

pub fn shown(folder: &Path) -> ShownFolder {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(folder).unwrap();
    ShownFolder {
        dev: meta.dev(),
        ino: meta.ino(),
        created: meta.created().ok().map(Into::into),
        mount: block_on(LocalFs.device_of(&vp(folder))).unwrap().mount_id,
    }
}

/// The folder a panel showed as `which` is at `folder` no more: neither it, nor
/// what was typed after it, is made or taken for the new name of a file.
#[track_caller]
fn refused_as_gone(
    from: &[PathBuf],
    folder: &Path,
    which: Option<ShownFolder>,
    replaced: bool,
    other: Option<OtherDrive>,
) {
    let shown = vp(folder);
    for kind in KINDS {
        // (Several, a folder, a file.)
        for from in [from, &from[1..2], &from[..1]] {
            let mut planned = vec![plan_to(
                &LocalFs,
                kind,
                from,
                Target::from(&shown).starting_from(&shown, which),
            )];
            for typed in ["", "/", "/new", "/new/", "/new/deeper"] {
                let text = format!("{}{typed}", folder.display());
                let path = vp(Path::new(&text));
                let target = Target::typed(&path, &text).starting_from(&shown, which);
                planned.push(plan_to(&LocalFs, kind, from, target));
            }
            if which.is_none() {
                planned.push(plan_to(&LocalFs, kind, from, Target::from(&shown)));
            }
            for planned in planned {
                let Err(PlannerError::DestinationGone {
                    folder,
                    replaced: r,
                    was,
                    now,
                    other_drive,
                }) = planned
                else {
                    panic!("{kind:?} {from:?}: {planned:?}");
                };
                assert_eq!((*folder, r), (shown.clone(), replaced));
                let there = replaced
                    .then(|| Box::new(crate::destinations::shown(&crate::model::real(&shown))));
                assert_eq!(now, there);
                assert_eq!(was, which.map(Box::new));
                assert_eq!(other_drive, other);
            }
        }
    }
}

#[test]
fn a_destination_that_was_deleted_is_not_made_again() {
    let world = World::new();
    let from = sources(&world.root.join("from"));
    let folder = world.root.join("usb/photos");
    std::fs::create_dir_all(&folder).unwrap();
    let which = shown(&folder);
    let shown = vp(&folder);
    let new = folder.join("new");
    let text = new.to_str().unwrap();
    let path = vp(&new);
    for which in [None, Some(which)] {
        // While it is there both ways are open.
        plan_to(&LocalFs, JobKind::Move, &from, Target::from(&shown)).unwrap();
        let target = Target::typed(&path, text).starting_from(&shown, which);
        let named = plan_to(&LocalFs, JobKind::Move, &from[..1], target).unwrap();
        assert!(matches!(&named.steps[..], [Step::Rename { dest, .. }] if *dest == path));
        let target = Target::typed(&path, text).starting_from(&shown, which);
        let made = plan_to(&LocalFs, JobKind::Move, &from, target).unwrap();
        assert!(matches!(&made.steps[0], Step::CreateDir { dest, .. } if *dest == path));
    }
    // What was typed instead of it does not need it.
    let other = world.root.join("other/new");
    std::fs::remove_dir(&folder).unwrap();
    let path = vp(&other);
    let target = Target::typed(&path, "/").starting_from(&shown, Some(which));
    plan_to(&LocalFs, JobKind::Move, &from, target).unwrap();

    let before = world.capture();
    refused_as_gone(&from, &folder, None, false, None);
    refused_as_gone(&from, &folder, Some(which), false, None);
    assert_eq!(world.capture(), before);
    std::fs::remove_dir(folder.parent().unwrap()).unwrap();
    refused_as_gone(&from, &folder, Some(which), false, None);
    assert!(!folder.parent().unwrap().exists());

    // A file there now is not overwritten by one that is to go into the folder.
    write_file(&folder, b"a file");
    let text = folder.to_str().unwrap();
    let target = Target::typed(&shown, text).starting_from(&shown, None);
    let planned = plan_to(&LocalFs, JobKind::Move, &from[..1], target);
    let Err(PlannerError::Vfs(e)) = planned else {
        panic!("{planned:?}");
    };
    assert!(e.to_string().contains("is a file, not a folder"), "{e}");
}

/// `..` after a folder that is not there: nothing is made for it.
#[test]
fn a_way_up_from_a_folder_that_is_not_there_is_refused() {
    let world = World::new();
    let from = sources(&world.root.join("from"));
    std::fs::create_dir(world.root.join("there")).unwrap();
    let before = world.capture();
    let to = |text: &str| {
        let text = format!("{}/{text}", world.root.display());
        let path = vp(Path::new(&text));
        // (One file, which can get a new name, and several.)
        [&from[..1], &from[..]]
            .map(|from| plan_to(&LocalFs, JobKind::Move, from, Target::typed(&path, &text)))
    };
    for text in ["gone/../b", "gone/..", "there/gone/../b/", "gone/a/../../b"] {
        for planned in to(text) {
            let Err(PlannerError::Vfs(e)) = planned else {
                panic!("{text}: {planned:?}");
            };
            assert!(e.to_string().contains("leads nowhere"), "{e}");
        }
    }
    for planned in to("there/../b") {
        planned.unwrap();
    }
    assert_eq!(world.capture(), before);
}

/// The stick is taken out: its folders are gone, and where it was mounted there is
/// an empty folder on the system's drive.
#[test]
fn a_destination_on_a_drive_that_was_taken_out_is_not_made() {
    in_namespace("a_destination_on_a_drive_that_was_taken_out_is_not_made");
}

pub fn on_a_drive_that_was_taken_out(small: &Path) {
    // Whatever is mounted there is no drive of the system, but this one is.
    // SAFETY: nothing else runs in this process.
    unsafe { std::env::set_var("HOME", small) };
    let from = sources(&small.join("from"));
    let usb = small.join("usb");
    let photos = usb.join("photos");
    std::fs::create_dir(&usb).unwrap();
    let run = |command: &mut Command| assert!(command.status().unwrap().success());
    let mount = || {
        run(Command::new("mount")
            .args(["-t", "tmpfs", "stick"])
            .arg(&usb))
    };
    mount();
    std::fs::create_dir(&photos).unwrap();
    let (top, folder) = (shown(&usb), shown(&photos));
    run(Command::new("umount").arg(&usb));
    let before = Tree::capture(&[small.to_path_buf()]);
    // (Also where nothing but the drive tells the two apart.)
    let bare = ShownFolder {
        ino: shown(&usb).ino,
        created: None,
        ..top
    };
    let own = Some(OtherDrive::System);
    refused_as_gone(&from, &usb, Some(bare), true, own);
    // (As another subvolume of a btrfs there.)
    let same_mount = ShownFolder {
        mount: shown(&usb).mount,
        ..top
    };
    refused_as_gone(&from, &usb, Some(same_mount), true, None);
    refused_as_gone(&from, &photos, None, false, None);
    refused_as_gone(&from, &photos, Some(folder), false, None);
    refused_as_gone(&from, &usb, Some(top), true, own);
    assert_eq!(Tree::capture(&[small.to_path_buf()]), before);
    // Another stick, with a folder of that name.
    mount();
    std::fs::create_dir(&photos).unwrap();
    // (It can have got the number of the first one.)
    let another = (shown(&usb).dev != top.dev).then_some(OtherDrive::Another);
    refused_as_gone(&from, &usb, Some(top), true, another);
    refused_as_gone(&from, &photos, Some(folder), true, another);
}

/// Another program puts a file where the folder is to be made, or a link leads
/// nowhere: neither is replaced.
#[test]
fn what_is_where_a_destination_is_to_be_made_stays() {
    for kind in KINDS {
        for at in ["new", "new/deeper"] {
            let world = World::new();
            let from = sources(&world.root.join("from"));
            let dest = world.root.join("new/deeper");
            let plan = overwriting(plan(&LocalFs, kind, &from, &dest).unwrap());
            write_file(&world.root.join(at), b"theirs");
            let report = run_job(Arc::new(LocalFs), &world.state, JOB, kind, plan, 2);
            assert_eq!(report.errors.len(), 1, "{report:?}");
            let says = format!("{} is a file, not a folder", vp(&world.root.join(at)));
            assert!(report.errors[0].message.contains(&says), "{report:?}");
            assert_eq!(std::fs::read(world.root.join(at)).unwrap(), b"theirs");
            assert!(world.root.join("from/a/sub/g").exists());
        }
        // A link to a folder is called that, and not followed.
        let world = World::new();
        let from = sources(&world.root.join("from"));
        let dest = world.root.join("new");
        let planned = plan(&LocalFs, kind, &from, &dest).unwrap();
        std::fs::create_dir(world.root.join("theirs")).unwrap();
        symlink("theirs", &dest).unwrap();
        let report = run_job(Arc::new(LocalFs), &world.state, JOB, kind, planned, 2);
        assert_eq!(report.errors.len(), 1, "{report:?}");
        let says = format!("{} is a link by now", vp(&dest));
        assert!(report.errors[0].message.contains(&says), "{report:?}");
        let inside = std::fs::read_dir(world.root.join("theirs")).unwrap();
        assert_eq!(inside.count(), 0);

        let world = World::new();
        let from = sources(&world.root.join("from"));
        let link = world.root.join("link");
        symlink("nowhere", &link).unwrap();
        for dest in [link.clone(), link.join("new")] {
            let Err(PlannerError::Vfs(e)) = plan(&LocalFs, kind, &from, &dest) else {
                panic!("{}", dest.display());
            };
            assert!(e.to_string().contains("is a link to a folder"), "{e}");
        }
    }
}

/// Killed before, between and after the folders are made.
#[test]
fn a_job_killed_while_it_makes_its_destination_is_resumed() {
    for kind in KINDS {
        for point in [
            "step.before_effect@0",
            "step.after_effect@0",
            "step.before_effect@1",
            "step.after_effect@1",
            "step.after_effect@2",
        ] {
            let context = format!("{kind:?} {point}");
            let world = World::with_second_device();
            let from = sources(&world.root.join("from"));
            let dest = world.far().join("new/deeper");
            let spec = ChildSpec {
                state_dir: world.state.clone(),
                job_id: JOB,
                kind,
                plan: plan(&LocalFs, kind, &from, &dest).unwrap(),
                concurrency: 2,
                backend: Backend::Local,
                linger: false,
            };
            crash_at(&world, &spec, point);
            let report = world.scan(JOB).expect("it was interrupted");
            let resumed = resume(&world, Backend::Local, &report).report;
            let resumed = resumed.expect("work was left");
            assert!(resumed.errors.is_empty(), "{context}: {resumed:?}");
            all_there(&world, &dest, kind, &context);
        }
    }
}
