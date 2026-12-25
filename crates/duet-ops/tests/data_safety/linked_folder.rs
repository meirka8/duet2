// SPDX-License-Identifier: MIT
//! Folders reached through a symbolic link. What counts is the drive the
//! folder is on, not the one the link is on: a move into it is a rename or a
//! copy accordingly, and trashing from it uses that drive's trash. An entry
//! that is itself a link is on the drive it is on, wherever it points.
//!
//! `world.root` and `world.far()` are on two devices.

use std::os::unix::fs::{MetadataExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_ops::{
    CancelToken, ConflictPolicy, DeleteMode, JobKind, JobReport, MountScan, Plan, PlanOptions,
    PlannerError, StepKind, list_trash_entries_with_mounts, plan_delete, plan_move,
    plan_trash_restore,
};
use duet_vfs::LocalFs;

use crate::drive_trash::{plan_trashing, turn_at_the_shared_trash};
use crate::harness::{
    Backend, ChildSpec, JOB, World, block_on, crash_at, resume, run_job, vp, write_file,
};

fn plan(sources: &[PathBuf], dest: &Path) -> Result<Plan, PlannerError> {
    let sources: Vec<_> = sources.iter().map(|p| vp(p)).collect();
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let cancel = CancelToken::new();
    block_on(plan_move(&LocalFs, &sources, &vp(dest), options, &cancel))
}

fn run(world: &World, kind: JobKind, plan: Plan) -> JobReport {
    run_job(Arc::new(LocalFs), &world.state, JOB, kind, plan, 4)
}

#[track_caller]
fn clean(report: &JobReport) {
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(report.skipped.is_empty(), "{report:?}");
}

/// A file, a folder and a symlink, in a folder of `world.root`.
fn sources(world: &World) -> [PathBuf; 3] {
    let from = world.root.join("from");
    write_file(&from.join("f"), b"the file");
    write_file(&from.join("d/g"), b"in the folder");
    symlink("f", from.join("s")).unwrap();
    ["f", "d", "s"].map(|name| from.join(name))
}

#[track_caller]
fn assert_all_in(dir: &Path) {
    assert_eq!(std::fs::read(dir.join("f")).unwrap(), b"the file");
    assert_eq!(std::fs::read(dir.join("d/g")).unwrap(), b"in the folder");
    assert_eq!(std::fs::read_link(dir.join("s")).unwrap(), Path::new("f"));
}

/// Where the folder is, and how it is reached.
struct Case {
    name: &'static str,
    folder: PathBuf,
    /// What the user gives as the destination.
    dest: PathBuf,
    renames: bool,
}

fn cases(world: &World) -> [Case; 6] {
    let (near, far) = (&world.root, world.far());
    for dir in [near.join("near/sub"), far.join("far/sub")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    symlink(far.join("far"), near.join("to-far")).unwrap();
    symlink("near", near.join("to-near")).unwrap();
    symlink(near.join("near"), far.join("to-near")).unwrap();
    symlink(near.join("to-far"), near.join("to-to-far")).unwrap();
    let case = |name, folder: PathBuf, dest: PathBuf, renames| Case {
        name,
        folder,
        dest,
        renames,
    };
    [
        case("another drive", far.join("far"), near.join("to-far"), false),
        case("same drive", near.join("near"), near.join("to-near"), true),
        case(
            "the link on another drive",
            near.join("near"),
            far.join("to-near"),
            true,
        ),
        case("two links", far.join("far"), near.join("to-to-far"), false),
        case(
            "a link in the middle",
            far.join("far/sub"),
            near.join("to-far/sub"),
            false,
        ),
        case(
            "a link in the middle, from another drive",
            near.join("near/sub"),
            far.join("to-near/sub"),
            true,
        ),
    ]
}

#[test]
fn a_move_goes_by_the_drive_the_folder_is_on() {
    for replaces in [false, true] {
        for n in 0..6 {
            let world = World::with_second_device();
            let items = sources(&world);
            let case = &cases(&world)[n];
            let context = format!("{}, replaces {replaces}", case.name);
            if replaces {
                write_file(&case.folder.join("f"), b"older");
            }
            let plan = plan(&items, &case.dest).unwrap();
            let renames = plan.steps.iter().any(|s| s.kind() == StepKind::Rename);
            let copies = plan.steps.iter().any(|s| s.kind() == StepKind::CopyFile);
            assert_eq!(
                (renames, copies),
                (case.renames, !case.renames),
                "{context}"
            );
            let report = run(&world, JobKind::Move, plan);
            assert!(report.errors.is_empty(), "{context}: {report:?}");
            assert_all_in(&case.folder);
            for item in &items {
                assert!(item.symlink_metadata().is_err(), "{context}: {item:?}");
            }
            assert!(case.dest.exists(), "{context}: the link is still there");
        }
    }
}

/// Neither a folder nor anything else: told before anything starts, or by
/// each item. No source is lost.
#[test]
fn a_link_that_leads_to_no_folder_keeps_the_sources() {
    let world = World::with_second_device();
    let items = sources(&world);
    let (near, far) = (&world.root, world.far());
    write_file(&far.join("file"), b"a file");
    symlink(far.join("nothing"), near.join("dangling")).unwrap();
    symlink("loop", near.join("loop")).unwrap();
    symlink(far.join("file"), near.join("to-file")).unwrap();
    let before = world.capture();
    for dest in ["dangling", "loop", "to-file", "dangling/sub"] {
        if let Ok(plan) = plan(&items, &near.join(dest)) {
            assert_eq!(dest, "to-file", "{plan:?}");
            let report = run(&world, JobKind::Move, plan);
            assert!(!report.errors.is_empty(), "{report:?}");
        }
        assert_eq!(world.capture(), before, "{dest}");
    }
}

/// The folder and itself, or one below it, through a link.
#[test]
fn a_folder_is_not_moved_into_itself_through_a_link() {
    for on_far in [false, true] {
        let world = World::with_second_device();
        let from = sources(&world)[1].parent().unwrap().to_path_buf();
        let links = if on_far { world.far() } else { &world.root };
        symlink(&from, links.join("same")).unwrap();
        symlink(from.join("d"), links.join("inside")).unwrap();
        let before = world.capture();
        let onto_itself = plan(&[from.join("f")], &links.join("same"));
        assert!(
            matches!(onto_itself, Err(PlannerError::SameFile { .. })),
            "{onto_itself:?}"
        );
        if let Ok(plan) = plan(&[from.join("d")], &links.join("inside")) {
            let report = run(&world, JobKind::Move, plan);
            assert!(!report.errors.is_empty(), "{report:?}");
        }
        assert_eq!(world.capture(), before, "links on the far drive: {on_far}");
    }
}

/// Another folder is behind the link when the job runs: nothing is written
/// into it, and no source is removed.
#[test]
fn a_link_that_leads_elsewhere_by_then_is_noticed() {
    for in_the_middle in [false, true] {
        for (planned_far, now_far) in [(true, true), (true, false), (false, true), (false, false)] {
            let context = format!("{in_the_middle} {planned_far} {now_far}");
            let world = World::with_second_device();
            let items = sources(&world);
            let on = |far: bool| if far { world.far() } else { &world.root };
            let planned = on(planned_far).join("planned");
            let other = on(now_far).join("other");
            for dir in [&planned, &other] {
                std::fs::create_dir_all(dir.join("sub")).unwrap();
            }
            let link = world.root.join("link");
            symlink(&planned, &link).unwrap();
            let dest = if in_the_middle {
                link.join("sub")
            } else {
                link.clone()
            };
            let plan = plan(&items, &dest).unwrap();
            std::fs::remove_file(&link).unwrap();
            symlink(&other, &link).unwrap();
            let before = world.capture();
            let report = run(&world, JobKind::Move, plan);
            assert!(!report.errors.is_empty(), "{context}: {report:?}");
            assert_eq!(world.capture(), before, "{context}: {report:?}");
        }
    }
}

/// Killed after the copies and before the first removal, and once in between.
#[test]
fn a_killed_move_through_a_link_is_finished_by_a_resume() {
    let world = World::with_second_device();
    let probe = plan(&sources(&world), &cases(&world)[0].dest).unwrap();
    let first = |kind| probe.steps.iter().position(|s| s.kind() == kind).unwrap();
    for failpoint in [
        format!("copy.before_publish@{}", first(StepKind::CopyFile)),
        format!("step.after_effect@{}", first(StepKind::CopyFile)),
        format!("step.before_effect@{}", first(StepKind::Remove)),
        format!("step.after_effect@{}", first(StepKind::Remove)),
    ] {
        let world = World::with_second_device();
        let items = sources(&world);
        let case = &cases(&world)[0];
        let spec = ChildSpec {
            plan: plan(&items, &case.dest).unwrap(),
            kind: JobKind::Move,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 1,
            backend: Backend::Local,
            linger: false,
        };
        crash_at(&world, &spec, &failpoint);
        for item in ["f", "d/g"] {
            let there = items[0].with_file_name(item).exists();
            assert!(
                there || case.folder.join(item).exists(),
                "{failpoint}: {item}"
            );
        }
        let interrupted = world.scan(JOB).expect("an interrupted job");
        resume(&world, Backend::Local, &interrupted);
        assert_all_in(&case.folder);
        assert!(!items[0].exists() && !items[1].exists(), "{failpoint}");
    }
}

/// The top folder of the drive `path` is on.
fn top_of(path: &Path) -> PathBuf {
    let dev = |p: &Path| p.metadata().unwrap().dev();
    let same = path.ancestors().take_while(|p| dev(p) == dev(path));
    same.last().unwrap().to_path_buf()
}

/// Trashes `target`, which is really at `really`, into the trash of `drive`
/// (`None`: the home trash), finds it there and puts it back.
fn trash_and_restore(world: &World, target: &Path, really: &Path, drive: Option<&Path>) {
    let (plan, entry) = plan_trashing(target, &world.state);
    let trash = entry.content_path.parent().unwrap().parent().unwrap();
    match drive {
        None => assert_eq!(trash, world.state.join("Trash"), "{target:?}"),
        Some(top) => assert!(
            trash.parent() == Some(top) || trash.parent() == Some(&top.join(".Trash")),
            "{target:?}: {trash:?}"
        ),
    }
    clean(&run(world, JobKind::Delete { permanent: false }, plan));
    assert!(target.symlink_metadata().is_err());
    let mounts = MountScan::Explicit(drive.map(Path::to_path_buf).into_iter().collect());
    let listed = list_trash_entries_with_mounts(&world.state, &mounts).unwrap();
    let entry = listed
        .iter()
        .find(|e| e.content_path == entry.content_path)
        .unwrap_or_else(|| panic!("{target:?} is not listed"));
    let at = if drive.is_some() { really } else { target };
    assert_eq!(entry.original_path, at);
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let entries = std::slice::from_ref(entry);
    let plan = block_on(plan_trash_restore(&LocalFs, entries, options, &cancel));
    clean(&run(world, JobKind::RestoreFromTrash, plan.unwrap()));
    assert!(target.symlink_metadata().is_ok());
    if drive.is_some() {
        // Only if nothing else is in it.
        for dir in [trash.join("files"), trash.join("info"), trash.into()] {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

#[test]
fn a_link_goes_to_the_trash_of_the_drive_it_is_on() {
    let _turn = turn_at_the_shared_trash();
    let world = World::with_second_device();
    let (near, far) = (&world.root, world.far());
    write_file(&far.join("folder/f"), b"far");
    write_file(&near.join("folder/f"), b"near");
    for (link, to) in [
        ("folder-link", far.join("folder")),
        ("file-link", far.join("folder/f")),
        ("dangling", far.join("nothing")),
    ] {
        let link = near.join(link);
        symlink(&to, &link).unwrap();
        trash_and_restore(&world, &link, &link, None);
        assert_eq!(std::fs::read_link(&link).unwrap(), to);
    }
    let link = far.join("link");
    symlink(near.join("folder"), &link).unwrap();
    trash_and_restore(&world, &link, &link, Some(&top_of(far)));
    assert_eq!(std::fs::read(near.join("folder/f")).unwrap(), b"near");
    assert_eq!(std::fs::read(far.join("folder/f")).unwrap(), b"far");
}

#[test]
fn what_is_in_a_linked_folder_goes_to_that_drives_trash() {
    let _turn = turn_at_the_shared_trash();
    let world = World::with_second_device();
    let (near, far) = (&world.root, world.far());
    write_file(&far.join("folder/sub/f"), b"far");
    write_file(&near.join("folder/sub/f"), b"near");
    symlink(far.join("folder"), near.join("link")).unwrap();
    symlink(near.join("folder"), far.join("link")).unwrap();
    let really = far.join("folder/sub/f");
    trash_and_restore(
        &world,
        &near.join("link/sub/f"),
        &really,
        Some(&top_of(far)),
    );
    assert_eq!(std::fs::read(really).unwrap(), b"far");
    let there = far.join("link/sub/f");
    trash_and_restore(&world, &there, &near.join("folder/sub/f"), None);
    assert_eq!(std::fs::read(there).unwrap(), b"near");
}

/// The path the user typed is always UTF-8, where it leads need not be.
#[test]
fn what_could_not_be_restored_to_its_folder_is_not_trashed() {
    use std::os::unix::ffi::OsStrExt;

    let _turn = turn_at_the_shared_trash();
    let world = World::with_second_device();
    let folder = world.far().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    write_file(&folder.join("f"), b"far");
    symlink(&folder, world.root.join("link")).unwrap();
    let target = vp(&world.root.join("link/f"));
    let data_home = vp(&world.state);
    let mode = DeleteMode::Trash { data_home };
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let plan = block_on(plan_delete(&LocalFs, &[target], mode, options, &cancel));
    let error = format!("{:?}", plan.unwrap_err());
    assert!(error.contains("not valid UTF-8"), "{error}");
    assert_eq!(std::fs::read(folder.join("f")).unwrap(), b"far");
}
