// SPDX-License-Identifier: MIT
//! Two jobs of one Duet that copy to the same drive when it goes.
//!
//! The kernel tells of a failed write once, to whoever flushes next. One of the
//! jobs copies by the buffered fallback (as out of an archive), the other by
//! the kernel, and the drive is pulled out while both run: what either said to
//! be done until then is whole, and of what either says afterwards every
//! damaged file is named.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, mpsc};

use duet_ops::{
    CancelToken, ExecutionControl, JobEvent, JobId, JobKind, JobReport, Journal, Plan, PlanOptions,
    Step, execute, plan_copy,
};
use duet_types::VPath;
use duet_vfs::FileSystem;

use crate::harness::{Backend, World, block_on, pattern, vp, write_file};
use crate::privileged::FlakeyFs;

const FILES: u64 = 600;

fn content(job: u64, i: u64) -> Vec<u8> {
    pattern(
        job * 1000 + i,
        if i.is_multiple_of(20) { 300_000 } else { 5000 },
    )
}

fn two_jobs(make: fn() -> Option<FlakeyFs>) {
    let mut damaged = 0;
    for after in [1, 150, 500] {
        let Some(drive) = make() else {
            eprintln!("skipped: no tool to make this one");
            return;
        };
        let world = World::new();
        let to = |job: u64| drive.mnt.join(format!("to{job}"));
        for job in 0..2 {
            std::fs::create_dir(to(job)).unwrap();
            for i in 0..FILES {
                let file = world.root.join(format!("s{job}/d{}/f{i:03}", i % 5));
                write_file(&file, &content(job, i));
            }
        }
        drive.settle();

        let done: Arc<Mutex<HashSet<VPath>>> = Arc::default();
        let (tell, told) = mpsc::channel();
        let jobs: Vec<_> = [Backend::Buffered, Backend::Local]
            .into_iter()
            .zip(0..)
            .map(|(backend, job)| {
                let (from, to) = (vp(&world.root.join(format!("s{job}"))), vp(&to(job)));
                let (fs, options) = (backend.fs(), PlanOptions::default());
                let cancel = CancelToken::new();
                let plan = block_on(plan_copy(&*fs, &[from], &to, options, &cancel)).unwrap();
                let journal = Journal::create(JobId(50 + job), &world.state).unwrap();
                let (done, tell) = (done.clone(), tell.clone());
                std::thread::spawn(move || run(fs, job, plan, journal, &done, &tell))
            })
            .collect();
        drop(tell);
        let said = told.iter().take(after).count();
        assert_eq!(said, after, "both are over already");
        let before = done.lock().unwrap().clone();
        drive.mode("error");
        let reports: Vec<JobReport> = jobs.into_iter().map(|j| j.join().unwrap()).collect();
        let said = done.lock().unwrap().clone();
        drive.remount();

        let case = format!("{}, after {after}", drive.kind);
        for (job, report) in (0..2).zip(&reports) {
            for i in 0..FILES {
                let file = to(job).join(format!("s{job}/d{}/f{i:03}", i % 5));
                let at = vp(&file);
                if std::fs::read(&file).is_ok_and(|now| now == content(job, i)) {
                    continue;
                }
                damaged += 1;
                assert!(
                    !before.contains(&at),
                    "{case}: {at} was done and is damaged"
                );
                let named = report.errors.iter().any(|e| e.path.as_ref() == Some(&at));
                assert!(
                    named || !said.contains(&at),
                    "{case}: {at} is damaged, and job {job} does not say so: {report:?}"
                );
            }
        }
    }
    // (The last cut can come after both.)
    assert!(damaged > 0, "nothing was lost: this proves nothing");
}

fn run(
    fs: Arc<dyn FileSystem>,
    job: u64,
    plan: Plan,
    journal: Journal,
    done: &Mutex<HashSet<VPath>>,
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
                            done.lock().unwrap().insert(dest.clone());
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
    two_jobs(|| Some(FlakeyFs::vfat(64)));
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_two_jobs_on_an_ext4_drive_that_goes_say_what_is_damaged() {
    two_jobs(|| Some(FlakeyFs::new(64)));
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_two_jobs_on_a_drive_without_a_journal_that_goes_say_what_is_damaged() {
    two_jobs(|| Some(FlakeyFs::without_journal(64)));
}

#[test]
#[ignore = "needs root (loop device / dm-flakey): run by CI's data-safety (privileged) job"]
fn dm_error_two_jobs_on_an_ntfs_drive_that_goes_say_what_is_damaged() {
    two_jobs(|| FlakeyFs::ntfs3(64));
}
