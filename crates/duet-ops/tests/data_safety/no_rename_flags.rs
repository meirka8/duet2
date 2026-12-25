// SPDX-License-Identifier: MIT
//! Every kind of job on a filesystem that refuses `renameat2`'s flags
//! (ntfs-3g and most FUSE drivers, NFS).
//!
//! The [`cases`] take a writable folder on such a filesystem. Two ways of
//! providing one:
//!
//! - **here**: a folder of a name for which `LocalFs` acts as if the
//!   filesystem refused (`duet_vfs::failpoint::Refused`), once with hard
//!   links to fall back on and once without;
//! - **`privileged::`**: a real NTFS image mounted with ntfs-3g.

use std::path::Path;

use crate::harness::World;

type Case = fn(&Path);

/// Runs every case in a fresh folder of `drive`, the rest too if one fails.
pub fn run_all(drive: &Path) {
    let cases: [(&str, Case); 11] = [
        ("copy", cases::copy_into_a_fresh_folder),
        ("overwrite", cases::copy_over_what_is_there),
        ("conflicts", cases::conflicts_are_still_noticed),
        ("move", cases::move_to_within_and_from),
        ("rename", cases::rename_in_place),
        ("mkdir", cases::new_folders),
        ("into-itself", cases::a_folder_into_itself_says_so),
        ("hard-links", cases::one_hard_link_over_the_other),
        ("saved-over", cases::a_file_saved_over_while_it_is_moved),
        ("long-names", cases::names_too_long_to_set_aside),
        ("many", cases::nothing_is_left_after_many_renames),
    ];
    let mut failed = Vec::new();
    for (name, case) in cases {
        eprintln!("case {name}");
        let dir = drive.join(name);
        std::fs::create_dir(&dir).unwrap();
        if std::panic::catch_unwind(|| case(&dir)).is_err() {
            failed.push(name);
        }
    }
    eprintln!("case trash");
    if std::panic::catch_unwind(|| crate::drive_trash::run_trash_twice(drive)).is_err() {
        failed.push("trash");
    }
    assert!(failed.is_empty(), "failed cases: {failed:?}");
}

/// The same on whatever is mounted at `DUET_TEST_DRIVE`: sshfs, NFS, a
/// driver of one's own.
#[test]
#[ignore = "needs a drive: DUET_TEST_DRIVE=<a writable folder on it>"]
fn every_job_works_on_the_given_drive() {
    // (CI runs every ignored test of the suite.)
    let Some(drive) = std::env::var_os("DUET_TEST_DRIVE") else {
        eprintln!("skipped: DUET_TEST_DRIVE is not set");
        return;
    };
    run_all(Path::new(&drive));
}

/// Inode numbers that do not say which file is which: one for every name, as
/// with sshfs, one for all files, and another at every look.
#[test]
fn every_job_works_where_inode_numbers_tell_nothing() {
    use duet_vfs::failpoint::{
        NO_FLAGS_CHANGING_NUMBERS, NO_FLAGS_ONE_NUMBER, NO_FLAGS_OWN_NUMBERS,
    };
    for numbers in [
        NO_FLAGS_OWN_NUMBERS,
        NO_FLAGS_ONE_NUMBER,
        NO_FLAGS_CHANGING_NUMBERS,
    ] {
        eprintln!("{numbers}");
        let world = World::new();
        let drive = world.root.join(numbers);
        std::fs::create_dir(&drive).unwrap();
        run_all(&drive);
    }
}

mod cases {
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    use duet_ops::{
        CancelToken, ConflictPolicy, Durability, JobKind, JobReport, Plan, PlanOptions, Step,
        plan_copy, plan_mkdir, plan_move, plan_rename_in_place,
    };
    use duet_types::ErrorKind;
    use duet_vfs::{FileSystem, LocalFs};

    use crate::harness::{Backend, JOB, World, block_on, pattern, run_job, vp, write_file};
    use crate::model::is_partial;

    fn run(backend: Backend, kind: JobKind, plan: Plan) -> JobReport {
        let state = World::new();
        run_job(backend.fs(), &state.state, JOB, kind, plan, 8)
    }

    #[track_caller]
    fn clean(report: &JobReport) {
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    }

    fn with(policy: ConflictPolicy) -> PlanOptions {
        PlanOptions {
            default_conflict: policy,
            ..PlanOptions::default()
        }
    }

    /// 120 files in three folders, named `<folder>/<n>`; `salt` tells two
    /// trees apart.
    fn tree(at: &Path, salt: u64) {
        for i in 0..120u64 {
            let f = at.join(format!("d{}/f{i:03}", i % 3));
            write_file(&f, &pattern(salt * 1000 + i, 100 + 37 * i as usize));
        }
    }

    #[track_caller]
    fn assert_tree(at: &Path, salt: u64) {
        for i in 0..120u64 {
            let f = at.join(format!("d{}/f{i:03}", i % 3));
            let got = std::fs::read(&f).unwrap_or_else(|e| panic!("{}: {e}", f.display()));
            assert!(
                got == pattern(salt * 1000 + i, 100 + 37 * i as usize),
                "{}",
                f.display()
            );
        }
        assert_eq!(files(at).len(), 120, "{:?}", files(at));
    }

    /// Every file below `at`, staged ones included.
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

    #[track_caller]
    fn no_partials(at: &Path) {
        let left: Vec<_> = files(at).into_iter().filter(|p| is_partial(p)).collect();
        assert!(left.is_empty(), "{left:?}");
    }

    fn copy_plan(from: &Path, to: &Path, options: PlanOptions) -> Plan {
        let cancel = CancelToken::new();
        block_on(plan_copy(&LocalFs, &[vp(from)], &vp(to), options, &cancel)).unwrap()
    }

    fn move_plan(from: &Path, to: &Path, options: PlanOptions) -> Plan {
        let cancel = CancelToken::new();
        block_on(plan_move(&LocalFs, &[vp(from)], &vp(to), options, &cancel)).unwrap()
    }

    pub fn copy_into_a_fresh_folder(dir: &Path) {
        let world = World::new();
        let src = world.root.join("src");
        tree(&src, 1);
        let all = [Durability::Batched, Durability::PerFile, Durability::None];
        for (i, durability) in all.into_iter().enumerate() {
            for (j, backend) in [Backend::Local, Backend::Buffered].into_iter().enumerate() {
                let to = dir.join(format!("to-{i}-{j}"));
                std::fs::create_dir(&to).unwrap();
                let options = PlanOptions {
                    durability,
                    verify: true,
                    ..PlanOptions::default()
                };
                clean(&run(backend, JobKind::Copy, copy_plan(&src, &to, options)));
                assert_tree(&to.join("src"), 1);
                // Published by a link, the staged name must be gone.
                for f in files(&to) {
                    assert_eq!(f.metadata().unwrap().nlink(), 1, "{}", f.display());
                }
            }
        }
        // And a copy from the drive onto itself.
        let to = dir.join("again");
        std::fs::create_dir(&to).unwrap();
        let from = dir.join("to-0-0/src");
        let plan = copy_plan(&from, &to, PlanOptions::default());
        clean(&run(Backend::Local, JobKind::Copy, plan));
        assert_tree(&to.join("src"), 1);
    }

    pub fn copy_over_what_is_there(dir: &Path) {
        let world = World::new();
        let src = world.root.join("src");
        tree(&src, 2);
        for backend in [Backend::Local, Backend::Buffered] {
            tree(&dir.join("src"), 3);
            let plan = copy_plan(&src, dir, with(ConflictPolicy::Overwrite));
            clean(&run(backend, JobKind::Copy, plan));
            assert_tree(&dir.join("src"), 2);
        }
    }

    pub fn conflicts_are_still_noticed(dir: &Path) {
        let world = World::new();
        let src = world.root.join("src");
        tree(&src, 4);
        // Skip: what is there stays, the rest arrives.
        let kept = dir.join("src/d0/f000");
        write_file(&kept, b"mine");
        let plan = copy_plan(&src, dir, PlanOptions::default());
        let report = run(Backend::Local, JobKind::Copy, plan);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
        assert_eq!(std::fs::read(&kept).unwrap(), b"mine");
        assert_eq!(files(dir).len(), 120);
        // Auto-rename: both are there.
        let one = world.root.join("src/d0/f000");
        let to = dir.join("src/d0");
        let plan = copy_plan(&one, &to, with(ConflictPolicy::AutoRename));
        clean(&run(Backend::Local, JobKind::Copy, plan));
        assert_eq!(std::fs::read(&kept).unwrap(), b"mine");
        assert_eq!(files(dir).len(), 121);
        // A move that meets a file leaves both where they are.
        let other = dir.join("f000");
        write_file(&other, b"other");
        let plan = move_plan(&other, &to, PlanOptions::default());
        let report = run(Backend::Local, JobKind::Move, plan);
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(std::fs::read(&other).unwrap(), b"other");
        assert_eq!(std::fs::read(&kept).unwrap(), b"mine");
        // Told to overwrite, it does.
        let plan = move_plan(&other, &to, with(ConflictPolicy::Overwrite));
        clean(&run(Backend::Local, JobKind::Move, plan));
        assert!(!other.exists());
        assert_eq!(std::fs::read(&kept).unwrap(), b"other");
        no_partials(dir);
    }

    pub fn move_to_within_and_from(dir: &Path) {
        let world = World::new();
        let src = world.root.join("src");
        tree(&src, 5);
        clean(&run(
            Backend::Local,
            JobKind::Move,
            move_plan(&src, dir, PlanOptions::default()),
        ));
        assert!(!src.exists());
        assert_tree(&dir.join("src"), 5);
        // Within: a folder, a file and a symlink.
        let to = dir.join("to");
        std::fs::create_dir(&to).unwrap();
        write_file(&dir.join("file"), b"file");
        std::os::unix::fs::symlink("nowhere", dir.join("link")).unwrap();
        for name in ["src", "file", "link"] {
            let plan = move_plan(&dir.join(name), &to, PlanOptions::default());
            assert!(matches!(plan.steps[..], [Step::Rename { .. }]), "{plan:?}");
            clean(&run(Backend::Local, JobKind::Move, plan));
            assert!(dir.join(name).symlink_metadata().is_err(), "{name}");
        }
        assert_tree(&to.join("src"), 5);
        assert_eq!(std::fs::read(to.join("file")).unwrap(), b"file");
        let target = std::fs::read_link(to.join("link")).unwrap();
        assert_eq!(target, Path::new("nowhere"));
        // And back.
        let plan = move_plan(&to.join("src"), &world.root, PlanOptions::default());
        clean(&run(Backend::Local, JobKind::Move, plan));
        assert!(!to.join("src").exists());
        assert_tree(&src, 5);
    }

    /// F2 and Shift+F6.
    pub fn rename_in_place(dir: &Path) {
        write_file(&dir.join("a"), b"a");
        write_file(&dir.join("b"), b"b");
        write_file(&dir.join("folder/x"), b"x");
        let rename = |from: &str, to: &str| {
            let plan = plan_rename_in_place(&vp(&dir.join(from)), to, PlanOptions::default());
            run(Backend::Local, JobKind::Move, plan.unwrap())
        };
        clean(&rename("a", "c"));
        clean(&rename("folder", "folder 2"));
        assert!(!dir.join("a").exists() && !dir.join("folder").exists());
        assert_eq!(std::fs::read(dir.join("c")).unwrap(), b"a");
        assert_eq!(std::fs::read(dir.join("folder 2/x")).unwrap(), b"x");
        for from in ["c", "folder 2"] {
            let report = rename(from, "b");
            assert_eq!(report.skipped.len(), 1, "{from}: {report:?}");
            assert!(dir.join(from).exists());
            assert_eq!(std::fs::read(dir.join("b")).unwrap(), b"b");
        }
    }

    pub fn new_folders(dir: &Path) {
        let new = dir.join("one/two/three");
        let plan = block_on(plan_mkdir(&LocalFs, &vp(&new))).unwrap();
        clean(&run(Backend::Local, JobKind::CreateDir, plan));
        assert!(new.is_dir());
    }

    /// `EINVAL` for a reason of its own is reported, not retried away.
    pub fn a_folder_into_itself_says_so(dir: &Path) {
        write_file(&dir.join("d/x"), b"x");
        let step = Step::Rename {
            source: vp(&dir.join("d")),
            dest: vp(&dir.join("d/sub")),
            conflict: None,
            depends_on: None,
        };
        let plan = Plan::new(vec![step], PlanOptions::default());
        let report = run(Backend::Local, JobKind::Move, plan);
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert_eq!(report.errors[0].kind, ErrorKind::Fatal);
        assert_eq!(std::fs::read(dir.join("d/x")).unwrap(), b"x");
    }

    /// `rename(2)` of one over the other does nothing and calls it done.
    pub fn one_hard_link_over_the_other(dir: &Path) {
        write_file(&dir.join("a"), b"x");
        std::fs::create_dir(dir.join("to")).unwrap();
        std::fs::hard_link(dir.join("a"), dir.join("to/a")).unwrap();
        let step = Step::Rename {
            source: vp(&dir.join("a")),
            dest: vp(&dir.join("to/a")),
            conflict: Some(ConflictPolicy::Overwrite),
            depends_on: None,
        };
        let plan = Plan::new(vec![step], with(ConflictPolicy::Overwrite));
        let report = run(Backend::Local, JobKind::Move, plan);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        // (The second where the drive's numbers do not show it.)
        let said = |what| report.skipped[0].reason.contains(what);
        assert!(
            said("hard link") || said("one file with two names"),
            "{report:?}"
        );
        assert!(dir.join("a").exists() && dir.join("to/a").exists());
    }

    /// Another program saves over the file the way editors do (a new file
    /// renamed over the old) while it is moved away: what it saved is there
    /// afterwards, under one of the two names, and the moved file does not
    /// have both.
    pub fn a_file_saved_over_while_it_is_moved(dir: &Path) {
        let fs = LocalFs;
        let (from, to) = (dir.join("doc"), dir.join("moved"));
        let tmp = dir.join("doc.tmp");
        for round in 0..400u32 {
            std::fs::write(&from, b"old").unwrap();
            let new = round.to_string();
            std::fs::write(&tmp, &new).unwrap();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                s.spawn(|| {
                    start.wait();
                    std::fs::rename(&tmp, &from).unwrap();
                });
                start.wait();
                let flags = duet_vfs::RenameFlags::NO_REPLACE;
                block_on(fs.rename(&vp(&from), &vp(&to), flags)).unwrap();
            });
            let read = |p: &Path| std::fs::read_to_string(p).ok();
            let (a, b) = (read(&from), read(&to));
            assert!(
                a.as_ref() == Some(&new) || b.as_ref() == Some(&new),
                "round {round}: the saved version is gone: {a:?} {b:?}"
            );
            assert_ne!(a, b, "round {round}: one file under both names");
            no_partials(dir);
            let _ = std::fs::remove_file(&from);
            std::fs::remove_file(&to).unwrap();
        }
    }

    /// The private name does not fit: up to the longest name there is.
    pub fn names_too_long_to_set_aside(dir: &Path) {
        for len in [200, 215, 220, 230, 255] {
            let from = dir.join("a".repeat(len));
            let to = dir.join("b".repeat(len));
            write_file(&from, b"x");
            let flags = duet_vfs::RenameFlags::NO_REPLACE;
            block_on(LocalFs.rename(&vp(&from), &vp(&to), flags)).unwrap();
            assert!(from.symlink_metadata().is_err(), "{len}: both names");
            assert_eq!(std::fs::read(&to).unwrap(), b"x", "{len}");
            assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1, "{len}");
            std::fs::remove_file(&to).unwrap();
        }
    }

    /// Neither the private name nor what was made to look at the numbers.
    pub fn nothing_is_left_after_many_renames(dir: &Path) {
        write_file(&dir.join("0"), b"x");
        for i in 0..20 {
            let (from, to) = (dir.join(i.to_string()), dir.join((i + 1).to_string()));
            let flags = duet_vfs::RenameFlags::NO_REPLACE;
            block_on(LocalFs.rename(&vp(&from), &vp(&to), flags)).unwrap();
        }
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);
        assert_eq!(std::fs::read(dir.join("20")).unwrap(), b"x");
    }
}
