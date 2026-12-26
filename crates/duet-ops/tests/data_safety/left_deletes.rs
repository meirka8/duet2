// SPDX-License-Identifier: MIT
//! A delete that was interrupted deletes nothing more: what has got the names by then
//! may be new (`docs/crash-safety.md`, "Remove").

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_ops::{
    CancelToken, DeleteMode, JobKind, NotAgain, Plan, PlanOptions, RecoveryReport, TrashEntry,
    plan_delete, plan_from_report, plan_trash_purge, run_again,
};
use duet_vfs::LocalFs;

use crate::drive_trash::{assert_waits_for_the_drive, interrupted, named_only};
use crate::harness::{
    Backend, JOB, World, assert_nothing_left_to_recover, block_on, crash_at, panic_at, resume,
    run_job, vp, write_file,
};
use crate::model::real;
use crate::scenarios::Scenario;

const PERMANENT: JobKind = JobKind::Delete { permanent: true };

fn delete(targets: &[PathBuf]) -> Plan {
    let targets: Vec<_> = targets.iter().map(|at| vp(at)).collect();
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let mode = DeleteMode::Permanent;
    block_on(plan_delete(&LocalFs, &targets, mode, options, &cancel)).unwrap()
}

fn purge(entries: &[TrashEntry]) -> Plan {
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    block_on(plan_trash_purge(&LocalFs, entries, options, &cancel)).unwrap()
}

/// The entry `name` of the trash in `trash`, which is made.
fn entry(trash: &Path, name: &str, is_folder: bool) -> TrashEntry {
    let content_path = trash.join("files").join(name);
    let info_path = trash.join("info").join(format!("{name}.trashinfo"));
    match is_folder {
        true => write_file(&content_path.join("in it"), b"old"),
        false => write_file(&content_path, b"old"),
    }
    write_file(
        &info_path,
        format!("[Trash Info]\nPath=/{name}\n").as_bytes(),
    );
    TrashEntry {
        content_path,
        info_path,
        original_path: Path::new("/").join(name),
        deleted_at: std::time::SystemTime::now(),
    }
}

/// Something else is saved under each name that is free or taken.
fn everything_anew(folders: &[PathBuf]) {
    for folder in folders {
        let _ = std::fs::remove_dir_all(folder);
        write_file(&folder.join("new"), b"new");
    }
}

/// Found by the review: at the next start, or by "Re-run failed" after a mistake in
/// Duet, the rest of the job took folders made since under the old names.
#[test]
fn data_safety_an_interrupted_delete_takes_nothing_new() {
    const COUNT: usize = 200;
    let points = [
        "journal.intent.before_write@0",
        "step.before_effect@0",
        "vfs.remove_recursive.unlinked#1",
        "step.after_effect@57",
        "step.before_effect@100",
        "vfs.remove_recursive.unlinked#301",
        "step.after_effect@199",
    ];
    for (nth, point) in points.into_iter().enumerate() {
        for (panics, is_old) in [(false, false), (false, true), (true, false), (true, true)] {
            if panics && !point.starts_with("step") {
                continue;
            }
            let what = format!("{point}, panics {panics}, old journal {is_old}");
            let world = World::new();
            let folders: Vec<PathBuf> = (0..COUNT)
                .map(|i| world.root.join(format!("src/{i:03}")))
                .collect();
            for folder in &folders {
                write_file(&folder.join("a"), b"old");
                write_file(&folder.join("b/c"), b"old");
            }
            let mut plan = delete(&folders);
            if is_old {
                plan.roots.clear();
            }
            let mut spec = Scenario::planned(PERMANENT, plan.clone()).spec(&world, Backend::Local);
            spec.concurrency = 1;
            let report = if panics {
                Some(panic_at(&world, &spec, point))
            } else {
                crash_at(&world, &spec, point);
                None
            };
            everything_anew(&folders);
            let before = world.capture();
            let named = match report {
                None => {
                    let left = world.scan(JOB).unwrap();
                    let resumed = resume(&world, Backend::Local, &left);
                    let begun = left.incomplete_steps.clone();
                    let named = resumed.report.unwrap();
                    assert!(named.errors.is_empty(), "{what}: {named:?}");
                    for skip in &named.skipped {
                        let index = folders.iter().position(|f| *f == real(&skip.path)).unwrap();
                        let begins = match begun.contains(&(index as u32)) {
                            true => "Perhaps partly deleted",
                            false => "Still there",
                        };
                        assert!(skip.reason.starts_with(begins), "{what}: {skip:?}");
                    }
                    named
                }
                Some(report) => {
                    let (_, second) =
                        crate::panics::re_run(&world, PERMANENT, &plan, &report).unwrap();
                    assert!(second.errors.is_empty(), "{what}: {second:?}");
                    crate::panics::is_closed(&world, JOB);
                    second
                }
            };
            assert_eq!(world.capture(), before, "{what}");
            // All that wasn't on record as done, each once.
            let paths: BTreeSet<_> = named.skipped.iter().map(|s| real(&s.path)).collect();
            assert_eq!(paths.len(), named.skipped.len(), "{what}");
            let done = match nth {
                0..=2 => 0,
                3 => 57,
                // (Three each.)
                4 | 5 => 100,
                _ => 199,
            };
            assert_eq!(paths.len(), COUNT - done, "{what}");
            assert_nothing_left_to_recover(&world);
        }
    }
}

/// The job that only names what is left is itself cut short, or run again.
#[test]
fn data_safety_what_an_interrupted_delete_left_is_never_run_again() {
    let world = World::new();
    let folders: Vec<PathBuf> = ["a", "b"].map(|n| world.root.join(n)).into();
    everything_anew(&folders);
    let report = interrupted(PERMANENT, delete(&folders));
    let resumed = |report: &RecoveryReport| {
        let state = crate::harness::no_journals();
        block_on(duet_ops::prepare_resume(&LocalFs, report, state)).unwrap()
    };
    let first = resumed(&report).plan;
    assert_eq!(first.steps.len(), 2);
    let mut again = interrupted(PERMANENT, first.clone());
    assert_eq!(resumed(&again).plan, first);
    again.unsuccessful_steps = vec![0, 1];
    (again.incomplete_steps, again.not_started_steps) = (Vec::new(), Vec::new());
    assert_eq!(resumed(&again).plan, first);

    let before = world.capture();
    let report = run_job(
        Arc::new(LocalFs),
        &world.state,
        1_000,
        PERMANENT,
        first.clone(),
        1,
    );
    assert_eq!(report.skipped.len(), 2, "{report:?}");
    assert!(plan_from_report(&first, &report).steps.is_empty());
    let nothing = block_on(run_again(&LocalFs, &first, &report, &world.state));
    assert!(matches!(nothing, Err(NotAgain::Nothing)), "{nothing:?}");
    assert_eq!(world.capture(), before);
}

/// The same for the trash: an entry of the same name can be another one, and
/// its `.trashinfo` with it. What the job removed takes its own along.
#[test]
fn data_safety_an_interrupted_emptying_of_the_trash_takes_nothing_new() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Since {
        Nothing,
        /// Something of the same name was put in the trash.
        TrashedAgain,
        /// It is just being put there: its `.trashinfo` comes first.
        BeingTrashed,
    }
    // Steps: 0 and 1 are of the first entry, 2 and 3 of the second.
    for (point, gone) in [
        ("step.before_effect@0", 0),
        ("step.after_effect@0", 1),
        ("step.before_effect@1", 1),
        ("step.after_effect@1", 1),
        ("step.before_effect@2", 1),
        ("step.after_effect@2", 2),
    ] {
        for since in [Since::Nothing, Since::TrashedAgain, Since::BeingTrashed] {
            for is_old in [false, true] {
                let what = format!("{point}, {since:?}, old journal {is_old}");
                let world = World::new();
                let trash = world.root.join("Trash");
                let names = [("folder", true), ("file", false)];
                let entries = names.map(|(name, is_folder)| entry(&trash, name, is_folder));
                let mut plan = purge(&entries);
                assert_eq!(plan.steps.len(), 4);
                if is_old {
                    plan.roots.clear();
                }
                let mut spec =
                    Scenario::planned(JobKind::PurgeTrash, plan).spec(&world, Backend::Local);
                spec.concurrency = 1;
                crash_at(&world, &spec, point);
                for e in &entries[..gone] {
                    assert!(!e.content_path.exists(), "{what}");
                    if since != Since::Nothing {
                        let _ = std::fs::remove_file(&e.info_path);
                        write_file(&e.info_path, b"[Trash Info]\nPath=/new\n");
                    }
                    if since == Since::TrashedAgain {
                        write_file(&e.content_path, b"new");
                    }
                }
                let before = world.capture();
                let left = world.scan(JOB).unwrap();
                let report = resume(&world, Backend::Local, &left).report;
                let after = world.capture();
                assert_eq!(after, before, "{what}");
                let notes = entries[..gone].iter().filter(|e| e.info_path.exists());
                let notes = notes.count();
                let named = report.map(|r| r.skipped).unwrap_or_default();
                let of = |start: &str| named.iter().filter(|s| s.reason.starts_with(start)).count();
                assert_eq!(
                    of("Still in the trash") + of("Perhaps partly") + of("What the trash noted"),
                    named.len(),
                    "{what}: {named:?}"
                );
                assert!(named.len() <= 2 - gone + notes, "{what}: {named:?}");
                assert!(named.len() >= 2 - gone, "{what}: {named:?}");
                for skip in &named {
                    assert!(real(&skip.path).exists(), "{what}: {skip:?}");
                }
                assert_nothing_left_to_recover(&world);
            }
        }
    }
}

/// Neither is an unplugged drive a deleted file, nor does it keep the job open.
#[test]
fn an_interrupted_delete_says_what_it_cannot_tell() {
    let world = World::new();
    let folder = world.root.join("drive");
    write_file(&folder.join("f"), b"");
    let plan = delete(&[folder.join("f")]);
    let mut old = plan.clone();
    old.roots.clear();
    let away = world.root.join("away");
    std::fs::rename(&folder, &away).unwrap();
    for plan in [&plan, &old] {
        let named = named_only(&interrupted(PERMANENT, plan.clone()));
        let [(path, reason)] = &named[..] else {
            panic!("{named:?}");
        };
        assert_eq!(*path, folder.join("f"));
        assert!(reason.starts_with("Duet can't tell whether this is still there (its folder"));
    }
    // It was the user who deleted it.
    std::fs::rename(&away, &folder).unwrap();
    std::fs::remove_file(folder.join("f")).unwrap();
    for plan in [plan, old] {
        assert!(named_only(&interrupted(PERMANENT, plan)).is_empty());
    }
}

/// The folder a desktop mounted the stick on goes with the stick.
#[test]
fn an_interrupted_delete_waits_for_a_stick_that_is_unplugged() {
    crate::enospc::in_namespace("an_interrupted_delete_waits_for_a_stick_that_is_unplugged");
}

/// In a namespace of its own: `/mnt` is this test's there.
pub fn unplugged(small: &Path) {
    let run = |command: &str, args: &[&Path]| {
        let done = std::process::Command::new(command).args(args).status();
        assert!(done.unwrap().success(), "{command} {args:?}");
    };
    let bind = |from: &Path, to: &Path| {
        std::fs::create_dir_all(to).unwrap();
        run("mount", &[Path::new("--bind"), from, to]);
    };
    let world = World::new();
    let mnt = Path::new("/mnt");
    let mine = world.root.join("mnt");
    std::fs::create_dir_all(&mine).unwrap();
    bind(&mine, mnt);
    // `small` is the drive, a mount of its own that stays.
    let by_link = world.root.join("link");
    let stick = mnt.join("STICK");
    std::os::unix::fs::symlink(stick.join("photos"), &by_link).unwrap();
    let elsewhere = world.root.join("disk/x");
    let (top, deep) = (stick.join("a"), stick.join("photos/b"));
    let linked = by_link.join("b");
    for at in [small.join("a"), small.join("photos/b"), elsewhere.clone()] {
        write_file(&at, b"old");
    }
    let plug = || bind(small, &stick);
    let pull = |leaves_a_folder: bool| {
        run("umount", &[&stick]);
        if !leaves_a_folder {
            std::fs::remove_dir(&stick).unwrap();
        }
    };
    // Another drive, with nothing of it.
    let other = world.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let tmpfs = ["-t", "tmpfs", "tmpfs"].map(Path::new);
    run("mount", &[&tmpfs[..], &[&other]].concat());

    plug();
    for (name, targets, on_stick) in [
        ("its top folder", vec![top.clone()], 1),
        ("a folder on it", vec![deep.clone()], 1),
        ("through a link", vec![linked.clone()], 1),
        ("and the disk", vec![deep.clone(), elsewhere.clone()], 1),
        ("the disk", vec![elsewhere.clone()], 0),
    ] {
        let report = interrupted(PERMANENT, delete(&targets));
        // As it is read from the journal.
        let text = serde_json::to_string(&report.plan).unwrap();
        let mut report = RecoveryReport {
            plan: serde_json::from_str(&text).unwrap(),
            ..report
        };
        for is_old in [false, true] {
            let what = format!("{name}, old journal {is_old}");
            if is_old {
                let mut roots = report.plan.roots.iter_mut();
                assert!(roots.all(|root| root.mount.take().is_some()), "{what}");
            }
            let is_told = |count: usize| {
                let named = named_only(&report);
                assert_eq!(named.len(), count, "{what}: {named:?}");
                let there = |n: &&(PathBuf, String)| n.1.starts_with("Still there");
                assert_eq!(named.iter().filter(there).count(), count, "{what}");
            };
            is_told(targets.len());
            for leaves_a_folder in [false, true] {
                pull(leaves_a_folder);
                // (An older Duet knew nothing of where the link leads.)
                let is_known = !(is_old && name == "through a link");
                match on_stick {
                    0 => is_told(targets.len()),
                    _ if is_known => {
                        assert_waits_for_the_drive(&report);
                        // But the user can always give it up.
                        let discarded = block_on(duet_ops::discard_orphaned_partials(
                            &LocalFs,
                            &report,
                            crate::harness::no_journals(),
                        ));
                        assert!(discarded.is_ok(), "{what}: {discarded:?}");
                    }
                    _ => {}
                }
                if on_stick > 0 && !is_old {
                    bind(&other, &stick);
                    assert_waits_for_the_drive(&report);
                    run("umount", &[&stick]);
                }
                plug();
                is_told(targets.len());
            }
        }
    }

    // With the stick there, it is the user who deleted the folder.
    for is_old in [false, true] {
        let mut report = interrupted(PERMANENT, delete(std::slice::from_ref(&deep)));
        if is_old {
            report.plan.roots[0].mount = None;
        }
        std::fs::remove_dir_all(small.join("photos")).unwrap();
        let named = named_only(&report);
        assert_eq!(named.len(), 1, "{named:?}");
        assert!(named[0].1.starts_with("Duet can't tell"), "{named:?}");
        write_file(&small.join("photos/b"), b"old");
    }
    for at in [&stick, &other, &mnt.to_path_buf()] {
        run("umount", &[at]);
    }
}

/// Another folder is in its place: the one a drive was mounted on, say. The journal
/// stays, or nobody could say what was left once the drive is back.
#[test]
fn an_interrupted_delete_waits_for_its_drive() {
    let world = World::new();
    let [drive, disk] = ["drive", "disk"].map(|name| world.root.join(name));
    let (there, here) = (drive.join("f"), disk.join("f"));
    [&there, &here].iter().for_each(|at| write_file(at, b""));
    let report = interrupted(PERMANENT, delete(std::slice::from_ref(&there)));
    let both = interrupted(PERMANENT, delete(&[there.clone(), here.clone()]));
    let away = world.root.join("away");
    std::fs::rename(&drive, &away).unwrap();
    std::fs::create_dir(&drive).unwrap();
    assert_waits_for_the_drive(&report);
    // Of one something can be said, and no drive is missing.
    let named = named_only(&both);
    let of = |at: &PathBuf| &named.iter().find(|(path, _)| path == at).unwrap().1;
    assert_eq!(named.len(), 2, "{named:?}");
    assert!(of(&there).starts_with("Duet can't tell"), "{named:?}");
    assert!(of(&here).starts_with("Still there"), "{named:?}");

    std::fs::remove_dir(&drive).unwrap();
    std::fs::rename(&away, &drive).unwrap();
    let named = named_only(&report);
    assert_eq!(named.len(), 1, "{named:?}");
    assert!(named[0].1.starts_with("Still there"), "{named:?}");
    assert!(there.exists() && here.exists());
}

/// Found by the audit: also if the user had cancelled the job when it panicked, on
/// record or not, its re-run took a new file at a name it had deleted.
#[test]
fn data_safety_a_re_run_of_a_delete_takes_nothing_new_cancelled_or_not() {
    for point in ["step.before_effect@1", "step.after_effect@1"] {
        for cancelled in [None, Some(false), Some(true)] {
            let what = format!("{point}, cancelled {cancelled:?}");
            let world = World::new();
            let files: Vec<PathBuf> = (0..4).map(|i| world.root.join(format!("{i}"))).collect();
            files.iter().for_each(|at| write_file(at, b"old"));
            let plan = delete(&files);
            let mut spec = Scenario::planned(PERMANENT, plan.clone()).spec(&world, Backend::Local);
            spec.concurrency = 1;
            let mut report = panic_at(&world, &spec, point);
            if let Some(is_on_record) = cancelled {
                report = crate::panics::then_cancelled(&world, report, is_on_record);
            }
            for at in &files[..2] {
                let _ = std::fs::remove_file(at);
                write_file(at, b"new");
            }
            let before = world.capture();
            let (_, second) = crate::panics::re_run(&world, PERMANENT, &plan, &report).unwrap();
            assert_eq!(world.capture(), before, "{what}");
            assert!(second.errors.is_empty(), "{what}: {second:?}");
            // What the user cancelled is not news.
            let named = if cancelled.is_some() { 1 } else { 3 };
            assert_eq!(second.skipped.len(), named, "{what}: {second:?}");
            crate::panics::is_closed(&world, JOB);
        }
    }
}

/// Found by the review: "everything it still had to do turned out to be done" was said
/// of a delete the user had cancelled, with most of it left.
#[test]
fn a_re_run_of_a_cancelled_delete_does_not_say_that_all_is_done() {
    let world = World::new();
    let files: Vec<PathBuf> = (0..8).map(|i| world.root.join(format!("{i}"))).collect();
    files.iter().for_each(|at| write_file(at, b"old"));
    let plan = delete(&files);
    let mut spec = Scenario::planned(PERMANENT, plan.clone()).spec(&world, Backend::Local);
    spec.concurrency = 1;
    let report = panic_at(&world, &spec, "step.after_effect@3");
    // Nor is it promised that it goes on.
    let said = &report.errors[0].message;
    assert!(
        said.contains("lists what is left and deletes nothing more"),
        "{said}"
    );
    let report = crate::panics::then_cancelled(&world, report, false);
    let before = world.capture();
    let again = crate::panics::re_run(&world, PERMANENT, &plan, &report);
    assert!(matches!(again, Err(NotAgain::Cancelled)), "{again:?}");
    assert_eq!(world.capture(), before);
    assert!(files[7].exists());
    crate::panics::is_closed(&world, JOB);
}
