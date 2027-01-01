// SPDX-License-Identifier: MIT
//! Two jobs of one Duet that copy to the same drive when it goes.
//!
//! The kernel tells of a failed write once, to whoever flushes next. One of the
//! jobs copies by the buffered fallback (as out of an archive), the other by
//! the kernel, and the drive is pulled out while both run: what either said to
//! be done until then is whole, and of what either says afterwards every
//! damaged file is named.
//!
//! Not so on NTFS: the kernel's driver rewrites a folder's index in place, and
//! has been seen to lose files that were finished, flushed and renamed, as
//! more were written to the same folder when the drive went; also without
//! Duet. There every file said to be done is whole, or the report names it:
//! among its errors, or in question (`JobReport::in_question`). On a drive
//! without a journal every file the job finished there is in question then; on
//! one with a journal none is.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use duet_ops::{
    CancelToken, ExecutionControl, JobEvent, JobId, JobKind, JobReport, Journal, Plan, PlanOptions,
    Step, execute, plan_copy,
};
use duet_types::VPath;
use duet_vfs::FileSystem;

use crate::harness::{BufferedOnly, World, block_on, pattern, vp, write_file};
use crate::privileged::FlakeyFs;

const FILES: u64 = 600;
/// So many files of each job are copied before the drive goes ...
const EARLY: u64 = 300;
/// ... and so many only once it has gone. The others are under way meanwhile.
const LATE: u64 = 100;
const _: () = assert!(LATE > 0 && 2 * EARLY >= 500 && EARLY + LATE < FILES);

/// Lets a job copy only so many files. A job flushes its small files together and
/// says of none that it is done before that: on a fast machine all of them are, by
/// the time the first is heard of and the drive has been taken away.
#[derive(Default)]
struct Gate {
    /// Files begun, and how many may be.
    files: Mutex<(u64, u64)>,
    opened: Condvar,
}

impl Gate {
    fn open_for(&self, files: u64) {
        self.files.lock().unwrap().1 = files;
        self.opened.notify_all();
    }

    /// By number, not by name: a file that waits here has one of the few places in
    /// which files are copied.
    fn pass(&self) {
        let mut files = self.files.lock().unwrap();
        files.0 += 1;
        let this = files.0;
        drop(
            self.opened
                .wait_while(files, |files| this > files.1)
                .unwrap(),
        );
    }
}

fn content(job: u64, i: u64) -> Vec<u8> {
    pattern(
        job * 1000 + i,
        if i.is_multiple_of(20) { 300_000 } else { 5000 },
    )
}

/// How it went, for each job.
struct Ran {
    /// What was said to be done before the drive went ...
    before: HashSet<VPath>,
    /// ... and in the end, with when.
    said: HashMap<VPath, Instant>,
    /// The drive began to go, and had gone.
    cut: [Instant; 2],
    reports: Vec<JobReport>,
}

/// Where file `i` of `job` goes, below `to`.
fn copy_of(to: &Path, job: u64, i: u64) -> std::path::PathBuf {
    to.join(format!("to{job}/s{job}/d{}/f{i:03}", i % 5))
}

/// Both jobs copy to `to`. Once they have said of `after` files that they are done,
/// `cut` takes the drive away, with files under way and [`LATE`] of each job to come.
fn run_both(world: &World, to: &Path, after: usize, cut: impl FnOnce()) -> Ran {
    let done: Arc<Mutex<HashMap<VPath, Instant>>> = Arc::default();
    let gates: [Arc<Gate>; 2] = Default::default();
    let open_for = |files| gates.iter().for_each(|gate| gate.open_for(files));
    open_for(EARLY);
    let (tell, told) = mpsc::channel();
    let jobs: Vec<_> = (0..2u64)
        .map(|job| {
            let gate = gates[job as usize].clone();
            let mut fs = BufferedOnly::default();
            fs.by_kernel = job == 1;
            fs.before_copy = Some(Arc::new(move || gate.pass()));
            let fs: Arc<dyn FileSystem> = Arc::new(fs);
            let from = vp(&world.root.join(format!("s{job}")));
            let to = vp(&to.join(format!("to{job}")));
            let (options, cancel) = (PlanOptions::default(), CancelToken::new());
            let plan = block_on(plan_copy(&*fs, &[from], &to, options, &cancel)).unwrap();
            let journal = Journal::create(JobId(50 + job), &world.state).unwrap();
            let (done, tell) = (done.clone(), tell.clone());
            std::thread::spawn(move || run(fs, job, plan, journal, &done, &tell))
        })
        .collect();
    drop(tell);
    for nth in 0..after {
        let heard = told.recv_timeout(Duration::from_secs(120));
        heard.unwrap_or_else(|e| panic!("only {nth} of {after} files were done: {e}"));
    }
    let before = done.lock().unwrap().keys().cloned().collect();
    open_for(FILES - LATE);
    let began = Instant::now();
    cut();
    let cut = [began, Instant::now()];
    open_for(u64::MAX);
    let reports = jobs.into_iter().map(|j| j.join().unwrap()).collect();
    let said = done.lock().unwrap().clone();
    Ran {
        before,
        said,
        cut,
        reports,
    }
}

/// What the jobs copy, and where to, below `to`.
fn set_up(world: &World, to: &Path) {
    for job in 0..2 {
        std::fs::create_dir(to.join(format!("to{job}"))).unwrap();
        for i in 0..FILES {
            let file = world.root.join(format!("s{job}/d{}/f{i:03}", i % 5));
            write_file(&file, &content(job, i));
        }
    }
}

/// How many files are done when the drive goes.
const CUTS: [usize; 3] = [1, 150, 500];

/// What the drive keeps of what was finished when it goes.
#[derive(Clone, Copy, PartialEq)]
enum Keeps {
    /// All of it: nothing finished is in question.
    Journal,
    /// What had been said to be done until then, but it keeps no journal: what
    /// was finished is in question.
    Finished,
    /// Not even that (NTFS): what was finished is in question, and can be gone.
    Nothing,
}

fn two_jobs(make: fn() -> Option<FlakeyFs>, keeps: Keeps) {
    for after in CUTS {
        let Some(drive) = make() else {
            eprintln!("skipped: no tool to make this one");
            return;
        };
        let world = World::new();
        set_up(&world, &drive.mnt);
        drive.settle();
        let ran = run_both(&world, &drive.mnt, after, || drive.mode("error"));
        drive.remount();

        let case = format!("{}, after {after}", drive.kind);
        for (job, report) in (0..2).zip(&ran.reports) {
            let failed = |at: &VPath| report.errors.iter().any(|e| e.path.as_ref() == Some(at));
            let in_question = |at: &VPath| report.in_question.iter().any(|e| e.path == *at);
            let mut damaged = 0;
            for i in 0..FILES {
                let file = copy_of(&drive.mnt, job, i);
                let at = vp(&file);
                if keeps != Keeps::Journal && ran.said.contains_key(&at) {
                    assert!(
                        failed(&at) || in_question(&at),
                        "{case}: {at} was done, and job {job} does not say that it is in \
                         question: {report:?}"
                    );
                }
                let (now, whole) = (std::fs::read(&file), content(job, i));
                if now.as_ref().is_ok_and(|now| *now == whole) {
                    continue;
                }
                damaged += 1;
                let found = || match &now {
                    Err(e) => e.to_string(),
                    Ok(now) => {
                        let same = now.iter().zip(&whole).take_while(|(a, b)| a == b);
                        let (is, was) = (now.len(), whole.len());
                        format!("{is} of {was} bytes, the first {} right", same.count())
                    }
                };
                // Before (-) or after it.
                let ms = |at: Instant, of: Instant| {
                    let after = at.saturating_duration_since(of).as_secs_f64();
                    (after - of.saturating_duration_since(at).as_secs_f64()) * 1000.0
                };
                let said = || {
                    let at = *ran.said.get(&at)?;
                    let [began, gone] = ran.cut.map(|of| ms(at, of));
                    Some(format!(
                        "{began:.1} ms after the drive began to go, {gone:.1} after it had"
                    ))
                };
                assert!(
                    keeps == Keeps::Nothing || !ran.before.contains(&at),
                    "{case}: {at} was done and is damaged: {}, done {:?}",
                    found(),
                    said()
                );
                assert!(
                    failed(&at) || in_question(&at) || !ran.said.contains_key(&at),
                    "{case}: {at} is damaged, and job {job} does not say so: {}, done {:?}: \
                     {report:?}",
                    found(),
                    said()
                );
            }
            for entry in &report.in_question {
                assert!(keeps != Keeps::Journal, "{case}: {entry:?}");
                assert!(ran.said.contains_key(&entry.path), "{case}: {entry:?}");
                assert!(!failed(&entry.path), "{case}: {entry:?}");
                let i: u64 = entry.path.inner().as_str()[entry.path.inner().as_str().len() - 3..]
                    .parse()
                    .unwrap();
                let from = world.root.join(format!("s{job}/d{}/f{i:03}", i % 5));
                assert_eq!(entry.source, Some(vp(&from)), "{case}: {entry:?}");
            }
            assert!(
                damaged >= LATE,
                "{case}: job {job} lost {damaged} files, and {LATE} were not begun when the \
                 drive went: this proves nothing"
            );
        }
    }
}

/// That the drive goes in the middle of both jobs, however fast they are: what the
/// tests that need root count on. Here it stays.
#[test]
fn the_drive_goes_in_the_middle_of_both_jobs() {
    for after in CUTS {
        let world = World::new();
        let to = world.root.join("drive");
        std::fs::create_dir(&to).unwrap();
        set_up(&world, &to);
        let there = |job: u64| {
            (0..FILES)
                .filter(|i| copy_of(&to, job, *i).exists())
                .count() as u64
        };
        let ran = run_both(&world, &to, after, || {
            let began = Instant::now();
            while (0..2).any(|job| there(job) < FILES - LATE) {
                assert!(began.elapsed() < Duration::from_secs(120), "after {after}");
                std::thread::sleep(Duration::from_millis(20));
            }
            // However long it takes to go.
            std::thread::sleep(Duration::from_millis(500));
            for job in 0..2 {
                assert_eq!(there(job), FILES - LATE, "after {after}, job {job}");
            }
        });
        assert!(ran.before.len() >= after);
        assert_eq!(ran.said.len() as u64, 2 * FILES);
        for (job, report) in (0..2).zip(&ran.reports) {
            assert!(report.errors.is_empty(), "{report:?}");
            assert!(report.in_question.is_empty(), "{report:?}");
            for i in 0..FILES {
                let now = std::fs::read(copy_of(&to, job, i)).unwrap();
                assert!(now == content(job, i), "after {after}, job {job}, file {i}");
            }
        }
    }
}

fn run(
    fs: Arc<dyn FileSystem>,
    job: u64,
    plan: Plan,
    journal: Journal,
    done: &Mutex<HashMap<VPath, Instant>>,
    tell: &mpsc::Sender<()>,
) -> JobReport {
    let steps = plan.steps.clone();
    block_on(async move {
        let (events, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let (id, control) = (JobId(50 + job), ExecutionControl::new());
        let its_control = control.clone();
        let running = execute(
            fs,
            id,
            JobKind::Copy,
            plan,
            journal,
            4,
            events,
            its_control,
            None,
        );
        let listening = async {
            while let Some(event) = heard.recv().await {
                match event {
                    JobEvent::StepCompleted { step_index, .. } => {
                        if let Step::CopyFile { dest, .. } = &steps[step_index as usize] {
                            done.lock().unwrap().insert(dest.clone(), Instant::now());
                            let _ = tell.send(());
                        }
                    }
                    // A drive that is gone may say that it is full.
                    JobEvent::QueuePausedForSpace { .. } => control.cancel(),
                    _ => {}
                }
            }
        };
        tokio::join!(running, listening).0
    })
}

// (A process each: a drive that failed is not trusted again by the same one,
// and the next may get its number.)

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_two_jobs_on_a_fat_stick_that_goes_say_what_is_damaged() {
    two_jobs(|| Some(FlakeyFs::vfat(64)), Keeps::Finished);
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_two_jobs_on_an_ext4_drive_that_goes_say_what_is_damaged() {
    two_jobs(|| Some(FlakeyFs::new(64)), Keeps::Journal);
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_two_jobs_on_a_drive_without_a_journal_that_goes_say_what_is_damaged() {
    two_jobs(|| Some(FlakeyFs::without_journal(64)), Keeps::Finished);
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_two_jobs_on_an_ntfs_drive_that_goes_say_what_is_damaged() {
    two_jobs(|| FlakeyFs::ntfs3(64), Keeps::Nothing);
}
