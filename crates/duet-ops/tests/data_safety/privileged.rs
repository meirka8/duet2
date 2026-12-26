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
    Backend, Child, ChildEnd, ChildSpec, JOB, RESUME_JOB, World, block_on, crash_at, discard,
    pattern, resume, resume_in, resume_until_full, run_job, vp, write_file,
};
use crate::model::{
    StepStatus, Tree, check_no_content_lost, is_partial, read_journal, real, step_statuses,
};
use crate::scenarios::Scenario;

pub const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/data-safety-device.sh"
);

#[track_caller]
pub fn device(args: &[&str]) {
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
pub fn scratch() -> TempDir {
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

    /// A FAT32 (`vfat`) or `exfat` stick.
    fn fat(kind: &str) -> LoopFs {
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
        LoopFs {
            _scratch: scratch,
            mnt,
        }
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

    /// Plugged in again: nobody repairs it.
    fn plugged_in_again(&self) {
        let mnt = self.mnt.to_str().unwrap();
        device(&["flakey-remount", &self.name, mnt, "unchecked"]);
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
pub fn installed(tool: &str) -> bool {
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
        let fs = LoopFs::fat(kind);
        eprintln!("case {kind}");
        crate::drive_trash::run_trash_twice(&fs.mnt);
    }
}

/// Writes everything on `drive` out: the kernel keeps what it still has to
/// write, and every folder above it.
pub fn write_out(drive: &Path) {
    let synced = Command::new("sync").arg("-f").arg(drive).status().unwrap();
    assert!(synced.success());
}

/// Drops the kernel's cache of files and folders again and again until it
/// is dropped itself.
struct MemoryPressure {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MemoryPressure {
    fn start() -> MemoryPressure {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = std::sync::Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                device(&["drop-caches"]);
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        MemoryPressure {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for MemoryPressure {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// FAT and exFAT give a folder another inode number whenever the kernel
/// drops it from its cache and loads it again. A copy or move to, from or
/// on such a drive carries everything over all the same, and a move removes
/// nothing that did not arrive.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn fat_jobs_finish_while_the_drive_renumbers_its_folders() {
    const FILES: u64 = 240;
    let file = |i: u64| PathBuf::from(format!("tree/d{}/f{i:03}.bin", i % 8));
    for fat in ["vfat", "exfat"] {
        if !installed(&format!("mkfs.{fat}")) {
            eprintln!("skipped: mkfs.{fat} is not installed");
            continue;
        }
        for (kind, from_drive, to_drive) in [
            (JobKind::Copy, false, true),
            (JobKind::Move, false, true),
            (JobKind::Move, true, false),
            (JobKind::Move, true, true),
        ] {
            let context = format!("{fat} {kind:?} from the drive {from_drive}, to it {to_drive}");
            let drive = LoopFs::fat(fat);
            let world = World::new();
            let side = |on_drive: bool, name: &str| {
                let base = if on_drive { &drive.mnt } else { &world.root };
                base.join("deep").join(name)
            };
            let (src, dst) = (side(from_drive, "src"), side(to_drive, "dst"));
            std::fs::create_dir_all(&dst).unwrap();
            for i in 0..FILES {
                write_file(&src.join(file(i)), &pattern(2000 + i, 3000));
            }
            // A move on one drive renames what it was given: each file by
            // itself, so that it does not end with the first.
            let sources: Vec<_> = if from_drive && to_drive {
                (0..FILES).map(|i| vp(&src.join(file(i)))).collect()
            } else {
                vec![vp(&src.join("tree"))]
            };
            let cancel = CancelToken::new();
            let options = PlanOptions::default();
            let plan = if kind == JobKind::Move {
                block_on(plan_move(&LocalFs, &sources, &vp(&dst), options, &cancel))
            } else {
                block_on(plan_copy(&LocalFs, &sources, &vp(&dst), options, &cancel))
            }
            .unwrap();
            let on_drive = if to_drive { &dst } else { &src };
            let number = || std::os::unix::fs::MetadataExt::ino(&on_drive.metadata().unwrap());
            let first = number();
            write_out(&drive.mnt);
            let pressure = if mounts_are_told_apart() {
                let pressure = MemoryPressure::start();
                // The folder has another number before the job's first step.
                let deadline = Instant::now() + Duration::from_secs(20);
                while number() == first {
                    assert!(Instant::now() < deadline, "{context}: never renumbered");
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::spawn(move || pressure)
            } else {
                let state = world.state.clone();
                std::thread::spawn(move || {
                    wait_for_journal(&state, 4);
                    MemoryPressure::start()
                })
            };
            let report = crate::harness::run_job(
                std::sync::Arc::new(LocalFs),
                &world.state,
                JOB,
                kind,
                plan,
                4,
            );
            drop(pressure.join().unwrap());
            assert!(
                report.errors.is_empty() && report.skipped.is_empty(),
                "{context}: {} errors, first {:?}, skipped {:?}",
                report.errors.len(),
                report.errors.first(),
                report.skipped.first()
            );
            for i in 0..FILES {
                let at = if from_drive && to_drive {
                    dst.join(file(i).file_name().unwrap())
                } else {
                    dst.join(file(i))
                };
                assert_eq!(
                    std::fs::read(&at).unwrap(),
                    pattern(2000 + i, 3000),
                    "{context}: {}",
                    at.display()
                );
                assert_eq!(
                    src.join(file(i)).exists(),
                    kind == JobKind::Copy,
                    "{context}: the source of file {i}"
                );
            }
        }
    }
}

/// A move killed half way is resumed, or discarded with its partial file,
/// after its folder on the drive got another number.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn fat_a_killed_move_is_known_again_under_another_number() {
    for fat in ["vfat", "exfat"] {
        if !installed(&format!("mkfs.{fat}")) {
            eprintln!("skipped: mkfs.{fat} is not installed");
            continue;
        }
        for resumed in [true, false] {
            let context = format!("{fat}, resumed: {resumed}");
            let drive = LoopFs::fat(fat);
            let world = World::new();
            let (scenario, dst) = move_onto(&world, &drive.mnt.join("deep"));
            let plan = &scenario.plan;
            let copy = plan
                .steps
                .iter()
                .rposition(|step| matches!(step, Step::CopyFile { .. }))
                .unwrap();
            crate::harness::crash_at(
                &world,
                &scenario.spec(&world, Backend::Local),
                &format!("copy.before_publish@{copy}"),
            );
            write_out(&drive.mnt);
            device(&["drop-caches"]);
            let number = std::os::unix::fs::MetadataExt::ino(&dst.metadata().unwrap());
            assert!(
                !plan
                    .roots
                    .iter()
                    .any(|root| root.identity.is_some_and(|(_, ino)| ino == number)),
                "{context}: not renumbered"
            );
            let left = || Tree::capture(std::slice::from_ref(&dst)).partials();
            assert!(!left().is_empty(), "{context}: no partial to remove");
            let report = world.scan(JOB).expect("an interrupted job");
            if !mounts_are_told_apart() {
                crate::drive_trash::assert_waits_for_the_drive(&report);
                assert!(!left().is_empty(), "{context}");
                continue;
            }
            if resumed {
                resume_in(&world.state, Backend::Local, &report);
                for i in 0..40u64 {
                    let name = format!("d{}/f{i:02}.bin", i % 4);
                    assert_eq!(
                        std::fs::read(dst.join("src").join(&name)).unwrap(),
                        pattern(700 + i, 256 * 1024),
                        "{context}"
                    );
                    assert!(!world.root.join("src").join(&name).exists(), "{context}");
                }
            } else {
                crate::harness::discard(&world, Backend::Local, &report);
            }
            assert!(left().is_empty(), "{context}: {:?}", left());
        }
    }
}

/// Files renamed to another case on a drive where case does not count, with
/// "overwrite", while the kernel drops its cache: each is renamed, or reported
/// as it is, and nobody is told that there are two of it and to delete one.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn fat_another_case_is_never_called_a_second_file() {
    for fat in ["vfat", "exfat"] {
        if !installed(&format!("mkfs.{fat}")) {
            eprintln!("skipped: mkfs.{fat} is not installed");
            continue;
        }
        let drive = LoopFs::fat(fat);
        let folder = drive.mnt.join("folder");
        let names: Vec<String> = (0..400).map(|i| format!("a name {i}.txt")).collect();
        for name in &names {
            write_file(&folder.join(name), name.as_bytes());
        }
        write_out(&drive.mnt);
        let rename = |name: &String| Step::Rename {
            source: vp(&folder.join(name)),
            dest: vp(&folder.join(name.to_uppercase())),
            conflict: Some(duet_ops::ConflictPolicy::Overwrite),
            depends_on: None,
        };
        let steps = names.iter().map(rename).collect();
        let world = World::new();
        let pressure = MemoryPressure::start();
        let report = crate::harness::run_job(
            std::sync::Arc::new(LocalFs),
            &world.state,
            JOB,
            JobKind::Move,
            duet_ops::Plan::new(steps, PlanOptions::default()),
            4,
        );
        drop(pressure);
        let told = |why: &str| why.contains("delete") || why.contains("second");
        assert!(
            !report.skipped.iter().any(|s| told(&s.reason)),
            "{report:?}"
        );
        assert!(report.errors.is_empty(), "{report:?}");
        let listed: Vec<String> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(listed.len(), names.len(), "{fat}");
        for name in &names {
            let content = std::fs::read(folder.join(name)).unwrap();
            assert_eq!(content, name.as_bytes(), "{fat}");
            let skipped = report
                .skipped
                .iter()
                .any(|s| s.path == vp(&folder.join(name.to_uppercase())));
            assert_eq!(
                listed.contains(&name.to_uppercase()),
                !skipped,
                "{fat} {name}"
            );
        }
    }
}

/// Whether the kernel never gives one mount the id of another (Linux 6.8).
/// Before that a folder on FAT or exFAT that has another number since the job
/// was planned is refused.
fn mounts_are_told_apart() -> bool {
    let on = block_on(LocalFs.device_of(&vp(Path::new("/")))).unwrap();
    on.mount_id.is_some_and(|id| id >= 1 << 31)
}

/// Clears the time of birth of the folder `name` (a short name) in the image
/// of an unmounted FAT drive, as a camera without a clock leaves it.
fn forget_birth(image: &Path, name: &str) {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut file = std::fs::File::options()
        .read(true)
        .write(true)
        .open(image)
        .unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    // Its entry: the name padded to 11 bytes, and "is a folder".
    let mut entry = format!("{name:<11}").into_bytes();
    entry.push(0x10);
    let at = bytes.windows(12).position(|w| w == entry);
    let at = at.expect("the folder's entry") as u64;
    file.seek(SeekFrom::Start(at + 13)).unwrap();
    file.write_all(&[0; 5]).unwrap();
}

/// A job planned on one memory stick touches nothing on another one that is
/// in its place when the job runs, is resumed, discarded or run again: not
/// if the two have the same folders made at the same time (one is a copy of
/// the other), nor if a camera dated them all 1980. The first one plugged in
/// again is refused as well: nothing tells the two apart yet.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn fat_a_job_planned_on_one_stick_touches_nothing_on_another() {
    use duet_ops::{ConflictPolicy, DeleteMode, plan_delete, plan_from_report, prepare_resume};
    use std::os::unix::fs::MetadataExt;
    for (fat, dated) in [("vfat", true), ("vfat", false), ("exfat", true)] {
        if !installed(&format!("mkfs.{fat}")) {
            eprintln!("skipped: mkfs.{fat} is not installed");
            continue;
        }
        let drive = LoopFs::fat(fat);
        let world = World::new();
        let mnt = drive.mnt.to_str().unwrap();
        let first = drive.mnt.with_file_name("fs.img");
        let second = drive.mnt.with_file_name("second.img");
        let pull = || {
            write_out(&drive.mnt);
            device(&["loop-down", mnt]);
        };
        let plug = |image: &Path| device(&["fat-again", image.to_str().unwrap(), mnt, fat]);
        let folder = drive.mnt.join("DCIM/100");
        let (photo, top) = (folder.join("DSC1.JPG"), drive.mnt.join("DSC0.JPG"));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&photo, b"first").unwrap();
        std::fs::write(&top, b"first").unwrap();
        pull();
        if !dated {
            forget_birth(&first, "100");
        }
        std::fs::copy(&first, &second).unwrap();
        plug(&second);
        std::fs::write(&photo, b"other").unwrap();
        std::fs::write(&top, b"other").unwrap();
        pull();
        plug(&first);
        let is = folder.metadata().unwrap();
        let born = is.created().unwrap();
        let born = born.duration_since(std::time::UNIX_EPOCH).unwrap();
        assert_eq!(born.as_secs() == 315_532_800, !dated, "{born:?}");

        let new = world.root.join("DSC1.JPG");
        write_file(&new, b"new");
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let cancel = CancelToken::new();
        let delete = |file: &Path| {
            let (files, mode) = ([vp(file)], DeleteMode::Permanent);
            block_on(plan_delete(&LocalFs, &files, mode, options, &cancel)).unwrap()
        };
        let mut plans = vec![
            (JobKind::Delete { permanent: true }, delete(&photo)),
            (
                JobKind::Copy,
                block_on(plan_copy(
                    &LocalFs,
                    &[vp(&new)],
                    &vp(&folder),
                    options,
                    &cancel,
                ))
                .unwrap(),
            ),
            (
                JobKind::Move,
                block_on(plan_move(
                    &LocalFs,
                    &[vp(&photo)],
                    &vp(&world.root),
                    options,
                    &cancel,
                ))
                .unwrap(),
            ),
        ];
        // The top folder has the same number on every drive.
        if mounts_are_told_apart() {
            plans.push((JobKind::Delete { permanent: true }, delete(&top)));
        }
        // One that is under way, and waits.
        let waiting = plans[0].1.confined(&LocalFs).expect("a guarded view");
        assert!(block_on(waiting.stat(&vp(&photo), false)).is_ok());

        for (image, content) in [(&second, b"other"), (&first, b"first")] {
            pull();
            // Nothing is plugged in: that is the same for good, whatever the
            // mount point is on.
            for (kind, plan) in &plans {
                let mut report = crate::drive_trash::interrupted(*kind, plan.clone());
                let resumed = block_on(prepare_resume(&LocalFs, &report, &World::new().state));
                assert!(
                    matches!(resumed, Err(duet_ops::ResumeError::NeverAgain { .. })),
                    "{fat}, no stick, {kind:?}: {resumed:?}"
                );
                let is_copy = |step: &Step| matches!(step, Step::CopyFile { .. });
                if *kind == JobKind::Copy {
                    let copy = report.plan.steps.iter().position(is_copy).unwrap() as u32;
                    report.orphaned_partials = vec![(copy, ".duet-partial-1-x".to_string())];
                }
                let discarded = block_on(duet_ops::discard_orphaned_partials(
                    &LocalFs,
                    &report,
                    &World::new().state,
                ))
                .unwrap();
                let named = usize::from(*kind == JobKind::Copy);
                assert_eq!(discarded.partials.len(), named, "{fat} {kind:?}");
            }
            assert_eq!(std::fs::read_dir(&drive.mnt).unwrap().count(), 0);
            plug(image);
            let now = folder.metadata().unwrap();
            assert_eq!(now.dev(), is.dev(), "the premise: one device number");
            assert_eq!(now.created().ok(), is.created().ok(), "and one birth");
            let untouched = |what: &str| {
                let context = format!("{fat}, dated: {dated}, {what}, {image:?}");
                assert_eq!(std::fs::read(&photo).unwrap(), content, "{context}");
                assert_eq!(std::fs::read(&top).unwrap(), content, "{context}");
                assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1, "{context}");
                assert_eq!(std::fs::read(&new).unwrap(), b"new", "{context}");
            };
            for (kind, plan) in &plans {
                let mut plan = plan.clone();
                for run in ["run", "run again"] {
                    let state = World::new();
                    let fs = std::sync::Arc::new(LocalFs);
                    let report =
                        crate::harness::run_job(fs, &state.state, JOB, *kind, plan.clone(), 2);
                    untouched(run);
                    assert!(!report.errors.is_empty(), "{kind:?} {run}: {report:?}");
                    plan = plan_from_report(&plan, &report);
                }
                // Through the journal, as after a crash.
                let text = serde_json::to_string(&plan).unwrap();
                let plan = serde_json::from_str(&text).unwrap();
                let report = crate::drive_trash::interrupted(*kind, plan);
                let resumed = block_on(prepare_resume(&LocalFs, &report, &World::new().state));
                assert!(
                    matches!(resumed, Err(duet_ops::ResumeError::NeverAgain { .. })),
                    "{kind:?}: {resumed:?}"
                );
                // Of an older Duet, which recorded no mount.
                let mut older = report.clone();
                for root in &mut older.plan.roots {
                    root.mount = None;
                }
                let resumed = block_on(prepare_resume(&LocalFs, &older, &World::new().state));
                assert!(
                    matches!(resumed, Err(duet_ops::ResumeError::NeverAgain { .. })),
                    "older, {kind:?}: {resumed:?}"
                );
                // On another drive, which this one only covers: it can come back.
                let mut covered = older.clone();
                for root in &mut covered.plan.roots {
                    root.identity = root.identity.map(|(dev, ino)| (dev ^ 0x3c3c, ino));
                }
                let journals = &World::new().state;
                let resumed = block_on(prepare_resume(&LocalFs, &covered, journals));
                assert!(
                    matches!(resumed, Err(duet_ops::ResumeError::Away { .. })),
                    "covered, {kind:?}: {resumed:?}"
                );
                // The oldest recorded no number either: then it is not that
                // which is refused, but a file in the folder's place, say.
                if *kind == JobKind::Copy {
                    for root in &mut older.plan.roots {
                        root.identity = None;
                    }
                    let aside = folder.with_file_name("aside");
                    std::fs::rename(&folder, &aside).unwrap();
                    std::fs::write(&folder, b"in the way").unwrap();
                    let journals = &World::new().state;
                    let resumed = block_on(prepare_resume(&LocalFs, &older, journals));
                    assert!(
                        matches!(resumed, Err(duet_ops::ResumeError::Away { .. })),
                        "oldest: {resumed:?}"
                    );
                    std::fs::remove_file(&folder).unwrap();
                    std::fs::rename(&aside, &folder).unwrap();
                }
                block_on(duet_ops::discard_orphaned_partials(
                    &LocalFs,
                    &report,
                    &World::new().state,
                ))
                .unwrap();
                untouched("resumed or discarded");
                // One that had left a partial file: somebody else's may have
                // that name here. The job is given up all the same.
                let is_copy = |step: &Step| matches!(step, Step::CopyFile { .. });
                if let (JobKind::Copy, Some(copy)) =
                    (kind, report.plan.steps.iter().position(is_copy))
                {
                    let name = ".duet-partial-1-DSC1.JPG";
                    let mut report = report.clone();
                    report.orphaned_partials = vec![(copy as u32, name.to_string())];
                    std::fs::write(folder.join(name), b"theirs").unwrap();
                    let discarded = block_on(duet_ops::discard_orphaned_partials(
                        &LocalFs,
                        &report,
                        &World::new().state,
                    ))
                    .unwrap();
                    assert_eq!(discarded.partials, [vp(&folder.join(name))]);
                    assert_eq!(std::fs::read(folder.join(name)).unwrap(), b"theirs");
                    std::fs::remove_file(folder.join(name)).unwrap();
                }
            }
            let e = block_on(waiting.remove(&vp(&photo), duet_vfs::RemoveKind::File)).unwrap_err();
            assert_eq!(e.kind(), duet_types::ErrorKind::Fatal, "{e}");
            untouched("waiting");
        }
        // Planned anew, it works.
        let fs = std::sync::Arc::new(LocalFs);
        let report = crate::harness::run_job(
            fs,
            &world.state,
            JOB,
            JobKind::Delete { permanent: true },
            delete(&photo),
            2,
        );
        assert!(report.errors.is_empty() && !photo.exists(), "{report:?}");
    }
}

/// One FAT drive at two places, and a folder or its files moved from the one
/// to the other, onto themselves, while the kernel keeps giving its folders
/// other numbers: whatever is done or refused, every content is still there.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn fat_a_drive_at_two_places_is_not_moved_onto_itself_while_its_numbers_change() {
    use duet_ops::ConflictPolicy;
    use std::os::unix::fs::MetadataExt;
    for fat in ["vfat", "exfat"] {
        if !installed(&format!("mkfs.{fat}")) {
            eprintln!("skipped: mkfs.{fat} is not installed");
            continue;
        }
        let drive = LoopFs::fat(fat);
        let two = BindMount::new(&drive.mnt, &drive.mnt.with_file_name("two"));
        let from = drive.mnt.join("x/d");
        let (mut numbers, mut refused) = (std::collections::BTreeSet::new(), 0);
        for round in 0..16u64 {
            let _ = std::fs::remove_dir_all(&from);
            let files: Vec<PathBuf> = (0..10u64)
                .map(|i| {
                    from.join(["", "l1", "l1/l2"][i as usize % 3])
                        .join(format!("F{i}.bin"))
                })
                .collect();
            let content = |i: usize| pattern(900 + 10 * round + i as u64, 5_000);
            for (i, file) in files.iter().enumerate() {
                write_file(file, &content(i));
            }
            write_out(&drive.mnt);
            let (items, to) = if round % 4 < 2 {
                (vec![vp(&from)], two.mnt.join("x"))
            } else {
                let flat = files.iter().step_by(3).map(|file| vp(file)).collect();
                (flat, two.mnt.join("x/d"))
            };
            let policies = [ConflictPolicy::Overwrite, ConflictPolicy::OverwriteIfOlder];
            let options = PlanOptions {
                default_conflict: policies[round as usize % 2],
                ..PlanOptions::default()
            };
            let state = World::new();
            let pressure = MemoryPressure::start();
            // `x` stays the same folder all the time; `d` is a new one in each
            // round, with a new number anyway.
            let numbered = drive.mnt.join("x").metadata().map(|meta| meta.ino());
            numbers.insert(numbered.unwrap());
            let (to, cancel) = (vp(&to), CancelToken::new());
            let plan = block_on(plan_move(&LocalFs, &items, &to, options, &cancel));
            let report = plan.map(|plan| {
                let fs = std::sync::Arc::new(LocalFs);
                crate::harness::run_job(fs, &state.state, JOB, JobKind::Move, plan, 4)
            });
            drop(pressure);
            refused += u32::from(!matches!(&report, Ok(report) if report.errors.is_empty()));
            let found = files_below(&drive.mnt);
            for i in 0..files.len() {
                let context = format!("{fat}, round {round}, file {i}: {report:?}");
                assert!(found.contains(&content(i)), "{context}");
            }
        }
        eprintln!(
            "{fat}: refused in {refused} of 16 rounds, {} numbers",
            numbers.len()
        );
        assert!(numbers.len() > 1, "the premise: the numbers change");
    }
}

/// The content of every file below `folder`, except of partial ones.
fn files_below(folder: &Path) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            found.extend(files_below(&entry.path()));
        } else if !entry.file_name().to_string_lossy().contains("duet-partial") {
            found.push(std::fs::read(entry.path()).unwrap());
        }
    }
    found
}

/// A FAT drive is unmounted at any moment of a discard: each partial file that
/// is on it afterwards was named, or the discard failed and the job stays.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn fat_a_drive_unmounted_during_a_discard_leaves_no_partial_unnamed() {
    for fat in ["vfat", "exfat"] {
        if !installed(&format!("mkfs.{fat}")) {
            eprintln!("skipped: mkfs.{fat} is not installed");
            continue;
        }
        let drive = LoopFs::fat(fat);
        let mnt = drive.mnt.to_str().unwrap();
        let image = drive.mnt.with_file_name("fs.img");
        let is_attached = || {
            let loops = std::fs::read_dir("/sys/block").unwrap().flatten();
            loops
                .filter_map(|block| {
                    std::fs::read_to_string(block.path().join("loop/backing_file")).ok()
                })
                .any(|file| Path::new(file.trim_end()) == image)
        };
        let dst = drive.mnt.join("deep/dst");
        let world = World::new();
        let sources: Vec<duet_types::VPath> = (0..40)
            .map(|i| {
                let file = world.root.join(format!("f{i:02}"));
                write_file(&file, b"new");
                vp(&file)
            })
            .collect();
        let (mut in_the_middle, mut all_gone) = (0, 0);
        for round in 0..24u64 {
            std::fs::create_dir_all(&dst).unwrap();
            let plan = block_on(plan_copy(
                &LocalFs,
                &sources,
                &vp(&dst),
                PlanOptions::default(),
                &CancelToken::new(),
            ))
            .unwrap();
            let mut report = crate::drive_trash::interrupted(JobKind::Copy, plan);
            let mut partials = Vec::new();
            for (index, step) in report.plan.steps.iter().enumerate() {
                if let Step::CopyFile { dest, .. } = step {
                    let name = format!(".duet-partial-1-{}", dest.inner().file_name().unwrap());
                    std::fs::write(dst.join(&name), b"half").unwrap();
                    partials.push(dst.join(&name));
                    report.orphaned_partials.push((index as u32, name));
                }
            }
            write_out(&drive.mnt);
            // (The script takes some ms to get to it.)
            let discarded = std::thread::scope(|scope| {
                scope.spawn(|| device(&["loop-down", mnt]));
                std::thread::sleep(Duration::from_micros(round * 1_500));
                block_on(duet_ops::discard_orphaned_partials(
                    &LocalFs,
                    &report,
                    &World::new().state,
                ))
            });
            let deadline = Instant::now() + Duration::from_secs(20);
            while is_attached() {
                assert!(Instant::now() < deadline, "the drive is still in use");
                std::thread::sleep(Duration::from_millis(5));
            }
            device(&["fat-again", image.to_str().unwrap(), mnt, fat]);
            let stay: Vec<duet_types::VPath> = (partials.iter().filter(|file| file.exists()))
                .map(|file| vp(file))
                .collect();
            if let Ok(discarded) = &discarded {
                let named = |file: &&duet_types::VPath| {
                    discarded.partials.contains(file) || discarded.left.contains(file)
                };
                let unnamed: Vec<_> = stay.iter().filter(|file| !named(file)).collect();
                assert!(unnamed.is_empty(), "{fat}, round {round}: {unnamed:?}");
            }
            in_the_middle += u32::from((1..partials.len()).contains(&stay.len()));
            all_gone += u32::from(stay.is_empty());
            std::fs::remove_dir_all(&dst).unwrap();
        }
        eprintln!(
            "{fat}: unmounted in the middle in {in_the_middle} of 24, after it in {all_gone}"
        );
        assert!(
            in_the_middle > 0,
            "{fat}: the premise: not in the middle of any"
        );
    }
}

/// The drive is mounted all the time and only not found where it was: a folder
/// on the way was renamed, the mount moved, another one put over it, or the
/// symlink to it removed. The job waits; once that is undone it goes on.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn fat_a_drive_that_is_only_not_found_is_not_given_up() {
    use duet_ops::{ResumeError, prepare_resume};
    struct Mounts(Vec<PathBuf>);
    impl Drop for Mounts {
        fn drop(&mut self) {
            for mnt in self.0.iter().rev() {
                device(&["bind-down", mnt.to_str().unwrap()]);
            }
        }
    }
    for fat in ["vfat", "exfat"] {
        if !installed(&format!("mkfs.{fat}")) {
            eprintln!("skipped: mkfs.{fat} is not installed");
            continue;
        }
        let base = scratch();
        let at = |name: &str| base.path().join(name);
        let (hold, mnt, moved) = (at("hold"), at("hold/way/mnt"), at("hold/moved"));
        for dir in [&mnt, &moved, &at("cover")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let text = |path: &Path| path.to_str().unwrap().to_owned();
        device(&["private-up", &text(&hold)]);
        let mut mounts = Mounts(vec![hold.clone()]);
        device(&["fat-up", &text(&at("fs.img")), &text(&mnt), "64", fat]);
        mounts.0.push(mnt.clone());
        std::fs::create_dir_all(mnt.join("deep/dst")).unwrap();
        let link = at("link");
        std::os::unix::fs::symlink(&mnt, &link).unwrap();
        write_file(&at("a.bin"), &pattern(5, 100));

        for (way, folder) in [
            (&mnt, "deep/dst"),
            (&mnt, ""),
            (&link, "deep/dst"),
            (&link, ""),
        ] {
            let dst = way.join(folder);
            let plan = block_on(plan_copy(
                &LocalFs,
                &[vp(&at("a.bin"))],
                &vp(&dst),
                PlanOptions::default(),
                &CancelToken::new(),
            ))
            .unwrap();
            let report = crate::drive_trash::interrupted(JobKind::Copy, plan);
            let resumed = || block_on(prepare_resume(&LocalFs, &report, &World::new().state));
            assert!(resumed().is_ok());
            for case in ["renamed", "moved", "covered", "another", "no link"] {
                if (case == "no link") != (way == &link) {
                    continue;
                }
                // Before Linux 6.8 it can be on the next drive, for all Duet
                // knows, and the job is given up.
                if case == "another" && (folder.is_empty() || !mounts_are_told_apart()) {
                    continue;
                }
                let context = format!("{fat} {} {case}", dst.display());
                let turn = |undo: bool| {
                    let renamed = at("hold/renamed");
                    match (case, undo) {
                        ("renamed", false) => std::fs::rename(at("hold/way"), renamed).unwrap(),
                        ("renamed", true) => std::fs::rename(renamed, at("hold/way")).unwrap(),
                        ("moved", false) => device(&["mount-move", &text(&mnt), &text(&moved)]),
                        ("moved", true) => device(&["mount-move", &text(&moved), &text(&mnt)]),
                        ("covered", false) => {
                            device(&["bind-up", &text(&at("cover")), &text(&mnt)])
                        }
                        ("covered", true) => device(&["bind-down", &text(&mnt)]),
                        ("another", false) => {
                            std::fs::rename(&dst, dst.with_file_name("old")).unwrap();
                            std::fs::create_dir(&dst).unwrap();
                        }
                        ("another", true) => {
                            std::fs::remove_dir(&dst).unwrap();
                            std::fs::rename(dst.with_file_name("old"), &dst).unwrap();
                        }
                        (_, false) => std::fs::remove_file(&link).unwrap(),
                        (_, true) => std::os::unix::fs::symlink(&mnt, &link).unwrap(),
                    }
                };
                turn(false);
                let meanwhile = resumed();
                turn(true);
                assert!(
                    matches!(meanwhile, Err(ResumeError::Away { .. })),
                    "{context}: {meanwhile:?}"
                );
                let again = resumed();
                assert!(again.is_ok(), "{context}: {again:?}");
            }
        }
    }
}

/// The other side of it: what is another folder is refused on FAT and
/// exFAT as everywhere, whether it is one on the same drive under the same
/// name, or a symlink on the way leads to one or to another filesystem.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn fat_another_folder_in_a_jobs_place_is_refused() {
    use duet_types::ErrorKind;
    for fat in ["vfat", "exfat"] {
        if !installed(&format!("mkfs.{fat}")) {
            eprintln!("skipped: mkfs.{fat} is not installed");
            continue;
        }
        let drive = LoopFs::fat(fat);
        let world = World::new();
        // The job's folder is reached through a symlink, which FAT itself
        // cannot hold.
        let way = world.root.join("way");
        let point_at = |target: &Path| {
            let _ = std::fs::remove_file(&way);
            std::os::unix::fs::symlink(target, &way).unwrap();
        };
        for name in ["one", "two"] {
            std::fs::create_dir_all(drive.mnt.join(name).join("job")).unwrap();
            // Both record the time they were made in steps of 10 ms (FAT)
            // or less; two seconds is the coarsest step there is.
            std::thread::sleep(Duration::from_millis(2100));
        }
        write_file(&world.root.join("elsewhere/job/x"), b"x");
        point_at(&drive.mnt.join("one"));
        write_file(&world.root.join("src/a.bin"), &pattern(5, 100));
        let plan = block_on(plan_copy(
            &LocalFs,
            &[vp(&world.root.join("src/a.bin"))],
            &vp(&way.join("job")),
            PlanOptions::default(),
            &CancelToken::new(),
        ))
        .unwrap();
        let fs = plan.confined(&LocalFs).expect("a guarded view");
        let make = |name: &str| {
            block_on(fs.create_dir(&vp(&way.join("job").join(name)), None)).map_err(|e| e.kind())
        };
        assert_eq!(make("before"), Ok(()), "{fat}");
        let number = || std::os::unix::fs::MetadataExt::ino(&way.join("job").metadata().unwrap());
        let first = number();
        write_out(&drive.mnt);
        device(&["drop-caches"]);
        assert_eq!(number(), first, "{fat}: a job's folder keeps its number");
        assert_eq!(make("after"), Ok(()), "{fat}");
        for target in [
            drive.mnt.join("two"),
            world.root.join("elsewhere"),
            // `job` is then a folder of the disk with the same name.
        ] {
            point_at(&target);
            device(&["drop-caches"]);
            assert_eq!(make("no"), Err(ErrorKind::Fatal), "{fat} {target:?}");
            assert!(!target.join("job/no").exists(), "{fat} {target:?}");
        }
        // Another folder of the same name, on the drive itself.
        point_at(&drive.mnt.join("one"));
        assert_eq!(make("again"), Ok(()), "{fat}");
        std::fs::rename(drive.mnt.join("one/job"), drive.mnt.join("one/old")).unwrap();
        std::fs::create_dir(drive.mnt.join("one/job")).unwrap();
        device(&["drop-caches"]);
        assert_eq!(make("no"), Err(ErrorKind::Fatal), "{fat}: made anew");
        assert!(!drive.mnt.join("one/job/no").exists());
        // What keeps the number does not keep the drive (`-l` would hide it).
        write_out(&drive.mnt);
        let unmounted = Command::new("sudo")
            .args(["-n", "umount", drive.mnt.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(unmounted.status.success(), "{fat}: {unmounted:?}");
        drop(fs);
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

// ------------------------------------------- a drive inside a folder

/// A real drive, and a folder of the same drive mounted in another.
#[test]
#[ignore = "needs root (loop device): run by CI's data-safety (privileged) job"]
fn loop_a_drive_mounted_inside_a_folder_is_not_emptied_with_it() {
    let scratch = scratch();
    let folder = scratch.path().canonicalize().unwrap().join("folder");
    std::fs::create_dir(&folder).unwrap();
    write_file(&folder.join("f"), b"mine");
    let drive = LoopFs::new_in(&folder, 16);
    // It is root's, and who runs this may not look into it.
    std::fs::remove_dir(drive.mnt.join("lost+found")).unwrap();
    let precious = drive.mnt.join("deep/precious");
    write_file(&precious, b"precious");
    let mnt = drive.mnt.canonicalize().unwrap();
    let below = mnt.strip_prefix(&folder).unwrap().to_str().unwrap();
    crate::mounted_inside::every_way_is_refused(&folder, below);
    assert_eq!(std::fs::read(&precious).unwrap(), b"precious");

    let (theirs, with) = (drive.mnt.join("theirs"), drive.mnt.join("with"));
    write_file(&theirs.join("precious"), b"precious");
    write_file(&with.join("f"), b"mine");
    let _bind = BindMount::new(&theirs, &with.join("bound"));
    crate::mounted_inside::every_way_is_refused(&with, "bound");
    assert_eq!(std::fs::read(theirs.join("precious")).unwrap(), b"precious");
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_btrfs_subvolumes_are_deleted_as_before() {
    let Some(fs) = FlakeyFs::big("btrfs") else {
        eprintln!("skipped: no tool to make this one");
        return;
    };
    let subvolume = |at: &Path| {
        let made = Command::new("btrfs")
            .args(["subvolume", "create"])
            .arg(at)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    };
    crate::mounted_inside::subvolumes_are_deleted(&fs.mnt, subvolume);
    // One that is mounted in the folder is another drive for all that.
    let (theirs, with) = (fs.mnt.join("theirs"), fs.mnt.join("with"));
    subvolume(&theirs);
    write_file(&theirs.join("precious"), b"precious");
    write_file(&with.join("f"), b"mine");
    let _bind = BindMount::new(&theirs, &with.join("bound"));
    crate::mounted_inside::every_way_is_refused(&with, "bound");
    assert_eq!(std::fs::read(theirs.join("precious")).unwrap(), b"precious");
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
            std::sync::Arc::new(LocalFs),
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

/// A stick that takes no writes for a moment while a move replaces files on it:
/// those not replaced by then keep what they had, although it works again, and
/// every source is still there or moved in one piece. (While it takes none, each
/// file fails by its content, before it replaces anything.)
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_stick_that_fails_writes_costs_no_file_that_was_still_to_be_replaced() {
    const FILES: u64 = 600;
    let mut in_time = 0;
    // (Every file can have failed before the stick works again: tried more than
    // once.)
    for (make, at_once) in [
        ((|| FlakeyFs::vfat(64)) as fn() -> FlakeyFs, 1),
        (|| FlakeyFs::vfat(64), 4),
        (|| FlakeyFs::exfat(64), 1),
        (|| FlakeyFs::exfat(64), 4),
    ]
    .repeat(3)
    {
        let fs = make();
        let world = World::new();
        let (src, into) = (world.root.join("src"), fs.mnt.join("into"));
        let old = |i: u64| format!("the user's file {i}").into_bytes();
        for i in 0..FILES {
            write_file(&src.join(format!("n{i:03}")), &pattern(i, 20_000));
            write_file(&into.join(format!("src/n{i:03}")), &old(i));
        }
        let options = PlanOptions {
            default_conflict: duet_ops::ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let cancel = duet_ops::CancelToken::new();
        let (from, to) = ([vp(&src)], vp(&into));
        let plan = duet_ops::plan_move(&LocalFs, &from, &to, options, &cancel);
        let plan = block_on(plan).unwrap();
        block_on(LocalFs.sync_fs(&vp(&into))).unwrap();
        let spec = ChildSpec {
            plan,
            kind: JobKind::Move,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: at_once,
            backend: Backend::Local,
            linger: false,
        };
        let child = Child::spawn(&world, &spec, None);
        wait_for_journal(&world.state, 24);
        fs.mode("error_writes");
        let journal = world.state.join(format!("jobs/{JOB}.journal"));
        let started = std::time::Instant::now();
        let knows = || {
            std::fs::read_to_string(&journal)
                .unwrap()
                .contains("DriveFailed")
        };
        while !knows() && started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(1));
        }
        fs.mode("allow");
        let ChildEnd::Finished(report) = child.wait() else {
            panic!("the child was killed");
        };
        fs.remount();
        let (mut kept, mut replaced, mut neither) = (0, 0, 0);
        for i in 0..FILES {
            let name = format!("n{i:03}");
            let now = std::fs::read(into.join("src").join(&name)).ok();
            let moved = now.as_ref() == Some(&pattern(i, 20_000));
            match now == Some(old(i)) {
                true => kept += 1,
                false if moved => replaced += 1,
                false => neither += 1,
            }
            let has_source = std::fs::read(src.join(&name)).ok() == Some(pattern(i, 20_000));
            assert!(moved || has_source, "{name}: {report:?}");
        }
        let refused = |e: &&duet_ops::StepFailure| e.message.starts_with("not replaced");
        let refused = report.errors.iter().filter(refused).count();
        eprintln!(
            "{} {at_once} at once: {kept} old files kept, {replaced} replaced, {neither} neither; \
             {refused} refused",
            fs.kind
        );
        in_time += refused;
        assert!(kept >= refused, "{report:?}");
        assert!(neither <= at_once, "{report:?}");
    }
    assert!(
        in_time > 0,
        "the stick never worked again in time: this proves nothing"
    );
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
    let told = |skip: &duet_ops::SkipEntry| {
        skip.reason
            .contains("delete anything there, check it for errors")
    };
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
            let prepare = || block_on(duet_ops::prepare_resume(&LocalFs, &report, &world.state));
            let mut ready = prepare();
            if let Err(duet_ops::ResumeError::Unchecked(drives)) = &ready {
                assert!(!journal, "{context}: {drives:?}");
                // The user says so, and it isn't true.
                duet_ops::drives_checked(&world.state, drives).unwrap();
                ready = prepare();
            }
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

/// A drive that was cut off is known by its volume ID after it was mounted
/// again, and asked about until the user says that it was checked. After a Duet
/// that was only killed it is not, nor is another drive in its place.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_drive_that_was_cut_off_is_asked_about_until_it_was_checked() {
    let asked = |world: &World, to: &Path| {
        let src = world.root.join("another");
        write_file(&src.join("f"), &pattern(9, 1000));
        let cancel = CancelToken::new();
        let options = PlanOptions::default();
        let (from, to) = ([vp(&src)], vp(to));
        let plan = block_on(plan_move(&LocalFs, &from, &to, options, &cancel)).unwrap();
        world.scan(JOB);
        let asked = duet_ops::unchecked_drives(&LocalFs, &world.state, JobKind::Move, &plan);
        block_on(asked).unwrap()
    };
    let killed = |world: &World, scenario: &Scenario| {
        let spec = ChildSpec {
            linger: true,
            ..scenario.spec(world, Backend::Local)
        };
        let mut child = Child::spawn(world, &spec, None);
        wait_for_journal(&world.state, scenario.plan.steps.len());
        child.kill();
        assert!(matches!(child.wait(), ChildEnd::Killed));
    };
    let has_udev = std::fs::read_dir("/run/udev/data").is_ok_and(|mut all| all.next().is_some());
    for (make, journal) in every_drive() {
        let Some(fs) = make() else {
            eprintln!("skipped: no tool to make this one");
            continue;
        };
        let world = World::new();
        let (scenario, dst) = move_onto(&world, &fs.mnt);
        let to = fs.mnt.join("dst");
        fs.settle();
        killed(&world, &scenario);
        let is_unique = block_on(LocalFs.device_of(&vp(&to))).unwrap().mount_id >= Some(1 << 31);
        if is_unique {
            assert_eq!(asked(&world, &to), [], "{}: only killed", fs.kind);
            let report = world.scan(JOB).unwrap();
            let resumed = resume(&world, Backend::Local, &report);
            // (FAT takes no links.)
            let mut left = walked(&world.root.join("src"));
            left.retain(|at| at.extension().is_some_and(|ext| ext == "bin"));
            let nothing: [PathBuf; 0] = [];
            assert_eq!(left, nothing, "{}: {:?}", fs.kind, resumed.report);
            fs.remount();
            assert_eq!(asked(&world, &to), [], "{}: finished", fs.kind);
        }

        let world = World::new();
        std::fs::remove_dir_all(&dst).ok();
        let (scenario, _) = move_onto(&world, &fs.mnt);
        fs.settle();
        killed(&world, &scenario);
        fs.mode("drop");
        fs.remount();
        let cut = asked(&world, &to);
        assert_eq!(cut.len(), usize::from(!journal), "{}: {cut:?}", fs.kind);
        let report = world.scan(JOB).unwrap();
        if journal {
            continue;
        }
        assert_eq!(cut[0].is_named(), has_udev, "{}: {cut:?}", fs.kind);
        if has_udev {
            let other = FlakeyFs::vfat(64);
            assert_eq!(asked(&world, &other.mnt), [], "{}: another one", fs.kind);
        }
        let there = walked(&dst);
        discard(&world, Backend::Local, &report);
        assert_eq!(walked(&dst), there, "{}: touched", fs.kind);
        fs.remount();
        assert_eq!(asked(&world, &to), cut, "{}: after the discard", fs.kind);
        duet_ops::drives_checked(&world.state, &cut).unwrap();
        assert_eq!(asked(&world, &to), [], "{}: checked", fs.kind);
    }
}

/// A move ends without an error, and a second later the stick is pulled out. What
/// the kernel had not written by then are the lists of what is used: the next move
/// to it would write over the files of the first, whose originals are gone.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_stick_pulled_out_after_a_move_keeps_its_files_through_the_next() {
    const FILES: u64 = 60;
    let content = |seed: u64, i: u64| pattern(seed + i, 3000 + i as usize * 2500);
    let moved = |world: &World, from: &str, seed: u64, to: &Path| {
        let src = world.root.join(from);
        for i in 0..FILES {
            write_file(&src.join(format!("d{}/f{i}", i % 5)), &content(seed, i));
        }
        let (cancel, options) = (CancelToken::new(), PlanOptions::default());
        let (src, to) = ([vp(&src)], vp(to));
        block_on(plan_move(&LocalFs, &src, &to, options, &cancel)).unwrap()
    };
    let kinds: [fn() -> Option<FlakeyFs>; 5] = [
        || Some(FlakeyFs::ext2(64)),
        || Some(FlakeyFs::without_journal(64)),
        || Some(FlakeyFs::vfat(64)),
        || Some(FlakeyFs::exfat(64)),
        || FlakeyFs::ntfs3(64),
    ];
    let mut damaged = Vec::new();
    for make in kinds {
        for wait in [1000, 7000] {
            let Some(fs) = make() else {
                eprintln!("skipped: no tool to make this one");
                continue;
            };
            let context = format!("{}, {wait} ms after the end", fs.kind);
            let world = World::new();
            fs.settle();
            let run = |job: u64, from: &str, seed: u64| {
                let plan = moved(&world, from, seed, &fs.mnt);
                let fs = std::sync::Arc::new(LocalFs);
                let report = run_job(fs, &world.state, job, JobKind::Move, plan, 4);
                assert!(report.errors.is_empty(), "{context}: {report:?}");
            };
            run(JOB, "first", 100);
            std::thread::sleep(Duration::from_millis(wait));
            fs.mode("drop");
            fs.plugged_in_again();
            run(JOB + 1, "second", 500);
            write_out(&fs.mnt);
            fs.plugged_in_again();
            for (from, seed) in [("first", 100), ("second", 500)] {
                let is_whole = |i: &u64| {
                    let at = fs.mnt.join(from).join(format!("d{}/f{i}", i % 5));
                    std::fs::read(at).ok() == Some(content(seed, *i))
                };
                let whole = (0..FILES).filter(is_whole).count() as u64;
                if whole < FILES {
                    let count = FILES - whole;
                    damaged.push(format!("{context}: {count} files of the {from} move"));
                }
            }
        }
    }
    assert!(damaged.is_empty(), "{damaged:#?}");
}

/// A move within such a drive flushes nothing before its end, and all of it then.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_stick_pulled_out_after_a_move_within_it_has_the_new_names() {
    let sticks = [
        Some(FlakeyFs::vfat(64)),
        Some(FlakeyFs::exfat(64)),
        FlakeyFs::ntfs3(64),
        FlakeyFs::ntfs_3g(64),
    ];
    for fs in sticks.into_iter().flatten() {
        let (world, to) = (World::new(), fs.mnt.join("to"));
        std::fs::create_dir(&to).unwrap();
        let from: Vec<PathBuf> = (0..100).map(|i| fs.mnt.join(format!("f{i}"))).collect();
        for (i, file) in from.iter().enumerate() {
            write_file(file, &pattern(i as u64, 2000));
        }
        write_out(&fs.mnt);
        fs.settle();
        let (from, cancel) = (
            from.iter().map(|p| vp(p)).collect::<Vec<_>>(),
            CancelToken::new(),
        );
        let to_there = vp(&to);
        let plan = plan_move(&LocalFs, &from, &to_there, PlanOptions::default(), &cancel);
        let plan = block_on(plan).unwrap();
        let local = std::sync::Arc::new(LocalFs);
        let report = run_job(local, &world.state, JOB, JobKind::Move, plan, 4);
        assert!(report.errors.is_empty(), "{}: {report:?}", fs.kind);
        fs.mode("drop");
        fs.remount();
        let is_there = |i: &u64| {
            std::fs::read(to.join(format!("f{i}"))).ok() == Some(pattern(*i, 2000))
                && !fs.mnt.join(format!("f{i}")).exists()
        };
        assert_eq!((0..100).filter(is_there).count(), 100, "{}", fs.kind);
    }
}

/// Which mounts a job of `kind` with this plan says it writes to.
fn written_to(kind: JobKind, plan: duet_ops::Plan) -> usize {
    let plan = block_on(duet_ops::as_begun(&LocalFs, kind, plan));
    let drives = serde_json::to_value(&plan.drives).unwrap();
    drives["written"].as_array().map_or(0, Vec::len)
}

/// Another drive is mounted in the job's folder, whatever way that is named.
#[test]
#[ignore = "needs root (bind mount): run by CI's data-safety (privileged) job"]
fn bind_mount_a_stick_mounted_inside_a_jobs_folder_is_one_it_writes_to() {
    let stick = LoopFs::fat("vfat");
    let world = World::new();
    let inside = world.root.join("real/holder/on the way");
    write_file(&stick.mnt.join("there/f"), b"x");
    std::fs::create_dir_all(&inside).unwrap();
    std::os::unix::fs::symlink(world.root.join("real"), world.root.join("link")).unwrap();
    let delete = |via: &str| {
        let deleted = [vp(&world.root.join(via).join("holder"))];
        let (mode, options) = (duet_ops::DeleteMode::Permanent, PlanOptions::default());
        let cancel = CancelToken::new();
        let plan = duet_ops::plan_delete(&LocalFs, &deleted, mode, options, &cancel);
        block_on(plan)
    };
    // (Planned before it is mounted: after that it is refused.)
    let deletes = ["real", "link"].map(|via| (via, delete(via).unwrap()));
    let _bind = BindMount::new(&stick.mnt.join("there"), &inside);
    let from = world.root.join("holder");
    write_file(&from.join("on the way/new"), b"x");
    let other = world.root.join("other/file");
    write_file(&other, b"x");
    let own = written_to(
        JobKind::Copy,
        copy_of(&other, &world.root.join("real/holder")),
    );
    for (via, plan) in deletes {
        let folder = world.root.join(via);
        let count = written_to(JobKind::Copy, copy_of(&from, &folder));
        assert_eq!(count, own + 1, "a copy into it, through {via}");
        let refused = delete(via);
        assert!(
            matches!(refused, Err(duet_ops::PlannerError::MountedInside { .. })),
            "{refused:?}"
        );
        let count = written_to(JobKind::Delete { permanent: true }, plan);
        assert_eq!(count, own + 1, "deleted with all in it, through {via}");
    }
    assert_eq!(
        own, 0,
        "the folder of the test is on a drive without a journal"
    );
}

fn copy_of(from: &Path, to: &Path) -> duet_ops::Plan {
    let cancel = CancelToken::new();
    let options = PlanOptions {
        default_conflict: duet_ops::ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    block_on(plan_copy(&LocalFs, &[vp(from)], &vp(to), options, &cancel)).unwrap()
}

/// The partial files of a job that was cut off are removed once the drive was
/// checked, and it is pulled out right after that: they do not come back.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_discard_after_a_cut_is_on_the_drive_when_it_is_done() {
    let sticks = [
        Some(FlakeyFs::ext2(64)),
        Some(FlakeyFs::without_journal(64)),
        Some(FlakeyFs::vfat(64)),
        Some(FlakeyFs::exfat(64)),
        FlakeyFs::ntfs3(64),
    ];
    let (mut back, mut removed) = (Vec::new(), 0);
    for fs in sticks.into_iter().flatten() {
        let world = World::new();
        write_file(&world.root.join("src/f"), &pattern(1, 9_000_000));
        let to = fs.mnt.join("dst");
        std::fs::create_dir(&to).unwrap();
        let plan = copy_of(&world.root.join("src/f"), &to);
        let copies = |step: &duet_ops::Step| matches!(step, duet_ops::Step::CopyFile { .. });
        let step = plan.steps.iter().position(copies).unwrap();
        let spec = ChildSpec {
            plan,
            kind: JobKind::Copy,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 1,
            backend: Backend::Local,
            linger: false,
        };
        crash_at(&world, &spec, &format!("copy.before_publish@{step}"));
        write_out(&fs.mnt);
        fs.plugged_in_again();
        assert_eq!(walked(&to).len(), 1, "{}: the premise", fs.kind);
        let report = world.scan(JOB).unwrap();
        let plan = copy_of(&world.root.join("src/f"), &to);
        let cut = duet_ops::unchecked_drives(&LocalFs, &world.state, JobKind::Copy, &plan);
        duet_ops::drives_checked(&world.state, &block_on(cut).unwrap()).unwrap();
        discard(&world, Backend::Local, &report);
        if !walked(&to).is_empty() {
            // It stays, and is named: on FAT and exFAT the folder is not known again
            // after they were mounted anew.
            let is_fat = fs.kind.ends_with("fat");
            assert!(is_fat, "{}: it is not removed", fs.kind);
            continue;
        }
        removed += 1;
        fs.mode("drop");
        fs.plugged_in_again();
        if !walked(&to).is_empty() {
            back.push(fs.kind.clone());
        }
    }
    assert!(
        removed >= 2,
        "ext2 at least, with and without the later features"
    );
    assert!(back.is_empty(), "came back on {back:?}");
}

/// Duet is killed after a cut and its check, while it discards the job, and then the
/// stick is pulled out: that is another cut.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_discard_that_was_killed_is_asked_about_once_the_stick_was_pulled() {
    use crate::drives::{killed_in_a_process_of_its_own, told};
    const NAME: &str = concat!(
        "privileged::",
        "dm_flakey_a_discard_that_was_killed_is_asked_about_once_the_stick_was_pulled"
    );
    if let Some(state) = told() {
        let job = duet_ops::Interrupted::take(duet_ops::JobId(JOB), Path::new(&state)).unwrap();
        block_on(job.discard_orphaned_partials(&LocalFs)).unwrap();
        return;
    }
    for at in ["drives.clearing.noted@0", "drives.clearing.removed@0"] {
        let fs = FlakeyFs::ext2(64);
        let world = World::new();
        write_file(&world.root.join("src/f"), &pattern(1, 9_000_000));
        let to = fs.mnt.join("dst");
        std::fs::create_dir(&to).unwrap();
        let plan = copy_of(&world.root.join("src/f"), &to);
        let copies = |step: &duet_ops::Step| matches!(step, duet_ops::Step::CopyFile { .. });
        let step = plan.steps.iter().position(copies).unwrap();
        let spec = ChildSpec {
            plan: plan.clone(),
            kind: JobKind::Copy,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 1,
            backend: Backend::Local,
            linger: false,
        };
        crash_at(&world, &spec, &format!("copy.before_publish@{step}"));
        write_out(&fs.mnt);
        fs.plugged_in_again();
        let ask = || {
            let cut = duet_ops::unchecked_drives(&LocalFs, &world.state, JobKind::Copy, &plan);
            block_on(cut).unwrap()
        };
        let cut = ask();
        assert_eq!(cut.len(), 1, "{at}: the premise");
        duet_ops::drives_checked(&world.state, &cut).unwrap();
        killed_in_a_process_of_its_own(NAME, world.state.to_str().unwrap(), at);
        assert_eq!(walked(&to).is_empty(), at.contains("removed"), "{at}");
        assert_eq!(ask(), [], "{at}: it is still there");
        fs.mode("drop");
        fs.plugged_in_again();
        assert_eq!(ask().len(), 1, "{at}");
    }
}

/// An encrypted drive that is pulled out leaves its mapping and its mount behind,
/// with the number they had. Plugged in again it gets new ones. One without a
/// volume ID can be any that was plugged in later, but none that was there before.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_a_mount_left_behind_does_not_say_that_the_drive_is_still_there() {
    let has_udev = std::fs::read_dir("/run/udev/data").is_ok_and(|mut all| all.next().is_some());
    let _there_before = FlakeyFs::vfat(64);
    for is_named in [true, false] {
        if is_named && !has_udev {
            eprintln!("skipped: without udev no drive has a name");
            continue;
        }
        let context = format!("named: {is_named}");
        let fs = FlakeyFs::vfat(64);
        let world = World::new();
        let to = fs.mnt.join("dst");
        std::fs::create_dir(&to).unwrap();
        write_file(&world.root.join("src/f"), &pattern(1, 9000));
        let cancel = CancelToken::new();
        let (from, options) = ([vp(&world.root.join("src"))], PlanOptions::default());
        let to = vp(&to);
        let plan = block_on(plan_move(&LocalFs, &from, &to, options, &cancel)).unwrap();
        let spec = ChildSpec {
            plan,
            kind: JobKind::Move,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 1,
            backend: Backend::Local,
            linger: false,
        };
        crash_at(&world, &spec, "step.after_effect@0");
        write_out(&fs.mnt);
        if !is_named {
            without_the_name(&world.state);
        }
        let asked = |to: &Path| {
            let plan = copy_of(&world.root.join("src"), to);
            let asked = duet_ops::unchecked_drives(&LocalFs, &world.state, JobKind::Copy, &plan);
            block_on(asked).unwrap().len()
        };
        assert_eq!(asked(&fs.mnt), 0, "{context}: only killed");
        // The same drive under another number; the mount of before stays.
        let again = fs._scratch.path().join("again");
        let image = fs._scratch.path().join("again.img");
        std::fs::create_dir(&again).unwrap();
        std::fs::copy(fs._scratch.path().join("fs.img"), &image).unwrap();
        fs.mode("error");
        let (image, at) = (image.to_str().unwrap(), again.to_str().unwrap());
        device(&["fat-again", image, at, "vfat"]);
        let _again = LoopFs {
            _scratch: scratch(),
            mnt: again.clone(),
        };
        assert_eq!(asked(&again), 1, "{context}");
    }
}

/// The check needs the stick unmounted, and on FAT and exFAT its folders have other
/// numbers after that: the job that waited knows them all the same.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_a_held_job_goes_on_once_its_stick_was_checked_and_mounted_again() {
    use crate::held::{copy_to, cuts, finished, held};
    let has_udev = std::fs::read_dir("/run/udev/data").is_ok_and(|mut all| all.next().is_some());
    if !has_udev {
        eprintln!("skipped: without udev no drive has a name");
        return;
    }
    let sticks = [
        Some(FlakeyFs::ext2(64)),
        Some(FlakeyFs::vfat(64)),
        Some(FlakeyFs::exfat(64)),
        FlakeyFs::ntfs3(64),
    ];
    for fs in sticks.into_iter().flatten() {
        let world = World::new();
        write_file(&world.root.join("src/f"), &pattern(1, 9000));
        let to = fs.mnt.join("deep/dst");
        std::fs::create_dir_all(&to).unwrap();
        let spec = ChildSpec {
            plan: copy_of(&world.root.join("src/f"), &to),
            kind: JobKind::Copy,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 1,
            backend: Backend::Local,
            linger: false,
        };
        crash_at(&world, &spec, "step.after_effect@0");
        write_out(&fs.mnt);
        fs.plugged_in_again();
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        let runtime = runtime.worker_threads(3).enable_all().build().unwrap();
        runtime.block_on(async {
            let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
            let queue = duet_ops::QueueManager::new(1, sender);
            let new = world.root.join("new");
            write_file(&new, b"new");
            let plan = copy_to(&LocalFs, &new, &vp(&to)).await;
            let local = std::sync::Arc::new(LocalFs);
            let state = world.state.clone();
            let id = queue.enqueue(JobKind::Copy, plan, 0, local, state, 1, None);
            let cut = cuts(held(&mut events, id).await);
            fs.plugged_in_again();
            queue.drives_checked(id, cut).await.unwrap().unwrap();
            let (outcome, report) = finished(&mut events, id).await;
            assert_eq!(
                outcome,
                duet_ops::JobOutcome::Completed,
                "{}: {report:?}",
                fs.kind
            );
            assert_eq!(std::fs::read(to.join("new")).unwrap(), b"new");
        });
    }
}

/// So does what is left of an interrupted job, whose folders are known by its journal.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_flakey_the_rest_of_a_job_goes_on_once_its_stick_was_checked_and_mounted_again() {
    use crate::held::{cuts, finished, held};
    let has_udev = std::fs::read_dir("/run/udev/data").is_ok_and(|mut all| all.next().is_some());
    if !has_udev {
        eprintln!("skipped: without udev no drive has a name");
        return;
    }
    // Pulled out while it waits, and mounted again before its turn or only after it.
    let makes: [fn(u32) -> FlakeyFs; 3] = [FlakeyFs::ext2, FlakeyFs::vfat, FlakeyFs::exfat];
    for (make, kind) in makes
        .into_iter()
        .flat_map(|make| [(make, JobKind::Copy), (make, JobKind::Move)])
    {
        let fs = make(64);
        let world = World::new();
        let src = world.root.join("src");
        for i in 0..6 {
            write_file(&src.join(format!("f{i}")), &pattern(i, 9000));
        }
        let to = fs.mnt.join("deep/dst");
        std::fs::create_dir_all(&to).unwrap();
        let (from, cancel) = ([vp(&src)], CancelToken::new());
        let plan = match kind {
            JobKind::Copy => copy_of(&src, &to),
            _ => {
                let options = PlanOptions::default();
                block_on(duet_ops::plan_move(
                    &LocalFs,
                    &from,
                    &vp(&to),
                    options,
                    &cancel,
                ))
                .unwrap()
            }
        };
        let is_copy = |step: &duet_ops::Step| matches!(step, duet_ops::Step::CopyFile { .. });
        let last = plan.steps.iter().rposition(is_copy).unwrap();
        let spec = ChildSpec {
            plan,
            kind,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 1,
            backend: Backend::Local,
            linger: false,
        };
        crash_at(&world, &spec, &format!("copy.before_publish@{last}"));
        world.scan(JOB).unwrap();
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        let runtime = runtime.worker_threads(3).enable_all().build().unwrap();
        runtime.block_on(async {
            let context = format!("{}, {kind:?}", fs.kind);
            let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
            let queue = duet_ops::QueueManager::new(1, sender);
            let state = world.state.clone();
            let taken = duet_ops::Interrupted::take(duet_ops::JobId(JOB), &state).unwrap();
            let plan = taken.prepare_resume(&LocalFs).await.unwrap().plan;
            write_out(&fs.mnt);
            fs.plugged_in_again();
            let local = std::sync::Arc::new(LocalFs);
            let (id, closed) = queue.enqueue_resumed(taken, plan, 0, local, state, 1, None);
            let cut = cuts(held(&mut events, id).await);
            fs.plugged_in_again();
            queue.drives_checked(id, cut).await.unwrap().unwrap();
            let (outcome, report) = finished(&mut events, id).await;
            assert!(report.errors.is_empty(), "{context}: {report:?}");
            closed.await.unwrap().unwrap();
            for i in 0..6 {
                let there = std::fs::read(to.join(format!("src/f{i}")));
                assert_eq!(
                    there.unwrap(),
                    pattern(i, 9000),
                    "{context}: f{i}, {report:?}"
                );
            }
            if kind == JobKind::Copy {
                assert_eq!(
                    outcome,
                    duet_ops::JobOutcome::Completed,
                    "{context}: {report:?}"
                );
            }
        });
    }
}

/// The journal of [`JOB`] as if its drive had no volume ID.
fn without_the_name(state_dir: &Path) {
    fn forget(value: &mut serde_json::Value) {
        if let Some(written) = value.pointer_mut("/JobStarted/plan/drives/written") {
            for drive in written.as_array_mut().unwrap() {
                drive.as_object_mut().unwrap().remove("name");
            }
        }
    }
    let at = state_dir.join(format!("jobs/{JOB}.journal"));
    let journal = std::fs::read_to_string(&at).unwrap();
    let lines = journal.lines().filter(|line| !line.is_empty()).map(|line| {
        let mut record = serde_json::from_str(line).unwrap();
        forget(&mut record);
        record.to_string() + "\n"
    });
    std::fs::write(&at, lines.collect::<String>()).unwrap();
}

/// Every entry below `dir`.
pub fn walked(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(dir) = open.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                open.push(entry.path());
            }
            found.push(entry.path());
        }
    }
    found.sort();
    found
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

/// On FAT and exFAT only its time of birth tells a folder from the one that was
/// there: to 10 ms.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn fat_a_folder_that_took_the_place_of_the_one_shown_is_not_filled() {
    for fat in ["vfat", "exfat"] {
        if !installed(&format!("mkfs.{fat}")) {
            eprintln!("skipped: mkfs.{fat} is not installed");
            continue;
        }
        let drive = LoopFs::fat(fat);
        let world = World::new();
        let from = world.root.join("new");
        write_file(&from, b"new");
        let folder = drive.mnt.join("photos");
        std::fs::create_dir(&folder).unwrap();
        let which = crate::destinations::shown(&folder);
        for kind in [JobKind::Copy, JobKind::Move] {
            let plan = || {
                crate::while_planned::plan_into(&LocalFs, kind, &from, (&folder, which), &folder)
            };
            // Its number is another one now, and it is the same folder.
            write_out(&drive.mnt);
            device(&["drop-caches"]);
            plan().unwrap_or_else(|e| panic!("{fat} {kind:?}: {e:?}"));
            let away = drive.mnt.join("away");
            std::fs::rename(&folder, &away).unwrap();
            std::thread::sleep(Duration::from_millis(30));
            std::fs::create_dir(&folder).unwrap();
            let refused = plan();
            assert!(
                matches!(
                    refused,
                    Err(duet_ops::PlannerError::DestinationGone { replaced: true, .. })
                ),
                "{fat} {kind:?}: {refused:?}"
            );
            std::fs::remove_dir(&folder).unwrap();
            std::fs::rename(&away, &folder).unwrap();
        }
    }
}

/// The kernel counts what it finds wrong in an ext4 filesystem.
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn an_ext4_drive_with_errors_is_known_to_be_damaged() {
    let fs = LoopFs::new(16);
    assert!(!duet_vfs::local::is_damaged(&fs.mnt));
    device(&["ext4-error", fs.mnt.to_str().unwrap()]);
    assert!(duet_vfs::local::is_damaged(&fs.mnt));
}

/// So is one behind the device mapper (LVM, LUKS).
#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn an_ext4_drive_behind_the_device_mapper_is_known_to_be_damaged() {
    let fs = FlakeyFs::new(16);
    assert!(!duet_vfs::local::is_damaged(&fs.mnt));
    device(&["ext4-error", fs.mnt.to_str().unwrap()]);
    assert!(duet_vfs::local::is_damaged(&fs.mnt));
}
