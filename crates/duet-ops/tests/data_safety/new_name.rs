// SPDX-License-Identifier: MIT
//! F5/F6 with one file and a path that is not a folder: its last part is the
//! file's new name ([`Target::typed`]). What has that name already is an
//! ordinary conflict, and never the file itself.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use duet_ops::{
    CancelToken, ConflictPolicy, ConflictPrompt, ConflictResolution, ConflictResolver,
    ExecutionControl, JobId, JobKind, Journal, Plan, PlanOptions, PlannerError, Step, Target,
    execute, plan_copy, plan_from_report, plan_move,
};
use duet_vfs::{FileSystem, LocalFs};

use crate::harness::{
    Backend, ChildSpec, JOB, World, block_on, crash_at, resume, run_job, vp, write_file,
};
use crate::model::Tree;
use crate::same_name::{FoldCaseFs, NOCASE};

const KINDS: [JobKind; 2] = [JobKind::Copy, JobKind::Move];

/// With `text` in the field of the dialog.
fn plan(
    fs: &dyn FileSystem,
    kind: JobKind,
    sources: &[PathBuf],
    text: &str,
) -> Result<Plan, PlannerError> {
    let sources: Vec<_> = sources.iter().map(|p| vp(p)).collect();
    let path = vp(Path::new(text));
    let dest = Target::typed(&path, text);
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    block_on(async {
        match kind {
            JobKind::Move => plan_move(fs, &sources, dest, options, &cancel).await,
            _ => plan_copy(fs, &sources, dest, options, &cancel).await,
        }
    })
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

fn with(mut plan: Plan, policy: ConflictPolicy) -> Plan {
    plan.options.default_conflict = policy;
    plan
}

/// `content` is at `at`, still at `from` if copied, and nothing staged is left.
#[track_caller]
fn arrived(kind: JobKind, from: &Path, at: &Path, content: &[u8], context: &str) {
    assert_eq!(std::fs::read(at).unwrap(), content, "{context}");
    let left = from.symlink_metadata().is_ok();
    assert_eq!(left, kind == JobKind::Copy, "{context}");
    let partials = Tree::capture(&[at.parent().unwrap().to_path_buf()]).partials();
    assert!(partials.is_empty(), "{context}: {partials:?}");
}

/// In its own folder, in another, on another drive, and below folders that are
/// not there; with a `/` it is a folder.
#[test]
fn one_file_gets_the_name_that_was_typed() {
    for backend in [Backend::Local, Backend::Buffered] {
        for kind in KINDS {
            let world = World::with_second_device();
            let from = world.root.join("from/a.txt");
            std::fs::create_dir(world.root.join("to")).unwrap();
            for (case, (typed, at)) in [
                (world.root.join("from/b.txt"), ""),
                (world.root.join("to/new.txt"), ""),
                (world.root.join("not/there/new.txt"), ""),
                (world.far().join("new.txt"), ""),
                (world.far().join("not/there/new.txt"), ""),
                (world.far().join("folder"), "/"),
                (world.root.join("folder/deeper"), "/"),
                (world.root.join("dot"), "/."),
            ]
            .into_iter()
            .enumerate()
            {
                write_file(&from, b"content");
                let typed_text = format!("{}{at}", text(&typed));
                let context = format!("{backend:?} {kind:?} {typed_text}");
                let only = std::slice::from_ref(&from);
                let plan = plan(&LocalFs, kind, only, &typed_text).unwrap();
                let job = JOB + case as u64;
                let report = run_job(backend.fs(), &world.state, job, kind, plan, 2);
                assert!(report.errors.is_empty(), "{context}: {report:?}");
                assert!(report.skipped.is_empty(), "{context}: {report:?}");
                let at = match at {
                    "" => typed,
                    _ => typed.join("a.txt"),
                };
                arrived(kind, &from, &at, b"content", &context);
            }
        }
    }
}

/// A link goes under its new name as the link.
#[test]
fn one_link_gets_the_name_that_was_typed() {
    for kind in KINDS {
        let world = World::with_second_device();
        std::fs::create_dir_all(world.root.join("from/folder")).unwrap();
        for (case, to) in [world.root.join("here"), world.far().join("new/there")]
            .into_iter()
            .enumerate()
        {
            // (To a folder, too: it is not entered.)
            let from = world.root.join("from/link");
            let _ = std::fs::remove_file(&from);
            symlink("folder", &from).unwrap();
            let plan = plan(&LocalFs, kind, std::slice::from_ref(&from), &text(&to)).unwrap();
            let job = JOB + case as u64;
            let report = run_job(Arc::new(LocalFs), &world.state, job, kind, plan, 1);
            assert!(report.errors.is_empty(), "{report:?}");
            assert_eq!(std::fs::read_link(&to).unwrap(), Path::new("folder"));
            let left = from.symlink_metadata().is_ok();
            assert_eq!(left, kind == JobKind::Copy, "{report:?}");
        }
    }
}

/// Into a folder that is there, also by a link; and several, or a folder, go
/// into a folder that is made.
#[test]
fn otherwise_the_path_is_a_folder() {
    let world = World::new();
    let (file, folder) = (world.root.join("a.txt"), world.root.join("folder"));
    write_file(&file, b"content");
    write_file(&folder.join("f"), b"f");
    let to = world.root.join("to");
    std::fs::create_dir(&to).unwrap();
    let link = world.root.join("link");
    symlink("to", &link).unwrap();
    let new = world.root.join("new");
    for kind in KINDS {
        let writes = |sources: &[PathBuf], typed: &Path, at: &Path| {
            let plan = plan(&LocalFs, kind, sources, &text(typed)).unwrap();
            let mut written = plan.steps.iter().filter_map(|step| match step {
                Step::Rename { dest, .. } | Step::CopyFile { dest, .. } => Some(dest.clone()),
                Step::CreateDir { dest, .. } if typed != dest_of(dest) => Some(dest.clone()),
                _ => None,
            });
            assert_eq!(written.next(), Some(vp(at)), "{kind:?}");
        };
        let one = std::slice::from_ref(&file);
        writes(one, &to, &to.join("a.txt"));
        writes(one, &link, &link.join("a.txt"));
        writes(std::slice::from_ref(&folder), &new, &new.join("folder"));
        writes(&[file.clone(), folder.clone()], &new, &new.join("a.txt"));
    }
}

fn dest_of(path: &duet_types::VPath) -> &Path {
    Path::new(path.inner().as_str())
}

/// Keeps what it was asked, and says yes.
#[derive(Default)]
struct Yes(Mutex<Vec<ConflictPrompt>>);

impl ConflictResolver for Yes {
    fn resolve(&self, prompt: &ConflictPrompt) -> ConflictResolution {
        self.0.lock().unwrap().push(prompt.clone());
        ConflictResolution::once(ConflictPolicy::Overwrite)
    }
}

/// A file of that name is asked about like any other, and by default stays; so
/// does what comes to be there once the job is planned.
#[test]
fn a_file_of_the_new_name_is_a_conflict() {
    for backend in [Backend::Local, Backend::Buffered] {
        for kind in KINDS {
            for far in [false, true] {
                for late in [false, true] {
                    let context = format!("{backend:?} {kind:?} far: {far} late: {late}");
                    let world = World::with_second_device();
                    let from = world.root.join("a.txt");
                    write_file(&from, b"content");
                    let root = if far { world.far() } else { &world.root };
                    let to = root.join("b.txt");
                    if !late {
                        write_file(&to, b"old");
                    }
                    let only = std::slice::from_ref(&from);
                    let plan = plan(&LocalFs, kind, only, &text(&to)).unwrap();
                    write_file(&to, b"old");

                    let kept = plan.clone();
                    let report = run_job(backend.fs(), &world.state, JOB, kind, kept, 1);
                    assert!(!report.skipped.is_empty(), "{context}: {report:?}");
                    assert_eq!(std::fs::read(&to).unwrap(), b"old", "{context}");
                    assert_eq!(std::fs::read(&from).unwrap(), b"content", "{context}");

                    let yes = Arc::new(Yes::default());
                    let resolver: Arc<dyn ConflictResolver> = yes.clone();
                    let journal = Journal::open(JobId(JOB + 1), &world.state).unwrap();
                    let report = block_on(async {
                        let (events, _keep) = tokio::sync::mpsc::unbounded_channel();
                        let control = ExecutionControl::new();
                        let (fs, id) = (backend.fs(), JobId(JOB + 1));
                        execute(
                            fs,
                            id,
                            kind,
                            plan,
                            journal,
                            1,
                            events,
                            control,
                            Some(resolver),
                        )
                        .await
                    });
                    assert!(report.errors.is_empty(), "{context}: {report:?}");
                    let asked = yes.0.lock().unwrap();
                    let asked: Vec<_> = asked.iter().map(|p| p.dest.clone()).collect();
                    assert_eq!(asked, [vp(&to)], "{context}");
                    arrived(kind, &from, &to, b"content", &context);
                }
            }
        }
    }
}

/// Itself, by a link to its folder, a second hard link or in other case; below a
/// file; and a link that leads nowhere.
#[test]
fn the_file_itself_and_what_cannot_be_are_refused() {
    let world = World::new();
    let dir = world.root.join(NOCASE);
    let file = dir.join("a.txt");
    write_file(&file, b"the only copy");
    std::fs::hard_link(&file, dir.join("second")).unwrap();
    let round = world.root.join("round");
    symlink(NOCASE, &round).unwrap();
    symlink("nowhere", world.root.join("dangling")).unwrap();
    let before = world.capture();
    let only = std::slice::from_ref(&file);
    for no_number in [None, Some("")] {
        let mut fs = FoldCaseFs::default();
        fs.no_number = no_number;
        for kind in KINDS {
            for to in [file.clone(), round.join("a.txt")] {
                let planned = plan(&fs, kind, only, &text(&to));
                let refused = matches!(planned, Err(PlannerError::SameFile { .. }));
                assert!(refused, "{kind:?} to {}: {planned:?}", to.display());
            }
            for (to, says) in [
                (file.join("new"), "is a file, not a folder"),
                (world.root.join("dangling"), "is a link to a folder"),
                (world.root.join("dangling/new"), "is a link to a folder"),
            ] {
                let Err(PlannerError::Vfs(e)) = plan(&fs, kind, only, &text(&to)) else {
                    panic!("{kind:?} to {}", to.display());
                };
                assert!(e.to_string().contains(says), "{e}");
            }
        }
        // A copy would replace the file by itself.
        assert!(plan(&fs, JobKind::Copy, only, &text(&dir.join("A.TXT"))).is_err());
    }
    let planned = plan(&LocalFs, JobKind::Move, only, &text(&dir.join("second")));
    assert!(matches!(planned, Err(PlannerError::SameFile { .. })));
    assert_eq!(world.capture(), before);
}

/// Where case does not count a file is not in its own way: nothing is asked, and
/// whatever the drive makes of it, the file is there.
#[test]
fn a_name_in_other_case_only_meets_the_file_itself() {
    for no_number in [None, Some("")] {
        let mut fs = FoldCaseFs::default();
        fs.no_number = no_number;
        let world = World::new();
        let dir = world.root.join(NOCASE);
        let file = dir.join("a.txt");
        write_file(&file, b"the only copy");
        let to = text(&dir.join("A.TXT"));
        let plan = plan(&fs, JobKind::Move, std::slice::from_ref(&file), &to).unwrap();
        let [Step::Rename { conflict, .. }] = &plan.steps[..] else {
            panic!("{plan:?}");
        };
        assert_eq!(*conflict, Some(ConflictPolicy::Overwrite));
        // (This drive does not change how it writes the name.)
        let report = run_job(Arc::new(fs), &world.state, JOB, JobKind::Move, plan, 1);
        assert!(report.errors.is_empty(), "{report:?}");
        let says = "rename to a different name first";
        assert!(report.skipped[0].reason.contains(says), "{report:?}");
        assert_eq!(std::fs::read(&file).unwrap(), b"the only copy");
    }
}

/// Nor while the drive gives the file another number at every look: it is refused
/// or renamed, and never copied over itself.
#[test]
fn a_name_in_other_case_is_known_while_the_number_changes() {
    let world = World::new();
    let dir = world.root.join(NOCASE);
    let file = dir.join("a.txt");
    write_file(&file, b"the only copy");
    let only = std::slice::from_ref(&file);
    for evictions in 0..12 {
        let mut fs = FoldCaseFs::default();
        fs.evictions = evictions;
        fs.no_exchange = true;
        let copied = plan(&fs, JobKind::Copy, only, &text(&dir.join("A.TXT")));
        let refused = matches!(copied, Err(PlannerError::SameFile { .. }));
        assert!(refused, "{evictions}: {copied:?}");
        let mut fs = FoldCaseFs::default();
        fs.evictions = evictions;
        fs.no_exchange = true;
        let moved = plan(&fs, JobKind::Move, only, &text(&dir.join("A.TXT"))).unwrap();
        let [Step::Rename { conflict, .. }] = &moved.steps[..] else {
            panic!("{moved:?}");
        };
        assert_eq!(*conflict, Some(ConflictPolicy::Overwrite), "{evictions}");
    }
}

/// Another file whose name differs in case is one, also if the drive gives all
/// files one number, or none.
#[test]
fn a_name_in_other_case_can_be_another_file() {
    for (one_number, no_number) in [(false, None), (true, None), (false, Some(""))] {
        let mut fs = FoldCaseFs::default();
        (fs.one_number, fs.no_number) = (one_number, no_number);
        let world = World::new();
        let (file, other) = (world.root.join("a.txt"), world.root.join("A.TXT"));
        write_file(&file, b"lower");
        write_file(&other, b"upper");
        for kind in KINDS {
            let planned = plan(&fs, kind, std::slice::from_ref(&file), &text(&other));
            let context = format!("{one_number} {no_number:?} {kind:?}: {planned:?}");
            let plan = match planned {
                // (Nothing tells the two apart.)
                Err(PlannerError::SameFile { .. }) if one_number => continue,
                planned => planned.unwrap(),
            };
            assert!(!one_number, "{context}");
            for step in &plan.steps {
                if let Step::Rename { conflict, .. } | Step::CopyFile { conflict, .. } = step {
                    assert_eq!(*conflict, None, "{context}");
                }
            }
            let fs = Arc::new(LocalFs);
            run_job(fs, &world.state, JOB, kind, plan, 1);
            assert_eq!(std::fs::read(&file).unwrap(), b"lower", "{context}");
            assert_eq!(std::fs::read(&other).unwrap(), b"upper", "{context}");
        }
    }
}

/// A name that leads to a third file is no other spelling of this one, whatever
/// the numbers say.
#[test]
fn a_name_that_leads_to_another_file_does_not_replace_it() {
    let mut fs = FoldCaseFs::default();
    fs.one_number = true;
    let world = World::new();
    let dir = world.root.join(NOCASE);
    write_file(&dir.join("a.txt"), b"a");
    write_file(&dir.join("b.txt"), b"b");
    let only = [dir.join("b.txt")];
    let planned = plan(&fs, JobKind::Move, &only, &text(&dir.join("A.TXT")));
    let refused = matches!(planned, Err(PlannerError::SameFile { .. }));
    assert!(refused, "{planned:?}");
}

/// Killed at every step; then the file is under one of its names, whole, and the
/// resume gives it the new one. A file somebody put there meanwhile stays.
#[test]
fn a_job_with_a_new_name_is_resumed() {
    for kind in KINDS {
        for far in [false, true] {
            let world = World::with_second_device();
            let from = world.root.join("a.txt");
            write_file(&from, b"content");
            let root = if far { world.far() } else { &world.root };
            let to = root.join("new/b.txt");
            let only = std::slice::from_ref(&from);
            let first = plan(&LocalFs, kind, only, &text(&to)).unwrap();
            for step in 0..first.steps.len() {
                for point in ["before", "after"] {
                    let point = format!("step.{point}_effect@{step}");
                    let context = format!("{kind:?} far: {far} {point}");
                    let world = World::with_second_device();
                    let from = world.root.join("a.txt");
                    write_file(&from, b"content");
                    let root = if far { world.far() } else { &world.root };
                    let to = root.join("new/b.txt");
                    let only = std::slice::from_ref(&from);
                    let spec = ChildSpec {
                        state_dir: world.state.clone(),
                        job_id: JOB,
                        kind,
                        plan: with(
                            plan(&LocalFs, kind, only, &text(&to)).unwrap(),
                            ConflictPolicy::Overwrite,
                        ),
                        concurrency: 1,
                        backend: Backend::Local,
                        linger: false,
                    };
                    crash_at(&world, &spec, &point);
                    let whole = |path: &Path| std::fs::read(path).is_ok_and(|c| c == b"content");
                    assert!(whole(&from) || whole(&to), "{context}");
                    let report = world.scan(JOB).expect("it was interrupted");
                    let resumed = resume(&world, Backend::Local, &report).report;
                    if let Some(report) = &resumed {
                        assert!(report.errors.is_empty(), "{context}: {report:?}");
                    }
                    arrived(kind, &from, &to, b"content", &context);
                }
            }
        }
    }
}

/// A failed job that is run again still knows the name.
#[test]
fn a_new_name_is_kept_by_a_re_run() {
    use std::os::unix::fs::PermissionsExt;
    for kind in KINDS {
        let world = World::new();
        let from = world.root.join("a.txt");
        write_file(&from, b"content");
        let closed = world.root.join("closed");
        std::fs::create_dir(&closed).unwrap();
        let to = closed.join("new/b.txt");
        let only = std::slice::from_ref(&from);
        let first = plan(&LocalFs, kind, only, &text(&to)).unwrap();
        let mode = |mode| std::fs::set_permissions(&closed, PermissionsExt::from_mode(mode));
        mode(0o555).unwrap();
        let run = |job, plan| run_job(Arc::new(LocalFs), &world.state, job, kind, plan, 1);
        let report = run(JOB, first.clone());
        assert_eq!(report.errors.len(), 1, "{report:?}");
        mode(0o755).unwrap();
        let report = run(JOB + 1, plan_from_report(&first, &report));
        assert!(report.errors.is_empty(), "{report:?}");
        arrived(kind, &from, &to, b"content", "re-run");
    }
}
