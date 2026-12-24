// SPDX-License-Identifier: MIT
//! The trash of a drive (`.Trash-<uid>`, `.Trash/<uid>`), which may be the
//! work of whoever had the drive before: trashing, listing, restoring and
//! purging must reach nothing off it.
//!
//! The cases take a writable folder, on the test's own filesystem here and
//! on real ext4, FAT, exFAT and NTFS drives in `privileged::`.
//!
//! With ntfs-3g only the prepared trash is tried: it refuses
//! `RENAME_NOREPLACE`, by which a job moves an entry into the trash and out
//! again, so trashing and restoring fail there, as every copy and move does
//! (`documentation/known_issues.md`).

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_ops::{
    CancelToken, DeleteMode, JobKind, JobReport, MountScan, Plan, PlanOptions, Step, TrashEntry,
    list_trash_entries_with_mounts, plan_delete, plan_trash_purge, plan_trash_restore,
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

    let plan = block_on(plan_trash_restore(&*fs, &entries, options, &cancel)).unwrap();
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
