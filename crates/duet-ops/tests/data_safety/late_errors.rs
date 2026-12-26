// SPDX-License-Identifier: MIT
//! A drive that takes what is written and says only when the file is closed that
//! it could not keep it (sshfs, NFS). Whoever closes without asking has lost it.
//!
//! [`cases`] take a folder on such a drive: a real one, by the libfuse driver
//! of `scripts/data-safety-fuse.sh`, or one of a name for which `LocalFs` acts as
//! if (`duet_vfs::failpoint::LATE_ERRORS`).

use std::path::Path;

use duet_ops::{
    CancelToken, ConflictPolicy, Durability, JobKind, JobReport, Plan, PlanOptions, plan_copy,
    plan_move,
};
use duet_vfs::LocalFs;

use crate::harness::{
    Backend, BufferedOnly, World, block_on, pattern, run_job_cancelled_when_full, vp, write_file,
};
use crate::model::is_partial;

/// What the drive answers, and big enough for several writes.
const ERRORS: [&str; 4] = ["EIO", "ENOSPC", "EDQUOT", "EINTR"];
const SIZE: usize = 5 << 20;

#[test]
fn data_safety_what_fails_only_at_the_close_is_not_published() {
    // (Within one device a move writes no content.)
    let world = World::with_second_device();
    let mut wrong = Vec::new();
    use duet_vfs::failpoint::{LATE_AT_FSYNC, LATE_ERRORS};
    for told in [LATE_ERRORS, LATE_AT_FSYNC] {
        let drive = world.far().join(told);
        std::fs::create_dir(&drive).unwrap();
        // `duet_vfs::local::close` tests all of them; each `EINTR` is tried for long.
        for (n, case) in cases(&ERRORS[..2]).iter().enumerate() {
            if let Err(why) = case.run_in(&drive, &drive, n) {
                wrong.push(format!("{told} {case:?}: {why}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} are wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// What a copy writes itself is flushed by the job's window, or by nobody if so
/// asked; its close is then the only one to hear of an error (the cases above).
/// What a move writes is flushed at once: its source goes on the strength of that.
#[test]
fn data_safety_a_move_leaves_no_flush_for_later() {
    let world = World::with_second_device();
    let mut n = 0;
    for durability in [Durability::None, Durability::Batched, Durability::PerFile] {
        for kind in [JobKind::Copy, JobKind::Move] {
            for is_there in [false, true] {
                n += 1;
                let from = world.root.join(format!("from{n}"));
                let to = world.far().join(format!("to{n}"));
                std::fs::create_dir(&to).unwrap();
                let names = ["a", "b", "c"];
                for name in names {
                    write_file(&from.join(name), &pattern(1, 3000));
                    if is_there {
                        write_file(&to.join(name), b"old");
                    }
                }
                let items = names.map(|name| vp(&from.join(name)));
                let options = PlanOptions {
                    default_conflict: ConflictPolicy::Overwrite,
                    durability,
                    ..PlanOptions::default()
                };
                let (dest, cancel) = (vp(&to), CancelToken::new());
                let plan = block_on(async {
                    match kind {
                        JobKind::Move => plan_move(&LocalFs, &items, &dest, options, &cancel).await,
                        _ => plan_copy(&LocalFs, &items, &dest, options, &cancel).await,
                    }
                })
                .unwrap();
                let fs = std::sync::Arc::new(BufferedOnly::default());
                let state = World::new();
                let report = run_job_cancelled_when_full(fs.clone(), &state.state, kind, plan);
                assert!(report.errors.is_empty(), "{report:?}");
                let later = kind == JobKind::Copy && durability != Durability::PerFile;
                let what = format!("{durability:?} {kind:?} {is_there}");
                assert_eq!(*fs.later.lock().unwrap(), [later; 3], "{what}");
                for name in names {
                    assert_eq!(std::fs::read(to.join(name)).unwrap(), pattern(1, 3000));
                    assert_eq!(from.join(name).exists(), kind == JobKind::Copy, "{what}");
                }
            }
        }
    }
}

/// The cases above on the drive mounted at `DUET_TEST_DRIVE`, whose files are in
/// `DUET_TEST_STORE`: what the kernel still has of a file is not what was kept.
#[test]
#[ignore = "needs a FUSE driver: scripts/data-safety-fuse.sh"]
fn on_the_given_drive() {
    let at = |name: &str| std::env::var_os(name).map(std::path::PathBuf::from);
    // (CI runs every ignored test of the suite.)
    let Some((drive, store)) = at("DUET_TEST_DRIVE").zip(at("DUET_TEST_STORE")) else {
        eprintln!("skipped: DUET_TEST_DRIVE is not set");
        return;
    };
    // Each in a process of its own: a drive that failed once is not believed any more
    // by the same process, which would hide that one failure was not heard.
    if let Some(n) = std::env::var_os("DUET_TEST_CASE") {
        let n: usize = n.to_str().unwrap().parse().unwrap();
        cases(&ERRORS)[n].run_in(&drive, &store, n).unwrap();
        return;
    }
    // (Several at once: each `EINTR` is tried for long.)
    let next = std::sync::atomic::AtomicUsize::new(0);
    let next = || next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let wrong = std::sync::Mutex::new(Vec::new());
    let run = |n: usize, case: &Case| {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--nocapture", "--exact"])
            .arg("late_errors::on_the_given_drive")
            .env("DUET_TEST_CASE", n.to_string())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stderr);
        // (Not only its status: one that ran no test ends well too.)
        if !child.status.success() || !said.contains(HAS_RUN) {
            wrong.lock().unwrap().push(format!("{case:?}: {said}"));
        }
    };
    let cases = cases(&ERRORS);
    std::thread::scope(|scope| {
        for _ in 0..12 {
            scope.spawn(|| {
                while let Some((n, case)) = Some(next()).and_then(|n| Some((n, cases.get(n)?))) {
                    run(n, case);
                }
            });
        }
    });
    let wrong = wrong.into_inner().unwrap();
    assert!(
        wrong.is_empty(),
        "{} are wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    eprintln!("every case was run on the given drive");
}

/// What Duet cannot hear (`known_issues.md`): a driver that tells once tells the
/// program that is started while the file is open, which has copies of all open files
/// until it runs. If this fails, that has been solved.
#[test]
#[ignore = "needs a FUSE driver: scripts/data-safety-fuse.sh"]
fn a_program_started_meanwhile_is_told_instead() {
    use duet_vfs::{FileSystem as _, WriteOpts};
    use tokio::io::AsyncWriteExt as _;
    let Some(drive) = std::env::var_os("DUET_TEST_DRIVE") else {
        eprintln!("skipped: DUET_TEST_DRIVE is not set");
        return;
    };
    let drive = std::path::PathBuf::from(drive);
    let write = |name: &str, starts_one: bool| {
        let at = vp(&drive.join(name));
        block_on(async {
            let mut to = LocalFs.open_write(&at, WriteOpts::overwrite()).await?;
            to.write_all(&pattern(1, SIZE)).await.unwrap();
            if starts_one {
                let ran = std::process::Command::new("true").status().unwrap();
                assert!(ran.success());
            }
            to.commit().await
        })
    };
    let e = write("alone-lost-EIO", false).unwrap_err();
    assert!(duet_vfs::local::was_not_kept(&e), "{e}");
    write("lost-EIO", true).unwrap();
    eprintln!("the program was told");
}

const HAS_RUN: &str = "the case was run";

fn cases(errors: &[&'static str]) -> Vec<Case> {
    let mut cases = Vec::new();
    for durability in [Durability::None, Durability::Batched, Durability::PerFile] {
        for backend in [Backend::Local, Backend::Buffered] {
            for &errno in errors {
                for (kind, is_there, from_the_drive) in [
                    (JobKind::Copy, false, false),
                    (JobKind::Copy, true, false),
                    (JobKind::Copy, false, true),
                    (JobKind::Copy, true, true),
                    // (Within a drive it writes no content.)
                    (JobKind::Move, false, false),
                    (JobKind::Move, true, false),
                ] {
                    cases.push(Case {
                        durability,
                        backend,
                        errno,
                        kind,
                        is_there,
                        from_the_drive,
                    });
                }
            }
        }
    }
    cases
}

#[derive(Debug)]
struct Case {
    durability: Durability,
    backend: Backend,
    errno: &'static str,
    kind: JobKind,
    /// A file is replaced.
    is_there: bool,
    /// The source is on the drive too, which can then be asked to copy it.
    from_the_drive: bool,
}

impl Case {
    /// `store`: where the files of `drive` really are.
    fn run_in(&self, drive: &Path, store: &Path, n: usize) -> Result<(), String> {
        let name = format!("case{n}");
        let (drive, store) = (&drive.join(&name), &store.join(&name));
        let world = World::new();
        let (lost, kept) = (format!("lost-{}", self.errno), "kept");
        let new = |seed| pattern(seed, SIZE);
        let old = pattern(9, 1000);
        // Behind the driver's back, before it has looked.
        let (from, sources) = match self.from_the_drive {
            true => (drive.join("from"), store.join("from")),
            false => (world.root.join("from"), world.root.join("from")),
        };
        write_file(&sources.join(&lost), &new(1));
        write_file(&sources.join(kept), &new(2));
        std::fs::create_dir_all(store.join("to")).unwrap();
        if self.is_there {
            write_file(&store.join("to").join(&lost), &old);
        }

        let items = [vp(&from.join(&lost)), vp(&from.join(kept))];
        let to = vp(&drive.join("to"));
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            durability: self.durability,
            ..PlanOptions::default()
        };
        let fs = self.backend.fs();
        let plan: Plan = block_on(async {
            match self.kind {
                JobKind::Move => {
                    plan_move(&LocalFs, &items, &to, options, &CancelToken::new()).await
                }
                _ => plan_copy(&LocalFs, &items, &to, options, &CancelToken::new()).await,
            }
        })
        .unwrap();
        let report: JobReport = run_job_cancelled_when_full(fs, &world.state, self.kind, plan);

        eprintln!("{HAS_RUN}");
        let mut wrong = Vec::new();
        if report.errors.is_empty() && report.files_completed >= 2 {
            wrong.push("nothing was reported");
        }
        if std::fs::read(sources.join(&lost)).ok() != Some(new(1)) {
            wrong.push("THE SOURCE IS GONE");
        }
        let there = std::fs::read(store.join("to").join(&lost)).ok();
        if there != self.is_there.then_some(old) {
            wrong.push("a wrong file was published");
        }
        // The other one may be held back: a flush of this drive proves little.
        let source = std::fs::read(sources.join(kept)).ok();
        let copy = std::fs::read(store.join("to").join(kept)).ok();
        if copy.as_ref().or(source.as_ref()) != Some(&new(2)) {
            wrong.push("the other file is wrong");
        }
        let names = std::fs::read_dir(store.join("to")).unwrap();
        if names.flatten().any(|e| is_partial(&e.path())) {
            wrong.push("a partial file is left");
        }
        match wrong.is_empty() {
            true => Ok(()),
            false => Err(format!("{} {:?}", wrong.join(", "), report.errors)),
        }
    }
}
