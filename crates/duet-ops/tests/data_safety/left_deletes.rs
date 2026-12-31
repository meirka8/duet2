// SPDX-License-Identifier: MIT
//! A delete that was interrupted deletes nothing more: what has got the names by then
//! may be new (`docs/crash-safety.md`, "Remove").

use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_ops::{
    CancelToken, DeleteMode, JobId, JobKind, Journal, JournalReader, JournalRecord, NotAgain, Plan,
    PlanOptions, RecoveryReport, Step, TrashEntry, plan_delete, plan_from_report, plan_trash_purge,
    run_again,
};
use duet_vfs::{FileSystem as _, LocalFs};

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

fn mount(args: &[&Path], at: &Path) {
    std::fs::create_dir_all(at).unwrap();
    let mut command = std::process::Command::new("mount");
    let done = command.args(args).arg(at).status().unwrap();
    assert!(done.success(), "{args:?} {at:?}");
}

fn bind(from: &Path, to: &Path) {
    mount(&[Path::new("--bind"), from], to);
}

fn mount_memory(at: &Path) {
    mount(&["-t", "tmpfs", "tmpfs"].map(Path::new), at);
}

fn unmount(at: &Path) {
    let done = std::process::Command::new("umount").arg(at).status();
    assert!(done.unwrap().success(), "{at:?}");
}

/// A folder on a disk: what is only in memory is never waited for.
fn on_a_disk() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    assert!(
        !block_on(LocalFs.is_in_memory(&vp(dir.path()))),
        "this test needs a target folder on a disk"
    );
    dir
}

/// A delete of `kind`, interrupted with its first step.
fn left_by(kind: JobKind, targets: &[PathBuf], data: &Path) -> RecoveryReport {
    let targets: Vec<_> = targets.iter().map(|at| vp(at)).collect();
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let mode = match kind {
        PERMANENT => DeleteMode::Permanent,
        _ => DeleteMode::Trash {
            data_home: vp(data),
        },
    };
    let plan = block_on(plan_delete(&LocalFs, &targets, mode, options, &cancel)).unwrap();
    // As it is read from the journal.
    let text = serde_json::to_string(&plan).unwrap();
    interrupted(kind, serde_json::from_str(&text).unwrap())
}

/// The same, of a job that began at `at` (in seconds).
fn begun_at(report: &RecoveryReport, at: i64) -> RecoveryReport {
    let state = tempfile::tempdir().unwrap();
    let mut journal = Journal::create(JobId(JOB), state.path()).unwrap();
    let started = JournalRecord::JobStarted {
        job_id: JobId(JOB),
        started_at: duet_types::Timestamp { secs: at, nanos: 0 },
        plan: report.plan.clone(),
        kind: report.kind,
    };
    journal.append(&started).unwrap();
    let begun = JournalRecord::Intent {
        step_index: 0,
        step: report.plan.steps[0].clone(),
        partial_name: None,
    };
    journal.append(&begun).unwrap();
    drop(journal);
    let mut left = JournalReader::scan(state.path()).unwrap();
    assert_eq!(left.len(), 1);
    left.remove(0)
}

const TO_TRASH: JobKind = JobKind::Delete { permanent: false };

/// In a namespace of its own: `/mnt` is this test's there.
pub fn unplugged(_: &Path) {
    let world = World::new();
    let disk = on_a_disk();
    let mnt = Path::new("/mnt");
    let mine = world.root.join("mnt");
    std::fs::create_dir_all(&mine).unwrap();
    bind(&mine, mnt);
    let drive = disk.path().join("drive");
    let by_link = world.root.join("link");
    let stick = mnt.join("STICK");
    std::os::unix::fs::symlink(stick.join("photos"), &by_link).unwrap();
    let elsewhere = world.root.join("disk/x");
    let (top, deep) = (stick.join("a"), stick.join("photos/b"));
    let linked = by_link.join("b");
    for at in [drive.join("a"), drive.join("photos/b"), elsewhere.clone()] {
        write_file(&at, b"old");
    }
    let plug = || bind(&drive, &stick);
    let pull = |leaves_a_folder: bool| {
        unmount(&stick);
        if !leaves_a_folder {
            std::fs::remove_dir(&stick).unwrap();
        }
    };
    // Another drive, with nothing of it.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let other = disk.path().join("other");
    std::fs::create_dir_all(&other).unwrap();

    plug();
    for (kind, name, targets, on_stick) in [
        (PERMANENT, "its top folder", vec![top.clone()], 1),
        (PERMANENT, "a folder on it", vec![deep.clone()], 1),
        (PERMANENT, "through a link", vec![linked.clone()], 1),
        (
            PERMANENT,
            "and more",
            vec![deep.clone(), elsewhere.clone()],
            1,
        ),
        (PERMANENT, "elsewhere", vec![elsewhere.clone()], 0),
        (TO_TRASH, "a folder on it", vec![deep.clone()], 1),
        (
            TO_TRASH,
            "and more",
            vec![deep.clone(), elsewhere.clone()],
            1,
        ),
        (TO_TRASH, "elsewhere", vec![elsewhere.clone()], 0),
    ] {
        let mut report = left_by(kind, &targets, &world.root.join("data"));
        for is_old in [false, true] {
            let what = format!("{kind:?}, {name}, old journal {is_old}");
            if is_old {
                let mut roots = report.plan.roots.iter_mut();
                assert!(roots.all(|root| root.mount.take().is_some()), "{what}");
            }
            let goes_on = |report: &RecoveryReport| {
                let resumed = prepare(report).unwrap_or_else(|e| panic!("{what}: {e:?}"));
                assert!(!resumed.plan.steps.is_empty(), "{what}");
                if kind == PERMANENT {
                    let named = named_only(report);
                    let there = |n: &&(PathBuf, String)| n.1.starts_with("Still there");
                    assert_eq!(named.iter().filter(there).count(), targets.len(), "{what}");
                }
            };
            goes_on(&report);
            for leaves_a_folder in [false, true] {
                pull(leaves_a_folder);
                // (An older Duet knew nothing of where the link leads.)
                let is_known = !(is_old && name == "through a link");
                match on_stick {
                    0 => goes_on(&report),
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
                    // Also if it was formatted only then, after a restart.
                    let restarted = with_mounts(&report, |mount| {
                        mount["boot"] = "another".into();
                    });
                    assert_waits_for_the_drive(&begun_at(&restarted, 1_000_000_000));
                    unmount(&stick);
                }
                plug();
                goes_on(&report);
            }
        }
    }

    // The next stick has the device number of the one before, and its first folders
    // the same inode numbers.
    for (kind, target) in [
        (PERMANENT, &top),
        (PERMANENT, &deep),
        (TO_TRASH, &deep),
        (JobKind::PurgeTrash, &deep),
    ] {
        let what = format!("{kind:?} {target:?}");
        let its = std::slice::from_ref(target);
        let mut report = match kind {
            JobKind::PurgeTrash => {
                let trash = entry(&stick.join(".Trash-0"), "x", false);
                interrupted(kind, purge(&[trash]))
            }
            _ => left_by(kind, its, &world.root.join("data")),
        };
        assert!(prepare(&report).is_ok(), "{what}");
        unmount(&stick);
        for name in [
            "a",
            "photos/b",
            ".Trash-0/files/x",
            ".Trash-0/info/x.trashinfo",
        ] {
            write_file(&other.join(name), b"another's");
        }
        bind(&other, &stick);
        let recorded: Vec<_> = report.plan.roots.iter().map(|r| r.identity).collect();
        for root in &mut report.plan.roots {
            let now = real(&root.path).metadata().unwrap();
            root.identity = Some((now.dev(), now.ino()));
        }
        let before = crate::model::Tree::capture(std::slice::from_ref(&other));
        assert_waits_for_the_drive(&report);
        assert_eq!(
            crate::model::Tree::capture(std::slice::from_ref(&other)),
            before,
            "{what}"
        );
        unmount(&stick);
        plug();
        for (root, was) in report.plan.roots.iter_mut().zip(recorded) {
            root.identity = was;
        }
        assert!(prepare(&report).is_ok(), "{what}, back");
    }

    // A job of an older Duet, which did not note the drive.
    let data = world.root.join("data");
    let older = |kind, at: &PathBuf, has_birth: bool| {
        let mut report = left_by(kind, std::slice::from_ref(at), &data);
        for root in &mut report.plan.roots {
            root.mount = None;
            root.born = root.born.filter(|_| has_birth);
        }
        report
    };
    for target in [&top, &deep, &linked] {
        // Its own folder, by the time that was made.
        assert!(prepare(&older(TO_TRASH, target, true)).is_ok());
        let unknown = older(TO_TRASH, target, false);
        let is_unknown = |report: &RecoveryReport| {
            let resumed = prepare(report);
            let is_so = matches!(
                resumed,
                Err(duet_ops::ResumeError::UnknownDrive {
                    of_an_older_duet: true,
                    ..
                })
            );
            assert!(is_so, "{target:?}: {resumed:?}");
        };
        is_unknown(&unknown);
        // (A list takes nothing.)
        assert_eq!(named_only(&older(PERMANENT, target, false)).len(), 1);
        let discard =
            duet_ops::discard_orphaned_partials(&LocalFs, &unknown, crate::harness::no_journals());
        assert!(block_on(discard).is_ok());

        let mut report = older(TO_TRASH, target, true);
        unmount(&stick);
        bind(&other, &stick);
        for root in &mut report.plan.roots {
            let now = real(&root.path).metadata().unwrap();
            root.identity = Some((now.dev(), now.ino()));
        }
        let before = crate::model::Tree::capture(std::slice::from_ref(&other));
        assert_waits_for_the_drive(&report);
        let after = crate::model::Tree::capture(std::slice::from_ref(&other));
        assert_eq!(after, before);
        unmount(&stick);
        plug();
    }
    assert!(prepare(&older(TO_TRASH, &elsewhere, false)).is_ok());
    // Nor at a place where nobody expects one, if its folder was made at another time.
    let place = world.root.join("place");
    bind(&drive, &place);
    let mut report = older(TO_TRASH, &place.join("photos/b"), true);
    assert!(prepare(&report).is_ok());
    unmount(&place);
    bind(&other, &place);
    for root in &mut report.plan.roots {
        let now = real(&root.path).metadata().unwrap();
        root.identity = Some((now.dev(), now.ino()));
    }
    let before = crate::model::Tree::capture(std::slice::from_ref(&other));
    assert_waits_for_the_drive(&report);
    let after = crate::model::Tree::capture(std::slice::from_ref(&other));
    assert_eq!(after, before);
    unmount(&place);
    // One that keeps no such times is another one as well.
    bind(&drive, &place);
    let mut blind = crate::harness::BufferedOnly::default();
    blind.no_births = true;
    let journals = crate::harness::no_journals();
    let report = older(TO_TRASH, &place.join("photos/b"), true);
    let resumed = block_on(duet_ops::prepare_resume(&blind, &report, journals));
    let waits = matches!(resumed, Err(duet_ops::ResumeError::Away { .. }));
    assert!(waits, "{resumed:?}");
    unmount(&place);
    // The mount was noted, but not what it was mounted at.
    let no_top = |has_birth: bool| {
        let mut report = with_mounts(
            &left_by(TO_TRASH, std::slice::from_ref(&deep), &data),
            |m| {
                m.as_object_mut().unwrap().remove("top");
            },
        );
        for root in &mut report.plan.roots {
            root.born = root.born.filter(|_| has_birth);
        }
        report
    };
    assert!(prepare(&no_top(true)).is_ok());
    let resumed = prepare(&no_top(false));
    let is_unknown = matches!(
        resumed,
        Err(duet_ops::ResumeError::UnknownDrive {
            of_an_older_duet: false,
            ..
        })
    );
    assert!(is_unknown, "{resumed:?}");

    // Only one of the two keeps times of birth.
    let mut blind = crate::harness::BufferedOnly::default();
    blind.no_births = true;
    let prepare_blind = |report: &RecoveryReport| {
        let journals = crate::harness::no_journals();
        block_on(duet_ops::prepare_resume(&blind, report, journals))
    };
    let without_births = |report: &RecoveryReport| {
        with_mounts(report, |mount| {
            // (None in memory.)
            if let Some(top) = mount.get_mut("top") {
                top.as_object_mut().unwrap().remove("born");
            }
        })
    };
    for (kind, target) in [(PERMANENT, &top), (TO_TRASH, &top), (TO_TRASH, &deep)] {
        let report = left_by(kind, std::slice::from_ref(target), &world.root.join("data"));
        assert!(prepare(&report).is_ok());
        assert_waits_for_the_drive(&without_births(&report));
        let resumed = prepare_blind(&report);
        let waits = matches!(resumed, Err(duet_ops::ResumeError::Away { .. }));
        assert!(waits, "{kind:?} {target:?}: {resumed:?}");
        // Neither does: files are only taken from the drive while it stays mounted.
        let report = without_births(&report);
        assert!(prepare_blind(&report).is_ok(), "{kind:?} {target:?}");
        let restarted = with_mounts(&report, |mount| mount["boot"] = "another".into());
        unmount(&stick);
        plug();
        for report in [&report, &restarted] {
            // It is there, and what was recorded never comes back.
            let resumed = prepare_blind(report);
            let is_unknown = matches!(
                resumed,
                Err(duet_ops::ResumeError::UnknownDrive {
                    of_an_older_duet: false,
                    ..
                })
            );
            assert_eq!(
                is_unknown,
                kind == TO_TRASH,
                "{kind:?} {target:?}: {resumed:?}"
            );
        }
    }

    // Through a link, after a restart, and the other stick was formatted since.
    let to_stick = world.root.join("to-stick");
    std::os::unix::fs::symlink(&stick, &to_stick).unwrap();
    for kind in [PERMANENT, TO_TRASH] {
        let report = left_by(kind, &[to_stick.join("photos/b")], &world.root.join("data"));
        let restarted = with_mounts(&report, |mount| mount["boot"] = "another".into());
        unmount(&stick);
        bind(&other, &stick);
        assert_waits_for_the_drive(&begun_at(&restarted, 1_000_000_000));
        unmount(&stick);
        plug();
        assert!(prepare(&begun_at(&restarted, 1_000_000_000)).is_ok());
    }

    // A drive that keeps no times of birth, and the folder is missing: it is the job's
    // only as long as it was not unmounted.
    let named_blind = |report: &RecoveryReport| prepare_blind(report).unwrap().plan.steps.len();
    let is_away = |report: &RecoveryReport| {
        matches!(
            prepare_blind(report),
            Err(duet_ops::ResumeError::Away { .. })
        )
    };
    let report = left_by(PERMANENT, std::slice::from_ref(&deep), &world.root);
    let report = without_births(&report);
    let aside = drive.join("aside");
    std::fs::rename(drive.join("photos"), &aside).unwrap();
    assert_eq!(named_blind(&report), 1);
    unmount(&stick);
    plug();
    assert!(is_away(&report));
    std::fs::rename(&aside, drive.join("photos")).unwrap();
    assert_eq!(named_blind(&report), 1);
    // The empty folder it was mounted on says enough, also with more to tell elsewhere.
    let both = [top.clone(), elsewhere.clone()];
    let report = without_births(&left_by(PERMANENT, &both, &world.root));
    pull(true);
    assert!(is_away(&report));
    plug();
    assert_eq!(named_blind(&report), 2);

    // With the stick there, it is the user who deleted the folder.
    for is_old in [false, true] {
        let mut report = interrupted(PERMANENT, delete(std::slice::from_ref(&deep)));
        if is_old {
            report.plan.roots[0].mount = None;
        }
        std::fs::remove_dir_all(drive.join("photos")).unwrap();
        let named = named_only(&report);
        assert_eq!(named.len(), 1, "{named:?}");
        assert!(named[0].1.starts_with("Duet can't tell"), "{named:?}");
        write_file(&drive.join("photos/b"), b"old");
    }
    unmount(&stick);
    unmount(mnt);
}

/// `report` with what its plan recorded of each mount as `change` makes it.
fn with_mounts(report: &RecoveryReport, change: impl Fn(&mut serde_json::Value)) -> RecoveryReport {
    let mut plan = serde_json::to_value(&report.plan).unwrap();
    for root in plan["roots"].as_array_mut().unwrap() {
        change(root.get_mut("mount").expect("a mount"));
    }
    RecoveryReport {
        plan: serde_json::from_value(plan).unwrap(),
        ..report.clone()
    }
}

fn prepare(report: &RecoveryReport) -> Result<duet_ops::ResumePlan, duet_ops::ResumeError> {
    let journals = crate::harness::no_journals();
    block_on(duet_ops::prepare_resume(&LocalFs, report, journals))
}

/// Found by the review: `/tmp` is another one after every restart. What the job had
/// left there is gone, and it waited for that for good.
#[test]
fn an_interrupted_delete_does_not_wait_for_a_drive_made_anew() {
    crate::enospc::in_namespace("an_interrupted_delete_does_not_wait_for_a_drive_made_anew");
}

/// In a namespace of its own: `/mnt` is this test's there.
pub fn made_anew(_: &Path) {
    let world = World::new();
    let disk = on_a_disk();
    let mine = world.root.join("mnt");
    std::fs::create_dir_all(&mine).unwrap();
    bind(&mine, Path::new("/mnt"));
    let elsewhere = disk.path().join("d/x");
    for place in [world.root.join("tmp"), PathBuf::from("/mnt/tmp")] {
        let (top, deep) = (place.join("x"), place.join("build/x"));
        for kind in [PERMANENT, TO_TRASH] {
            for targets in [
                vec![deep.clone()],
                vec![top.clone()],
                vec![deep.clone(), elsewhere.clone()],
                vec![top.clone(), elsewhere.clone()],
            ] {
                for is_mounted_again in [true, false] {
                    let what = format!("{kind:?} {targets:?}, again {is_mounted_again}");
                    mount_memory(&place);
                    for at in [&top, &deep, &elsewhere] {
                        write_file(at, b"old");
                    }
                    let data = disk.path().join("data");
                    let report = left_by(kind, &targets, &data);
                    // With the job's own mount there, nothing is gone. Nor if the
                    // kernel can't tell of that mount (its ids were small then).
                    let of_old_linux = with_mounts(&report, |mount| {
                        mount["id"] = 40.into();
                    });
                    for report in [&report, &of_old_linux] {
                        let steps = prepare(report).expect(&what).plan.steps;
                        let is_move = |step: &&Step| matches!(step, Step::Rename { .. });
                        let moves = steps.iter().filter(is_move).count();
                        let expected = if kind == TO_TRASH { targets.len() } else { 0 };
                        assert_eq!(moves, expected, "{what}: {steps:?}");
                    }
                    unmount(&place);
                    if is_mounted_again {
                        mount_memory(&place);
                    }
                    let resumed = prepare(&report);
                    let resumed = resumed.unwrap_or_else(|e| panic!("{what}: {e:?}"));
                    if kind == PERMANENT {
                        let named = named_only(&report);
                        // (By chance the new one can have the old one's numbers. Then
                        // what isn't there is known to be gone, as it is.)
                        for (at, why) in &named {
                            let expected = match *at == elsewhere {
                                true => "Still there",
                                false => "Duet can't tell",
                            };
                            assert!(why.starts_with(expected), "{what}: {named:?}");
                        }
                        let is_named = named.iter().any(|(at, _)| *at == elsewhere);
                        assert_eq!(is_named, targets.len() > 1, "{what}: {named:?}");
                        let has_other_numbers = targets[0] == deep || !is_mounted_again;
                        if has_other_numbers {
                            assert_eq!(named.len(), targets.len(), "{what}: {named:?}");
                        }
                    } else {
                        // Its job does not know that folder any more.
                        let mut roots = resumed.plan.roots.iter();
                        assert!(!roots.any(|root| real(&root.path).starts_with(&place)));
                        // It touches nothing there now, and says what is gone.
                        if is_mounted_again {
                            write_file(&targets[0], b"new");
                        }
                        let again = run_job(
                            Arc::new(LocalFs),
                            &world.state,
                            2_000,
                            kind,
                            resumed.plan,
                            1,
                        );
                        assert!(again.errors.is_empty(), "{what}: {again:?}");
                        let [gone] = &again.skipped[..] else {
                            panic!("{what}: {again:?}");
                        };
                        assert_eq!(real(&gone.path), targets[0], "{what}");
                        assert!(gone.reason.starts_with("Gone: "), "{what}: {gone:?}");
                        if is_mounted_again {
                            assert_eq!(std::fs::read(&targets[0]).unwrap(), b"new");
                        }
                        let is_there = elsewhere.exists();
                        assert_eq!(is_there, targets.len() == 1, "{what}: {again:?}");
                        std::fs::remove_dir_all(world.state.join("jobs")).ok();
                    }
                    if is_mounted_again {
                        unmount(&place);
                    }
                }
            }
        }
    }
    unmount(Path::new("/mnt"));

    // On a disk, but formatted at every start.
    let place = world.root.join("anew");
    let [one, two] = ["one", "two"].map(|name| disk.path().join(name));
    for at in [&one, &two] {
        write_file(&at.join("build/x"), b"old");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let made = two.metadata().unwrap().created().unwrap();
    let made = made.duration_since(std::time::UNIX_EPOCH).unwrap();
    let made = made.as_secs() as i64;
    bind(&one, &place);
    let report = left_by(PERMANENT, &[place.join("build/x")], disk.path());
    unmount(&place);
    bind(&two, &place);
    let restarted = with_mounts(&report, |mount| mount["boot"] = "another".into());
    // (Not one that was there before the job, nor without a restart.)
    assert_waits_for_the_drive(&begun_at(&restarted, made));
    assert_waits_for_the_drive(&begun_at(&report, made - 1));
    let named = named_only(&begun_at(&restarted, made - 1));
    assert_eq!(named.len(), 1, "{named:?}");
    // A move to the trash takes nothing of it, and does not call the old one lost.
    unmount(&place);
    bind(&one, &place);
    let report = left_by(
        TO_TRASH,
        &[place.join("build/x")],
        &disk.path().join("data"),
    );
    unmount(&place);
    bind(&two, &place);
    let restarted = with_mounts(&report, |mount| mount["boot"] = "another".into());
    let named = named_only(&begun_at(&restarted, made - 1));
    let [(_, why)] = &named[..] else {
        panic!("{named:?}");
    };
    assert!(why.starts_with("Another drive is there now"), "{why}");
    // Only the trash was there: the file stays where it is.
    write_file(&elsewhere, b"old");
    for folder in ["files", "info"] {
        std::fs::create_dir_all(one.join("data/Trash").join(folder)).unwrap();
    }
    unmount(&place);
    bind(&one, &place);
    let targets = std::slice::from_ref(&elsewhere);
    let report = left_by(TO_TRASH, targets, &place.join("data"));
    unmount(&place);
    bind(&two, &place);
    let restarted = with_mounts(&report, |mount| mount["boot"] = "another".into());
    let named = named_only(&begun_at(&restarted, made - 1));
    assert_eq!(named.len(), 1, "{named:?}");
    assert_eq!(named[0].0, elsewhere);
    assert!(named[0].1.starts_with("Not moved: "), "{named:?}");
    unmount(&place);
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
