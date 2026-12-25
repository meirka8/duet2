// SPDX-License-Identifier: MIT
//! The cases that need root: a real block device that fills up, fails,
//! or loses power.
//!
//! design.md §14.4 names them -- "ENOSPC via a small loop device ...
//! `dm-flakey` for I/O errors" -- and they are the only cases in the suite
//! where the fault comes from below the filesystem:
//!
//! - **`ENOSPC` on a loop device**: the same cases as `enospc::`, on a
//!   16 MiB `ext4` instead of a `tmpfs`; and `ENOSPC` that only writeback
//!   meets (an `ext4` whose loop image lives on a smaller `ext4`), which
//!   only the sync window's flush can report.
//! - **A device that goes away mid-transfer** (`dm` `error` target): every
//!   read and write fails with `EIO` from the block layer up, the job
//!   ends in errors, the device comes back and is remounted.
//! - **Power loss** (`dm-flakey` `drop_writes`): the process is killed and,
//!   before anything it left in the page cache can be written back, the
//!   device starts discarding every write; then the filesystem is
//!   remounted. This is the one fault `SIGKILL` cannot stand in for,
//!   because it also loses whatever was written and not flushed -- it is
//!   what tests that a source is never unlinked before its copy is
//!   *durable*, that a plain copy is never reported done -- or left under
//!   its final name -- before it is durable, and that the journal survives
//!   losing its unflushed tail.
//!
//!   The order matters. A power cut stops the process and the disk at the
//!   same instant. Switching the device to `drop_writes` while the process
//!   is still running models something else -- a disk that acknowledges
//!   `fsync` and keeps nothing -- which no program can defend against, and
//!   which the first CI run of this file duly "failed" (every `fsync`
//!   returned success in microseconds, the job finished, all forty sources
//!   were unlinked, and the remount showed an empty destination).
//!
//! # Why these are `#[ignore]`d, and why that is not a loophole
//!
//! Creating a loop device and a device-mapper target needs root, which a
//! developer's `cargo nextest run` does not have and should not need. So
//! the tests are ignored by default and run by CI's
//! `data-safety (privileged)` job on every pull request, with
//! `--run-ignored ignored-only` and no retries. They are part of the
//! release gate; "ignored" only says where they run. Run them locally
//! with passwordless `sudo`:
//!
//! ```text
//! cargo nextest run -p duet-ops --test data_safety \
//!     --run-ignored ignored-only -j 1
//! ```
//!
//! The test process itself stays unprivileged (Duet is an unprivileged
//! program writing to a filesystem somebody else mounted) and calls
//! `scripts/data-safety-device.sh` through `sudo -n` for the device
//! plumbing only. Without passwordless `sudo` they fail, saying so.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use duet_ops::{
    CancelToken, Durability, JobKind, JournalReader, JournalRecord, PlanOptions, Step, plan_copy,
    plan_from_report, plan_move,
};
use duet_vfs::{FileSystem, LocalFs};
use tempfile::TempDir;

use crate::harness::{
    Backend, Child, ChildEnd, ChildSpec, JOB, RESUME_JOB, World, block_on, crash_at, pattern,
    resume, resume_in, resume_until_full, run_job, vp, write_file,
};
use crate::model::{
    StepStatus, Tree, check_no_content_lost, is_partial, read_journal, real, step_statuses,
};
use crate::scenarios::Scenario;

const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/data-safety-device.sh"
);

#[track_caller]
fn device(args: &[&str]) {
    let what = format!("{SCRIPT} {}", args.join(" "));
    // What the script itself waits for is not to be seen in this process.
    let _overdue = crate::harness::Overdue::watch(move || {
        let ps = Command::new("ps")
            .args(["-eo", "pid,stat,wchan:32,args"])
            .output();
        let all = ps.map(|ps| String::from_utf8_lossy(&ps.stdout).into_owned());
        format!(
            "{what}\n{}",
            all.unwrap_or_else(|e| format!("(no ps: {e})"))
        )
    });
    let output = Command::new("sudo")
        .arg("-n")
        .arg(SCRIPT)
        .args(args)
        .output()
        .expect("run sudo");
    assert!(
        output.status.success(),
        "`sudo -n {SCRIPT} {}` failed ({:?}). The privileged data-safety cases need passwordless \
         sudo and the dm-flakey kernel module.\n{}{}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Where device images and mount points live: on a real disk, not a
/// `tmpfs` (a loop device over a `tmpfs` file has no stable storage to
/// lose).
fn scratch() -> TempDir {
    tempfile::Builder::new()
        .prefix("duet-data-safety-dev-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
}

/// A small `ext4` on a loop device, torn down on drop.
struct LoopFs {
    _scratch: TempDir,
    mnt: PathBuf,
}

impl LoopFs {
    fn new(size_mb: u32) -> LoopFs {
        LoopFs::with_scratch(scratch(), size_mb, false)
    }

    /// The same, with its image and mount point inside `dir`: a loop
    /// device whose backing file lives on another (small) filesystem.
    ///
    /// Its inode tables and journal are written by `mkfs`, not lazily by
    /// the kernel after mounting, so no background initialisation eats
    /// into the small filesystem underneath during the test.
    fn new_in(dir: &Path, size_mb: u32) -> LoopFs {
        let scratch = tempfile::Builder::new()
            .prefix("duet-data-safety-dev-")
            .tempdir_in(dir)
            .unwrap();
        LoopFs::with_scratch(scratch, size_mb, true)
    }

    fn with_scratch(scratch: TempDir, size_mb: u32, eager_init: bool) -> LoopFs {
        let image = scratch.path().join("fs.img");
        let mnt = scratch.path().join("mnt");
        let size = size_mb.to_string();
        let mut args = vec![
            "loop-up",
            image.to_str().unwrap(),
            mnt.to_str().unwrap(),
            &size,
        ];
        if eager_init {
            args.push("eager");
        }
        device(&args);
        LoopFs {
            _scratch: scratch,
            mnt,
        }
    }
}

impl Drop for LoopFs {
    fn drop(&mut self) {
        let _ = Command::new("sudo")
            .args(["-n", SCRIPT, "loop-down", self.mnt.to_str().unwrap()])
            .status();
    }
}

/// An `ext4` on a `dm-flakey` device, torn down on drop.
struct FlakeyFs {
    _scratch: TempDir,
    name: String,
    mnt: PathBuf,
    /// The script's verb that made it: which filesystem it is.
    kind: String,
}

impl FlakeyFs {
    fn new(size_mb: u32) -> FlakeyFs {
        FlakeyFs::create(size_mb, "flakey-up")
    }

    /// The same with FAT32: a memory stick.
    fn vfat(size_mb: u32) -> FlakeyFs {
        FlakeyFs::create(size_mb, "flakey-up-vfat")
    }

    /// The same with exFAT: a larger memory stick.
    fn exfat(size_mb: u32) -> FlakeyFs {
        FlakeyFs::create(size_mb, "flakey-up-exfat")
    }

    /// The same with NTFS mounted with ntfs-3g, if that is installed.
    fn ntfs_3g(size_mb: u32) -> Option<FlakeyFs> {
        (installed("ntfs-3g") && installed("mkfs.ntfs"))
            .then(|| FlakeyFs::create(size_mb, "flakey-up-ntfs-3g"))
    }

    /// The same with NTFS and the kernel's own driver, if `mkfs.ntfs` is
    /// installed.
    fn ntfs3(size_mb: u32) -> Option<FlakeyFs> {
        installed("mkfs.ntfs").then(|| FlakeyFs::create(size_mb, "flakey-up-ntfs3"))
    }

    /// The same with one of the filesystems that need more room, if its mkfs
    /// is installed.
    fn big(kind: &str) -> Option<FlakeyFs> {
        installed(&format!("mkfs.{kind}"))
            .then(|| FlakeyFs::create(320, &format!("flakey-up-{kind}")))
    }

    /// The same with `ext2`: no journal to say that a flush failed.
    fn ext2(size_mb: u32) -> FlakeyFs {
        FlakeyFs::create(size_mb, "flakey-up-ext2")
    }

    /// The same with an `ext4` made without its journal.
    fn without_journal(size_mb: u32) -> FlakeyFs {
        FlakeyFs::create(size_mb, "flakey-up-nojournal")
    }

    /// The same with XFS; `None` where `mkfs.xfs` is not installed.
    fn xfs() -> Option<FlakeyFs> {
        installed("mkfs.xfs").then(|| FlakeyFs::create(320, "flakey-up-xfs"))
    }

    /// The same, with the `ext4` journal on a separate, healthy device:
    /// writes to the data device can fail without the journal aborting
    /// and the filesystem going read-only -- the case where a failed
    /// writeback is reported only through the writeback error mechanism.
    fn with_external_journal(size_mb: u32) -> FlakeyFs {
        FlakeyFs::create(size_mb, "flakey-up-extjournal")
    }

    fn create(size_mb: u32, verb: &str) -> FlakeyFs {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let scratch = scratch();
        let name = format!(
            "duet-ds-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let image = scratch.path().join("fs.img");
        let journal = scratch.path().join("journal.img");
        let mnt = scratch.path().join("mnt");
        let size = size_mb.to_string();
        let mut args = vec![verb, &name, image.to_str().unwrap()];
        if verb == "flakey-up-extjournal" {
            args.push(journal.to_str().unwrap());
        }
        args.extend([mnt.to_str().unwrap(), &size]);
        device(&args);
        FlakeyFs {
            _scratch: scratch,
            name,
            mnt,
            kind: verb.to_string(),
        }
    }

    fn mode(&self, mode: &str) {
        device(&["flakey-mode", &self.name, mode]);
    }

    /// Makes everything the test has set up on the device so far durable:
    /// the directories a job is about to write into existed long before
    /// the job, and a fault injected into the job must not be able to take
    /// them away as well.
    ///
    /// Without this the fixture's own `mkdir`s sit in the filesystem's
    /// journal until something commits it. Usually the job's first `fsync`
    /// does; when the device was cut before that, the remount came back
    /// without the destination directory and the check failed on the
    /// fixture, not on the engine -- once in CI, on a pull request that
    /// changed no code.
    fn settle(&self) {
        let sync = |dir: &Path| {
            // `lost+found` is root's; it is not part of the fixture.
            if let Ok(dir) = std::fs::File::open(dir) {
                dir.sync_all().expect("fsync a fixture directory");
            }
        };
        for entry in std::fs::read_dir(&self.mnt).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                sync(&entry.path());
            }
        }
        std::fs::File::open(&self.mnt)
            .unwrap()
            .sync_all()
            .expect("fsync the device's root directory");
    }

    /// The machine coming back: unmount, restore the device, replay the
    /// filesystem journal, mount.
    fn remount(&self) {
        device(&["flakey-remount", &self.name, self.mnt.to_str().unwrap()]);
    }
}

impl Drop for FlakeyFs {
    fn drop(&mut self) {
        let _ = Command::new("sudo")
            .args([
                "-n",
                SCRIPT,
                "flakey-down",
                &self.name,
                self.mnt.to_str().unwrap(),
            ])
            .status();
    }
}

// ------------------------------------------------- ENOSPC on a loop device

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn loop_device_copy_onto_a_full_filesystem_pauses_then_completes_when_space_is_freed() {
    let fs = LoopFs::new(16);
    crate::enospc::run_case("copy_pauses_then_completes", &fs.mnt);
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn loop_device_cross_device_move_onto_a_full_filesystem_keeps_every_file_it_could_not_copy() {
    let fs = LoopFs::new(16);
    crate::enospc::run_case("move_onto_full_filesystem_then_cancel", &fs.mnt);
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn loop_device_a_job_whose_journal_cannot_be_written_touches_nothing() {
    let fs = LoopFs::new(16);
    crate::enospc::run_case("journal_on_full_filesystem_touches_nothing", &fs.mnt);
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn loop_device_a_journal_that_fills_up_mid_job_stops_the_job_cleanly_and_resumes_later() {
    let fs = LoopFs::new(16);
    crate::enospc::run_case(
        "journal_filling_up_mid_job_stops_cleanly_and_resumes",
        &fs.mnt,
    );
}

/// Whether `tool` is there; if not, the case is skipped, unless
/// `DUET_REQUIRE_DRIVE_TOOLS=1` (set in CI) says that it must run.
#[track_caller]
fn installed(tool: &str) -> bool {
    let found = ["/usr/bin", "/usr/sbin", "/bin", "/sbin"]
        .iter()
        .any(|dir| Path::new(dir).join(tool).exists());
    let required = std::env::var_os("DUET_REQUIRE_DRIVE_TOOLS").is_some_and(|v| v == "1");
    assert!(
        found || !required,
        "DUET_REQUIRE_DRIVE_TOOLS=1 but {tool} is not installed"
    );
    found
}

/// Every kind of job on a real NTFS filesystem mounted with ntfs-3g, which
/// refuses `renameat2`'s flags: before the fallback every copy there failed
/// at its last step. Skipped where ntfs-3g is not installed; the same cases
/// run everywhere against `LocalFs` told to act like it
/// (`no_rename_flags`).
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn ntfs_3g_every_kind_of_job_works() {
    if !installed("ntfs-3g") || !installed("mkfs.ntfs") {
        eprintln!("skipped: ntfs-3g or mkfs.ntfs is not installed");
        return;
    }
    let scratch = scratch();
    let image = scratch.path().join("fs.img");
    let mnt = scratch.path().join("mnt");
    device(&[
        "ntfs-up",
        image.to_str().unwrap(),
        mnt.to_str().unwrap(),
        "128",
    ]);
    // Unmounted on drop, like any other.
    let fs = LoopFs {
        _scratch: scratch,
        mnt,
    };
    // The premise: a flag is refused, a plain rename is not.
    let (a, b) = (fs.mnt.join("a"), fs.mnt.join("b"));
    std::fs::write(&a, b"a").unwrap();
    let cwd = rustix::fs::CWD;
    let flag = rustix::fs::RenameFlags::NOREPLACE;
    let refused = rustix::fs::renameat_with(cwd, &a, cwd, &b, flag);
    assert_eq!(refused, Err(rustix::io::Errno::INVAL));
    std::fs::remove_file(&a).unwrap();
    crate::no_rename_flags::run_all(&fs.mnt);
    let mut world = World::new();
    world.root = fs.mnt.join("withdrawn");
    std::fs::create_dir(&world.root).unwrap();
    crate::sigkill_matrix::withdrawn_without_a_trace(&world);
    crate::drive_trash::run_hostile_trash(&fs.mnt);
}

/// The first thing done on a freshly mounted ntfs-3g drive is a copy into its
/// top folder, or a move out of it. That folder has another inode number until
/// somebody asks the driver, so nothing may look at the drive before the job;
/// with an owner given at mounting, the kernel would do so itself.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn ntfs_3g_a_job_in_the_top_folder_right_after_mounting() {
    if !installed("ntfs-3g") || !installed("mkfs.ntfs") {
        eprintln!("skipped: ntfs-3g or mkfs.ntfs is not installed");
        return;
    }
    let world = World::new();
    let here = world.root.join("here");
    write_file(&here.join("dir/file"), b"mine");
    let mount = || {
        let scratch = scratch();
        let (image, mnt) = (scratch.path().join("fs.img"), scratch.path().join("mnt"));
        let (image, at) = (image.to_str().unwrap(), mnt.to_str().unwrap());
        device(&["ntfs-up", image, at, "64", "no-owner"]);
        LoopFs {
            _scratch: scratch,
            mnt,
        }
    };
    let (options, cancel) = (PlanOptions::default, CancelToken::new());
    let run = |fs: &LoopFs, moving: bool, from: &Path, to: &Path| {
        let (sources, to) = ([vp(from)], vp(to));
        let (kind, plan) = if moving {
            let plan = block_on(plan_move(&LocalFs, &sources, &to, options(), &cancel));
            (JobKind::Move, plan)
        } else {
            let plan = block_on(plan_copy(&LocalFs, &sources, &to, options(), &cancel));
            (JobKind::Copy, plan)
        };
        let state = World::new();
        let report = crate::harness::run_job(
            Backend::Local.fs(),
            &state.state,
            JOB,
            kind,
            plan.unwrap(),
            8,
        );
        assert!(
            report.errors.is_empty(),
            "{:?}: {:?}",
            fs.mnt,
            report.errors
        );
    };

    let fs = mount();
    run(&fs, false, &here.join("dir"), &fs.mnt);
    assert_eq!(std::fs::read(fs.mnt.join("dir/file")).unwrap(), b"mine");
    let fs = mount();
    run(&fs, true, &here.join("dir"), &fs.mnt);
    assert_eq!(std::fs::read(fs.mnt.join("dir/file")).unwrap(), b"mine");
    run(&fs, true, &fs.mnt.join("dir"), &here);
    assert_eq!(std::fs::read(here.join("dir/file")).unwrap(), b"mine");
}

/// The trash of a drive that is pulled out before the job got to it, with the
/// file in the drive's top folder, which then is the job's only folder: a
/// resume waits, also when the mount point is gone as well.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn trashing_from_a_drives_top_folder_waits_for_the_drive() {
    let world = World::new();
    let fs = LoopFs::new(16);
    let file = fs.mnt.join("file");
    std::fs::write(&file, b"mine").unwrap();
    let (plan, entry) = crate::drive_trash::plan_trashing(&file, &world.state);
    assert!(entry.content_path.starts_with(&fs.mnt), "{entry:?}");
    let kind = JobKind::Delete { permanent: false };
    let report = crate::drive_trash::interrupted(kind, plan);
    assert!(block_on(duet_ops::prepare_resume(&LocalFs, &report, &world.state)).is_ok());
    device(&["loop-down", fs.mnt.to_str().unwrap()]);
    assert!(!file.exists());
    crate::drive_trash::assert_waits_for_the_drive(&report);
    std::fs::remove_dir(&fs.mnt).unwrap();
    crate::drive_trash::assert_waits_for_the_drive(&report);
    std::fs::create_dir(&fs.mnt).unwrap();
}

/// lowntfs-3g with `ignore_case`, where `a.txt` and `A.txt` are one entry
/// that may count two links (a short name): F2 from one to the other, told
/// to overwrite, must not call it a second hard link to delete, and must not
/// claim to have done what it has not.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn lowntfs_3g_another_case_is_not_another_file() {
    if !installed("lowntfs-3g") || !installed("mkfs.ntfs") {
        eprintln!("skipped: lowntfs-3g or mkfs.ntfs is not installed");
        return;
    }
    let scratch = scratch();
    let image = scratch.path().join("fs.img");
    let mnt = scratch.path().join("mnt");
    device(&[
        "ntfs-ignore-case-up",
        image.to_str().unwrap(),
        mnt.to_str().unwrap(),
        "64",
    ]);
    let fs = LoopFs {
        _scratch: scratch,
        mnt,
    };
    for name in ["a.txt", "a rather long name.txt"] {
        let (from, to) = (fs.mnt.join(name), fs.mnt.join(name.to_uppercase()));
        std::fs::write(&from, b"mine").unwrap();
        let options = PlanOptions {
            default_conflict: duet_ops::ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let step = Step::Rename {
            source: vp(&from),
            dest: vp(&to),
            conflict: Some(duet_ops::ConflictPolicy::Overwrite),
            depends_on: None,
        };
        let state = World::new();
        let report = crate::harness::run_job(
            std::sync::Arc::new(LocalFs),
            &state.state,
            JOB,
            JobKind::Move,
            duet_ops::Plan::new(vec![step], options),
            1,
        );
        let names: Vec<_> = std::fs::read_dir(&fs.mnt)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        eprintln!("{name}: {names:?} {report:?}");
        assert_eq!(names.len(), 1, "{names:?}");
        let renamed = names[0] == to.file_name().unwrap();
        let said = format!("{:?} {:?}", report.errors, report.skipped);
        assert_eq!(
            report.errors.is_empty() && report.skipped.is_empty(),
            renamed
        );
        assert!(!said.contains("delete one"), "{said}");
        assert_eq!(std::fs::read(&from).unwrap(), b"mine");
        std::fs::remove_file(&from).unwrap();
    }
}

/// The trash of an ext4 drive: made, used again, listed; and one that
/// somebody prepared.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn ext4_trash_works_and_a_prepared_one_reaches_nothing() {
    let fs = LoopFs::new(64);
    crate::drive_trash::run_trash_twice(&fs.mnt);
    crate::drive_trash::run_hostile_trash(&fs.mnt);
    // Swapped in where Duet's own trash was: refused, and nothing outside
    // gets another mode.
    let world = World::new();
    use std::os::unix::fs::PermissionsExt as _;
    let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
    let before = mode(&world.root);
    let trash = fs
        .mnt
        .join(format!(".Trash-{}", rustix::process::getuid().as_raw()));
    std::fs::remove_dir(trash.join("files")).unwrap();
    std::os::unix::fs::symlink(&world.root, trash.join("files")).unwrap();
    std::fs::write(fs.mnt.join("f"), b"f").unwrap();
    let mode_home = duet_ops::DeleteMode::Trash {
        data_home: vp(&world.state),
    };
    let planned = block_on(duet_ops::plan_delete(
        &LocalFs,
        &[vp(&fs.mnt.join("f"))],
        mode_home,
        PlanOptions::default(),
        &duet_ops::CancelToken::new(),
    ));
    assert!(planned.is_err(), "{planned:?}");
    assert_eq!(mode(&world.root), before);
    assert!(fs.mnt.join("f").exists());
}

/// The trash of a drive that keeps no permissions and ignores `chmod`:
/// used a second time and listed, though it cannot be made private.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn fat_trash_works_more_than_once() {
    for kind in ["vfat", "exfat"] {
        if !installed(&format!("mkfs.{kind}")) {
            eprintln!("skipped: mkfs.{kind} is not installed");
            continue;
        }
        let scratch = scratch();
        let image = scratch.path().join("fs.img");
        let mnt = scratch.path().join("mnt");
        device(&[
            "fat-up",
            image.to_str().unwrap(),
            mnt.to_str().unwrap(),
            "64",
            kind,
        ]);
        let fs = LoopFs {
            _scratch: scratch,
            mnt,
        };
        eprintln!("case {kind}");
        crate::drive_trash::run_trash_twice(&fs.mnt);
    }
}

/// Reads `path` as the device has it, not as the page cache does: a page
/// whose writeback failed stays in the cache, clean and readable, so only
/// a read after dropping it shows what was really written. `None` if the
/// file cannot be read at all.
fn read_from_device(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed).ok()?;
    std::fs::read(path).ok()
}

/// `ENOSPC` that no `write` sees. The destination is a 128 MiB `ext4`
/// whose image lives on a 32 MiB `ext4`: every `write` into the page cache
/// finds room (the destination's own accounting says there is plenty), and
/// it is writing back to the image that runs out. The first place the
/// engine can learn of it is the sync window's `syncfs`. Batched
/// durability must then (a) not report a clean finish, (b) never journal
/// a copy as done whose bytes did not reach the device, and (c) never
/// leave a file under its final name that is not whole on the device.
///
/// What this probably does *not* exercise is a writeback error consumed by
/// an earlier flush (the case the per-file check exists for): with the
/// journal on the failing device, `jbd2` aborts at the first failed write
/// and every later flush reports the abort. That case is
/// `dm_flakey_a_writeback_error_reported_to_another_flush_still_fails_the_copy`.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn loop_device_enospc_at_writeback_surfaces_at_the_window_flush_and_publishes_no_short_copy() {
    let outer = LoopFs::new(32);
    // Declared after `outer`, so it is unmounted first.
    let inner = LoopFs::new_in(&outer.mnt, 128);
    let world = World::new();
    let src = world.root.join("src");
    // 40 MiB: more than the image's filesystem can hold, a third of what
    // the destination believes it has.
    for i in 0..80u64 {
        write_file(
            &src.join(format!("f{i:02}.bin")),
            &pattern(300 + i, 512 * 1024),
        );
    }
    let dst = inner.mnt.join("dst");
    std::fs::create_dir_all(&dst).unwrap();
    let plan = block_on(plan_copy(
        &LocalFs,
        &[vp(&src)],
        &vp(&dst),
        PlanOptions::default(),
        &CancelToken::new(),
    ))
    .unwrap();
    assert_eq!(plan.options.durability, Durability::Batched);

    let mut running =
        crate::enospc::Running::start(&world.state, JOB, JobKind::Copy, plan.clone()).unwrap();
    let paused = running.paused_for_space_or_finished();
    if paused {
        // Nothing frees space on the image's filesystem; the user gives up.
        running.control.cancel();
    }
    let report = running.finish();
    let outer_free = block_on(LocalFs.volume_stats(&vp(&outer.mnt)))
        .map(|stats| stats.available_bytes)
        .unwrap_or(0);
    assert!(
        paused || !report.errors.is_empty(),
        "40 MiB were copied onto a device that holds less, and the job reported a clean \
         finish ({report:?}). Either the flush did not report the failed writeback, or the rig \
         did not run out of space ({outer_free} bytes still free under the image)"
    );

    let statuses = step_statuses(&plan, &read_journal(&world.state, JOB));
    let mut published_whole = 0;
    for (i, step) in plan.steps.iter().enumerate() {
        let Step::CopyFile { source, dest, .. } = step else {
            continue;
        };
        let want = std::fs::read(real(source)).unwrap();
        let on_device = read_from_device(&real(dest));
        if matches!(statuses[i], StepStatus::Succeeded) {
            assert_eq!(
                on_device.as_deref(),
                Some(want.as_slice()),
                "step {i} is journaled as copied, but {dest} is not whole on the device"
            );
        }
        if let Some(got) = on_device {
            assert!(
                got == want,
                "{dest} is under its final name but holds {} of {} bytes correctly on the device",
                got.iter().zip(&want).take_while(|(a, b)| a == b).count(),
                want.len()
            );
            published_whole += 1;
        }
    }
    assert!(
        published_whole < 80,
        "every file arrived whole: the device never ran out of space, so this run proves nothing"
    );
}

// ----------------------------------------------------------- bind mount

/// A directory bind-mounted at a second path, unmounted on drop.
struct BindMount {
    mnt: PathBuf,
}

impl BindMount {
    fn new(src: &Path, mnt: &Path) -> BindMount {
        std::fs::create_dir_all(mnt).unwrap();
        device(&["bind-up", src.to_str().unwrap(), mnt.to_str().unwrap()]);
        BindMount {
            mnt: mnt.to_path_buf(),
        }
    }
}

impl Drop for BindMount {
    fn drop(&mut self) {
        let _ = Command::new("sudo")
            .args(["-n", SCRIPT, "bind-down", self.mnt.to_str().unwrap()])
            .status();
    }
}

/// A move from a directory onto the same directory bind-mounted
/// elsewhere, with Overwrite: `rename(2)` across the two mount points
/// fails with `EXDEV`, so without the planner's same-file guard the move
/// would copy each file onto itself and then remove the source -- the only
/// copy. The plan must be refused and the files left alone.
#[test]
#[ignore = "needs root (bind mount): run by CI's data-safety (privileged) job"]
fn bind_mount_move_of_a_file_onto_itself_is_refused_and_loses_nothing() {
    let scratch = scratch();
    let src = scratch.path().join("src");
    write_file(&src.join("a.bin"), &pattern(30, 4096));
    write_file(&src.join("tree/b.bin"), &pattern(31, 4096));
    let bind = BindMount::new(&src, &scratch.path().join("bind"));
    let overwrite = || PlanOptions {
        default_conflict: duet_ops::ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    for source in [src.join("a.bin"), src.join("tree")] {
        let result = block_on(plan_move(
            &LocalFs,
            std::slice::from_ref(&vp(&source)),
            &vp(&bind.mnt),
            overwrite(),
            &CancelToken::new(),
        ));
        assert!(
            matches!(result, Err(duet_ops::PlannerError::SameFile { .. })),
            "{}: a move onto itself through a bind mount must be refused, got {result:?}",
            source.display()
        );
    }
    assert_eq!(std::fs::read(src.join("a.bin")).unwrap(), pattern(30, 4096));
    assert_eq!(
        std::fs::read(src.join("tree/b.bin")).unwrap(),
        pattern(31, 4096)
    );
}

/// A drive unmounted under a paused job, for real: a directory on another
/// filesystem bind-mounted at a mount point the user owns, so that once it
/// is unmounted the mount point is an empty, writable directory on the
/// filesystem underneath -- an `fstab` disk at `~/backup`. The job is
/// paused mid-way, the mount taken away while it holds nothing on it, and
/// resumed. The device guard (`duet_ops`'s `anchor` module) must stop it:
/// nothing may land in the directory underneath, no source may be
/// removed, and once the drive is back "re-run failed" finishes the job.
/// `unmount::` covers the same ground unprivileged, with a simulated drive.
#[test]
#[ignore = "needs root (bind mount): run by CI's data-safety (privileged) job"]
fn bind_mount_unmounted_under_a_paused_copy_or_move_lands_nothing_underneath() {
    use std::sync::Arc;

    use duet_ops::{ExecutionControl, JobEvent, plan_from_report};

    use crate::harness::{RESUME_JOB, run_job, tempdir_on_another_device};
    use crate::unmount::{Device, DeviceFs, run_controlled};

    for kind in [JobKind::Copy, JobKind::Move] {
        let world = World::new();
        let drive = tempdir_on_another_device(&world.root);
        let drive_dir = drive.path().canonicalize().unwrap();
        let mnt = world.root.join("mnt");
        let mut mounted = Some(BindMount::new(&drive_dir, &mnt));
        let src = world.root.join("src");
        let file = |i: u64| PathBuf::from(format!("d{}/f{i:02}.bin", i % 3));
        for i in 0..24u64 {
            write_file(&src.join(file(i)), &pattern(900 + i, 64 * 1024));
        }
        let cancel = CancelToken::new();
        let plan = match kind {
            JobKind::Move => block_on(plan_move(
                &LocalFs,
                &[vp(&src)],
                &vp(&mnt),
                PlanOptions::default(),
                &cancel,
            )),
            _ => block_on(plan_copy(
                &LocalFs,
                &[vp(&src)],
                &vp(&mnt),
                PlanOptions::default(),
                &cancel,
            )),
        }
        .unwrap();
        assert!(
            plan.anchors
                .iter()
                .any(|anchor| anchor.path == vp(&mnt) && anchor.mount_root),
            "{kind:?}: the mount point must be anchored as a mount root: {:?}",
            plan.anchors
        );
        let before = Tree::capture(std::slice::from_ref(&src));

        // `LocalFs` underneath (no path here is a simulated drive), only so
        // the bind mount can be taken away at the job's next probe.
        let fs = Arc::new(DeviceFs::new(Device::Mounted));
        let control = ExecutionControl::new();
        let mut completed = 0;
        let mut unmounted = false;
        let report = run_controlled(
            fs.clone(),
            &world,
            kind,
            plan.clone(),
            control.clone(),
            |event| match event {
                JobEvent::StepCompleted { .. } if !unmounted => {
                    completed += 1;
                    if completed == 8 {
                        control.pause();
                    }
                }
                JobEvent::Paused { .. } if !unmounted => {
                    unmounted = true;
                    // The drive goes away (`bind-down`) at the job's next
                    // look at it, whenever that is: no sleeping on the hope
                    // that the job has gone quiet.
                    let bind = mounted.take();
                    fs.at_next_probe(move || drop(bind));
                    control.resume();
                }
                _ => {}
            },
        );
        assert!(
            unmounted,
            "{kind:?}: the job ended before it was paused: {report:?}"
        );
        assert!(
            report
                .errors
                .iter()
                .any(|failure| failure.message.contains("is no longer on the drive")),
            "{kind:?}: the job must stop on the unmounted destination: {:#?}",
            report.errors
        );
        let underneath: Vec<_> = std::fs::read_dir(&mnt).unwrap().collect();
        assert!(
            underneath.is_empty(),
            "{kind:?}: the job wrote into the directory underneath the mount point: \
             {underneath:?}"
        );
        let after = Tree::capture(&[src.clone(), drive_dir.clone()]);
        assert!(after.partials().is_empty(), "{:?}", after.partials());
        check_no_content_lost(&before, &after, &[]).unwrap_or_else(|why| panic!("{why}"));
        if kind == JobKind::Move {
            for i in 0..24u64 {
                assert!(
                    src.join(file(i)).exists(),
                    "a source was removed after the destination went away"
                );
            }
        }

        // The drive is back: re-running what failed finishes the job.
        let _mounted = BindMount::new(&drive_dir, &mnt);
        let finished = run_job(
            Arc::new(LocalFs),
            &world.state,
            RESUME_JOB,
            kind,
            plan_from_report(&plan, &report),
            1,
        );
        assert!(finished.errors.is_empty(), "{kind:?}: {finished:?}");
        for i in 0..24u64 {
            assert_eq!(
                std::fs::read(mnt.join("src").join(file(i))).unwrap(),
                pattern(900 + i, 64 * 1024)
            );
            assert_eq!(src.join(file(i)).exists(), kind == JobKind::Copy);
        }
    }
}

// ------------------------------------------------------------- dm-flakey

/// Forty 256 KiB files in a few directories, to be moved onto the device.
fn move_onto(world: &World, device_root: &Path) -> (Scenario, PathBuf) {
    let src = world.root.join("src");
    for i in 0..40u64 {
        write_file(
            &src.join(format!("d{}/f{i:02}.bin", i % 4)),
            &pattern(700 + i, 256 * 1024),
        );
    }
    // And a link beside every tenth file (FR-OPS-01): a link has no
    // content to lose, but it is an entry, and a move that removed the old
    // one before the new one was on the platter would lose it. Its text is too
    // long for the inode (59 bytes on ext2 and ext4), so that every link needs
    // a block of its own.
    for i in (0..40u64).step_by(10) {
        std::os::unix::fs::symlink(
            format!("{}f{i:02}.bin", "./".repeat(40)),
            src.join(format!("d{}/link{i:02}", i % 4)),
        )
        .unwrap();
    }
    let dst = device_root.join("dst");
    std::fs::create_dir_all(&dst).unwrap();
    let plan = block_on(plan_move(
        &LocalFs,
        &[vp(&src)],
        &vp(&dst),
        PlanOptions::default(),
        &CancelToken::new(),
    ))
    .unwrap();
    (Scenario::planned(JobKind::Move, plan), dst)
}

/// Blocks until the job's journal holds at least `records` records.
fn wait_for_journal(state: &Path, records: usize) {
    let journal = state.join("jobs").join(format!("{JOB}.journal"));
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let have = std::fs::read(&journal)
            .map(|bytes| bytes.iter().filter(|b| **b == b'\n').count())
            .unwrap_or(0);
        if have >= records {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the job never got {records} records into its journal (has {have})"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The one thing that must hold whatever the device did: every file that
/// existed before the move still exists, whole, under a real name -- at
/// its source or at its destination. (A truncated destination does not
/// count: it is a different content, so its source had better still be
/// there.)
#[track_caller]
fn assert_every_file_survives(before: &Tree, world: &World, dst: &Path, context: &str) {
    let mut roots = world.roots();
    roots.push(dst.to_path_buf());
    let after = Tree::capture(&roots);
    check_no_content_lost(before, &after, &[]).unwrap_or_else(|why| panic!("{context}: {why}"));
    // Likewise every symlink: still at its source, or at its destination,
    // with the text it had.
    let src = world.root.join("src");
    for (path, node) in &before.nodes {
        if !matches!(node, crate::model::Node::Symlink { .. }) {
            continue;
        }
        let Ok(relative) = path.strip_prefix(&src) else {
            continue;
        };
        let arrived = dst.join("src").join(relative);
        assert!(
            after.get(path) == Some(node) || after.get(&arrived) == Some(node),
            "{context}: the symlink {} is at neither its source nor its destination \
             (source: {:?}, destination: {:?})",
            path.display(),
            after.get(path),
            after.get(&arrived)
        );
    }
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_device_disappearing_mid_move_loses_no_file() {
    device_disappears_mid_move(|| FlakeyFs::new(64), true, 2);
}

/// The same on `ext2`, and on `ext4` made without a journal, with more
/// copies at a time: there a new file is accepted whether or not the device
/// is still there. Until 2026-12-24 about one run in seven lost files.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_an_ext_drive_without_a_journal_disappearing_mid_move_loses_no_file() {
    device_disappears_mid_move(|| FlakeyFs::ext2(64), false, 8);
    device_disappears_mid_move(|| FlakeyFs::without_journal(64), false, 8);
}

/// The same with a FAT32 memory stick. FAT keeps a file's size and first
/// block in its directory entry and writes an empty one on a rename, does
/// not commit a new folder with the files in it, and forgets a failed
/// flush once it was reported: until 2026-12-24 every run of this lost
/// files.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_memory_stick_disappearing_mid_move_loses_no_file() {
    device_disappears_mid_move(|| FlakeyFs::vfat(64), false, 2);
}

/// The kernel behaviour both tests above meet by chance, met on purpose:
/// a file is renamed, the device goes, and *another* flush is told so. The
/// next flush of the same folder finds nothing left to wait for, and on
/// `ext4` succeeds. Asked whether the new name is durable, `LocalFs` must
/// still say no.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_a_flush_answered_from_a_failed_commit_is_not_believed() {
    for fs in [
        FlakeyFs::new(64),
        FlakeyFs::vfat(64),
        FlakeyFs::ext2(64),
        FlakeyFs::without_journal(64),
    ] {
        let (staged, published) = (fs.mnt.join("staged"), fs.mnt.join("published"));
        write_file(&staged, &pattern(77, 64 * 1024));
        std::fs::File::open(&staged).unwrap().sync_all().unwrap();
        fs.settle();
        std::fs::rename(&staged, &published).unwrap();
        fs.mode("error");
        let flush = || std::fs::File::open(&fs.mnt).unwrap().sync_all();
        let first = flush();
        assert!(
            first.is_err(),
            "the device was not gone: this proves nothing"
        );
        println!("the next flush of the folder answers {:?}", flush());
        let answer = block_on(LocalFs.sync_published(&vp(&published)));
        assert!(
            answer.is_err(),
            "a name that never reached the device was called durable"
        );
    }
}

/// Empty folders of a move whose device disappears are, like files, still
/// at the source or on the device. Until 2026-12-24 the source's were
/// removed although nothing had arrived.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_device_disappearing_mid_move_loses_no_empty_folder() {
    for make in [
        (|| FlakeyFs::new(64)) as fn() -> FlakeyFs,
        || FlakeyFs::vfat(64),
        || FlakeyFs::ext2(64),
    ] {
        for records in [4, 20, 60, 120] {
            let fs = make();
            let world = World::new();
            let src = world.root.join("src");
            for i in 0..20 {
                std::fs::create_dir_all(src.join(format!("d{}/empty{i}", i % 4))).unwrap();
            }
            let (scenario, dst) = move_onto(&world, &fs.mnt);
            fs.settle();
            let child = Child::spawn(&world, &scenario.spec(&world, Backend::Local), None);
            wait_for_journal(&world.state, records);
            fs.mode("error");
            assert!(matches!(child.wait(), ChildEnd::Finished(_)));
            fs.remount();
            for i in 0..20 {
                let name = format!("d{}/empty{i}", i % 4);
                assert!(
                    src.join(&name).is_dir() || dst.join("src").join(&name).is_dir(),
                    "{name} is gone ({}, device gone after {records} journal records)",
                    fs.kind
                );
            }
        }
    }
}

/// A move that replaces files on a device that disappears. Whatever became
/// of the file that was there: the one that was to replace it is whole, at
/// its source or at the destination.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_device_disappearing_mid_overwriting_move_loses_no_file() {
    for make in [(|| FlakeyFs::new(64)) as fn() -> FlakeyFs, || {
        FlakeyFs::vfat(64)
    }] {
        for records in [4, 60, 100] {
            let fs = make();
            let world = World::new();
            let (mut scenario, dst) = move_onto(&world, &fs.mnt);
            scenario.plan.options.default_conflict = duet_ops::ConflictPolicy::Overwrite;
            let there = |i: u64| dst.join(format!("src/d{}/f{i:02}.bin", i % 4));
            for i in 0..40 {
                write_file(&there(i), &pattern(7000 + i, 8 * 1024));
            }
            assert!(Command::new("sync").status().unwrap().success());
            let child = Child::spawn(&world, &scenario.spec(&world, Backend::Local), None);
            wait_for_journal(&world.state, records);
            fs.mode("error");
            assert!(matches!(child.wait(), ChildEnd::Finished(_)));
            fs.remount();
            assert_every_file_is_whole_somewhere(
                &world,
                &dst,
                &format!("overwriting, device gone after {records} journal records"),
            );
        }
    }
}

/// The process dies in the middle of a move, then the device goes with
/// whatever was not on it yet, and then the job is resumed. (On FAT the
/// resume may be refused: the folder has another inode number after a
/// remount.)
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_crash_then_device_loss_then_resume_loses_no_file() {
    for (make, always_resumes) in [
        ((|| FlakeyFs::new(64)) as fn() -> FlakeyFs, true),
        (|| FlakeyFs::vfat(64), false),
    ] {
        for records in [20, 60, 100, 160] {
            let fs = make();
            let world = World::new();
            let (scenario, dst) = move_onto(&world, &fs.mnt);
            fs.settle();
            let mut spec = scenario.spec(&world, Backend::Local);
            spec.linger = true;
            let mut child = Child::spawn(&world, &spec, None);
            wait_for_journal(&world.state, records);
            child.kill();
            assert!(matches!(child.wait(), ChildEnd::Killed));
            fs.mode("error");
            fs.remount();
            let context = format!("killed after {records} journal records");
            assert_every_file_is_whole_somewhere(&world, &dst, &context);
            let Some(report) = world.scan(JOB) else {
                continue;
            };
            match block_on(duet_ops::prepare_resume(&LocalFs, &report, &world.state)) {
                Ok(_) => {
                    let resumed = crate::harness::resume(&world, Backend::Local, &report);
                    let errors = resumed.report.map(|report| report.errors);
                    assert!(
                        errors.as_ref().is_none_or(|errors| errors.is_empty()),
                        "{context}: {errors:?}"
                    );
                }
                Err(e) => assert!(!always_resumes, "{context}: {e}"),
            }
            assert_every_file_is_whole_somewhere(&world, &dst, &format!("{context}, resumed"));
        }
    }
}

/// A copy that took the last room of an XFS is on disk and has to be called
/// so, although there is no room to ask the filesystem for a change. One
/// whose device is gone still is not.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_a_file_on_a_full_filesystem_is_durable_until_the_device_goes() {
    use std::io::Write;
    for fs in [FlakeyFs::xfs(), Some(FlakeyFs::new(16))]
        .into_iter()
        .flatten()
    {
        let (staged, published) = (fs.mnt.join("staged"), fs.mnt.join("published"));
        write_file(&staged, &pattern(80, 64 * 1024));
        std::fs::File::open(&staged).unwrap().sync_all().unwrap();
        std::fs::rename(&staged, &published).unwrap();
        write_file(&staged, &pattern(81, 64 * 1024));
        std::fs::File::open(&staged).unwrap().sync_all().unwrap();
        let mut full = false;
        for (i, size) in [1 << 20, 4096, 1].into_iter().enumerate() {
            let block = vec![7u8; size];
            for n in 0..100_000 {
                let filler = std::fs::File::create(fs.mnt.join(format!("filler{i}-{n}")));
                let wrote = filler.and_then(|mut f| {
                    f.write_all(&block)?;
                    f.sync_all()
                });
                if let Err(e) = wrote {
                    assert_eq!(e.raw_os_error(), Some(28), "{e}");
                    full = true;
                    break;
                }
            }
        }
        assert!(full, "never full: this proves nothing");
        let on = &fs.kind;
        let answer = block_on(LocalFs.sync_published(&vp(&published)));
        assert!(answer.is_ok(), "{on}: {answer:?}");
        fs.mode("error");
        // Published after the device went: nothing may call that durable.
        let late = fs.mnt.join("late");
        if std::fs::rename(&staged, &late).is_ok() {
            let answer = block_on(LocalFs.sync_published(&vp(&late)));
            assert!(
                answer.is_err(),
                "{on}: believed although the device is gone"
            );
        }
    }
}

/// "Done" means on the device: a stick (or disk) pulled out the moment a
/// plain copy, or a move, reported a clean finish has every file whole under
/// its final name, every empty folder, and every link the filesystem can
/// hold. The same for a copy over older files. On FAT every file came back
/// empty until 2026-12-24; without a journal the links were missing.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_a_device_pulled_out_right_after_a_copy_is_done_has_all_of_it() {
    let mut damage: Vec<String> = Vec::new();
    for (make, links) in [
        (
            (|| Some(FlakeyFs::vfat(64))) as fn() -> Option<FlakeyFs>,
            false,
        ),
        (|| Some(FlakeyFs::exfat(64)), false),
        (|| Some(FlakeyFs::new(64)), true),
        (|| Some(FlakeyFs::ext2(64)), true),
        (|| Some(FlakeyFs::without_journal(64)), true),
        (|| FlakeyFs::ntfs_3g(64), true),
        (|| FlakeyFs::ntfs3(64), true),
        (|| FlakeyFs::big("xfs"), true),
        (|| FlakeyFs::big("btrfs"), true),
        (|| FlakeyFs::big("f2fs"), true),
    ] {
        // Few links are flushed one by one, many together. `killed`: the job
        // is killed on the way, and it is its resume that says "done".
        for (durability, moves, many, over, killed) in [
            (Durability::Batched, false, false, false, None),
            (Durability::Batched, false, true, false, None),
            (Durability::Batched, false, true, false, Some(12)),
            (Durability::PerFile, false, false, false, None),
            (Durability::Batched, true, false, false, None),
            (Durability::Batched, true, true, false, None),
            (Durability::Batched, true, true, false, Some(12)),
            (Durability::Batched, false, false, true, None),
            (Durability::Batched, true, false, true, None),
        ] {
            let case = format!(
                "{durability:?}, move: {moves}, many links: {many}, over: {over}, killed: {killed:?}"
            );
            let Some(fs) = make() else {
                eprintln!("skipped: no tool to make this one: {case}");
                break;
            };
            let world = World::new();
            let src = world.root.join("src");
            let mut empties = vec!["empty".to_string(), "d0/inner/empty".to_string()];
            // Enough of them that a folder's list has a block of its own.
            empties.extend((0..if many { 60 } else { 0 }).map(|i| format!("d1/empty folder {i}")));
            for empty in &empties {
                std::fs::create_dir_all(src.join(empty)).unwrap();
            }
            let links: Vec<String> = (0..if many { 40 } else { 2 })
                .filter(|_| links)
                .map(|i| format!("d0/{}link{i}", if i % 2 == 0 { "" } else { "inner/" }))
                .collect();
            for link in &links {
                std::os::unix::fs::symlink("nowhere", src.join(link)).unwrap();
            }
            let (mut scenario, src, dst) = copy_onto(&world, &fs.mnt);
            let whole: Vec<_> = (0..40u64)
                .map(|i| format!("d{}/f{i:02}.bin", i % 4))
                .map(|name| (std::fs::read(src.join(&name)).unwrap(), name))
                .collect();
            if over {
                for (content, name) in &whole {
                    write_file(&dst.join(name), &vec![b'o'; content.len() / 2]);
                }
                assert!(Command::new("sync").status().unwrap().success());
            }
            if moves || over {
                let options = PlanOptions {
                    default_conflict: duet_ops::ConflictPolicy::Overwrite,
                    ..PlanOptions::default()
                };
                let (from, to) = ([vp(&src)], vp(dst.parent().unwrap()));
                let cancel = CancelToken::new();
                scenario = if moves {
                    let plan = block_on(plan_move(&LocalFs, &from, &to, options, &cancel));
                    Scenario::planned(JobKind::Move, plan.unwrap())
                } else {
                    let plan = block_on(plan_copy(&LocalFs, &from, &to, options, &cancel));
                    Scenario::planned(JobKind::Copy, plan.unwrap())
                };
            }
            scenario.plan.options.durability = durability;
            fs.settle();
            let spec = scenario.spec(&world, Backend::Local);
            let report = if let Some(step) = killed {
                crash_at(&world, &spec, &format!("step.after_effect@{step}"));
                let report = world.scan(JOB).expect("a journal was written");
                resume(&world, Backend::Local, &report)
                    .report
                    .expect("work was left")
            } else {
                let ChildEnd::Finished(report) = Child::spawn(&world, &spec, None).wait() else {
                    panic!("the child was killed");
                };
                report
            };
            // Before Linux 6.8 a resume cannot tell that this is still the same
            // mount, and leaves every source of a move.
            let mount = block_on(LocalFs.device_of(&vp(&fs.mnt))).unwrap().mount_id;
            let stays = moves
                && killed.is_some()
                && !block_on(LocalFs.journal_is_certain(&vp(&fs.mnt)))
                && mount.is_none_or(|id| id < 1 << 31);
            fs.mode("error");
            let mut found = |what: &str, lost: Vec<&String>| {
                if !lost.is_empty() {
                    damage.push(format!("{what} {lost:?} ({}, {case})", fs.kind));
                }
            };
            if !report.errors.is_empty() || report.skipped.is_empty() == stays {
                found(&format!("{report:?}"), vec![&fs.kind]);
            }
            fs.remount();
            let files = whole.iter().filter(|(content, name)| {
                std::fs::read(dst.join(name)).ok().as_ref() != Some(content)
            });
            found("files", files.map(|(_, name)| name).collect());
            let lost = empties.iter().filter(|e| !dst.join(e).is_dir());
            found("folders", lost.collect());
            let lost = links.iter().filter(|link| {
                !std::fs::read_link(dst.join(link)).is_ok_and(|to| to == Path::new("nowhere"))
            });
            found("links", lost.collect());
            assert_eq!(src.exists(), !moves || stays, "{case}");
        }
    }
    assert!(damage.is_empty(), "{}", damage.join("\n"));
}

/// A stick that stops taking writes while plain copies are being made final
/// and then works again: no copy the job calls done is damaged, and every
/// damaged file under a final name is one the report names as failed.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_stick_that_fails_writes_mid_copy_names_every_damaged_file() {
    for make in [
        (|| Some(FlakeyFs::vfat(64))) as fn() -> Option<FlakeyFs>,
        || Some(FlakeyFs::exfat(64)),
        || FlakeyFs::ntfs_3g(64),
    ] {
        let mut failed = 0;
        for records in [20, 50, 90] {
            let Some(fs) = make() else {
                eprintln!("skipped: ntfs-3g is not installed");
                failed = 1;
                break;
            };
            let world = World::new();
            let (scenario, src, dst) = copy_onto(&world, &fs.mnt);
            fs.settle();
            let child = Child::spawn(&world, &scenario.spec(&world, Backend::Local), None);
            wait_for_journal(&world.state, records);
            fs.mode("error_writes");
            let ChildEnd::Finished(report) = child.wait() else {
                panic!("the child was killed");
            };
            let withdrawn = |e: &&duet_ops::StepFailure| e.message.contains("removed again");
            eprintln!(
                "{}: cut after {records} records, {} failed, {} of them withdrawn",
                fs.kind,
                report.errors.len(),
                report.errors.iter().filter(withdrawn).count()
            );
            fs.remount();
            for i in 0..40u64 {
                let name = format!("d{}/f{i:02}.bin", i % 4);
                let at = dst.join(&name);
                let whole = std::fs::read(&at).ok() == std::fs::read(src.join(&name)).ok();
                let named = report
                    .errors
                    .iter()
                    .any(|e| e.path.as_ref() == Some(&vp(&at)));
                failed += u32::from(named);
                assert!(
                    whole || named,
                    "{name} is damaged or missing and the report does not say so (cut after \
                     {records} records): {report:?}"
                );
            }
        }
        assert!(failed > 0, "no write failed: this proves nothing");
    }
}

/// A rename on FAT writes the new name into another sector than the old one
/// was in, or not, depending on what else is in the folder. Whichever it
/// is: once `LocalFs` calls the name durable, a stick pulled out has the
/// file under that name and no other. (A folder's `fsync` alone left it
/// under the scratch name.)
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_a_name_called_durable_on_a_stick_is_the_only_one_there() {
    for make in [(|| FlakeyFs::vfat(64)) as fn() -> FlakeyFs, || {
        FlakeyFs::exfat(64)
    }] {
        let fs = make();
        for others in 0..10 {
            let dir = fs.mnt.join(format!("d{others}"));
            let staged = dir.join(".duet-partial-1391-1798140469389940969-0-f39.bin");
            let published = dir.join("a rather long name, over several slots.bin");
            let content = pattern(79, 64 * 1024);
            write_file(&staged, &content);
            for i in 0..others {
                write_file(&dir.join(format!("P{i}")), b"");
            }
            assert!(Command::new("sync").status().unwrap().success());
            std::fs::rename(&staged, &published).unwrap();
            block_on(LocalFs.sync_published(&vp(&published))).unwrap();
            fs.mode("error");
            fs.remount();
            assert_eq!(
                std::fs::read(&published).ok().as_ref(),
                Some(&content),
                "with {others} other files in the folder"
            );
            assert!(!staged.exists(), "with {others} other files in the folder");
        }
    }
}

/// `syncfs` on FAT and exFAT, which the batched copy relies on: a directory
/// entry that could not be written is reported.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_whole_flush_of_a_stick_reports_an_entry_it_could_not_write() {
    for fs in [FlakeyFs::vfat(64), FlakeyFs::exfat(64)] {
        let (staged, published) = (fs.mnt.join("staged"), fs.mnt.join("published"));
        write_file(&staged, &pattern(78, 64 * 1024));
        std::fs::File::open(&staged).unwrap().sync_all().unwrap();
        std::fs::rename(&staged, &published).unwrap();
        fs.mode("error_writes");
        assert!(block_on(LocalFs.sync_fs(&vp(&fs.mnt))).is_err());
        fs.mode("allow");
    }
}

/// [`assert_every_file_survives`] for [`move_onto`]'s files on a
/// filesystem without a journal: every one is whole at its source or at
/// its destination. There, a file that was being written or flushed when
/// the device went -- a scratch file, or one that had just got its final
/// name -- can come back with a broken block chain, which reads as an error
/// (and cannot even be removed). That is a file which is not there; what
/// must hold is that it is never the only copy.
#[track_caller]
fn assert_every_file_is_whole_somewhere(world: &World, dst: &Path, context: &str) {
    for i in 0..40u64 {
        let name = format!("src/d{}/f{i:02}.bin", i % 4);
        let content = pattern(700 + i, 256 * 1024);
        let whole = |root: &Path| std::fs::read(root.join(&name)).is_ok_and(|got| got == content);
        assert!(
            whole(&world.root) || whole(dst),
            "{context}: {name} is whole at neither its source (there: {}) nor its destination \
             (there: {})",
            world.root.join(&name).exists(),
            dst.join(&name).exists()
        );
    }
}

/// Moves files onto the device `make` creates and takes it away before the
/// job starts (0) and at three different depths into it. `journal`: whether
/// its filesystem has one, and so must come back with every file readable.
fn device_disappears_mid_move(make: impl Fn() -> FlakeyFs, journal: bool, concurrency: usize) {
    for records in [0, 20, 60, 120] {
        let fs = make();
        let world = World::new();
        let (scenario, dst) = move_onto(&world, &fs.mnt);
        fs.settle();
        let before = world.capture();
        let spec = ChildSpec {
            concurrency,
            ..scenario.spec(&world, Backend::Local)
        };
        let child = if records == 0 {
            fs.mode("error");
            Child::spawn(&world, &spec, None)
        } else {
            let child = Child::spawn(&world, &spec, None);
            wait_for_journal(&world.state, records);
            fs.mode("error");
            child
        };
        // The job must *end* -- in errors -- not hang on a dead device.
        let report = match child.wait() {
            ChildEnd::Finished(report) => report,
            ChildEnd::Killed => panic!("the child was killed"),
        };
        let context = format!("device gone after {records} journal records");
        // With the device still gone: nothing that was at the source and
        // is no longer there may be missing from the page cache's view.
        fs.remount();
        if journal {
            assert_every_file_survives(&before, &world, &dst, &context);
        } else {
            assert_every_file_is_whole_somewhere(&world, &dst, &context);
        }
        // A job that lost its device must not have reported a clean
        // finish unless everything really arrived.
        if report.errors.is_empty() && report.skipped.is_empty() {
            let after = Tree::capture(std::slice::from_ref(&dst));
            assert_eq!(
                after
                    .nodes
                    .values()
                    .filter(|node| matches!(node, crate::model::Node::File { .. }))
                    .count(),
                40,
                "{context}: the job reported success but files are missing after remount"
            );
        }
    }
}

/// What the test itself writes to the device around the power cut, to
/// prove the rig did what the test's name says. Without these a remount
/// that lost *nothing* (the device never dropped a write) or *everything*
/// (the filesystem came back empty) could not be told from a pass or a
/// failure of the engine.
struct Canaries {
    before: PathBuf,
    after: PathBuf,
    content: Vec<u8>,
}

impl Canaries {
    fn new(mnt: &Path) -> Canaries {
        Canaries {
            before: mnt.join("canary-synced-before-the-cut"),
            after: mnt.join("canary-written-after-the-cut"),
            content: pattern(9001, 256 * 1024),
        }
    }

    /// Written and `fsync`'d, file and directory -- the same thing the
    /// engine does for a copy it is about to rely on.
    fn write_durably(path: &Path, content: &[u8]) {
        use std::io::Write;
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(content).unwrap();
        file.sync_all().unwrap();
        std::fs::File::open(path.parent().unwrap())
            .unwrap()
            .sync_all()
            .unwrap();
    }

    /// While the device still works.
    fn before_the_cut(&self) {
        Self::write_durably(&self.before, &self.content);
    }

    /// Once the device is discarding writes. `drop_writes` acknowledges
    /// everything, `fsync` included; the results are ignored all the same,
    /// because what is being established is only that none of it lasts.
    fn after_the_cut(&self) {
        use std::io::Write;
        if let Ok(mut file) = std::fs::File::create(&self.after) {
            let _ = file.write_all(&self.content);
            let _ = file.sync_all();
        }
    }

    #[track_caller]
    fn assert_power_was_cut(&self, context: &str) {
        assert_eq!(
            std::fs::read(&self.before).ok().as_deref(),
            Some(self.content.as_slice()),
            "{context}: a file fsync'd before the cut did not survive the remount -- the rig \
             loses more than a power cut does, so this run proves nothing"
        );
        assert_ne!(
            std::fs::read(&self.after).ok().as_deref(),
            Some(self.content.as_slice()),
            "{context}: a file written after the cut survived the remount -- the device never \
             dropped a write, so this run proves nothing"
        );
    }
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_power_loss_mid_move_loses_no_file_and_leaves_a_recoverable_journal() {
    // Power is cut at five different depths into the job, given as a
    // share of the journal records the whole job writes (an intent and a
    // completion per step). The journal lives on the same device as the
    // destination, so it loses its unflushed tail exactly as the data
    // does.
    for percent in [5, 20, 40, 65, 90] {
        let fs = FlakeyFs::new(64);
        let world = World::new();
        let state = fs.mnt.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let (scenario, dst) = move_onto(&world, &fs.mnt);
        fs.settle();
        let records = (2 * scenario.plan.steps.len() * percent / 100).max(2);
        let before = world.capture();
        let canaries = Canaries::new(&fs.mnt);
        let spec = ChildSpec {
            state_dir: state.clone(),
            concurrency: 2,
            linger: true,
            ..scenario.spec(&world, Backend::Local)
        };
        let mut child = Child::spawn(&world, &spec, None);
        wait_for_journal(&state, records);
        canaries.before_the_cut();
        // The lights go out: the process stops mid-syscall...
        child.kill();
        assert!(matches!(child.wait(), ChildEnd::Killed));
        // ...and nothing it left in the page cache ever reaches the
        // platter. (Whatever the kernel wrote back on its own between the
        // two lines is what a power cut a few milliseconds later would
        // have kept too.)
        fs.mode("drop");
        canaries.after_the_cut();
        fs.remount();

        let context = format!("power lost {percent}% in, after {records} journal records");
        canaries.assert_power_was_cut(&context);
        assert_every_file_survives(&before, &world, &dst, &context);

        // The journal came back with a torn or missing tail; it must
        // still scan, and a resume from it must lose nothing either.
        let reports = JournalReader::scan(&state).unwrap_or_else(|e| {
            panic!("{context}: the journal does not scan after power loss: {e}")
        });
        if let Some(report) = reports.into_iter().find(|r| r.needs_attention()) {
            let _ = resume_in(&state, Backend::Local, &report);
            assert_every_file_survives(&before, &world, &dst, &format!("{context}, after resume"));
            JournalReader::scan(&state)
                .unwrap_or_else(|e| panic!("{context}: journal unreadable after resume: {e}"));
        }
    }
}

/// The files and links of [`move_onto`]'s source, by name, with what is in
/// them.
fn files_and_links(world: &World) -> Vec<(String, Vec<u8>)> {
    let src = world.root.join("src");
    let mut found = Vec::new();
    for i in 0..40u64 {
        found.push(format!("d{}/f{i:02}.bin", i % 4));
        if i % 10 == 0 {
            found.push(format!("d{}/link{i:02}", i % 4));
        }
    }
    let with_content = found.into_iter().map(|name| {
        let content = content_of(&src.join(&name)).expect("the fixture made it");
        (name, content)
    });
    with_content.collect()
}

fn content_of(at: &Path) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStringExt;
    if let Ok(text) = std::fs::read_link(at) {
        return Some(text.into_os_string().into_vec());
    }
    std::fs::read(at).ok()
}

/// Those of `wanted` that are whole neither at their source nor at their
/// destination under `dst`. (Unlike [`assert_every_file_survives`] it can be
/// used on a drive so damaged that it cannot be listed.)
fn missing(
    wanted: &[(String, Vec<u8>)],
    world: &World,
    dst: &Path,
) -> impl Iterator<Item = String> {
    let (from, to) = (world.root.join("src"), dst.join("src"));
    wanted.iter().filter_map(move |(name, content)| {
        let whole = |at: &Path| content_of(&at.join(name)).as_ref() == Some(content);
        (!whole(&from) && !whole(&to)).then(|| name.clone())
    })
}

/// Makes a drive, if the tools are installed.
type Make = fn() -> Option<FlakeyFs>;

/// The one list of drives: [`every_drive`], and a test for each of them.
macro_rules! drives {
    ($($name:ident: $make:expr, $journal:literal;)*) => {
        /// Every kind of drive, and whether it is certain to keep a journal.
        fn every_drive() -> Vec<(Make, bool)> {
            vec![$(($make, $journal)),*]
        }

        /// One test for each drive, so that a slow one or one that hangs has a
        /// name and does not use up the time of the others.
        mod dm_flakey_a_move_run_again_after_a_short_failure_loses_no_file {
            use super::*;
            $(
                #[test]
                #[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
                fn $name() {
                    a_move_run_again_after_a_short_failure_loses_no_file($make, $journal);
                }
            )*
        }
    };
}

drives! {
    vfat: || Some(FlakeyFs::vfat(64)), false;
    exfat: || Some(FlakeyFs::exfat(64)), false;
    ext2: || Some(FlakeyFs::ext2(64)), false;
    ext4_without_journal: || Some(FlakeyFs::without_journal(64)), false;
    ntfs3: || FlakeyFs::ntfs3(64), false;
    ntfs_3g: || FlakeyFs::ntfs_3g(64), false;
    // Its journal is listed under the other device's name.
    ext4_with_external_journal: || Some(FlakeyFs::with_external_journal(64)), false;
    ext4: || Some(FlakeyFs::new(64)), true;
    xfs: || FlakeyFs::big("xfs"), true;
    btrfs: || FlakeyFs::big("btrfs"), true;
    f2fs: || FlakeyFs::big("f2fs"), true;
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_drive_is_said_to_keep_a_journal_only_if_it_does() {
    for (make, journal) in every_drive() {
        let Some(fs) = make() else {
            eprintln!("skipped: no tool to make this one");
            continue;
        };
        let certain = block_on(LocalFs.journal_is_certain(&vp(&fs.mnt)));
        assert_eq!(certain, journal, "{}", fs.kind);
    }
}

/// A drive that fails its writes for a moment while it is moved to; what was
/// left is run again at once, on the same mount; and then it is pulled out.
/// Whatever the kernel reported to the first job, and not to the second, can be
/// missing: nothing may be at neither place. (Until 2026-12-25: files lost in
/// 18 of 43 rounds on FAT, and on every drive without a journal.)
fn a_move_run_again_after_a_short_failure_loses_no_file(make: Make, journal: bool) {
    let mut lost = Vec::new();
    let mut failures = 0;
    for percent in [2, 5, 10, 20, 35, 50, 65, 80] {
        let started = Instant::now();
        // Before the drive, so that it watches its end too.
        let drive = std::sync::Arc::new(std::sync::OnceLock::new());
        let kind = std::sync::Arc::clone(&drive);
        let _overdue = crate::harness::Overdue::watch(move || {
            format!(
                "{}, a short failure {percent}% in",
                kind.get().map_or("a drive being made", String::as_str)
            )
        });
        let Some(fs) = make() else {
            eprintln!("skipped: no tool to make this one");
            return;
        };
        let _ = drive.set(fs.kind.clone());
        let world = World::new();
        let (scenario, dst) = move_onto(&world, &fs.mnt);
        fs.settle();
        let wanted = files_and_links(&world);
        let context = format!("{}, a short failure {percent}% in", fs.kind);
        let run = |job, plan| {
            let fs = std::sync::Arc::new(LocalFs);
            run_job(fs, &world.state, job, JobKind::Move, plan, 2)
        };
        let records = (2 * scenario.plan.steps.len() * percent / 100).max(2);
        let report = std::thread::scope(|scope| {
            let first = scope.spawn(|| run(JOB, scenario.plan.clone()));
            wait_for_journal(&world.state, records);
            fs.mode("error_writes");
            std::thread::sleep(Duration::from_millis(100));
            fs.mode("allow");
            first.join().expect("the job runs to its end")
        });
        let known = read_journal(&world.state, JOB)
            .iter()
            .any(|record| matches!(record, JournalRecord::DriveFailed { .. }));
        failures += u32::from(known);
        let again = run(RESUME_JOB, plan_from_report(&scenario.plan, &report));
        if known {
            let gone = again.errors.is_empty() && again.skipped.is_empty();
            let nothing_left = report.errors.is_empty() && report.skipped.is_empty();
            assert!(nothing_left || !gone, "{context}: {again:?}");
        }
        // And once more by hand, over what is there.
        if world.root.join("src").exists() {
            let options = PlanOptions {
                default_conflict: duet_ops::ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            };
            let (from, to) = ([vp(&world.root.join("src"))], vp(&dst));
            let cancel = CancelToken::new();
            let plan = plan_move(&LocalFs, &from, &to, options, &cancel);
            if let Ok(plan) = block_on(plan) {
                run(992, plan);
            }
        }
        fs.mode("error");
        fs.remount();
        lost.extend(missing(&wanted, &world, &dst).map(|name| format!("{name}: {context}")));
        eprintln!("{context}: {:.1} s", started.elapsed().as_secs_f32());
    }
    eprintln!("journal: {journal}: {failures} of 8 rounds had a failure on record");
    assert!(lost.is_empty(), "files lost: {lost:#?}");
}

/// A drive on which a write failed is mounted in a second place as well, and
/// then unmounted in the first: it was never read afresh, so a new move to the
/// second place leaves the sources, in this process and in the next one.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_failed_drive_is_known_under_a_mount_made_since() {
    if let Some(told) = crate::drives::told() {
        let (state, src, to): (PathBuf, PathBuf, PathBuf) = serde_json::from_str(&told).unwrap();
        duet_ops::JournalReader::scan(&state).expect("the look at the journals at the start");
        a_new_move_leaves_its_source(&state, &src, &to);
        return;
    }
    // Where the failure hits the driver's own tables the drive becomes
    // read-only, and nothing can be moved there: then another one is tried.
    assert!(
        (0..8).any(|_| a_failed_drive_in_a_second_place_was_written_to()),
        "no drive could be written to after the failure"
    );
}

fn a_failed_drive_in_a_second_place_was_written_to() -> bool {
    let fs = FlakeyFs::vfat(64);
    let world = World::new();
    let (scenario, _) = move_onto(&world, &fs.mnt);
    fs.settle();
    let run = |job, plan| {
        let fs = std::sync::Arc::new(LocalFs);
        run_job(fs, &world.state, job, JobKind::Move, plan, 2)
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(|| run(JOB, scenario.plan.clone()));
        wait_for_journal(&world.state, scenario.plan.steps.len() / 5);
        fs.mode("error_writes");
        std::thread::sleep(Duration::from_millis(100));
        fs.mode("allow");
        first.join().expect("the job runs to its end")
    });
    // Before Linux 6.8 this mount can have the id of the one tried before, and
    // then the job knew from the start that it had failed.
    let failed = |record: &JournalRecord| match record {
        JournalRecord::DriveFailed { .. } => true,
        JournalRecord::JobStarted { plan, .. } => serde_json::to_string(&plan.drives)
            .unwrap()
            .contains("\"failed\""),
        _ => false,
    };
    if !read_journal(&world.state, JOB).iter().any(failed) {
        return false;
    }

    let second = tempfile::TempDir::new().unwrap();
    let bind = BindMount::new(&fs.mnt, second.path());
    std::thread::sleep(Duration::from_millis(500));
    device(&["bind-down", fs.mnt.to_str().unwrap()]);
    let to = bind.mnt.join("dst");
    // Duet is closed, and started again: nothing ran after the second place was
    // there, so that no job's journal has it.
    let next = (&world.state, world.root.join("newer"), &to);
    crate::drives::in_a_process_of_its_own(
        "privileged::dm_flakey_a_failed_drive_is_known_under_a_mount_made_since",
        &serde_json::to_string(&next).unwrap(),
    );
    a_new_move_leaves_its_source(&world.state, &world.root.join("new"), &to)
}

/// Whether there is a copy of it.
fn a_new_move_leaves_its_source(state: &Path, src: &Path, to: &Path) -> bool {
    write_file(&src.join("f"), &pattern(9, 100_000));
    let cancel = CancelToken::new();
    let options = PlanOptions::default();
    let plan = block_on(plan_move(&LocalFs, &[vp(src)], &vp(to), options, &cancel));
    let fs = std::sync::Arc::new(LocalFs);
    let report = run_job(fs, state, 990, JobKind::Move, plan.unwrap(), 2);
    assert!(src.join("f").exists(), "{report:?}");
    let told = |skip: &duet_ops::SkipEntry| skip.reason.contains("Unmount it and mount it again");
    let copied = to.join(src.file_name().unwrap()).join("f").exists();
    assert!(!copied || report.skipped.iter().any(told), "{report:?}");
    copied
}

/// Power goes in the middle of a move, the drive is mounted again as it is, the
/// job is resumed, and power goes again. The first cut can leave the list of
/// used blocks out of date, and what the resume writes is then written over
/// copies that were finished: their sources must still be there.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_move_resumed_after_a_cut_and_cut_again_loses_no_file() {
    let mut lost = Vec::new();
    for (make, journal) in every_drive() {
        for percent in [10, 25, 40, 55, 70, 85] {
            let Some(fs) = make() else {
                eprintln!("skipped: no tool to make this one");
                break;
            };
            if fs.kind == "flakey-up-extjournal" {
                // Only the data device can be cut off here: the unmounting then
                // empties the journal for writes that were dropped, which no
                // power cut does.
                break;
            }
            let world = World::new();
            let (scenario, dst) = move_onto(&world, &fs.mnt);
            fs.settle();
            let wanted = files_and_links(&world);
            let context = format!("{}, cut {percent}% in", fs.kind);
            let records = (2 * scenario.plan.steps.len() * percent / 100).max(2);
            let spec = ChildSpec {
                linger: true,
                ..scenario.spec(&world, Backend::Local)
            };
            let mut child = Child::spawn(&world, &spec, None);
            wait_for_journal(&world.state, records);
            child.kill();
            assert!(matches!(child.wait(), ChildEnd::Killed));
            fs.mode("drop");
            fs.remount();
            let sources = || {
                let there =
                    |name: &str| world.root.join("src").join(name).symlink_metadata().is_ok();
                wanted.iter().filter(|(name, _)| there(name)).count()
            };
            let left = sources();
            let report = world.scan(JOB).expect("a journal was written");
            // FAT numbers its folders anew each time it is mounted, so that
            // the job's folder cannot be recognised: nothing is resumed.
            let ready = block_on(duet_ops::prepare_resume(&LocalFs, &report, &world.state));
            if let Err(e) = &ready {
                assert!(!journal, "{context}: {e}");
                eprintln!("not resumed: {context}: {e}");
            }
            if report.needs_attention() && ready.is_ok() {
                // Without a journal, the lists of what is free are damaged by
                // the cut, and nobody has repaired them.
                let resumed = if journal {
                    resume(&world, Backend::Local, &report)
                } else {
                    resume_until_full(&world, Backend::Local, &report)
                };
                if !journal {
                    assert_eq!(sources(), left, "{context}: {:?}", resumed.report);
                }
            }
            fs.mode("error");
            fs.remount();
            lost.extend(missing(&wanted, &world, &dst).map(|name| format!("{name}: {context}")));
        }
    }
    assert!(lost.is_empty(), "files lost: {lost:#?}");
}

/// Forty 256 KiB files in four directories, to be copied onto the device.
fn copy_onto(world: &World, device_root: &Path) -> (Scenario, PathBuf, PathBuf) {
    let src = world.root.join("src");
    for i in 0..40u64 {
        write_file(
            &src.join(format!("d{}/f{i:02}.bin", i % 4)),
            &pattern(800 + i, 256 * 1024),
        );
    }
    let dst = device_root.join("dst");
    std::fs::create_dir_all(&dst).unwrap();
    let plan = block_on(plan_copy(
        &LocalFs,
        &[vp(&src)],
        &vp(&dst),
        PlanOptions::default(),
        &CancelToken::new(),
    ))
    .unwrap();
    assert_eq!(plan.options.durability, Durability::Batched);
    (Scenario::planned(JobKind::Copy, plan), src, dst.join("src"))
}

/// FR-OPS-07 under power loss, for a plain copy (G3 audit item 7). Before
/// batched durability a copy was renamed into place straight from the page
/// cache: a power cut could leave a file under its final name with less
/// than its content (on `ext4` with delayed allocation, typically none),
/// and the journal saying it was copied. Now, after a cut at any depth:
///
/// - every file under a final name in the destination is whole -- the
///   rename only ever follows the flush of its content;
/// - every copy the journal records as succeeded is at its destination,
///   whole -- its `Completion` only ever follows the flush of the rename;
/// - a resume finishes the job.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_power_loss_mid_plain_copy_never_leaves_a_short_file_under_its_final_name() {
    for percent in [5, 20, 40, 65, 90] {
        let fs = FlakeyFs::new(64);
        let world = World::new();
        let state = fs.mnt.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let (scenario, src, arrived) = copy_onto(&world, &fs.mnt);
        fs.settle();
        let records = (2 * scenario.plan.steps.len() * percent / 100).max(2);
        let canaries = Canaries::new(&fs.mnt);
        let spec = ChildSpec {
            state_dir: state.clone(),
            concurrency: 2,
            linger: true,
            ..scenario.spec(&world, Backend::Local)
        };
        let mut child = Child::spawn(&world, &spec, None);
        wait_for_journal(&state, records);
        canaries.before_the_cut();
        child.kill();
        assert!(matches!(child.wait(), ChildEnd::Killed));
        fs.mode("drop");
        canaries.after_the_cut();
        fs.remount();

        let context = format!("power lost {percent}% into a plain copy, after {records} records");
        canaries.assert_power_was_cut(&context);

        // No short file under a final name.
        let check_destination = |context: &str| {
            // A cut before the destination folder's own creation was
            // flushed takes the folder away too; nothing in it to check.
            if !arrived.exists() {
                return;
            }
            let after = Tree::capture(std::slice::from_ref(&arrived));
            for path in after.nodes.keys() {
                if is_partial(path) || !path.is_file() {
                    continue;
                }
                let relative = path.strip_prefix(&arrived).unwrap();
                let want = std::fs::read(src.join(relative)).unwrap();
                let got = std::fs::read(path).unwrap();
                assert!(
                    got == want,
                    "{context}: {} is under its final name with {} of {} bytes",
                    path.display(),
                    got.len(),
                    want.len()
                );
            }
        };
        check_destination(&context);

        // No copy journaled as done that the cut took away.
        let statuses = step_statuses(&scenario.plan, &read_journal(&state, JOB));
        for (i, step) in scenario.plan.steps.iter().enumerate() {
            let Step::CopyFile { source, dest, .. } = step else {
                continue;
            };
            if matches!(statuses[i], StepStatus::Succeeded) {
                assert_eq!(
                    std::fs::read(real(dest)).ok(),
                    Some(std::fs::read(real(source)).unwrap()),
                    "{context}: step {i} is journaled as copied, but {dest} did not survive whole"
                );
            }
        }

        // The journal still scans, and a resume completes the copy.
        let reports = JournalReader::scan(&state).unwrap_or_else(|e| {
            panic!("{context}: the journal does not scan after power loss: {e}")
        });
        if let Some(report) = reports.into_iter().find(|r| r.needs_attention()) {
            let _ = resume_in(&state, Backend::Local, &report);
        }
        check_destination(&format!("{context}, after resume"));
        for step in &scenario.plan.steps {
            if let Step::CopyFile { source, dest, .. } = step {
                assert_eq!(
                    std::fs::read(real(dest)).ok(),
                    Some(std::fs::read(real(source)).unwrap()),
                    "{context}: after resume {dest} is missing or not whole"
                );
            }
        }
    }
}

/// The per-file check (review finding F1). A copy is staged and held in
/// the sync window before its flush. Meanwhile the data device starts
/// failing writes, and an outside `sync -f` writes the copy's content back
/// -- which fails, and is reported to that `sync -f`, not to Duet: `ext4`
/// marks the failed pages clean and the superblock's error as seen. The
/// device recovers and the window is released; its own `syncfs` now
/// succeeds. The copy must still not be published or journaled as done --
/// its own descriptor, opened before the error, reports it -- and nothing
/// under a final name may be short on the device. The journal is on a
/// separate, healthy device, so it does not abort and hide the case.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_writeback_error_reported_to_another_flush_still_fails_the_copy() {
    let fs = FlakeyFs::with_external_journal(64);
    let world = World::new();
    let src = world.root.join("src");
    let content = pattern(4242, 1024 * 1024);
    write_file(&src.join("f.bin"), &content);
    let dst = fs.mnt.join("dst");
    std::fs::create_dir_all(&dst).unwrap();
    fs.settle();
    let plan = block_on(plan_copy(
        &LocalFs,
        &[vp(&src.join("f.bin"))],
        &vp(&dst),
        PlanOptions::default(),
        &CancelToken::new(),
    ))
    .unwrap();
    assert_eq!(plan.options.durability, Durability::Batched);
    let scenario = Scenario::planned(JobKind::Copy, plan.clone());
    let hold = tempfile::tempdir().unwrap();
    let child = Child::spawn_holding(
        &world,
        &scenario.spec(&world, Backend::Local),
        Some("sync_window.before_flush@0"),
        Some(hold.path()),
    );
    let deadline = Instant::now() + Duration::from_secs(120);
    while !hold.path().join("reached").exists() {
        assert!(
            Instant::now() < deadline,
            "the window never reached its flush"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // The copy is staged and dirty in the page cache, its descriptor open.
    fs.mode("error_writes");
    let outside = Command::new("sync")
        .arg("-f")
        .arg(&fs.mnt)
        .status()
        .expect("run sync -f");
    assert!(
        !outside.success(),
        "the outside sync -f did not see the failed writeback -- the rig did not fail it, so \
         this run proves nothing"
    );
    fs.mode("allow");
    std::fs::write(hold.path().join("release"), b"").unwrap();
    let report = match child.wait() {
        ChildEnd::Finished(report) => report,
        ChildEnd::Killed => panic!("the child was killed"),
    };
    assert!(
        !report.errors.is_empty(),
        "the copy whose writeback failed was reported done: {report:?}"
    );
    let statuses = step_statuses(&plan, &read_journal(&world.state, JOB));
    for (i, step) in plan.steps.iter().enumerate() {
        if let Step::CopyFile { dest, .. } = step {
            assert!(
                !matches!(statuses[i], StepStatus::Succeeded),
                "step {i} is journaled as copied although its content never reached the device"
            );
            if let Some(got) = read_from_device(&real(dest)) {
                assert!(
                    got == content,
                    "{dest} is under its final name but not whole on the device"
                );
            }
        }
    }
    drop(fs);
}
