// SPDX-License-Identifier: MIT
//! The trash of a drive (`.Trash-<uid>`, `.Trash/<uid>`), which may be the
//! work of whoever had the drive before: trashing, listing, restoring and
//! purging must reach nothing off it.
//!
//! The cases take a writable folder, on the test's own filesystem here and
//! on real ext4, FAT, exFAT and NTFS drives in `privileged::`.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_ops::{
    AnchorRole, CancelToken, DeleteMode, JobKind, JobReport, MountScan, Plan, PlanOptions,
    RecoveryReport, Step, TrashEntry, list_trash_entries_with_mounts, plan_delete,
    plan_trash_purge, plan_trash_restore,
};
use duet_vfs::{FileSystem, LocalFs};

use crate::harness::{Backend, JOB, World, block_on, run_job, vp, write_file};
use crate::model::real;

/// Trash and restore in `drive`, twice: the second time the drive's trash is
/// there already.
pub fn run_trash_twice(drive: &Path) {
    for name in ["trash-1", "trash-2"] {
        let dir = drive.join(name);
        std::fs::create_dir(&dir).unwrap();
        trash_and_restore(&dir);
    }
}

#[test]
fn trash_and_restore_twice() {
    let world = World::new();
    run_trash_twice(&world.root);
}

/// On a drive of its own, never on one the user has a trash on.
#[test]
fn a_file_goes_to_its_own_drives_trash_and_back() {
    crate::enospc::in_namespace("a_file_goes_to_its_own_drives_trash_and_back");
}

/// `drive` is where a drive is mounted. A file in its top folder makes that
/// both the folder the file comes from and the one the trash is in.
pub fn own_trash(drive: &Path) {
    let world = World::new();
    let dev = |p: &Path| p.metadata().unwrap().dev();
    assert_ne!(dev(drive), dev(&world.root));
    let path = drive.join("file");
    write_file(&path, b"mine");
    let (plan, entry) = plan_trashing(&path, &world.state);
    let trash = entry.content_path.parent().unwrap().parent().unwrap();
    assert_eq!(trash.parent(), Some(drive), "{entry:?}");
    let roots: Vec<_> = plan.roots.iter().map(|r| (real(&r.path), r.role)).collect();
    assert_eq!(roots, [(drive.to_path_buf(), AnchorRole::Destination)]);

    clean(&run(
        Backend::Local,
        JobKind::Delete { permanent: false },
        plan,
    ));
    assert!(!path.exists());
    let mounts = MountScan::Explicit(vec![drive.to_path_buf()]);
    let listed = list_trash_entries_with_mounts(&world.state, &mounts).unwrap();
    // (As it is listed, with its own time.)
    let entry = listed.into_iter().find(|e| e.original_path == path);
    let entry = entry.expect("it is listed");
    let cancel = CancelToken::new();
    let options = PlanOptions::default();
    let plan = block_on(plan_trash_restore(
        &LocalFs,
        std::slice::from_ref(&entry),
        options,
        &cancel,
    ));
    clean(&run(
        Backend::Local,
        JobKind::RestoreFromTrash,
        plan.unwrap(),
    ));
    assert_eq!(std::fs::read(&path).unwrap(), b"mine");
    assert!(!entry.info_path.exists() && !entry.content_path.exists());
}

/// The plan that trashes `path`, and the entry it makes.
pub fn plan_trashing(path: &Path, data_home: &Path) -> (Plan, TrashEntry) {
    let mode = DeleteMode::Trash {
        data_home: vp(data_home),
    };
    let options = PlanOptions::default();
    let cancel = CancelToken::new();
    let plan = block_on(plan_delete(&LocalFs, &[vp(path)], mode, options, &cancel)).unwrap();
    let [
        Step::WriteTrashInfo { info_path, .. },
        Step::Rename { dest, .. },
    ] = &plan.steps[..]
    else {
        panic!("{plan:?}");
    };
    let entry = TrashEntry {
        content_path: real(dest),
        info_path: real(info_path),
        original_path: path.to_path_buf(),
        deleted_at: std::time::SystemTime::now(),
    };
    (plan, entry)
}

/// A job killed before it did anything.
pub fn interrupted(kind: JobKind, plan: Plan) -> RecoveryReport {
    RecoveryReport {
        job_id: duet_ops::JobId(JOB),
        kind,
        incomplete_steps: vec![0],
        not_started_steps: (1..plan.steps.len() as u32).collect(),
        plan,
        orphaned_partials: Vec::new(),
        withdrawn: Vec::new(),
        unsuccessful_steps: Vec::new(),
        last_outcome: None,
    }
}

/// What a resume says of an interrupted delete, which does nothing else.
#[track_caller]
pub fn named_only(report: &RecoveryReport) -> Vec<(PathBuf, String)> {
    let state = crate::harness::no_journals();
    let resumed = block_on(duet_ops::prepare_resume(&LocalFs, report, state)).unwrap();
    let steps = resumed.plan.steps.into_iter();
    let named = steps.map(|step| match step {
        Step::Skip { path, reason } => (real(&path), reason),
        step => panic!("{step:?}"),
    });
    named.collect()
}

/// Resuming is refused, and so the journal stays.
#[track_caller]
pub fn assert_waits_for_the_drive(report: &RecoveryReport) {
    let resumed = block_on(duet_ops::prepare_resume(
        &LocalFs,
        report,
        crate::harness::no_journals(),
    ));
    assert!(
        matches!(
            resumed,
            Err(duet_ops::ResumeError::Away { .. } | duet_ops::ResumeError::NeverAgain { .. })
        ),
        "{resumed:?}"
    );
}

/// The drive is pulled out while a restore or purge is unfinished: its
/// folder is gone, or empty and another one. The job must not be found
/// finished ("nothing there any more"). A restore goes on when the drive is back; a
/// purge removes nothing more, and only says that it can't tell.
#[test]
fn restore_and_purge_wait_for_a_drive_that_is_away() {
    for purge in [false, true] {
        let world = World::new();
        let drive = world.root.join("drive");
        let trash = drive.join(".Trash-1000");
        write_file(&trash.join("files/x"), b"x");
        write_file(&trash.join("info/x.trashinfo"), b"info");
        let entry = TrashEntry {
            content_path: trash.join("files/x"),
            info_path: trash.join("info/x.trashinfo"),
            original_path: drive.join("x"),
            deleted_at: std::time::SystemTime::now(),
        };
        let cancel = CancelToken::new();
        let options = PlanOptions::default();
        let entries = std::slice::from_ref(&entry);
        let (kind, plan) = if purge {
            let plan = block_on(plan_trash_purge(&LocalFs, entries, options, &cancel));
            (JobKind::PurgeTrash, plan)
        } else {
            let plan = block_on(plan_trash_restore(&LocalFs, entries, options, &cancel));
            (JobKind::RestoreFromTrash, plan)
        };
        let report = interrupted(kind, plan.unwrap());
        let elsewhere = world.root.join("elsewhere");
        let waits = || {
            if !purge {
                return assert_waits_for_the_drive(&report);
            }
            let named = named_only(&report);
            let [(path, reason)] = &named[..] else {
                panic!("{named:?}");
            };
            assert_eq!(path, &entry.content_path);
            assert!(reason.starts_with("Can't check: "), "{reason}");
        };
        std::fs::rename(&drive, &elsewhere).unwrap();
        waits();
        std::fs::create_dir(&drive).unwrap();
        waits();
        // It can be given up all the same, also with its steps failed.
        let unseen = [vp(&trash.join("files"))];
        let mut failed = report.clone();
        failed.unsuccessful_steps = std::mem::take(&mut failed.incomplete_steps);
        for report in [&report, &failed] {
            let discarded = block_on(duet_ops::discard_orphaned_partials(
                &LocalFs,
                report,
                crate::harness::no_journals(),
            ));
            let expected = if purge { &[][..] } else { &unseen };
            assert_eq!(discarded.unwrap().unseen, expected);
        }
        std::fs::remove_dir(&drive).unwrap();
        std::fs::rename(&elsewhere, &drive).unwrap();
        if purge {
            let named = named_only(&report);
            assert_eq!(named.len(), 1, "{named:?}");
            assert_eq!(named[0].1, "Still in the trash");
            assert!(entry.content_path.exists() && entry.info_path.exists());
            continue;
        }
        let resumed = block_on(duet_ops::prepare_resume(
            &LocalFs,
            &report,
            crate::harness::no_journals(),
        ))
        .unwrap();
        clean(&run(Backend::Local, kind, resumed.plan));
        assert!(!entry.content_path.exists() && !entry.info_path.exists());
        assert!(entry.original_path.exists());
    }
}

/// A move into the trash that fails leaves no `.trashinfo` of a file that is
/// not there, and works when it is tried again.
#[test]
fn a_failed_move_into_the_trash_leaves_no_sidecar() {
    for folder in ["", duet_vfs::failpoint::NO_RENAME_FLAGS] {
        for failure in ["not allowed", "taken", "gone"] {
            let world = World::new();
            let dir = world.root.join(folder);
            let file = dir.join("file");
            write_file(&file, b"mine");
            let (plan, entry) = plan_trashing(&file, &dir.join("data"));
            let files = entry.content_path.parent().unwrap().to_path_buf();
            std::fs::create_dir_all(&files).unwrap();
            let allow = |mode| {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&files, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            match failure {
                "not allowed" => allow(0o500),
                "taken" => write_file(&entry.content_path, b"other"),
                // (Another file there would not be taken.)
                _ => std::fs::rename(&file, dir.join("elsewhere")).unwrap(),
            }
            let what = format!("{folder} {failure}");
            let kind = JobKind::Delete { permanent: false };
            let report = run(Backend::Local, kind, plan.clone());
            let failed = report.errors.len() + report.skipped.len();
            assert_eq!(failed, 1, "{what}: {report:?}");
            assert!(!entry.info_path.exists(), "{what}: a sidecar of nothing");
            match failure {
                "not allowed" => allow(0o700),
                "taken" => {
                    assert_eq!(std::fs::read(&entry.content_path).unwrap(), b"other");
                    std::fs::remove_file(&entry.content_path).unwrap();
                }
                _ => std::fs::rename(dir.join("elsewhere"), &file).unwrap(),
            }
            assert_eq!(std::fs::read(&file).unwrap(), b"mine", "{what}");
            let again = duet_ops::plan_from_report(&plan, &report);
            clean(&run(Backend::Local, kind, again));
            assert!(entry.info_path.exists(), "{what}: no way back");
            assert_eq!(std::fs::read(&entry.content_path).unwrap(), b"mine");
        }
    }
}

/// Two jobs that trash the same path, planned in the same second (two
/// windows, or a file made anew at once), have the same entry down to its
/// `.trashinfo`. The one that comes second must not take away the first's,
/// without which the trashed file is not listed.
#[test]
fn a_second_job_leaves_the_sidecar_of_the_first() {
    for made_anew in [false, true] {
        let world = World::new();
        let file = world.root.join("file");
        write_file(&file, b"mine");
        let data = world.root.join("data");
        // Planned until both fall into one second.
        let ((first, entry), (second, _)) = loop {
            let both = (plan_trashing(&file, &data), plan_trashing(&file, &data));
            if both.0.0.steps == both.1.0.steps {
                break both;
            }
        };
        let kind = JobKind::Delete { permanent: false };
        clean(&run(Backend::Local, kind, first));
        if made_anew {
            write_file(&file, b"new");
        }
        let report = run(Backend::Local, kind, second);
        let failed = report.errors.len() + report.skipped.len();
        assert_eq!(failed, 1, "{report:?}");
        assert_eq!(std::fs::read(&entry.content_path).unwrap(), b"mine");
        assert!(entry.info_path.exists(), "made anew: {made_anew}");
        assert_eq!(
            std::fs::read(&file).ok(),
            made_anew.then(|| b"new".to_vec())
        );
    }
}

#[test]
fn a_prepared_trash_reaches_nothing_off_the_drive() {
    let world = World::new();
    run_hostile_trash(&world.root);
}

fn run(backend: Backend, kind: JobKind, plan: Plan) -> JobReport {
    let state = World::new();
    run_job(backend.fs(), &state.state, JOB, kind, plan, 8)
}

#[track_caller]
fn clean(report: &JobReport) {
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
}

/// Everything below `at` but folders.
fn files(at: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(at).unwrap() {
        let p = e.unwrap().path();
        if p.symlink_metadata().unwrap().is_dir() {
            out.extend(files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Trash, and putting back.
fn trash_and_restore(dir: &Path) {
    let world = World::new();
    let data_home = dir.parent().unwrap().join("data-home");
    // On the drive too where that is a folder of the test's own; the
    // trash of a mounted drive is on the drive anyway.
    let data_home = if dir.metadata().unwrap().dev() == world.root.metadata().unwrap().dev() {
        data_home
    } else {
        world.root.join("data-home")
    };
    std::fs::create_dir_all(&data_home).unwrap();
    write_file(&dir.join("file"), b"file");
    write_file(&dir.join("folder/x"), b"x");
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
    let cancel = CancelToken::new();
    let mode = DeleteMode::Trash {
        data_home: vp(&data_home),
    };
    let targets = [vp(&dir.join("file")), vp(&dir.join("folder"))];
    let options = PlanOptions::default();
    let plan = block_on(plan_delete(&*fs, &targets, mode, options, &cancel)).unwrap();
    let mut entries = Vec::new();
    let mut info = None;
    for step in &plan.steps {
        match step {
            Step::WriteTrashInfo { info_path, .. } => info = Some(real(info_path)),
            Step::Rename { source, dest, .. } => entries.push(TrashEntry {
                content_path: real(dest),
                info_path: info.take().unwrap(),
                original_path: real(source),
                deleted_at: std::time::SystemTime::now(),
            }),
            _ => {}
        }
    }
    assert_eq!(entries.len(), 2, "{plan:?}");
    let kind = JobKind::Delete { permanent: false };
    clean(&run(Backend::Local, kind, plan));
    assert!(files(dir).is_empty(), "{:?}", files(dir));
    assert!(entries.iter().all(|e| e.content_path.exists()));
    // The trash browser finds them.
    let mounts = MountScan::Explicit(vec![dir.parent().unwrap().to_path_buf()]);
    let mut listed = list_trash_entries_with_mounts(&data_home, &mounts).unwrap();
    listed.sort_by(|a, b| a.content_path.cmp(&b.content_path));
    let paths = |of: &[TrashEntry]| -> Vec<(PathBuf, PathBuf)> {
        of.iter()
            .map(|e| (e.content_path.clone(), e.original_path.clone()))
            .collect()
    };
    assert_eq!(paths(&listed), paths(&entries));

    let plan = block_on(plan_trash_restore(&*fs, &listed, options, &cancel)).unwrap();
    clean(&run(Backend::Local, JobKind::RestoreFromTrash, plan));
    assert_eq!(std::fs::read(dir.join("file")).unwrap(), b"file");
    assert_eq!(std::fs::read(dir.join("folder/x")).unwrap(), b"x");
    assert!(entries.iter().all(|e| !e.info_path.exists()));
}

/// Entries of a trash whose `files`, or `info`, or folder to restore to
/// is a symlink to a folder of the user's, handed to restore and purge
/// as if the listing had not refused them (swapped in since): nothing
/// off the drive changes.
pub fn run_hostile_trash(drive: &Path) {
    let fs = LocalFs;
    let cancel = CancelToken::new();
    let options = PlanOptions::default();
    let link = |to: &Path, at: &Path| std::os::unix::fs::symlink(to, at).unwrap();
    for (i, linked) in ["files", "info", "restore", "restore-deep", "root"]
        .into_iter()
        .enumerate()
    {
        for shared in [false, true] {
            let world = World::new();
            let mine = world.root.join("mine");
            write_file(&mine.join("x"), b"mine");
            write_file(&mine.join("x.trashinfo"), b"mine");
            write_file(&mine.join("files/x"), b"mine");
            write_file(&mine.join("info/x.trashinfo"), b"mine");
            let top = drive.join(format!("prepared-{i}-{shared}"));
            std::fs::create_dir(&top).unwrap();
            let root = top.join(if shared { ".Trash/1000" } else { ".Trash-1000" });
            std::fs::create_dir_all(root.parent().unwrap()).unwrap();
            if linked == "root" {
                link(&mine, &root);
            } else {
                std::fs::create_dir(&root).unwrap();
                for name in ["files", "info"] {
                    if name == linked {
                        link(&mine, &root.join(name));
                    } else {
                        std::fs::create_dir(root.join(name)).unwrap();
                    }
                }
            }
            if linked != "files" && linked != "root" {
                write_file(&root.join("files/x"), b"theirs");
            }
            if linked != "info" && linked != "root" {
                write_file(&root.join("info/x.trashinfo"), b"theirs");
            }
            link(&mine, &top.join("way"));
            let original = match linked {
                "restore" => "way/new",
                "restore-deep" => "way/files/new",
                _ => "back",
            };
            let entry = TrashEntry {
                content_path: root.join("files/x"),
                info_path: root.join("info/x.trashinfo"),
                original_path: top.join(original),
                deleted_at: std::time::SystemTime::now(),
            };
            let before = files(&mine);
            let entries = [entry];
            let what = format!("{linked}, shared {shared}");
            let restore = block_on(plan_trash_restore(&fs, &entries, options, &cancel));
            let report = run(Backend::Local, JobKind::RestoreFromTrash, restore.unwrap());
            assert!(!report.errors.is_empty(), "{what}: {report:?}");
            assert_eq!(files(&mine), before, "{what}: restore");
            let purge = block_on(plan_trash_purge(&fs, &entries, options, &cancel));
            let kind = JobKind::Delete { permanent: true };
            let report = run(Backend::Local, kind, purge.unwrap());
            let reachable = linked.starts_with("restore");
            assert_eq!(report.errors.is_empty(), reachable, "{what}");
            assert_eq!(files(&mine), before, "{what}: purge");
            for f in &before {
                assert_eq!(std::fs::read(f).unwrap(), b"mine", "{what}");
            }
        }
    }
    // A trashed symlink: the link goes, not what it points to.
    let world = World::new();
    write_file(&world.root.join("mine/x"), b"mine");
    let top = drive.join("prepared-link");
    let root = top.join(".Trash-1000");
    std::fs::create_dir_all(root.join("files")).unwrap();
    link(&world.root.join("mine"), &root.join("files/x"));
    write_file(&root.join("info/x.trashinfo"), b"theirs");
    let entry = TrashEntry {
        content_path: root.join("files/x"),
        info_path: root.join("info/x.trashinfo"),
        original_path: top.join("x"),
        deleted_at: std::time::SystemTime::now(),
    };
    let purge = block_on(plan_trash_purge(&fs, &[entry], options, &cancel)).unwrap();
    clean(&run(
        Backend::Local,
        JobKind::Delete { permanent: true },
        purge,
    ));
    assert!(files(&root).is_empty());
    assert_eq!(std::fs::read(world.root.join("mine/x")).unwrap(), b"mine");
}
