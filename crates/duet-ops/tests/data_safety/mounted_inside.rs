// SPDX-License-Identifier: MIT
//! A drive, or another folder, mounted inside a folder that is deleted or
//! moved away: nothing on it goes with the folder, however the folder is
//! removed and whenever it was mounted.
//!
//! The cases run in a private user and mount namespace; `privileged::` has
//! those with a real drive, and a btrfs subvolume.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use duet_ops::{
    CancelToken, DeleteMode, JobKind, JobReport, Plan, PlanOptions, PlannerError, RemoveMode, Step,
    TrashEntry, plan_delete, plan_move, plan_trash_purge,
};
use duet_types::ErrorKind;
use duet_vfs::{FileSystem, LocalFs, RemoveKind};

use crate::destinations::shown;
use crate::enospc::in_namespace;
use crate::harness::{
    Backend, Child, ChildEnd, ChildSpec, JOB, World, block_on, resume, run_job, vp, write_file,
};
use crate::model::Tree;
use crate::while_planned::{plan_into, planned};

fn mount(args: &[&str], at: &Path) {
    let done = Command::new("mount").args(args).arg(at).status().unwrap();
    assert!(done.success(), "mount {args:?} {at:?}");
}

/// `drive`'s folder `on it` is mounted at `at`: a bind mount.
fn bind(drive: &Path, at: &Path) {
    mount(&["--bind", drive.to_str().unwrap()], at);
}

fn delete(targets: &[&Path], mode: DeleteMode) -> Result<Plan, PlannerError> {
    let targets: Vec<_> = targets.iter().map(|t| vp(t)).collect();
    let cancel = CancelToken::new();
    let options = PlanOptions::default();
    block_on(plan_delete(&LocalFs, &targets, mode, options, &cancel))
}

fn move_to(folder: &Path, to: &Path) -> Result<Plan, PlannerError> {
    let (sources, to) = ([vp(folder)], vp(to));
    let cancel = CancelToken::new();
    let options = PlanOptions::default();
    block_on(plan_move(&LocalFs, &sources, &to, options, &cancel))
}

fn run(state: &Path, kind: JobKind, plan: Plan) -> JobReport {
    run_job(Arc::new(LocalFs), state, JOB, kind, plan, 1)
}

const PERMANENT: JobKind = JobKind::Delete { permanent: true };

#[track_caller]
fn assert_refused<T: std::fmt::Debug>(
    result: Result<T, PlannerError>,
    at: &Path,
    below: &str,
    moving: bool,
) {
    match result {
        Err(PlannerError::MountedInside {
            folder,
            mount,
            moved,
        }) => assert_eq!((*folder, &*mount, moved), (vp(at), below, moving)),
        other => panic!("{at:?} with {below:?} mounted must be refused: {other:?}"),
    }
}

/// `folder/below` is where something is mounted. Every way to remove the
/// folder, or that place itself, is refused and changes nothing.
pub fn every_way_is_refused(folder: &Path, below: &str) {
    let world = World::with_second_device();
    let place = folder.join(below);
    let beside = world.root.join("beside");
    write_file(&beside.join("f"), b"beside");
    let state = [folder.to_path_buf(), beside.clone()];
    let before = Tree::capture(&state);
    let trash = || DeleteMode::Trash {
        data_home: vp(&world.state),
    };

    assert_refused(
        delete(&[&beside, folder], DeleteMode::Permanent),
        folder,
        below,
        false,
    );
    assert_refused(delete(&[&place], DeleteMode::Permanent), &place, "", false);
    assert_refused(delete(&[&beside, folder], trash()), folder, below, false);
    assert_refused(delete(&[&place], trash()), &place, "", false);
    let entries = [TrashEntry {
        content_path: folder.to_path_buf(),
        info_path: world.root.join("x.trashinfo"),
        original_path: PathBuf::from("/nowhere"),
        deleted_at: std::time::SystemTime::now(),
    }];
    let cancel = CancelToken::new();
    let purge = plan_trash_purge(&LocalFs, &entries, PlanOptions::default(), &cancel);
    assert_refused(block_on(purge), folder, below, false);
    let dev = |p: &Path| p.metadata().unwrap().dev();
    let elsewhere = [&world.root, world.far()];
    let to = elsewhere.into_iter().find(|to| dev(to) != dev(folder));
    let to = to.unwrap();
    assert_refused(move_to(folder, to), folder, below, true);

    // A plan made before anything was mounted is what comes to this.
    for target in [folder, &place] {
        let plan = removal_of(target);
        let report = run(&world.state, PERMANENT, plan);
        let [error] = &report.errors[..] else {
            panic!("{target:?}: {report:?}");
        };
        assert_eq!(error.kind, ErrorKind::CrossMount, "{error:?}");
        let said = match target == folder {
            true => "is a mounted drive inside this folder. Nothing on it was deleted",
            false => "This folder is a mounted drive; nothing on it was deleted",
        };
        assert!(error.message.contains(said), "{error:?}");
        let _ = std::fs::remove_dir_all(&world.state);
        std::fs::create_dir(&world.state).unwrap();
    }
    assert!(Tree::capture(&state) == before, "something was changed");
}

fn removal_of(target: &Path) -> Plan {
    let step = Step::Remove {
        target: vp(target),
        mode: RemoveMode::Recursive,
        depends_on: None,
    };
    Plan::new(vec![step], PlanOptions::default())
}

#[test]
fn a_folder_with_a_drive_in_it_is_neither_deleted_nor_emptied() {
    in_namespace("a_folder_with_a_drive_in_it_is_neither_deleted_nor_emptied");
}

pub fn a_drive(small: &Path) {
    // Of another device, of the same one, a single file, and with a name the
    // kernel escapes.
    let theirs = small.join("theirs");
    write_file(&theirs.join("deep/precious"), b"precious");
    for (case, at) in [
        ("tmpfs", "sub/stick"),
        ("bind", "a b\\c"),
        ("file", "sub/f"),
    ] {
        let folder = small.join(case);
        write_file(&folder.join("first"), b"first");
        write_file(&folder.join("sub/last"), b"last");
        let place = folder.join(at);
        match case {
            "file" => {
                write_file(&place, b"below");
                bind(&theirs.join("deep/precious"), &place);
                assert_refused(
                    delete(&[&folder], DeleteMode::Permanent),
                    &folder,
                    at,
                    false,
                );
                // The file itself, beside another item: neither goes.
                let world = World::new();
                for plan in [
                    delete(&[&folder.join("first"), &place], DeleteMode::Permanent),
                    move_to(&place, &world.root),
                ] {
                    let Err(PlannerError::Vfs(e)) = plan else {
                        panic!("{plan:?}");
                    };
                    assert_eq!(e.path(), Some(&vp(&place)));
                    assert!(e.message().contains("is mounted on this one"), "{e}");
                }
                assert_eq!(std::fs::read(&place).unwrap(), b"precious");
                assert!(folder.join("first").exists());
                continue;
            }
            "bind" => {
                std::fs::create_dir(&place).unwrap();
                bind(&theirs, &place);
            }
            _ => {
                std::fs::create_dir(&place).unwrap();
                mount(&["-t", "tmpfs", "tmpfs"], &place);
                write_file(&place.join("deep/precious"), b"precious");
            }
        }
        every_way_is_refused(&folder, at);
        assert_eq!(
            std::fs::read(place.join("deep/precious")).unwrap(),
            b"precious"
        );
    }
    // Through a link the drive is as much inside.
    std::os::unix::fs::symlink(small, small.with_file_name("link")).unwrap();
    let by_link = small.with_file_name("link").join("bind");
    assert_refused(
        delete(&[&by_link], DeleteMode::Permanent),
        &by_link,
        "a b\\c",
        false,
    );
    // The link itself is a file, and what it leads to stays.
    let link = small.with_file_name("link");
    let plan = delete(&[&link], DeleteMode::Permanent).unwrap();
    let world = World::new();
    let report = run(&world.state, PERMANENT, plan);
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(!link.exists() && theirs.join("deep/precious").exists());
}

/// Two folders side by side: only the one with nothing in it is deleted, and
/// a move on the same drive takes the mount along as before.
#[test]
fn a_folder_beside_a_mounted_drive_is_deleted_as_before() {
    in_namespace("a_folder_beside_a_mounted_drive_is_deleted_as_before");
}

pub fn beside(small: &Path) {
    let theirs = small.join("theirs");
    write_file(&theirs.join("precious"), b"precious");
    let (with, without) = (small.join("photos"), small.join("photos 2"));
    std::fs::create_dir_all(with.join("stick")).unwrap();
    write_file(&without.join("sub/f"), b"mine");
    bind(&theirs, &with.join("stick"));
    let world = World::new();
    let plan = delete(&[&without], DeleteMode::Permanent).unwrap();
    let report = run(&world.state, PERMANENT, plan);
    assert!(report.errors.is_empty() && !without.exists(), "{report:?}");

    let to = small.join("to");
    std::fs::create_dir(&to).unwrap();
    let world = World::new();
    let report = run(&world.state, JobKind::Move, move_to(&with, &to).unwrap());
    assert!(report.errors.is_empty(), "{report:?}");
    for precious in [&theirs, &to.join("photos/stick")] {
        let there = std::fs::read(precious.join("precious")).unwrap();
        assert_eq!(there, b"precious", "{precious:?}");
    }
    // On top of the folder: what is mounted below that is out of reach.
    let over = small.join("over");
    std::fs::create_dir_all(over.join("x/stick")).unwrap();
    bind(&theirs, &over.join("x/stick"));
    mount(&["-t", "tmpfs", "tmpfs"], &over);
    write_file(&over.join("x/stick/f"), b"mine");
    let plan = delete(&[&over.join("x")], DeleteMode::Permanent).unwrap();
    let world = World::new();
    let report = run(&world.state, PERMANENT, plan);
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(!over.join("x").exists() && theirs.join("precious").exists());
}

/// Folders of an overlay have another device number each and are no mounts.
#[test]
fn a_folder_of_an_overlay_is_deleted_as_before() {
    in_namespace("a_folder_of_an_overlay_is_deleted_as_before");
}

pub fn an_overlay(small: &Path) {
    let [lower, upper, work, merged] = ["lower", "upper", "work", "merged"].map(|name| {
        let dir = small.join(name);
        std::fs::create_dir(&dir).unwrap();
        dir
    });
    write_file(&lower.join("photos/sub/f"), b"below");
    let options = format!(
        "userxattr,lowerdir={},upperdir={},workdir={}",
        lower.display(),
        upper.display(),
        work.display()
    );
    mount(&["-t", "overlay", "overlay", "-o", &options], &merged);
    let photos = merged.join("photos");
    write_file(&photos.join("sub/new"), b"above");
    let plan = delete(&[&photos], DeleteMode::Permanent).unwrap();
    let world = World::new();
    let report = run(&world.state, PERMANENT, plan);
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(!photos.exists());
    assert!(lower.join("photos/sub/f").exists());
}

/// Between the plan and the job, and while the folder is being deleted, also
/// after a crash.
#[test]
fn a_drive_mounted_after_the_plan_was_made_is_not_emptied() {
    in_namespace("a_drive_mounted_after_the_plan_was_made_is_not_emptied");
}

#[track_caller]
fn untouched(theirs: &Path) {
    for precious in ["f", "deep/f"] {
        assert_eq!(std::fs::read(theirs.join(precious)).unwrap(), b"precious");
    }
}

pub fn meanwhile(small: &Path) {
    let theirs = small.join("theirs");
    write_file(&theirs.join("f"), b"precious");
    write_file(&theirs.join("deep/f"), b"precious");
    let subs = ["a", "b", "c", "d"];
    for (case, failpoint) in [
        ("before", None),
        ("held", Some(false)),
        ("killed", Some(true)),
    ] {
        let world = World::new();
        let folder = small.join(case);
        for sub in subs {
            write_file(&folder.join(sub).join("f"), b"mine");
        }
        let spec = ChildSpec {
            plan: delete(&[&folder], DeleteMode::Permanent).unwrap(),
            kind: PERMANENT,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 1,
            backend: Backend::Local,
            linger: false,
        };
        // Whichever is still untouched once one file is gone.
        let mount_on_one = || {
            let mut left = subs.map(|sub| folder.join(sub)).into_iter();
            let place = left.rfind(|sub| sub.join("f").exists()).unwrap();
            bind(&theirs, &place);
            place
        };
        const POINT: &str = "vfs.remove_recursive.unlinked";
        let report = match failpoint {
            None => {
                mount_on_one();
                crate::harness::run_to_end(&world, &spec)
            }
            Some(false) => {
                let hold = world.state.join("hold");
                std::fs::create_dir(&hold).unwrap();
                let child = Child::spawn_holding(&world, &spec, Some(POINT), Some(&hold));
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                while !hold.join("reached").exists() {
                    assert!(std::time::Instant::now() < deadline, "never held");
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                mount_on_one();
                std::fs::write(hold.join("release"), b"").unwrap();
                match child.wait() {
                    ChildEnd::Finished(report) => report,
                    ChildEnd::Killed => panic!("held, not killed"),
                }
            }
            Some(true) => {
                crate::harness::crash_at(&world, &spec, POINT);
                mount_on_one();
                let left = world.scan(JOB).expect("an unfinished job");
                let resumed = resume(&world, Backend::Local, &left).report.unwrap();
                let named: Vec<_> = resumed
                    .skipped
                    .iter()
                    .map(|s| crate::model::real(&s.path))
                    .collect();
                assert_eq!(named, std::slice::from_ref(&folder), "{resumed:?}");
                assert!(resumed.errors.is_empty(), "{resumed:?}");
                // The user chooses it again.
                let plan = delete(&[&folder], DeleteMode::Permanent);
                assert!(plan.is_err(), "{plan:?}");
                untouched(&theirs);
                continue;
            }
        };
        let [error] = &report.errors[..] else {
            panic!("{case}: {report:?}");
        };
        assert_eq!(error.kind, ErrorKind::CrossMount, "{case}: {error:?}");
        // (Before the resume a part of the folder went.)
        let said = match failpoint {
            Some(false) => "Nothing on it was deleted, but part of the folder may be gone",
            _ => "Nothing on it was deleted, and nothing more from the folder",
        };
        assert!(error.message.contains(said), "{case}: {error:?}");
        untouched(&theirs);
        let left = subs
            .iter()
            .filter(|sub| folder.join(sub).join("f").exists());
        let whole = if failpoint.is_none() { 4 } else { 1 };
        assert!(left.count() >= whole, "{case}");
    }
}

/// The same for a move to another drive: only what the plan names is taken, and
/// that is at the destination.
#[test]
fn a_drive_mounted_after_a_move_was_planned_loses_nothing() {
    in_namespace("a_drive_mounted_after_a_move_was_planned_loses_nothing");
}

pub fn before_a_move(small: &Path) {
    let (theirs, folder) = (small.join("theirs"), small.join("folder"));
    write_file(&theirs.join("f"), b"precious");
    write_file(&theirs.join("other"), b"precious");
    write_file(&folder.join("sub/f"), b"mine");
    let world = World::new();
    let plan = move_to(&folder, &world.root).unwrap();
    bind(&theirs, &folder.join("sub"));
    let report = run(&world.state, JobKind::Move, plan);
    let whole = |at: &Path| std::fs::read(at).is_ok_and(|there| there == b"precious");
    let arrived = world.root.join("folder/sub/f");
    assert!(whole(&theirs.join("other")), "{report:?}");
    assert!(whole(&theirs.join("f")) || whole(&arrived), "{report:?}");
    let away = Command::new("umount").arg(folder.join("sub")).status();
    assert!(away.unwrap().success());
    assert_eq!(std::fs::read(folder.join("sub/f")).unwrap(), b"mine");
}

/// A move across drives takes what was listed: also what was mounted while the
/// folder was being listed must not be in it.
#[test]
fn a_drive_mounted_while_a_move_is_planned_is_not_in_the_plan() {
    in_namespace("a_drive_mounted_while_a_move_is_planned_is_not_in_the_plan");
}

pub fn while_a_move_is_planned(small: &Path) {
    let theirs = small.join("theirs");
    write_file(&theirs.join("precious"), b"precious");
    let (mut refused, mut planned_well) = (0, 0);
    for at in 0.. {
        let folder = small.join(format!("folder{at}"));
        write_file(&folder.join("sub/f"), b"mine");
        let to = World::new();
        let to = &to.root;
        let act = || bind(&theirs, &folder.join("sub"));
        let into = (&**to, shown(to));
        let plan = planned(at, &act, JobKind::Move, &folder, into, to);
        match plan {
            None => break,
            Some(Err(PlannerError::MountedInside { mount, moved, .. })) => {
                assert!(moved && mount == "sub", "{mount:?}");
                refused += 1;
            }
            Some(Ok(plan)) => {
                let named = format!("{plan:?}");
                assert!(!named.contains("precious"), "call {at}: {named}");
                planned_well += 1;
            }
            Some(Err(e)) => panic!("call {at}: {e:?}"),
        }
    }
    assert!(refused > 5 && planned_well > 0, "{refused} {planned_well}");
}

/// The rename into the trash would take the drive along.
#[test]
fn a_drive_mounted_before_a_folder_goes_to_the_trash_stays_where_it_is() {
    in_namespace("a_drive_mounted_before_a_folder_goes_to_the_trash_stays_where_it_is");
}

pub fn before_the_trash(small: &Path) {
    let theirs = small.join("theirs");
    write_file(&theirs.join("precious"), b"precious");
    for (case, at) in [("inside", "sub"), ("itself", ""), ("killed", "sub")] {
        let folder = small.join(case);
        let beside = small.join(format!("beside {case}"));
        write_file(&folder.join("sub/f"), b"mine");
        write_file(&beside.join("f"), b"mine");
        let world = World::new();
        let trash = DeleteMode::Trash {
            data_home: vp(&small.join("data")),
        };
        let spec = ChildSpec {
            plan: delete(&[&folder, &beside], trash).unwrap(),
            kind: JobKind::Delete { permanent: false },
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 1,
            backend: Backend::Local,
            linger: false,
        };
        let place = folder.join(at);
        let report = if case == "killed" {
            // The sidecar is written, and the rename is all that is left.
            crate::harness::crash_at(&world, &spec, "step.before_effect@1");
            bind(&theirs, &place);
            let left = world.scan(JOB).expect("an unfinished job");
            resume(&world, Backend::Local, &left).report.unwrap()
        } else {
            bind(&theirs, &place);
            crate::harness::run_to_end(&world, &spec)
        };
        let [error] = &report.errors[..] else {
            panic!("{case}: {report:?}");
        };
        assert_eq!(error.kind, ErrorKind::CrossMount, "{case}: {error:?}");
        assert!(
            error.message.contains("not moved to the trash"),
            "{error:?}"
        );
        assert!(
            place.join("precious").exists(),
            "{case}: still mounted there"
        );
        assert!(!beside.exists(), "{case}: the other one goes");
    }
}

/// Nothing goes if the kernel cannot be asked what is mounted.
#[test]
fn without_a_list_of_mounts_nothing_is_removed() {
    in_namespace("without_a_list_of_mounts_nothing_is_removed");
}

pub fn no_list(small: &Path) {
    let folder = small.join("folder");
    write_file(&folder.join("f"), b"mine");
    let world = World::new();
    let known = shown(&world.root);
    mount(&["-t", "tmpfs", "tmpfs"], Path::new("/proc"));
    let to = (&*world.root, known);
    let moved = plan_into(&LocalFs, JobKind::Move, &folder, to, &world.root);
    let deleted = delete(&[&folder], DeleteMode::Permanent);
    let removed = block_on(LocalFs.remove(&vp(&folder), RemoveKind::Recursive));
    let back = Command::new("umount").arg("/proc").status();
    assert!(back.unwrap().success());
    for plan in [moved, deleted] {
        let Err(PlannerError::Vfs(e)) = plan else {
            panic!("{plan:?}");
        };
        assert!(e.message().contains("it can't be told whether"), "{e}");
    }
    let e = removed.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::CrossMount, "{e}");
    assert!(e.message().contains("nothing more was deleted"), "{e}");
    assert_eq!(std::fs::read(folder.join("f")).unwrap(), b"mine");
}

/// `drive` is mounted btrfs, on which every subvolume has a device number of
/// its own; `subvolume` makes one.
pub fn subvolumes_are_deleted(drive: &Path, subvolume: impl Fn(&Path)) {
    let folder = drive.join("folder");
    write_file(&folder.join("f"), b"mine");
    let inner = folder.join("inner");
    subvolume(&inner);
    write_file(&inner.join("sub/f"), b"mine");
    let dev = |p: &Path| p.metadata().unwrap().dev();
    assert_ne!(dev(&folder), dev(&inner), "a number of its own");
    for target in [&inner.join("sub"), &folder] {
        let world = World::new();
        let plan = delete(&[target], DeleteMode::Permanent).unwrap();
        let report = run(&world.state, PERMANENT, plan);
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(!target.exists());
    }
    assert!(block_on(LocalFs.stat(&vp(&folder), false)).is_err());
}
