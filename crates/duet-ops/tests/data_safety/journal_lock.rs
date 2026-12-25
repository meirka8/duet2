// SPDX-License-Identifier: MIT
//! Two Duets and one journal: only one writes to it, and an interrupted job is
//! gone on with once.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use duet_ops::{
    Interrupted, JobId, JobKind, JobOutcome, Journal, JournalReader, JournalRecord, NotTaken, Step,
};
use duet_types::{ErrorKind, Timestamp};

use crate::drives::{in_a_process_of_its_own, told};
use crate::harness::{
    Backend, Child, ChildSpec, JOB, RESUME_JOB, World, block_on, crash_at, pattern, resume,
    run_to_end, vp, write_file,
};
use crate::scenarios;

fn copy_of_a_tree(world: &World) -> ChildSpec {
    scenarios::copy_tree(world, false).spec(world, Backend::Local)
}

fn journal_of(state: &Path, job: u64) -> std::path::PathBuf {
    state.join(format!("jobs/{job}.journal"))
}

fn is_running(state: &Path, job: u64) -> bool {
    let scanned = JournalReader::scan_each(state).unwrap();
    assert!(scanned.unreadable.is_empty(), "{:?}", scanned.unreadable);
    let offered = scanned.reports.iter().any(|r| r.job_id == JobId(job));
    let running = scanned.running.contains(&journal_of(state, job));
    assert!(!(offered && running));
    running
}

/// A job that runs in another process is not offered, not resumed and not
/// touched; killed, it is.
#[test]
fn a_job_of_another_process_is_its_own_until_that_dies() {
    let world = World::new();
    let spec = copy_of_a_tree(&world);
    let hold = world.state.join("hold");
    std::fs::create_dir(&hold).unwrap();
    let at = "step.before_effect@2";
    let mut child = Child::spawn_holding(&world, &spec, Some(at), Some(&hold));
    let began = Instant::now();
    while std::fs::read_dir(&hold).unwrap().next().is_none() {
        assert!(began.elapsed() < Duration::from_secs(60), "never got there");
        std::thread::sleep(Duration::from_millis(5));
    }

    let before = std::fs::read(journal_of(&world.state, JOB)).unwrap();
    assert!(is_running(&world.state, JOB));
    let taken = Interrupted::take(JobId(JOB), &world.state);
    assert!(matches!(taken, Err(NotTaken::InUse)), "{taken:?}");
    let opened = Journal::open(JobId(JOB), &world.state).unwrap_err();
    assert_eq!(opened.kind(), ErrorKind::Retryable, "{opened}");
    assert!(is_running(&world.state, JOB), "asking takes nothing");
    assert_eq!(
        std::fs::read(journal_of(&world.state, JOB)).unwrap(),
        before
    );

    child.kill();
    child.wait();
    assert!(!is_running(&world.state, JOB));
    let report = world.scan(JOB).expect("offered");
    assert!(report.needs_attention());
    let resumed = resume(&world, Backend::Local, &report);
    let resumed = resumed.report.expect("work was left");
    assert!(resumed.errors.is_empty(), "{resumed:?}");
}

/// While another process appends, opening the journal cuts nothing: every
/// record whose append returned is there.
#[test]
fn opening_a_journal_beside_its_writer_loses_no_record() {
    // (Many short ones: a long one takes too long to read to be caught in the
    // middle of a write.)
    const JOURNALS: u64 = 40;
    const BATCHES: u32 = 40;
    const RECORDS: u32 = 128;
    if let Some(state) = told() {
        let state = Path::new(&state);
        for job in 1..=JOURNALS {
            let mut journal = Journal::create(JobId(job), state).unwrap();
            let mut step_index = 0;
            for _ in 0..BATCHES {
                let record = || {
                    step_index += 1;
                    let (path, reason) = (vp(state), "why ".repeat(60));
                    let step = Step::Skip { path, reason };
                    JournalRecord::Intent {
                        step_index,
                        step,
                        partial_name: None,
                    }
                };
                let batch: Vec<_> = std::iter::repeat_with(record)
                    .take(RECORDS as usize)
                    .collect();
                journal.append_batch(&batch).unwrap();
            }
        }
        return;
    }
    let world = World::new();
    let done = AtomicBool::new(false);
    let refused = AtomicU64::new(0);
    std::thread::scope(|threads| {
        threads.spawn(|| {
            let name = "journal_lock::opening_a_journal_beside_its_writer_loses_no_record";
            let ran = std::panic::catch_unwind(|| {
                in_a_process_of_its_own(name, world.state.to_str().unwrap());
            });
            done.store(true, Ordering::SeqCst);
            ran.unwrap();
        });
        for _ in 0..3 {
            threads.spawn(|| {
                let mut job = 1;
                while !done.load(Ordering::SeqCst) {
                    // (Not made here: the number is to be the child's.)
                    if !journal_of(&world.state, job).exists() {
                        continue;
                    }
                    if let Err(e) = Journal::open(JobId(job), &world.state) {
                        assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
                        refused.fetch_add(1, Ordering::SeqCst);
                    }
                    if journal_of(&world.state, job + 1).exists() {
                        job += 1;
                    }
                }
            });
        }
    });
    assert!(refused.into_inner() > 0);
    for job in 1..=JOURNALS {
        let text = std::fs::read(journal_of(&world.state, job)).unwrap();
        let records = text
            .split(|byte| *byte == b'\n')
            .filter(|line| serde_json::from_slice::<JournalRecord>(line).is_ok());
        assert_eq!(records.count(), (BATCHES * RECORDS) as usize, "{job}");
    }
}

/// Of several that want to go on with one job, one does; and once that is done,
/// none of the others can.
#[test]
fn an_interrupted_job_is_taken_once() {
    let world = World::new();
    crash_at(&world, &copy_of_a_tree(&world), "step.after_effect@2");
    let taken: Vec<_> = std::thread::scope(|threads| {
        let take = || Interrupted::take(JobId(JOB), &world.state);
        let all: Vec<_> = (0..8).map(|_| threads.spawn(take)).collect();
        all.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let (taken, not): (Vec<_>, Vec<_>) = taken.into_iter().partition(Result::is_ok);
    assert_eq!(taken.len(), 1);
    let not: Vec<_> = not.into_iter().map(Result::unwrap_err).collect();
    assert!(not.iter().all(|e| matches!(e, NotTaken::InUse)), "{not:?}");
    let taken = taken.into_iter().next().unwrap().unwrap();
    assert!(is_running(&world.state, JOB), "not offered meanwhile");
    // Not done after all: there for the next.
    drop(taken);
    let taken = Interrupted::take(JobId(JOB), &world.state).unwrap();
    taken.resolve("done").unwrap();
    let again = Interrupted::take(JobId(JOB), &world.state);
    assert!(matches!(again, Err(NotTaken::Closed)), "{again:?}");
}

/// Another Duet went on with the job, and died before it could close its
/// journal: the later job is offered, this one is not, although a dialog that
/// is open since before shows it.
#[test]
fn a_job_another_one_went_on_with_is_not_taken() {
    for finished in [false, true] {
        let world = World::new();
        let spec = copy_of_a_tree(&world);
        crash_at(&world, &spec, "step.after_effect@2");
        let report = world.scan(JOB).unwrap();
        let taken = Interrupted::take(JobId(JOB), &world.state).unwrap();
        let resume = block_on(taken.prepare_resume(&duet_vfs::LocalFs)).unwrap();
        drop(taken);
        // (What the queue sets.)
        let mut plan = serde_json::to_value(&resume.plan).unwrap();
        plan["goes_on_with"] = serde_json::to_value(report.job_id).unwrap();
        let later = ChildSpec {
            plan: serde_json::from_value(plan).unwrap(),
            job_id: RESUME_JOB,
            ..spec
        };
        if finished {
            run_to_end(&world, &later);
        } else {
            crash_at(&world, &later, "step.before_effect@1");
        }
        let taken = Interrupted::take(JobId(JOB), &world.state);
        assert!(matches!(taken, Err(NotTaken::Closed)), "{taken:?}");
        let later = Interrupted::take(JobId(RESUME_JOB), &world.state);
        assert_eq!(later.is_ok(), !finished, "{later:?}");
    }
}

/// What a crash left half written is cut off by whoever takes the job, and what
/// it then notes is read again.
#[test]
fn a_taken_job_has_its_torn_end_cut_and_is_closed_after_it() {
    use std::io::Write as _;
    let world = World::new();
    crash_at(&world, &copy_of_a_tree(&world), "step.after_effect@2");
    let path = journal_of(&world.state, JOB);
    let whole = std::fs::read(&path).unwrap();
    let mut file = std::fs::File::options().append(true).open(&path).unwrap();
    file.write_all(b"{\"Completion\":{\"step_ind").unwrap();
    let taken = Interrupted::take(JobId(JOB), &world.state).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), whole);
    taken.resolve("done").unwrap();
    assert!(!world.scan(JOB).unwrap().needs_attention());
}

/// A journal that is not there is not made by asking for it.
#[test]
fn a_job_without_a_journal_is_not_taken() {
    let world = World::new();
    let taken = Interrupted::take(JobId(JOB), &world.state);
    let Err(NotTaken::Journal(e)) = taken else {
        panic!("{taken:?}");
    };
    assert_eq!(e.kind(), ErrorKind::NotFound);
    assert!(!journal_of(&world.state, JOB).exists());
}

/// A journal is free again as soon as its job is over.
#[test]
fn a_finished_job_lets_its_journal_go() {
    let world = World::new();
    write_file(&world.root.join("a"), &pattern(1, 100));
    let spec = copy_of_a_tree(&world);
    for job in 1..20 {
        let report = crate::harness::run_job(
            Backend::Local.fs(),
            &world.state,
            job,
            JobKind::Copy,
            spec.plan.clone(),
            2,
        );
        assert!(report.finished_at.is_some());
        let mut journal = Journal::open(JobId(job), &world.state).unwrap();
        journal
            .append(&JournalRecord::JobFinished {
                outcome: JobOutcome::Completed,
                finished_at: Timestamp::EPOCH,
            })
            .unwrap();
    }
}
