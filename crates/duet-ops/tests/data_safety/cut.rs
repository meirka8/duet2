// SPDX-License-Identifier: MIT
//! Drives that were cut off while a job wrote to them (`duet_ops`'s
//! `drives::cut`): nothing is written there, and nothing removed, before the user
//! has said that the drive was checked; and what a journal says of a file there
//! is not believed after that either. [`DriveFs`] plays the drive; the real ones
//! are in `privileged`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_ops::{
    CutDrive, Discarded, Interrupted, JobId, JobKind, Plan, ResumeError, drives_checked,
    unchecked_drives,
};
use duet_types::VPath;

use crate::drives::{Drive, DriveFs, Fails, MARKER, Moved, NAMES};
use crate::harness::{Backend, JOB, RESUME_JOB, block_on, crash_at, pattern, resume, run_job, vp};
use crate::harness::{discard, write_file};
use crate::model::real;

fn stick(mounted: u64) -> Drive {
    Drive {
        id: Some(0xABCD),
        attached: Some(7),
        ..Drive::sound(mounted)
    }
}

/// Unplugged, or the computer was restarted.
fn plugged_in_again(drive: Drive) -> Drive {
    Drive {
        mounted: drive.mounted + 1,
        attached: drive.attached.map(|n| n + 1),
        failing: None,
        ..drive
    }
}

/// What is asked before a move to `drive`, by a Duet that was just started.
fn asked(moved: &Moved, drive: Drive) -> Vec<CutDrive> {
    moved.world.scan(JOB);
    if moved.sources().is_empty() {
        write_file(
            &moved.world.root.join("src/another.bin"),
            b"to be moved next",
        );
    }
    asked_now(moved, drive, JobKind::Move, &moved.plan(drive))
}

fn asked_now(moved: &Moved, drive: Drive, kind: JobKind, plan: &Plan) -> Vec<CutDrive> {
    let fs = DriveFs::new(drive);
    block_on(unchecked_drives(&fs, &moved.world.state, kind, plan)).unwrap()
}

/// A move that was killed when it had published a file, or before the end of its
/// step `step`.
fn killed(drive: Drive, at: &str) -> Moved {
    let moved = Moved::new();
    crash_at(&moved.world, &moved.spec(drive), at);
    moved
}

fn in_the_middle(moved: &Moved, drive: Drive) -> String {
    format!("step.after_effect@{}", moved.plan(drive).steps.len() / 3)
}

fn cut_in_the_middle(drive: Drive) -> Moved {
    let at = in_the_middle(&Moved::new(), drive);
    killed(drive, &at)
}

fn partials(moved: &Moved) -> Vec<PathBuf> {
    fn below(dir: &Path, into: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(".duet-partial-") {
                into.push(entry.path());
            } else if entry.file_type().unwrap().is_dir() {
                below(&entry.path(), into);
            }
        }
    }
    let mut found = Vec::new();
    below(&real(&moved.to), &mut found);
    found
}

fn cleared(moved: &Moved, drive: Drive) -> Discarded {
    let taken = Interrupted::take(JobId(JOB), &moved.world.state).unwrap();
    let discarded = block_on(taken.discard_orphaned_partials(&DriveFs::new(drive))).unwrap();
    taken.resolve("discarded").unwrap();
    discarded
}

#[test]
fn a_drive_that_was_cut_off_is_asked_about_until_it_was_checked() {
    let drive = stick(50_000);
    let moved = cut_in_the_middle(drive);
    let again = plugged_in_again(drive);
    let cut = asked(&moved, again);
    assert_eq!(cut.len(), 1, "{cut:?}");
    assert!(cut[0].is_named() && cut[0].kind() == JobKind::Move);
    assert_eq!(cut[0].at(), &moved.to);

    // Another drive, one with a journal, and one that is only read from.
    let other = Drive {
        id: Some(1),
        ..again
    };
    assert_eq!(asked(&moved, other), []);
    let sure = Drive {
        journal: true,
        ..again
    };
    assert_eq!(asked(&moved, sure), []);
    let copy = moved.plan(again);
    let mut from_there = copy.clone();
    for root in &mut from_there.roots {
        let there = real(&root.path).to_string_lossy().contains(MARKER);
        root.role = match there {
            true => duet_ops::AnchorRole::Source,
            false => duet_ops::AnchorRole::Destination,
        };
    }
    assert_eq!(asked_now(&moved, again, JobKind::Copy, &from_there), []);
    let moves_away = asked_now(&moved, again, JobKind::Move, &from_there);
    assert_eq!(moves_away, cut, "a move removes its sources");
    // One that cannot be told can be it, and so can one of the same name.
    let unnamed = Drive {
        id: Some(0),
        ..again
    };
    assert_eq!(asked(&moved, unnamed), cut);
    let twin = Drive {
        mounted: 60_000,
        attached: Some(90),
        ..again
    };
    assert_eq!(asked(&moved, twin), cut);

    // The discard forgets the job, not the drive.
    let left = partials(&moved);
    let discarded = cleared(&moved, again);
    assert_eq!(partials(&moved), left, "{discarded:?}");
    assert_eq!(asked(&moved, again), cut);
    drives_checked(&moved.world.state, &cut).unwrap();
    assert_eq!(asked(&moved, again), []);
    assert_eq!(asked(&moved, twin), []);

    // And the next cut is another one.
    let plan = moved.plan(again);
    let spec = crate::harness::ChildSpec {
        job_id: 700,
        plan,
        ..moved.spec(again)
    };
    crash_at(&moved.world, &spec, &in_the_middle(&moved, again));
    moved.world.scan(700);
    let last = plugged_in_again(again);
    let cut = asked_now(&moved, last, JobKind::Move, &moved.plan(last));
    assert_eq!(cut.len(), 1, "{cut:?}");
}

/// The kernel goes on writing: nothing is wrong with the drive.
#[test]
fn a_duet_that_was_only_killed_raises_no_question() {
    let drive = stick(51_000);
    let moved = cut_in_the_middle(drive);
    assert_eq!(asked(&moved, drive), []);
    // Before Linux 6.8 it can be another mount of the same number.
    let old = Drive {
        old_linux: true,
        ..drive
    };
    let before = cut_in_the_middle(old);
    assert_eq!(asked(&before, old).len(), 1);
    // Pulled out it stays mounted for a while, and the next one can get its
    // number: also the same drive once more.
    let dead = Drive {
        attached: None,
        id: Some(0),
        ..drive
    };
    assert_eq!(asked(&moved, dead).len(), 1);
    let replaced = Drive {
        attached: Some(8),
        ..drive
    };
    assert_eq!(asked(&moved, replaced).len(), 1);

    let report = moved.world.scan(JOB).unwrap();
    let resumed = resume(&moved.world, Backend::Drive(drive), &report);
    assert!(moved.sources().is_empty(), "{:?}", resumed.report);
    assert_eq!(asked(&moved, drive), []);
    // (That it is not asked about after that is tested with real drives: a
    // journal is closed by a look at those.)
}

/// Written by a Duet without the field.
#[test]
fn a_journal_that_does_not_name_the_drive_raises_the_question_for_any() {
    let drive = stick(52_000);
    let moved = cut_in_the_middle(drive);
    crate::drives::forget_the_drives(&moved.world.state);
    let other = Drive {
        id: Some(9),
        ..drive
    };
    let cut = asked(&moved, other);
    assert!(!cut.is_empty() && !cut[0].is_named(), "{cut:?}");
    drives_checked(&moved.world.state, &cut).unwrap();
    assert_eq!(asked(&moved, other), []);
}

/// Duet goes on, the job comes to its end: with failures, or by its last step.
#[test]
fn a_drive_that_fails_while_duet_runs_is_asked_about_once_it_was_unplugged() {
    let moved = Moved::new();
    let drive = Drive {
        failing: Some(1),
        fails: Fails::Flush,
        ..stick(53_000)
    };
    moved.run(DriveFs::new(drive), JOB, &moved.plan(drive), "it fails");
    let sound = Drive {
        failing: None,
        ..drive
    };
    assert_eq!(asked(&moved, sound), [], "it is still mounted");
    assert_eq!(asked(&moved, plugged_in_again(drive)).len(), 1);

    let well = Moved::new();
    let drive = stick(54_000);
    well.run(DriveFs::new(drive), JOB, &well.plan(drive), "it goes well");
    assert_eq!(asked(&well, plugged_in_again(drive)), []);
    let old = Drive {
        old_linux: true,
        ..drive
    };
    let well = Moved::new();
    well.run(DriveFs::new(old), JOB, &well.plan(old), "on an older Linux");
    assert_eq!(asked(&well, plugged_in_again(old)), []);
}

/// Between any two things that are written down.
#[test]
fn no_kill_makes_duet_forget_that_a_drive_was_cut_off() {
    let drive = Drive {
        failing: Some(1),
        ..stick(55_000)
    };
    for at in ["drives.cut.noted@0", "journal.drive_failed.after_fsync@0"] {
        let moved = killed(drive, at);
        let again = plugged_in_again(drive);
        assert_eq!(asked(&moved, again).len(), 1, "{at}");
    }
    // All was done, and only the end of the job is missing from its journal.
    let drive = stick(56_000);
    let moved = Moved::new();
    let last = moved.plan(drive).steps.len() - 1;
    let moved = killed(drive, &format!("step.after_effect@{last}"));
    assert_eq!(asked(&moved, plugged_in_again(drive)).len(), 1);
}

#[test]
fn an_answer_or_a_note_that_cannot_be_written_or_read_is_an_error() {
    let drive = stick(57_000);
    let moved = cut_in_the_middle(drive);
    let again = plugged_in_again(drive);
    let cut = asked(&moved, again);
    let notes = moved.world.state.join("cut-drives");
    std::fs::create_dir(&notes).unwrap();
    drives_checked(&moved.world.state, &cut).unwrap_err();
    let ask = || {
        let (fs, plan) = (DriveFs::new(again), moved.plan(again));
        block_on(unchecked_drives(
            &fs,
            &moved.world.state,
            JobKind::Move,
            &plan,
        ))
    };
    ask().unwrap_err();
    // Then the job stays, which knows it too.
    let taken = Interrupted::take(JobId(JOB), &moved.world.state).unwrap();
    let refused = block_on(taken.prepare_resume(&DriveFs::new(again))).unwrap_err();
    assert!(matches!(refused, ResumeError::Unread(_)), "{refused:?}");
    block_on(taken.discard_orphaned_partials(&DriveFs::new(again))).unwrap_err();
    taken.resolve("discarded").unwrap_err();
    std::fs::remove_dir(&notes).unwrap();
    assert_eq!(asked(&moved, again), cut);
    // Torn by a crash, and by a newer Duet.
    std::fs::write(&notes, b"\n{\"Cut\":{\"jo").unwrap();
    assert_eq!(ask().unwrap(), cut);
    drives_checked(&moved.world.state, &cut).unwrap();
    assert_eq!(ask().unwrap(), []);
    std::fs::write(&notes, b"{\"Other\":1}\n").unwrap();
    ask().unwrap_err();
}

fn refused(moved: &Moved, drive: Drive) -> Vec<CutDrive> {
    let taken = Interrupted::take(JobId(JOB), &moved.world.state).unwrap();
    match block_on(taken.prepare_resume(&DriveFs::new(drive))) {
        Err(ResumeError::Unchecked(drives)) => drives,
        other => panic!("{other:?}"),
    }
}

/// Before the answer nothing is touched. After it nothing is believed: the check
/// can have shortened a finished file, and a partial one can hold the rest.
#[test]
fn a_resume_waits_for_the_check_and_then_compares_what_was_finished() {
    let drive = stick(58_000);
    let again = plugged_in_again(drive);
    let probe = Moved::new();
    let plan = probe.plan(drive);
    // Its partial file is written, and not published.
    let last = plan.steps.iter().rposition(|step| {
        matches!(step, duet_ops::Step::CopyFile { dest, .. } if dest.to_string().ends_with("c.bin"))
    });
    let at = format!("copy.before_publish@{}", last.expect("a copy"));
    let mut tried = 0;
    for damage in ["none", "a finished file", "the partial file"] {
        let is_there = |moved: &Moved| real(&moved.to).join("src/a.bin").exists();
        // (The files are copied at the same time: the first is mostly there.)
        let mut kills = (0..20).map(|_| killed(drive, &at));
        let moved = kills.find(is_there).expect("a finished file");
        let left = partials(&moved);
        assert_eq!(left.len(), 1, "{left:?}");
        let before = moved.world.capture();
        let cut = refused(&moved, again);
        assert!(!cut.is_empty());
        assert_eq!(moved.world.capture(), before, "touched before the answer");
        drives_checked(&moved.world.state, &cut).unwrap();

        let sources = moved.sources();
        let finished = real(&moved.to).join("src/a.bin");
        match damage {
            "a finished file" => std::fs::write(&finished, b"").unwrap(),
            "the partial file" => write_file(&left[0], &pattern(77, 5000)),
            _ => {}
        }
        let report = moved.world.scan(JOB).unwrap();
        // It can be there and the record of it not yet.
        let is_a = |index: &u32| {
            let path = report.plan.steps[*index as usize].written_path();
            path.is_some_and(|path| path.to_string().ends_with("src/a.bin"))
        };
        let on_record = !report.incomplete_steps.iter().any(is_a);
        let resumed = resume(&moved.world, Backend::Drive(again), &report);
        let resumed = resumed.report.expect("work was left");
        assert_eq!(moved.sources(), sources, "{damage}: {resumed:?}");
        assert!(moved.all_arrived(), "{damage}: {resumed:?}");
        let told = |what: &str| {
            resumed
                .skipped
                .iter()
                .any(|skip| skip.reason.contains(what))
        };
        assert_eq!(
            left[0].exists(),
            damage == "the partial file",
            "{resumed:?}"
        );
        assert_eq!(
            told("does not agree with its source"),
            damage == "the partial file"
        );
        if damage == "a finished file" && sources.contains(&"a.bin") {
            tried += 1;
            assert_eq!(std::fs::read(&finished).unwrap(), b"", "not overwritten");
            let why = match on_record {
                true => "or damaged when its drive was cut off",
                false => "perhaps a damaged copy left by the interrupted job",
            };
            assert!(told(why), "{resumed:?}");
        }
        if !sources.contains(&"a.bin") {
            tried += 1;
            assert!(told("their originals are gone"), "{resumed:?}");
        }
    }
    assert!(tried > 0);
}

/// The same for a copy: its sources are all there.
#[test]
fn a_resumed_copy_makes_no_claim_about_a_finished_file_it_did_not_compare() {
    let drive = stick(59_000);
    let again = plugged_in_again(drive);
    for damage in ["shortened", "gone", "its original is gone"] {
        let moved = Moved::new();
        let from = [vp(&moved.world.root.join("src"))];
        let fs = DriveFs::new(drive);
        let cancel = duet_ops::CancelToken::new();
        let options = duet_ops::PlanOptions::default();
        let plan = duet_ops::plan_copy(&fs, &from, &moved.to, options, &cancel);
        let plan = block_on(plan).unwrap();
        let last = plan.steps.len() - 1;
        let spec = crate::harness::ChildSpec {
            plan,
            kind: JobKind::Copy,
            ..moved.spec(drive)
        };
        crash_at(&moved.world, &spec, &format!("step.after_effect@{last}"));
        let finished = real(&moved.to).join("src/a.bin");
        assert!(finished.exists());
        match damage {
            "gone" => std::fs::remove_file(&finished).unwrap(),
            "its original is gone" => {
                std::fs::remove_file(moved.world.root.join("src/a.bin")).unwrap()
            }
            _ => std::fs::write(&finished, b"").unwrap(),
        }
        drives_checked(&moved.world.state, &refused(&moved, again)).unwrap();
        let report = moved.world.scan(JOB).unwrap();
        let resumed = resume(&moved.world, Backend::Drive(again), &report);
        let resumed = resumed.report.expect("one file is to be made or reported");
        if damage == "its original is gone" {
            let told = |skip: &duet_ops::SkipEntry| {
                skip.path == vp(&finished) && skip.reason.contains("their originals are gone")
            };
            assert!(resumed.skipped.iter().any(told), "{resumed:?}");
            continue;
        }
        let source = std::fs::read(moved.world.root.join("src/a.bin")).unwrap();
        let there = std::fs::read(&finished).unwrap();
        if damage == "gone" {
            assert_eq!(there, source, "{resumed:?}");
        } else {
            assert_eq!(there, b"", "{resumed:?}");
            assert_eq!(resumed.skipped.len(), 1, "{resumed:?}");
        }
        assert_eq!(moved.sources(), NAMES);
    }
}

/// Another job's partial files on the same drive stay as well.
#[test]
fn a_discard_leaves_the_files_on_a_drive_that_nobody_has_checked() {
    let drive = stick(61_000);
    let step = |plan: &Plan| {
        let is_copy = |step: &duet_ops::Step| matches!(step, duet_ops::Step::CopyFile { .. });
        plan.steps.iter().position(is_copy).unwrap()
    };
    let at = format!("copy.before_publish@{}", step(&Moved::new().plan(drive)));
    let moved = killed(drive, &at);
    let left: Vec<VPath> = partials(&moved).iter().map(|path| vp(path)).collect();
    assert_eq!(left.len(), 1);
    let again = plugged_in_again(drive);
    let discarded = cleared(&moved, again);
    assert_eq!(discarded.partials, left, "{discarded:?}");
    assert!(real(&left[0]).exists());

    // Checked: what is in its source goes.
    let moved = killed(drive, &at);
    drives_checked(&moved.world.state, &refused(&moved, again)).unwrap();
    assert_eq!(cleared(&moved, again), Discarded::default());
    assert_eq!(partials(&moved), Vec::<PathBuf>::new());

    // Only killed: as always.
    let moved = killed(drive, &at);
    let report = moved.world.scan(JOB).unwrap();
    discard(&moved.world, Backend::Drive(drive), &report);
    assert_eq!(partials(&moved), Vec::<PathBuf>::new());
    let fs = Arc::new(DriveFs::new(drive));
    let plan = moved.plan(drive);
    run_job(fs, &moved.world.state, RESUME_JOB, JobKind::Move, plan, 1);
    assert!(moved.sources().is_empty());
}
