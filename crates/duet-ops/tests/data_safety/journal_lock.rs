// SPDX-License-Identifier: MIT
//! Two Duets and one journal: only one writes to it, and an interrupted job is
//! gone on with once.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use duet_ops::{
    AnchorRole, Interrupted, JobEvent, JobId, JobKind, JobOutcome, Journal, JournalReader,
    JournalRecord, NotTaken, QueueManager, ResumeError, Step,
};
use duet_types::{ErrorKind, Timestamp};

use crate::drives::{in_a_process_of_its_own, killed_in_a_process_of_its_own, told};
use crate::harness::{
    Backend, Child, ChildSpec, FAILPOINT_ENV, JOB, RESUME_JOB, World, block_on, crash_at, pattern,
    resume, run_to_end, vp, write_file,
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
    // (What it had handed over to be written can have come after.)
    let after = std::fs::read(journal_of(&world.state, JOB)).unwrap();
    assert!(after.starts_with(&before), "something was cut off");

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

/// A job whose folder is away is asked for only by the one that has it, and can
/// be had again after each refusal: to discard it, too, which names what it
/// cannot reach.
#[test]
fn a_job_whose_folder_is_away_is_given_back_with_the_refusal() {
    let world = World::new();
    let spec = copy_of_a_tree(&world);
    let is_copy = |step: &Step| matches!(step, Step::CopyFile { .. });
    let copy = spec.plan.steps.iter().position(is_copy).unwrap();
    crash_at(&world, &spec, &format!("copy.before_publish@{copy}"));
    let partials = world.scan(JOB).unwrap().orphaned_partials;
    let mut roots = spec.plan.roots.iter();
    let to = roots.find(|root| root.role == AnchorRole::Destination);
    let to = std::path::PathBuf::from(to.unwrap().path.inner().as_str());
    let elsewhere = to.with_extension("elsewhere");
    std::fs::rename(&to, &elsewhere).unwrap();
    let before = std::fs::read(journal_of(&world.state, JOB)).unwrap();
    let fs = duet_vfs::LocalFs;
    let take = || Interrupted::take(JobId(JOB), &world.state);
    let is_away = |taken: &Interrupted| {
        let refused = block_on(taken.prepare_resume(&fs)).unwrap_err();
        assert!(matches!(refused, ResumeError::Away { .. }), "{refused:?}");
        assert!(matches!(take(), Err(NotTaken::InUse)));
    };
    is_away(&take().unwrap());
    // Another folder in its place.
    std::fs::create_dir(&to).unwrap();
    is_away(&take().unwrap());
    let after = std::fs::read(journal_of(&world.state, JOB)).unwrap();
    assert!(before == after, "nothing was noted");
    assert!(world.scan(JOB).unwrap().needs_attention(), "still offered");

    let taken = take().unwrap();
    let left = block_on(taken.discard_orphaned_partials(&fs)).unwrap();
    assert_eq!(left.partials.len(), partials.len(), "{left:?}");
    // (Of the copies that had only begun there may be nothing.)
    let mut there = 0;
    for (_, name) in &partials {
        let named = |at: &&duet_types::VPath| at.inner().as_str().ends_with(name);
        let named = left.partials.iter().find(named).expect(name);
        let named = Path::new(named.inner().as_str());
        let is = elsewhere.join(named.strip_prefix(&to).unwrap());
        assert!(!named.exists());
        there += usize::from(is.exists());
    }
    assert!(there > 0, "{partials:?}");
    taken.resolve("discarded").unwrap();
    assert!(matches!(take(), Err(NotTaken::Closed)));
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

/// A Duet that goes on with a job is killed when the later job has begun and the
/// interrupted one is not closed, or just before. Another one, whose list is
/// from before, does the rest: everything once, whichever of the two it takes.
#[test]
fn a_job_is_gone_on_with_once_when_its_resume_is_killed() {
    if let Some(state) = told() {
        goes_on(Path::new(&state));
        unreachable!("killed before");
    }
    let name = "journal_lock::a_job_is_gone_on_with_once_when_its_resume_is_killed";
    for (point, has_begun) in [
        ("journal.job_started.before_write", false),
        ("journal.job_started.after_fsync", true),
    ] {
        let world = World::new();
        let spec = copy_of_a_tree(&world);
        crash_at(&world, &spec, "step.after_effect@2");
        let state = world.state.to_str().unwrap();
        killed_in_a_process_of_its_own(name, state, point);

        let offered = JournalReader::scan(&world.state).unwrap();
        let mut offered = offered.into_iter().filter(|r| r.needs_attention());
        let report = offered.next().expect("one of them is offered");
        assert!(offered.next().is_none(), "{point}: both are");
        assert_eq!(report.job_id != JobId(JOB), has_begun, "{point}");
        let listed = Interrupted::take(JobId(JOB), &world.state);
        let is_free = if has_begun {
            matches!(listed, Err(NotTaken::Closed))
        } else {
            listed.is_ok()
        };
        assert!(is_free, "{point}: {listed:?}");
        drop(listed);
        let resumed = resume(&world, Backend::Local, &report);
        let resumed = resumed.report.expect("work was left");
        assert!(resumed.errors.is_empty(), "{point}: {resumed:?}");
        let again = Interrupted::take(JobId(JOB), &world.state);
        assert!(matches!(again, Err(NotTaken::Closed)), "{point}: {again:?}");
    }
}

/// The product's resume of [`JOB`], through the queue, until the later job ends.
fn goes_on(state: &Path) {
    let taken = Interrupted::take(JobId(JOB), state).unwrap();
    let fs = Backend::Local.fs();
    block_on(async {
        let resume = taken.prepare_resume(&*fs).await.unwrap();
        let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let queue = QueueManager::new(1, events);
        let state = state.to_path_buf();
        let (_, closed) = queue.enqueue_resumed(taken, resume.plan, 0, fs, state, 2, None);
        closed.await.unwrap().unwrap();
        while let Some(event) = seen.recv().await {
            if let JobEvent::Finished { report, .. } = event {
                assert!(report.errors.is_empty(), "{report:?}");
                return;
            }
        }
        panic!("it never ended");
    });
}

/// The same, but it only stands still there: nobody else gets either of the two
/// jobs, however long that takes. Then it goes on, or is killed after all.
#[test]
fn a_resume_that_stands_still_keeps_both_jobs() {
    if let Some(state) = told() {
        return goes_on(Path::new(&state));
    }
    let name = "journal_lock::a_resume_that_stands_still_keeps_both_jobs";
    for is_killed in [false, true] {
        let world = World::new();
        let spec = copy_of_a_tree(&world);
        crash_at(&world, &spec, "step.after_effect@2");
        let hold = world.state.join("hold");
        std::fs::create_dir(&hold).unwrap();
        let mut other = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("DUET_DRIVES_ALONE", &world.state)
            .env(FAILPOINT_ENV, "journal.job_started.after_fsync")
            .env("DUET_FAILPOINT_HOLD", &hold)
            .spawn()
            .unwrap();
        let began = Instant::now();
        while !hold.join("reached").exists() {
            assert!(began.elapsed() < Duration::from_secs(60), "never got there");
            assert!(other.try_wait().unwrap().is_none(), "it has ended");
            std::thread::sleep(Duration::from_millis(5));
        }

        let scanned = JournalReader::scan_each(&world.state).unwrap();
        let taken = Interrupted::take(JobId(JOB), &world.state).map(drop);
        let later = scanned.running.iter().find_map(|path| {
            let number = path.file_stem()?.to_str()?.parse().ok()?;
            (number != JOB).then_some(number)
        });
        let of_later = later.map(|job| Interrupted::take(JobId(job), &world.state).map(drop));
        if is_killed {
            other.kill().unwrap();
        } else {
            std::fs::write(hold.join("release"), b"").unwrap();
        }
        let ended = other.wait().unwrap();
        assert_eq!(ended.success(), !is_killed, "{ended}");
        assert_eq!(scanned.running.len(), 2, "{scanned:?}");
        assert!(scanned.reports.is_empty(), "{scanned:?}");
        assert!(matches!(taken, Err(NotTaken::InUse)), "{taken:?}");
        let of_later = of_later.unwrap();
        assert!(matches!(of_later, Err(NotTaken::InUse)), "{of_later:?}");

        let taken = Interrupted::take(JobId(JOB), &world.state);
        assert!(matches!(taken, Err(NotTaken::Closed)), "{taken:?}");
        let reports = JournalReader::scan(&world.state).unwrap();
        let mut offered = reports.into_iter().filter(|r| r.needs_attention());
        let offered = (offered.next(), offered.next());
        if is_killed {
            let (Some(report), None) = offered else {
                panic!("{offered:?}");
            };
            assert_eq!(Some(report.job_id.0), later);
            let resumed = resume(&world, Backend::Local, &report);
            let resumed = resumed.report.expect("work was left");
            assert!(resumed.errors.is_empty(), "{resumed:?}");
        } else {
            assert!(matches!(offered, (None, None)), "{offered:?}");
        }
    }
}

/// The later job was begun by a newer Duet, and its journal has a record this
/// one does not know: the interrupted one is not taken all the same; nor if it
/// cannot be told whether it is a later job of this one, and then it says so.
#[test]
fn a_job_is_not_taken_if_a_journal_that_cannot_be_read_can_go_on_with_it() {
    let world = World::new();
    crash_at(&world, &copy_of_a_tree(&world), "step.after_effect@2");
    let before = std::fs::read(journal_of(&world.state, JOB)).unwrap();
    let first = before.split(|byte| *byte == b'\n').next().unwrap();
    let later = journal_of(&world.state, RESUME_JOB);
    let take = || Interrupted::take(JobId(JOB), &world.state);
    let is_offered = || {
        let scanned = JournalReader::scan_each(&world.state).unwrap();
        assert_eq!(scanned.unreadable.len(), 1);
        scanned.reports.iter().any(|r| r.job_id == JobId(JOB))
    };
    let with = |goes_on_with: serde_json::Value| {
        let mut started: serde_json::Value = serde_json::from_slice(first).unwrap();
        started["JobStarted"]["job_id"] = RESUME_JOB.into();
        started["JobStarted"]["plan"]["goes_on_with"] = goes_on_with;
        format!("{started}\n{{\"FromTheFuture\":{{}}}}\n")
    };

    std::fs::write(&later, with(JOB.into())).unwrap();
    let taken = take();
    assert!(matches!(taken, Err(NotTaken::Closed)), "{taken:?}");
    assert!(!is_offered());

    for unclear in [
        with("someone".into()),
        "{\"FromTheFuture\":{}}\n".to_string(),
        format!("damaged\n{}", with(JOB.into())),
    ] {
        std::fs::write(&later, &unclear).unwrap();
        let taken = take();
        let Err(NotTaken::Unclear(path, _)) = &taken else {
            panic!("{unclear}: {taken:?}");
        };
        assert_eq!(*path, later);
        assert!(is_offered());
    }
    // So can one whose name is no number.
    let unnamed = world.state.join("jobs/copy of 0.journal");
    std::fs::rename(&later, &unnamed).unwrap();
    let taken = take();
    assert!(
        matches!(&taken, Err(NotTaken::Unclear(path, _)) if *path == unnamed),
        "{taken:?}"
    );
    let after = std::fs::read(journal_of(&world.state, JOB)).unwrap();
    assert_eq!(after, before, "nothing was touched");
    // An earlier job does not go on with a later one, but hides no later one either.
    let earlier = journal_of(&world.state, JOB - 1);
    std::fs::rename(&unnamed, &earlier).unwrap();
    assert!(is_offered());
    drop(take().unwrap());
    std::fs::write(&later, "{\"FromTheFuture\":{}}\n").unwrap();
    let taken = take();
    assert!(
        matches!(&taken, Err(NotTaken::Unclear(path, _)) if *path == later),
        "{taken:?}"
    );
    std::fs::remove_file(&earlier).unwrap();

    // One of another job, and one that was cut off before it could do anything.
    for harmless in [with((JOB + 7).into()), with(serde_json::Value::Null)] {
        std::fs::write(&later, &harmless).unwrap();
        drop(take().unwrap());
    }
    std::fs::write(&later, &with(JOB.into())[..60]).unwrap();
    drop(take().unwrap());
}

/// A resume is given up on while a flush of it still waits for the drive: the job
/// is there to be taken again at once, also before the drive answers.
#[test]
fn a_resume_given_up_at_a_drive_that_hangs_does_not_hold_the_job() {
    use crate::unmount::{Device, DeviceFs};
    use std::sync::Arc;
    let world = World::new();
    let src = world.root.join("src");
    for n in 0..30 {
        std::fs::create_dir_all(src.join(format!("{n}"))).unwrap();
    }
    // (Copied after all the folders are made: with it they go on record.)
    write_file(&src.join("0/z"), b"content");
    let dst = world.root.join("dst");
    std::fs::create_dir(&dst).unwrap();
    let (options, cancel) = (Default::default(), duet_ops::CancelToken::new());
    let (sources, into) = ([vp(&src)], vp(&dst));
    let plan = duet_ops::plan_copy(&duet_vfs::LocalFs, &sources, &into, options, &cancel);
    let plan = block_on(plan).unwrap();
    let last = plan.steps.len() - 1;
    let spec = ChildSpec {
        plan,
        kind: JobKind::Copy,
        job_id: JOB,
        state_dir: world.state.clone(),
        concurrency: 1,
        backend: Backend::Local,
        linger: false,
    };
    crash_at(&world, &spec, &format!("step.after_effect@{last}"));

    let [waits, answers] = [0; 2].map(|_| Arc::new(AtomicBool::new(false)));
    let mut fs = DeviceFs::new(Device::Mounted);
    fs.confines = true;
    let (is_reached, goes_on) = (Arc::clone(&waits), Arc::clone(&answers));
    fs.at_call = Some(Arc::new(move |op, _| {
        if op == "sync_fs" {
            is_reached.store(true, Ordering::SeqCst);
            while !goes_on.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        None
    }));
    let runtime = crate::harness::build_runtime();
    let taken = Interrupted::take(JobId(JOB), &world.state).unwrap();
    let open = taken.report().incomplete_steps.clone();
    let prepared = runtime.block_on(taken.prepare_resume(&fs));
    let was_reached = waits.load(Ordering::SeqCst);
    drop(taken);
    let again = Interrupted::take(JobId(JOB), &world.state).map(drop);
    let runs = is_running(&world.state, JOB);
    answers.store(true, Ordering::SeqCst); // Or the runtime waits for it.
    prepared.unwrap();
    assert!(was_reached, "no flush of the whole drive, open: {open:?}");
    again.unwrap();
    assert!(!runs);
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
