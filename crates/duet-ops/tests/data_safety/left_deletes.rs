// SPDX-License-Identifier: MIT
//! A delete deletes what the user chose, and only that: not what has got its name
//! while the job waited, and nothing at all once the job was interrupted
//! (`docs/crash-safety.md`, "Remove").

use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_ops::{
    CancelToken, DeleteMode, JobId, JobKind, JobReport, Journal, JournalReader, JournalRecord,
    NotAgain, Plan, PlanOptions, RecoveryReport, Step, TrashEntry, plan_delete, plan_from_report,
    plan_move, plan_trash_purge, plan_trash_restore, run_again,
};
use duet_vfs::{FileSystem, LocalFs};

use crate::drive_trash::{assert_waits_for_the_drive, interrupted, named_only, plan_trashing};
use crate::harness::{
    Backend, JOB, World, assert_nothing_left_to_recover, block_on, crash_at, panic_at, resume,
    run_job, vp, write_file,
};
use crate::model::{Tree, real};
use crate::scenarios::Scenario;
use crate::source_changed::{MeanwhileFs, Numbers};

const PERMANENT: JobKind = JobKind::Delete { permanent: true };

/// `plan` with its `chosen` as `change` makes it. It is in the journal, and nowhere
/// else outside the crate.
fn with_chosen(plan: &Plan, change: impl FnOnce(&mut serde_json::Value)) -> Plan {
    let mut value = serde_json::to_value(plan).unwrap();
    change(
        value
            .get_mut("chosen")
            .expect("a plan that knows its files"),
    );
    serde_json::from_value(value).unwrap()
}

/// `plan` without what tells its files from others.
pub fn as_an_older_duet_wrote_it(plan: Plan) -> Plan {
    let mut value = serde_json::to_value(&plan).unwrap();
    value.as_object_mut().unwrap().remove("chosen");
    serde_json::from_value(value).unwrap()
}

/// `plan`, made so many seconds earlier.
pub fn waited(plan: &Plan, seconds: i64) -> Plan {
    with_chosen(plan, |chosen| {
        let at = &mut chosen["at"]["secs"];
        *at = (at.as_i64().unwrap() - seconds).into();
    })
}

pub fn delete(targets: &[PathBuf]) -> Plan {
    let targets: Vec<_> = targets.iter().map(|at| vp(at)).collect();
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let mode = DeleteMode::Permanent;
    block_on(plan_delete(&LocalFs, &targets, mode, options, &cancel)).unwrap()
}

fn purge(entries: &[TrashEntry]) -> Plan {
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    block_on(plan_trash_purge(&LocalFs, entries, options, &cancel)).unwrap()
}

/// The entry `name` of the trash in `trash`, which is made.
fn entry(trash: &Path, name: &str, is_folder: bool) -> TrashEntry {
    let content_path = trash.join("files").join(name);
    let info_path = trash.join("info").join(format!("{name}.trashinfo"));
    match is_folder {
        true => write_file(&content_path.join("in it"), b"old"),
        false => write_file(&content_path, b"old"),
    }
    write_file(
        &info_path,
        format!("[Trash Info]\nPath=/{name}\n").as_bytes(),
    );
    TrashEntry {
        content_path,
        info_path,
        original_path: Path::new("/").join(name),
        deleted_at: std::time::SystemTime::now(),
    }
}

pub fn run(world: &World, kind: JobKind, plan: &Plan) -> JobReport {
    run_on(Arc::new(LocalFs), world, kind, plan)
}

pub fn run_on(fs: Arc<dyn FileSystem>, world: &World, kind: JobKind, plan: &Plan) -> JobReport {
    static JOBS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1_000);
    let job = JOBS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    run_job(fs, &world.state, job, kind, plan.clone(), 1)
}

/// Its skipped items, each with the beginning of the reason.
#[track_caller]
pub fn skipped(report: &JobReport) -> Vec<(PathBuf, &str)> {
    assert!(report.errors.is_empty(), "{report:?}");
    let skipped = report.skipped.iter();
    let named = skipped.map(|skip| (real(&skip.path), skip.reason.split('.').next().unwrap()));
    named.collect()
}

pub const ANOTHER: &str = "Another one is there now than the one you chose, so it was left alone";
pub const CHANGED: &str = "It was changed since you chose it, so it was left alone";

/// Something else is saved under each name that is free or taken.
fn everything_anew(folders: &[PathBuf]) {
    for folder in folders {
        let _ = std::fs::remove_dir_all(folder);
        write_file(&folder.join("new"), b"new");
    }
}

/// Found by the review: at the next start, or by "Re-run failed" after a mistake in
/// Duet, the rest of the job took folders made since under the old names.
#[test]
fn data_safety_an_interrupted_delete_takes_nothing_new() {
    const COUNT: usize = 200;
    let points = [
        "journal.intent.before_write@0",
        "step.before_effect@0",
        "vfs.remove_recursive.unlinked#1",
        "step.after_effect@57",
        "step.before_effect@100",
        "vfs.remove_recursive.unlinked#301",
        "step.after_effect@199",
    ];
    for (nth, point) in points.into_iter().enumerate() {
        for (panics, is_old) in [(false, false), (false, true), (true, false), (true, true)] {
            if panics && !point.starts_with("step") {
                continue;
            }
            let what = format!("{point}, panics {panics}, old journal {is_old}");
            let world = World::new();
            let folders: Vec<PathBuf> = (0..COUNT)
                .map(|i| world.root.join(format!("src/{i:03}")))
                .collect();
            for folder in &folders {
                write_file(&folder.join("a"), b"old");
                write_file(&folder.join("b/c"), b"old");
            }
            let mut plan = delete(&folders);
            if is_old {
                plan = as_an_older_duet_wrote_it(plan);
                if nth % 2 == 0 {
                    plan.roots.clear();
                }
            }
            let mut spec = Scenario::planned(PERMANENT, plan.clone()).spec(&world, Backend::Local);
            spec.concurrency = 1;
            let report = if panics {
                Some(panic_at(&world, &spec, point))
            } else {
                crash_at(&world, &spec, point);
                None
            };
            everything_anew(&folders);
            let before = world.capture();
            let named = match report {
                None => {
                    let left = world.scan(JOB).unwrap();
                    let resumed = resume(&world, Backend::Local, &left);
                    let begun = left.incomplete_steps.clone();
                    let named = resumed.report.unwrap();
                    assert!(named.errors.is_empty(), "{what}: {named:?}");
                    for skip in &named.skipped {
                        let index = folders.iter().position(|f| *f == real(&skip.path)).unwrap();
                        let begins = match begun.contains(&(index as u32)) {
                            true => "Perhaps partly deleted",
                            false => "Still there",
                        };
                        assert!(skip.reason.starts_with(begins), "{what}: {skip:?}");
                    }
                    named
                }
                Some(report) => {
                    let (_, second) =
                        crate::panics::re_run(&world, PERMANENT, &plan, &report).unwrap();
                    assert!(second.errors.is_empty(), "{what}: {second:?}");
                    crate::panics::is_closed(&world, JOB);
                    second
                }
            };
            assert_eq!(world.capture(), before, "{what}");
            // All that wasn't on record as done, each once.
            let paths: BTreeSet<_> = named.skipped.iter().map(|s| real(&s.path)).collect();
            assert_eq!(paths.len(), named.skipped.len(), "{what}");
            let done = match nth {
                0..=2 => 0,
                3 => 57,
                // (Three each.)
                4 | 5 => 100,
                _ => 199,
            };
            assert_eq!(paths.len(), COUNT - done, "{what}");
            assert_nothing_left_to_recover(&world);
        }
    }
}

/// The job that only names what is left is itself cut short, or run again.
#[test]
fn data_safety_what_an_interrupted_delete_left_is_never_run_again() {
    let world = World::new();
    let folders: Vec<PathBuf> = ["a", "b"].map(|n| world.root.join(n)).into();
    everything_anew(&folders);
    let report = interrupted(PERMANENT, delete(&folders));
    let resumed = |report: &RecoveryReport| {
        let state = crate::harness::no_journals();
        block_on(duet_ops::prepare_resume(&LocalFs, report, state)).unwrap()
    };
    let first = resumed(&report).plan;
    assert_eq!(first.steps.len(), 2);
    let mut again = interrupted(PERMANENT, first.clone());
    assert_eq!(resumed(&again).plan, first);
    again.unsuccessful_steps = vec![0, 1];
    (again.incomplete_steps, again.not_started_steps) = (Vec::new(), Vec::new());
    assert_eq!(resumed(&again).plan, first);

    let before = world.capture();
    let report = run(&world, PERMANENT, &first);
    assert_eq!(report.skipped.len(), 2, "{report:?}");
    assert!(plan_from_report(&first, &report).steps.is_empty());
    let nothing = block_on(run_again(&LocalFs, &first, &report, &world.state));
    assert!(matches!(nothing, Err(NotAgain::Nothing)), "{nothing:?}");
    assert_eq!(world.capture(), before);
}

/// The same for the trash: an entry of the same name can be another one, and
/// its `.trashinfo` with it. What the job removed takes its own along.
#[test]
fn data_safety_an_interrupted_emptying_of_the_trash_takes_nothing_new() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Since {
        Nothing,
        /// Something of the same name was put in the trash.
        TrashedAgain,
        /// It is just being put there: its `.trashinfo` comes first.
        BeingTrashed,
    }
    // Steps: 0 and 1 are of the first entry, 2 and 3 of the second.
    for (point, gone) in [
        ("step.before_effect@0", 0),
        ("step.after_effect@0", 1),
        ("step.before_effect@1", 1),
        ("step.after_effect@1", 1),
        ("step.before_effect@2", 1),
        ("step.after_effect@2", 2),
    ] {
        for since in [Since::Nothing, Since::TrashedAgain, Since::BeingTrashed] {
            for is_old in [false, true] {
                let what = format!("{point}, {since:?}, old journal {is_old}");
                let world = World::new();
                let trash = world.root.join("Trash");
                let names = [("folder", true), ("file", false)];
                let entries = names.map(|(name, is_folder)| entry(&trash, name, is_folder));
                let mut plan = purge(&entries);
                assert_eq!(plan.steps.len(), 4);
                if is_old {
                    plan = as_an_older_duet_wrote_it(plan);
                    for step in &mut plan.steps {
                        let Step::Remove { depends_on, .. } = step else {
                            panic!("{step:?}");
                        };
                        *depends_on = None;
                    }
                }
                let mut spec =
                    Scenario::planned(JobKind::PurgeTrash, plan).spec(&world, Backend::Local);
                spec.concurrency = 1;
                crash_at(&world, &spec, point);
                for e in &entries[..gone] {
                    assert!(!e.content_path.exists(), "{what}");
                    if since != Since::Nothing {
                        let _ = std::fs::remove_file(&e.info_path);
                        write_file(&e.info_path, b"[Trash Info]\nPath=/new\n");
                    }
                    if since == Since::TrashedAgain {
                        write_file(&e.content_path, b"new");
                    }
                }
                let before = world.capture();
                let left = world.scan(JOB).unwrap();
                let report = resume(&world, Backend::Local, &left).report;
                let after = world.capture();
                let mut expected: Tree = before.clone();
                let mut notes = 0;
                for (i, e) in entries[..gone].iter().enumerate() {
                    // (Its removal is on record as done.)
                    let is_over = i == 0 && point.ends_with("@2");
                    if since == Since::Nothing && !is_old {
                        assert!(!e.info_path.exists(), "{what}: left {e:?}");
                        expected.nodes.remove(&e.info_path);
                    } else if since != Since::Nothing && !is_over || e.info_path.exists() {
                        notes += 1;
                    }
                }
                expected.nodes.retain(|at, _| !at.ends_with("info"));
                let mut found = after.clone();
                found.nodes.retain(|at, _| !at.ends_with("info"));
                assert_eq!(found.nodes, expected.nodes, "{what}");
                let named = report.map(|r| r.skipped).unwrap_or_default();
                let of = |start: &str| named.iter().filter(|s| s.reason.starts_with(start)).count();
                assert_eq!(
                    of("Still in the trash") + of("Perhaps partly") + of("What the trash noted"),
                    named.len(),
                    "{what}: {named:?}"
                );
                assert!(named.len() <= 2 - gone + notes, "{what}: {named:?}");
                assert!(named.len() >= 2 - gone, "{what}: {named:?}");
                for skip in &named {
                    assert!(real(&skip.path).exists(), "{what}: {skip:?}");
                }
                assert_nothing_left_to_recover(&world);
            }
        }
    }
}

/// Found by the audit: a restore was killed once its note was gone, but not on record.
/// The next thing trashed got the same name, and its own note was removed: nobody could
/// restore it.
#[test]
fn data_safety_a_restore_takes_no_other_items_note() {
    let since = ["nothing", "trashed again", "being trashed"];
    for point in [
        "step.after_effect@0",
        "step.before_effect@1",
        "step.after_effect@1",
    ] {
        for (since, is_old) in since.iter().flat_map(|s| [(*s, false), (*s, true)]) {
            for from_report in [false, true] {
                let what = format!("{point}, {since}, old {is_old}, re-run {from_report}");
                let world = World::new();
                let mut e = entry(&world.root.join("Trash"), "x", false);
                e.original_path = world.root.join("home/x");
                std::fs::create_dir(world.root.join("home")).unwrap();
                let (options, cancel) = (PlanOptions::default(), CancelToken::new());
                let entries = std::slice::from_ref(&e);
                let plan = plan_trash_restore(&LocalFs, entries, options, &cancel);
                let mut plan = block_on(plan).unwrap();
                assert_eq!(plan.steps.len(), 2, "{plan:?}");
                if is_old {
                    plan = as_an_older_duet_wrote_it(plan);
                }
                let kind = JobKind::RestoreFromTrash;
                let mut spec = Scenario::planned(kind, plan.clone()).spec(&world, Backend::Local);
                spec.concurrency = 1;
                let panicked = from_report.then(|| panic_at(&world, &spec, point));
                if panicked.is_none() {
                    crash_at(&world, &spec, point);
                }
                assert_eq!(std::fs::read(&e.original_path).unwrap(), b"old", "{what}");
                if since != "nothing" {
                    // (While that is there, no other can be made.)
                    let _ = std::fs::remove_file(&e.info_path);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    write_file(&e.info_path, b"[Trash Info]\nPath=/new\n");
                }
                if since == "trashed again" {
                    write_file(&e.content_path, b"new");
                }
                let report = match &panicked {
                    Some(report) => match crate::panics::re_run(&world, kind, &plan, report) {
                        Ok((_, report)) => Some(report),
                        Err(NotAgain::AllDone) => None,
                        Err(why) => panic!("{what}: {why:?}"),
                    },
                    None => resume(&world, Backend::Local, &world.scan(JOB).unwrap()).report,
                };
                assert_eq!(std::fs::read(&e.original_path).unwrap(), b"old", "{what}");
                // Without a record of the note only another item tells.
                let stays = since == "trashed again" || since == "being trashed" && !is_old;
                assert_eq!(e.info_path.exists(), stays, "{what}");
                assert_eq!(e.content_path.exists(), since == "trashed again", "{what}");
                let named = report.as_ref().map(skipped).unwrap_or_default();
                let why = "This note is about another item of that name in the trash, so it was \
                           left alone";
                let expected = match stays {
                    // The move back is not on record either: nobody knows whether it is
                    // the item at home or this one.
                    true if since == "trashed again" && point.ends_with("@0") => {
                        named.iter().map(|(at, _)| at.clone()).collect()
                    }
                    true => vec![e.info_path.clone()],
                    false => vec![],
                };
                let paths: Vec<_> = named.iter().map(|(at, _)| at.clone()).collect();
                assert_eq!(paths, expected, "{what}");
                assert_eq!(named.len(), usize::from(stays), "{what}");
                assert!(
                    named.iter().all(|n| n.0 != e.info_path || n.1 == why),
                    "{named:?}"
                );
                if let Some(report) = &report {
                    let is_known = named.iter().all(|(at, _)| *at == e.info_path);
                    let again = plan_from_report(&plan, report).steps.is_empty();
                    assert!(again || !is_known, "{what}");
                }
                assert_nothing_left_to_recover(&world);
            }
        }
    }
}

/// Neither is an unplugged drive a deleted file, nor does it keep the job open.
#[test]
fn an_interrupted_delete_says_what_it_cannot_tell() {
    let world = World::new();
    let folder = world.root.join("drive");
    write_file(&folder.join("f"), b"");
    let plan = delete(&[folder.join("f")]);
    let mut old = as_an_older_duet_wrote_it(plan.clone());
    old.roots.clear();
    let away = world.root.join("away");
    std::fs::rename(&folder, &away).unwrap();
    for plan in [&plan, &old] {
        let named = named_only(&interrupted(PERMANENT, plan.clone()));
        let [(path, reason)] = &named[..] else {
            panic!("{named:?}");
        };
        assert_eq!(*path, folder.join("f"));
        let why = match std::ptr::eq(plan, &old) {
            false => "its folder is not there, or its drive",
            true => "it isn't at its path, and the job didn't note",
        };
        let said = format!("Duet can't tell whether this is still there ({why}");
        assert!(reason.starts_with(&said), "{reason}");
    }
    // The empty folder a drive was mounted on. (It has another number.) A job that knows
    // its folder's number waits for that drive (`an_interrupted_delete_waits_for_its_drive`);
    // one that doesn't can't tell.
    std::fs::create_dir(&folder).unwrap();
    assert_waits_for_the_drive(&interrupted(PERMANENT, plan.clone()));
    let mut no_number = plan.clone();
    no_number.roots[0].identity = None;
    for plan in [&no_number, &old] {
        let named = named_only(&interrupted(PERMANENT, plan.clone()));
        let [(path, reason)] = &named[..] else {
            panic!("{named:?}");
        };
        assert_eq!(*path, folder.join("f"));
        let cannot_tell = "Duet can't tell whether this is still there (";
        assert!(reason.starts_with(cannot_tell), "{reason}");
    }
    std::fs::remove_dir(&folder).unwrap();
    // It was the user who deleted it.
    std::fs::rename(&away, &folder).unwrap();
    std::fs::remove_file(folder.join("f")).unwrap();
    assert!(named_only(&interrupted(PERMANENT, plan)).is_empty());
    // An older Duet's job can't know that.
    assert_eq!(named_only(&interrupted(PERMANENT, old)).len(), 1);
}

/// Saved again, as an editor does it.
pub fn replace(at: &Path) {
    let beside = at.with_extension("beside");
    match at.is_dir() {
        true => {
            std::fs::create_dir(&beside).unwrap();
            std::fs::remove_dir_all(at).unwrap();
        }
        false => std::fs::copy(at, &beside).map(drop).unwrap(),
    }
    std::fs::rename(&beside, at).unwrap();
}

/// The job waited in the queue, or not at all: another file or folder stays.
#[test]
fn data_safety_a_delete_takes_no_other_file_than_the_one_chosen() {
    for seconds in [0, 3600, -3600] {
        for kind in [PERMANENT, JobKind::Delete { permanent: false }] {
            for is_folder in [false, true] {
                let what = format!("{seconds} s, {kind:?}, folder {is_folder}");
                let world = World::new();
                let at = world.root.join("item");
                match is_folder {
                    true => write_file(&at.join("f"), b"old"),
                    false => write_file(&at, b"old"),
                }
                let data = world.root.join("data");
                let (plan, trashed) = match kind {
                    PERMANENT => (delete(std::slice::from_ref(&at)), None),
                    _ => {
                        let (plan, entry) = plan_trashing(&at, &data);
                        (plan, Some(entry))
                    }
                };
                let plan = waited(&plan, seconds);
                replace(&at);
                let report = run(&world, kind, &plan);
                assert_eq!(skipped(&report), [(at.clone(), ANOTHER)], "{what}");
                assert!(at.exists(), "{what}");
                if let Some(entry) = trashed {
                    assert!(!entry.info_path.exists() && !entry.content_path.exists());
                }
                // Nor is it run again: the user has to choose it.
                assert!(plan_from_report(&plan, &report).steps.is_empty(), "{what}");
            }
        }
    }
}

/// Another kind of thing, whatever its number: these are used again at once.
#[test]
fn data_safety_a_delete_takes_no_folder_for_a_file() {
    let world = World::new();
    let at = world.root.join("item");
    write_file(&at.join("f"), b"old");
    let plan = with_chosen(&delete(std::slice::from_ref(&at)), |chosen| {
        let item = &mut chosen["items"]["0"];
        item["kind"] = "File".into();
    });
    let report = run(&world, PERMANENT, &plan);
    assert_eq!(skipped(&report), [(at, ANOTHER)]);
}

/// A log grows all the time, and is to go all the same. If the job had to wait, what
/// was written since may be what somebody wants.
#[test]
fn data_safety_a_growing_file_goes_unless_the_job_waited() {
    use std::io::Write as _;
    // (The clock can have been set back.)
    for (seconds, is_kept) in [(0, false), (60, true), (-60, true)] {
        for kind in [PERMANENT, JobKind::Delete { permanent: false }] {
            let world = World::new();
            let log = world.root.join("log");
            write_file(&log, b"one\n");
            let plan = match kind {
                PERMANENT => delete(std::slice::from_ref(&log)),
                _ => plan_trashing(&log, &world.root.join("data")).0,
            };
            let mut open = std::fs::File::options().append(true).open(&log).unwrap();
            open.write_all(b"two\n").unwrap();
            let plan = waited(&plan, seconds);
            let report = run(&world, kind, &plan);
            assert_eq!(log.exists(), is_kept, "{seconds} {kind:?}");
            let expected = [(log, CHANGED)];
            let expected = if is_kept { &expected[..] } else { &[] };
            assert_eq!(skipped(&report), expected, "{seconds} {kind:?}");
        }
    }
}

/// Only its times tell: it is as long as before.
#[test]
fn data_safety_a_file_written_over_while_the_delete_waited_stays() {
    let world = World::new();
    let [same, set_back, untouched] = ["same", "set back", "untouched"].map(|n| world.root.join(n));
    let all = [same.clone(), set_back.clone(), untouched.clone()];
    all.iter().for_each(|at| write_file(at, b"old"));
    let plan = waited(&delete(&all), 60);
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_file(&same, b"new");
    let modified = set_back.metadata().unwrap().modified().unwrap();
    write_file(&set_back, b"new");
    let file = std::fs::File::options()
        .write(true)
        .open(&set_back)
        .unwrap();
    file.set_modified(modified).unwrap();
    let report = run(&world, PERMANENT, &plan);
    let expected = [(same.clone(), CHANGED), (set_back.clone(), CHANGED)];
    assert_eq!(skipped(&report), expected);
    assert!(same.exists() && set_back.exists() && !untouched.exists());
}

/// The job itself gives the second name another change time.
#[test]
fn a_waiting_delete_takes_all_names_of_a_file() {
    for kind in [PERMANENT, JobKind::Delete { permanent: false }] {
        for is_written in [false, true] {
            let world = World::new();
            let names = ["a", "b", "c"].map(|name| world.root.join(name));
            write_file(&names[0], b"one");
            std::fs::hard_link(&names[0], &names[1]).unwrap();
            std::fs::hard_link(&names[0], &names[2]).unwrap();
            let plan = match kind {
                PERMANENT => delete(&names),
                _ => {
                    let targets = names.clone().map(|at| vp(&at));
                    let data_home = vp(&world.root.join("data"));
                    let mode = DeleteMode::Trash { data_home };
                    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
                    block_on(plan_delete(&LocalFs, &targets, mode, options, &cancel)).unwrap()
                }
            };
            let plan = waited(&plan, 60);
            std::thread::sleep(std::time::Duration::from_millis(20));
            if is_written {
                write_file(&names[0], b"two, and longer");
            }
            let report = run(&world, kind, &plan);
            let left = names.iter().filter(|at| at.exists()).count();
            assert_eq!(left, if is_written { 3 } else { 0 }, "{report:?}");
            assert_eq!(skipped(&report).len(), left, "{report:?}");
        }
    }
}

/// Where numbers say nothing (FAT, FUSE, a server) a file is not taken for another
/// one because of them.
#[test]
fn a_delete_does_not_go_by_numbers_that_change() {
    for numbers in [Numbers::Changing, Numbers::One, Numbers::None] {
        for seconds in [0, 60] {
            let world = World::new();
            let names = ["kept", "replaced", "written"].map(|name| world.root.join(name));
            names.iter().for_each(|at| write_file(at, b"old"));
            let targets = names.clone().map(|at| vp(&at));
            let (options, cancel) = (PlanOptions::default(), CancelToken::new());
            let mode = DeleteMode::Permanent;
            let fs = MeanwhileFs::new(numbers);
            let plan = block_on(plan_delete(&fs, &targets, mode, options, &cancel)).unwrap();
            let plan = waited(&plan, seconds);
            std::thread::sleep(std::time::Duration::from_millis(20));
            replace(&names[1]);
            write_file(&names[2], b"longer than before");
            let report = run_on(Arc::new(fs), &world, PERMANENT, &plan);
            let another = (names[1].clone(), ANOTHER);
            let expected = match seconds {
                0 => vec![another],
                _ => vec![another, (names[2].clone(), CHANGED)],
            };
            assert_eq!(skipped(&report), expected, "{numbers:?}, {seconds} s");
            assert!(!names[0].exists());
        }
    }
}

/// The folder it was chosen in is reached through a link: the numbers count there too.
#[test]
fn a_delete_below_a_linked_folder_knows_its_files() {
    let world = World::new();
    let folder = world.root.join("folder");
    for name in ["kept", "replaced"] {
        write_file(&folder.join(name), b"old");
    }
    let link = world.root.join("link");
    std::os::unix::fs::symlink(&folder, &link).unwrap();
    let plan = delete(&[link.join("kept"), link.join("replaced")]);
    // As from a filesystem that keeps no times of birth: only the number is left.
    let plan = with_chosen(&plan, |chosen| {
        for item in chosen["items"].as_object_mut().unwrap().values_mut() {
            assert!(item["number"].is_u64(), "{item}");
            item.as_object_mut().unwrap().remove("born");
        }
    });
    // (Its number stays in use.)
    std::fs::rename(folder.join("replaced"), folder.join("old one")).unwrap();
    write_file(&folder.join("replaced"), b"old");
    let ino = |name: &str| folder.join(name).metadata().unwrap().ino();
    assert_ne!(ino("replaced"), ino("old one"));
    let mut fs = MeanwhileFs::new(Numbers::Kept);
    fs.no_births = true;
    let report = run_on(Arc::new(fs), &world, PERMANENT, &plan);
    assert_eq!(skipped(&report), [(link.join("replaced"), ANOTHER)]);
    assert!(!folder.join("kept").exists() && folder.join("old one").exists());
}

/// The user puts right what kept a file from going: that is a change too, and no
/// reason to leave it. But another file is.
#[test]
fn a_re_run_of_a_delete_takes_what_failed_and_no_other() {
    for is_replaced in [false, true] {
        let world = World::new();
        let file = world.root.join("f");
        write_file(&file, b"old");
        let plan = waited(&delete(std::slice::from_ref(&file)), 60);
        let report = JobReport {
            started_at: Some(duet_types::Timestamp { secs: 1, nanos: 0 }),
            errors: vec![duet_ops::StepFailure {
                step_index: 0,
                path: Some(vp(&file)),
                kind: duet_types::ErrorKind::Permission,
                message: String::new(),
            }],
            ..JobReport::default()
        };
        if is_replaced {
            replace(&file);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o600);
        std::fs::set_permissions(&file, mode).unwrap();
        let again = plan_from_report(&plan, &report);
        let report = run(&world, PERMANENT, &again);
        assert_eq!(file.exists(), is_replaced, "{report:?}");
        assert_eq!(report.skipped.len(), usize::from(is_replaced), "{report:?}");
    }
}

/// Another program is taking the item out of the trash: that removes its own note.
#[test]
fn data_safety_an_emptying_leaves_the_note_of_what_it_did_not_remove() {
    let world = World::new();
    let trash = world.root.join("Trash");
    let entries = ["a", "b"].map(|name| entry(&trash, name, false));
    let mut report = interrupted(JobKind::PurgeTrash, purge(&entries));
    entries.iter().for_each(|e| {
        std::fs::remove_file(&e.content_path).unwrap();
    });
    // Tried and failed is not removed either.
    for failed in [false, true] {
        if failed {
            report.not_started_steps.retain(|step| *step != 2);
            report.unsuccessful_steps = vec![2];
        }
        let named = named_only(&report);
        let note = "What the trash noted about an item that isn't in it any more.";
        let [(at, why)] = &named[..] else {
            panic!("{named:?}");
        };
        assert_eq!(*at, entries[1].info_path, "{named:?}");
        assert!(why.starts_with(note), "{named:?}");
        assert!(entries[1].info_path.exists());
    }
}

/// A trash reached through a link is on a drive nothing is known of: its note stays.
#[test]
fn data_safety_a_note_behind_a_link_stays_and_asks_for_the_check() {
    let world = World::new();
    let real = world.root.join("real");
    std::fs::create_dir(&real).unwrap();
    let link = world.root.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let entries = ["a"].map(|n| entry(&link.join("Trash"), n, false));
    let report = interrupted(JobKind::PurgeTrash, purge(&entries));
    std::fs::remove_file(&entries[0].content_path).unwrap();
    let named = named_only(&report);
    let [(at, why)] = &named[..] else {
        panic!("{named:?}")
    };
    // (Named by the path it was chosen by, as every item is.)
    assert_eq!(*at, entries[0].info_path);
    assert!(real.join("Trash/info/a.trashinfo").exists());
    assert!(why.starts_with("What the trash noted"), "{why}");
    assert!(duet_ops::DriveCheck::is_asked_for_in(why), "{why}");
    assert!(entries[0].info_path.exists());
}

/// What stays in the trash keeps what says where it was, and is reported once.
#[test]
fn data_safety_what_stays_in_the_trash_can_still_be_restored() {
    let world = World::new();
    let trash = world.root.join("Trash");
    let entries = ["a", "b"].map(|name| entry(&trash, name, false));
    let plan = purge(&entries);
    replace(&entries[0].content_path);
    let report = run(&world, JobKind::PurgeTrash, &plan);
    let left = entries[0].content_path.clone();
    assert_eq!(skipped(&report), [(left, ANOTHER)]);
    assert!(entries[0].info_path.exists() && entries[0].content_path.exists());
    assert!(!entries[1].info_path.exists() && !entries[1].content_path.exists());

    // And if it cannot go: that is an error of one item, not of two.
    use std::os::unix::fs::PermissionsExt as _;
    let plan = purge(&entries[..1]);
    let files = trash.join("files");
    std::fs::set_permissions(&files, std::fs::Permissions::from_mode(0o500)).unwrap();
    let report = run(&world, JobKind::PurgeTrash, &plan);
    std::fs::set_permissions(&files, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        (report.errors.len(), report.skipped.len()),
        (1, 0),
        "{report:?}"
    );
    assert!(entries[0].info_path.exists() && entries[0].content_path.exists());
    let again = plan_from_report(&plan, &report);
    let report = run(&world, JobKind::PurgeTrash, &again);
    assert!(skipped(&report).is_empty());
    assert!(!entries[0].info_path.exists() && !entries[0].content_path.exists());
}

/// Goes on after an interruption, as nothing is lost; not with another file.
#[test]
fn an_interrupted_move_to_the_trash_goes_on_with_the_files_it_was_for() {
    let world = World::new();
    let names = ["a", "b"].map(|name| world.root.join(name));
    names.iter().for_each(|at| write_file(at, b"old"));
    let data_home = vp(&world.root.join("data"));
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let mode = DeleteMode::Trash { data_home };
    let targets = names.clone().map(|at| vp(&at));
    let plan = block_on(plan_delete(&LocalFs, &targets, mode, options, &cancel)).unwrap();
    let kind = JobKind::Delete { permanent: false };
    let mut spec = Scenario::planned(kind, plan).spec(&world, Backend::Local);
    spec.concurrency = 1;
    crash_at(&world, &spec, "step.before_effect@1");
    assert!(names.iter().all(|at| at.exists()));
    replace(&names[0]);
    // (It was written to by the time the job goes on.)
    write_file(&names[1], b"longer than before");
    let left = world.scan(JOB).unwrap();
    let report = resume(&world, Backend::Local, &left).report.unwrap();
    assert_eq!(skipped(&report), [(names[0].clone(), ANOTHER)]);
    assert!(names[0].exists() && !names[1].exists());
    // (The interrupted job's `a.trashinfo` stays: one that trashed the same file in
    // the same second would have written that very one.)
    let trash = world.root.join("data/Trash");
    assert!(trash.join("files/b").exists() && trash.join("info/b.trashinfo").exists());
    assert!(!trash.join("files/a").exists());
}

/// A move within one drive renames, and nothing is compared with a copy: it takes
/// what was chosen, whatever was written to it.
#[test]
fn data_safety_a_waiting_move_takes_no_other_file_than_the_one_chosen() {
    for numbers in [Numbers::Kept, Numbers::Changing] {
        let world = World::new();
        let names = ["kept", "replaced", "written"].map(|name| world.root.join("src").join(name));
        names.iter().for_each(|at| write_file(at, b"old"));
        let dst = world.root.join("dst");
        std::fs::create_dir(&dst).unwrap();
        let sources = names.clone().map(|at| vp(&at));
        let (options, cancel) = (PlanOptions::default(), CancelToken::new());
        let fs = MeanwhileFs::new(numbers);
        let plan = block_on(plan_move(&fs, &sources, &vp(&dst), options, &cancel)).unwrap();
        let plan = waited(&plan, 60);
        std::thread::sleep(std::time::Duration::from_millis(20));
        replace(&names[1]);
        write_file(&names[2], b"longer than before");
        let report = run_on(Arc::new(fs), &world, JobKind::Move, &plan);
        let mut expected = vec![(names[1].clone(), ANOTHER)];
        // Nothing else says which file it is there.
        if numbers == Numbers::Changing {
            expected.push((names[2].clone(), CHANGED));
        }
        assert_eq!(skipped(&report), expected, "{numbers:?}");
        for at in &names {
            let stays = expected.iter().any(|(left, _)| left == at);
            assert_eq!(at.exists(), stays, "{at:?}");
            let moved = dst.join(at.file_name().unwrap());
            assert_eq!(moved.exists(), !stays, "{at:?}");
        }
    }
}

/// A journal from before knows nothing of the files: a job that loses nothing goes on.
#[test]
fn a_job_from_before_takes_what_it_finds() {
    let world = World::new();
    let file = world.root.join("f");
    write_file(&file, b"old");
    let (plan, entry) = plan_trashing(&file, &world.root.join("data"));
    let plan = as_an_older_duet_wrote_it(plan);
    replace(&file);
    let report = run(&world, JobKind::Delete { permanent: false }, &plan);
    assert!(skipped(&report).is_empty());
    assert!(!file.exists() && entry.info_path.exists());
}

/// The folder a desktop mounted the stick on goes with the stick.
#[test]
fn an_interrupted_delete_waits_for_a_stick_that_is_unplugged() {
    crate::enospc::in_namespace("an_interrupted_delete_waits_for_a_stick_that_is_unplugged");
}

fn mount(args: &[&Path], at: &Path) {
    std::fs::create_dir_all(at).unwrap();
    let mut command = std::process::Command::new("mount");
    let done = command.args(args).arg(at).status().unwrap();
    assert!(done.success(), "{args:?} {at:?}");
}

fn bind(from: &Path, to: &Path) {
    mount(&[Path::new("--bind"), from], to);
}

fn mount_memory(at: &Path) {
    mount(&["-t", "tmpfs", "tmpfs"].map(Path::new), at);
}

fn unmount(at: &Path) {
    let done = std::process::Command::new("umount").arg(at).status();
    assert!(done.unwrap().success(), "{at:?}");
}

/// A folder on a disk: what is only in memory is never waited for.
fn on_a_disk() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    assert!(
        !block_on(LocalFs.is_in_memory(&vp(dir.path()))),
        "this test needs a target folder on a disk"
    );
    dir
}

/// A delete of `kind`, interrupted with its first step.
fn left_by(kind: JobKind, targets: &[PathBuf], data: &Path) -> RecoveryReport {
    let targets: Vec<_> = targets.iter().map(|at| vp(at)).collect();
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let mode = match kind {
        PERMANENT => DeleteMode::Permanent,
        _ => DeleteMode::Trash {
            data_home: vp(data),
        },
    };
    let plan = block_on(plan_delete(&LocalFs, &targets, mode, options, &cancel)).unwrap();
    // As it is read from the journal.
    let text = serde_json::to_string(&plan).unwrap();
    interrupted(kind, serde_json::from_str(&text).unwrap())
}

/// The same, of a job that began at `at` (in seconds).
fn begun_at(report: &RecoveryReport, at: i64) -> RecoveryReport {
    let state = tempfile::tempdir().unwrap();
    let mut journal = Journal::create(JobId(JOB), state.path()).unwrap();
    let started = JournalRecord::JobStarted {
        job_id: JobId(JOB),
        started_at: duet_types::Timestamp { secs: at, nanos: 0 },
        plan: report.plan.clone(),
        kind: report.kind,
    };
    journal.append(&started).unwrap();
    let begun = JournalRecord::Intent {
        step_index: 0,
        step: report.plan.steps[0].clone(),
        partial_name: None,
    };
    journal.append(&begun).unwrap();
    drop(journal);
    let mut left = JournalReader::scan(state.path()).unwrap();
    assert_eq!(left.len(), 1);
    left.remove(0)
}

const TO_TRASH: JobKind = JobKind::Delete { permanent: false };

/// In a namespace of its own: `/mnt` is this test's there.
pub fn unplugged(_: &Path) {
    let world = World::new();
    let disk = on_a_disk();
    let mnt = Path::new("/mnt");
    let mine = world.root.join("mnt");
    std::fs::create_dir_all(&mine).unwrap();
    bind(&mine, mnt);
    let drive = disk.path().join("drive");
    let by_link = world.root.join("link");
    let stick = mnt.join("STICK");
    std::os::unix::fs::symlink(stick.join("photos"), &by_link).unwrap();
    let elsewhere = world.root.join("disk/x");
    let (top, deep) = (stick.join("a"), stick.join("photos/b"));
    let linked = by_link.join("b");
    for at in [drive.join("a"), drive.join("photos/b"), elsewhere.clone()] {
        write_file(&at, b"old");
    }
    let plug = || bind(&drive, &stick);
    let pull = |leaves_a_folder: bool| {
        unmount(&stick);
        if !leaves_a_folder {
            std::fs::remove_dir(&stick).unwrap();
        }
    };
    // Another drive, with nothing of it.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let other = disk.path().join("other");
    std::fs::create_dir_all(&other).unwrap();

    plug();
    for (kind, name, targets, on_stick) in [
        (PERMANENT, "its top folder", vec![top.clone()], 1),
        (PERMANENT, "a folder on it", vec![deep.clone()], 1),
        (PERMANENT, "through a link", vec![linked.clone()], 1),
        (
            PERMANENT,
            "and more",
            vec![deep.clone(), elsewhere.clone()],
            1,
        ),
        (PERMANENT, "elsewhere", vec![elsewhere.clone()], 0),
        (TO_TRASH, "a folder on it", vec![deep.clone()], 1),
        (
            TO_TRASH,
            "and more",
            vec![deep.clone(), elsewhere.clone()],
            1,
        ),
        (TO_TRASH, "elsewhere", vec![elsewhere.clone()], 0),
    ] {
        let mut report = left_by(kind, &targets, &world.root.join("data"));
        for is_old in [false, true] {
            let what = format!("{kind:?}, {name}, old journal {is_old}");
            if is_old {
                let mut roots = report.plan.roots.iter_mut();
                assert!(roots.all(|root| root.mount.take().is_some()), "{what}");
            }
            let goes_on = |report: &RecoveryReport| {
                let resumed = prepare(report).unwrap_or_else(|e| panic!("{what}: {e:?}"));
                assert!(!resumed.plan.steps.is_empty(), "{what}");
                if kind == PERMANENT {
                    let named = named_only(report);
                    let there = |n: &&(PathBuf, String)| n.1.starts_with("Still there");
                    assert_eq!(named.iter().filter(there).count(), targets.len(), "{what}");
                }
            };
            goes_on(&report);
            for leaves_a_folder in [false, true] {
                pull(leaves_a_folder);
                // (An older Duet knew nothing of where the link leads.)
                let is_known = !(is_old && name == "through a link");
                match on_stick {
                    0 => goes_on(&report),
                    _ if is_known => {
                        assert_waits_for_the_drive(&report);
                        // But the user can always give it up.
                        let discarded = block_on(duet_ops::discard_orphaned_partials(
                            &LocalFs,
                            &report,
                            crate::harness::no_journals(),
                        ));
                        assert!(discarded.is_ok(), "{what}: {discarded:?}");
                    }
                    _ => {}
                }
                if on_stick > 0 && !is_old {
                    bind(&other, &stick);
                    assert_waits_for_the_drive(&report);
                    // Also if it was formatted only then, after a restart.
                    let restarted = with_mounts(&report, |mount| {
                        mount["boot"] = "another".into();
                    });
                    assert_waits_for_the_drive(&begun_at(&restarted, 1_000_000_000));
                    unmount(&stick);
                }
                plug();
                goes_on(&report);
            }
        }
    }

    // The next stick has the device number of the one before, and its first folders
    // the same inode numbers.
    for (kind, target) in [
        (PERMANENT, &top),
        (PERMANENT, &deep),
        (TO_TRASH, &deep),
        (JobKind::PurgeTrash, &deep),
    ] {
        let what = format!("{kind:?} {target:?}");
        let its = std::slice::from_ref(target);
        let mut report = match kind {
            JobKind::PurgeTrash => {
                let trash = entry(&stick.join(".Trash-0"), "x", false);
                interrupted(kind, purge(&[trash]))
            }
            _ => left_by(kind, its, &world.root.join("data")),
        };
        assert!(prepare(&report).is_ok(), "{what}");
        unmount(&stick);
        for name in [
            "a",
            "photos/b",
            ".Trash-0/files/x",
            ".Trash-0/info/x.trashinfo",
        ] {
            write_file(&other.join(name), b"another's");
        }
        bind(&other, &stick);
        let recorded: Vec<_> = report.plan.roots.iter().map(|r| r.identity).collect();
        for root in &mut report.plan.roots {
            let now = real(&root.path).metadata().unwrap();
            root.identity = Some((now.dev(), now.ino()));
        }
        let before = crate::model::Tree::capture(std::slice::from_ref(&other));
        assert_waits_for_the_drive(&report);
        assert_eq!(
            crate::model::Tree::capture(std::slice::from_ref(&other)),
            before,
            "{what}"
        );
        unmount(&stick);
        plug();
        for (root, was) in report.plan.roots.iter_mut().zip(recorded) {
            root.identity = was;
        }
        assert!(prepare(&report).is_ok(), "{what}, back");
    }

    // A job of an older Duet, which did not note the drive.
    let data = world.root.join("data");
    let older = |kind, at: &PathBuf, has_birth: bool| {
        let mut report = left_by(kind, std::slice::from_ref(at), &data);
        for root in &mut report.plan.roots {
            root.mount = None;
            root.born = root.born.filter(|_| has_birth);
        }
        report
    };
    for target in [&top, &deep, &linked] {
        // Its own folder, by the time that was made.
        assert!(prepare(&older(TO_TRASH, target, true)).is_ok());
        let unknown = older(TO_TRASH, target, false);
        let is_unknown = |report: &RecoveryReport| {
            let resumed = prepare(report);
            let is_so = matches!(
                resumed,
                Err(duet_ops::ResumeError::UnknownDrive {
                    of_an_older_duet: true,
                    ..
                })
            );
            assert!(is_so, "{target:?}: {resumed:?}");
        };
        is_unknown(&unknown);
        // (A list takes nothing.)
        assert_eq!(named_only(&older(PERMANENT, target, false)).len(), 1);
        let discard =
            duet_ops::discard_orphaned_partials(&LocalFs, &unknown, crate::harness::no_journals());
        assert!(block_on(discard).is_ok());

        let mut report = older(TO_TRASH, target, true);
        unmount(&stick);
        bind(&other, &stick);
        for root in &mut report.plan.roots {
            let now = real(&root.path).metadata().unwrap();
            root.identity = Some((now.dev(), now.ino()));
        }
        let before = crate::model::Tree::capture(std::slice::from_ref(&other));
        assert_waits_for_the_drive(&report);
        let after = crate::model::Tree::capture(std::slice::from_ref(&other));
        assert_eq!(after, before);
        unmount(&stick);
        plug();
    }
    assert!(prepare(&older(TO_TRASH, &elsewhere, false)).is_ok());
    // Nor at a place where nobody expects one, if its folder was made at another time.
    let place = world.root.join("place");
    bind(&drive, &place);
    let mut report = older(TO_TRASH, &place.join("photos/b"), true);
    assert!(prepare(&report).is_ok());
    unmount(&place);
    bind(&other, &place);
    for root in &mut report.plan.roots {
        let now = real(&root.path).metadata().unwrap();
        root.identity = Some((now.dev(), now.ino()));
    }
    let before = crate::model::Tree::capture(std::slice::from_ref(&other));
    assert_waits_for_the_drive(&report);
    let after = crate::model::Tree::capture(std::slice::from_ref(&other));
    assert_eq!(after, before);
    unmount(&place);
    // One that keeps no such times is another one as well.
    bind(&drive, &place);
    let mut blind = crate::harness::BufferedOnly::default();
    blind.no_births = true;
    let journals = crate::harness::no_journals();
    let report = older(TO_TRASH, &place.join("photos/b"), true);
    let resumed = block_on(duet_ops::prepare_resume(&blind, &report, journals));
    let waits = matches!(resumed, Err(duet_ops::ResumeError::Away { .. }));
    assert!(waits, "{resumed:?}");
    unmount(&place);
    // The mount was noted, but not what it was mounted at.
    let no_top = |has_birth: bool| {
        let mut report = with_mounts(
            &left_by(TO_TRASH, std::slice::from_ref(&deep), &data),
            |m| {
                m.as_object_mut().unwrap().remove("top");
            },
        );
        for root in &mut report.plan.roots {
            root.born = root.born.filter(|_| has_birth);
        }
        report
    };
    assert!(prepare(&no_top(true)).is_ok());
    let resumed = prepare(&no_top(false));
    let is_unknown = matches!(
        resumed,
        Err(duet_ops::ResumeError::UnknownDrive {
            of_an_older_duet: false,
            ..
        })
    );
    assert!(is_unknown, "{resumed:?}");

    // Only one of the two keeps times of birth.
    let mut blind = crate::harness::BufferedOnly::default();
    blind.no_births = true;
    let prepare_blind = |report: &RecoveryReport| {
        let journals = crate::harness::no_journals();
        block_on(duet_ops::prepare_resume(&blind, report, journals))
    };
    let without_births = |report: &RecoveryReport| {
        with_mounts(report, |mount| {
            // (None in memory.)
            if let Some(top) = mount.get_mut("top") {
                top.as_object_mut().unwrap().remove("born");
            }
        })
    };
    for (kind, target) in [(PERMANENT, &top), (TO_TRASH, &top), (TO_TRASH, &deep)] {
        let report = left_by(kind, std::slice::from_ref(target), &world.root.join("data"));
        assert!(prepare(&report).is_ok());
        assert_waits_for_the_drive(&without_births(&report));
        let resumed = prepare_blind(&report);
        let waits = matches!(resumed, Err(duet_ops::ResumeError::Away { .. }));
        assert!(waits, "{kind:?} {target:?}: {resumed:?}");
        // Neither does: files are only taken from the drive while it stays mounted.
        let report = without_births(&report);
        assert!(prepare_blind(&report).is_ok(), "{kind:?} {target:?}");
        let restarted = with_mounts(&report, |mount| mount["boot"] = "another".into());
        unmount(&stick);
        plug();
        for report in [&report, &restarted] {
            // It is there, and what was recorded never comes back.
            let resumed = prepare_blind(report);
            let is_unknown = matches!(
                resumed,
                Err(duet_ops::ResumeError::UnknownDrive {
                    of_an_older_duet: false,
                    ..
                })
            );
            assert_eq!(
                is_unknown,
                kind == TO_TRASH,
                "{kind:?} {target:?}: {resumed:?}"
            );
        }
    }

    // Through a link, after a restart, and the other stick was formatted since.
    let to_stick = world.root.join("to-stick");
    std::os::unix::fs::symlink(&stick, &to_stick).unwrap();
    for kind in [PERMANENT, TO_TRASH] {
        let report = left_by(kind, &[to_stick.join("photos/b")], &world.root.join("data"));
        let restarted = with_mounts(&report, |mount| mount["boot"] = "another".into());
        unmount(&stick);
        bind(&other, &stick);
        assert_waits_for_the_drive(&begun_at(&restarted, 1_000_000_000));
        unmount(&stick);
        plug();
        assert!(prepare(&begun_at(&restarted, 1_000_000_000)).is_ok());
    }

    // A drive that keeps no times of birth, and the folder is missing: it is the job's
    // only as long as it was not unmounted.
    let named_blind = |report: &RecoveryReport| prepare_blind(report).unwrap().plan.steps.len();
    let is_away = |report: &RecoveryReport| {
        matches!(
            prepare_blind(report),
            Err(duet_ops::ResumeError::Away { .. })
        )
    };
    let report = left_by(PERMANENT, std::slice::from_ref(&deep), &world.root);
    let report = without_births(&report);
    let aside = drive.join("aside");
    std::fs::rename(drive.join("photos"), &aside).unwrap();
    assert_eq!(named_blind(&report), 1);
    unmount(&stick);
    plug();
    assert!(is_away(&report));
    std::fs::rename(&aside, drive.join("photos")).unwrap();
    assert_eq!(named_blind(&report), 1);
    // The empty folder it was mounted on says enough, also with more to tell elsewhere.
    let both = [top.clone(), elsewhere.clone()];
    let report = without_births(&left_by(PERMANENT, &both, &world.root));
    pull(true);
    assert!(is_away(&report));
    plug();
    assert_eq!(named_blind(&report), 2);

    // With the stick there, it is the user who deleted the folder.
    for is_old in [false, true] {
        let mut report = interrupted(PERMANENT, delete(std::slice::from_ref(&deep)));
        if is_old {
            report.plan.roots[0].mount = None;
        }
        std::fs::remove_dir_all(drive.join("photos")).unwrap();
        let named = named_only(&report);
        assert_eq!(named.len(), 1, "{named:?}");
        assert!(named[0].1.starts_with("Duet can't tell"), "{named:?}");
        write_file(&drive.join("photos/b"), b"old");
    }
    unmount(&stick);
    unmount(mnt);
}

/// `report` with what its plan recorded of each mount as `change` makes it.
fn with_mounts(report: &RecoveryReport, change: impl Fn(&mut serde_json::Value)) -> RecoveryReport {
    let mut plan = serde_json::to_value(&report.plan).unwrap();
    for root in plan["roots"].as_array_mut().unwrap() {
        change(root.get_mut("mount").expect("a mount"));
    }
    RecoveryReport {
        plan: serde_json::from_value(plan).unwrap(),
        ..report.clone()
    }
}

fn prepare(report: &RecoveryReport) -> Result<duet_ops::ResumePlan, duet_ops::ResumeError> {
    let journals = crate::harness::no_journals();
    block_on(duet_ops::prepare_resume(&LocalFs, report, journals))
}

/// Found by the review: `/tmp` is another one after every restart. What the job had
/// left there is gone, and it waited for that for good.
#[test]
fn an_interrupted_delete_does_not_wait_for_a_drive_made_anew() {
    crate::enospc::in_namespace("an_interrupted_delete_does_not_wait_for_a_drive_made_anew");
}

/// In a namespace of its own: `/mnt` is this test's there.
pub fn made_anew(_: &Path) {
    let world = World::new();
    let disk = on_a_disk();
    let mine = world.root.join("mnt");
    std::fs::create_dir_all(&mine).unwrap();
    bind(&mine, Path::new("/mnt"));
    let elsewhere = disk.path().join("d/x");
    for place in [world.root.join("tmp"), PathBuf::from("/mnt/tmp")] {
        let (top, deep) = (place.join("x"), place.join("build/x"));
        for kind in [PERMANENT, TO_TRASH] {
            for targets in [
                vec![deep.clone()],
                vec![top.clone()],
                vec![deep.clone(), elsewhere.clone()],
                vec![top.clone(), elsewhere.clone()],
            ] {
                for is_mounted_again in [true, false] {
                    let what = format!("{kind:?} {targets:?}, again {is_mounted_again}");
                    mount_memory(&place);
                    for at in [&top, &deep, &elsewhere] {
                        write_file(at, b"old");
                    }
                    let data = disk.path().join("data");
                    let report = left_by(kind, &targets, &data);
                    // With the job's own mount there, nothing is gone. Nor if the
                    // kernel can't tell of that mount (its ids were small then).
                    let of_old_linux = with_mounts(&report, |mount| {
                        mount["id"] = 40.into();
                    });
                    for report in [&report, &of_old_linux] {
                        let steps = prepare(report).expect(&what).plan.steps;
                        let is_move = |step: &&Step| matches!(step, Step::Rename { .. });
                        let moves = steps.iter().filter(is_move).count();
                        let expected = if kind == TO_TRASH { targets.len() } else { 0 };
                        assert_eq!(moves, expected, "{what}: {steps:?}");
                    }
                    unmount(&place);
                    if is_mounted_again {
                        mount_memory(&place);
                    }
                    let resumed = prepare(&report);
                    let resumed = resumed.unwrap_or_else(|e| panic!("{what}: {e:?}"));
                    if kind == PERMANENT {
                        let named = named_only(&report);
                        // (By chance the new one can have the old one's numbers. Then
                        // what isn't there is known to be gone, as it is.)
                        for (at, why) in &named {
                            let expected = match *at == elsewhere {
                                true => "Still there",
                                false => "Duet can't tell",
                            };
                            assert!(why.starts_with(expected), "{what}: {named:?}");
                        }
                        let is_named = named.iter().any(|(at, _)| *at == elsewhere);
                        assert_eq!(is_named, targets.len() > 1, "{what}: {named:?}");
                        let has_other_numbers = targets[0] == deep || !is_mounted_again;
                        if has_other_numbers {
                            assert_eq!(named.len(), targets.len(), "{what}: {named:?}");
                        }
                    } else {
                        // Its job does not know that folder any more.
                        let mut roots = resumed.plan.roots.iter();
                        assert!(!roots.any(|root| real(&root.path).starts_with(&place)));
                        // It touches nothing there now, and says what is gone.
                        if is_mounted_again {
                            write_file(&targets[0], b"new");
                        }
                        let again = run_job(
                            Arc::new(LocalFs),
                            &world.state,
                            2_000,
                            kind,
                            resumed.plan,
                            1,
                        );
                        assert!(again.errors.is_empty(), "{what}: {again:?}");
                        let [gone] = &again.skipped[..] else {
                            panic!("{what}: {again:?}");
                        };
                        assert_eq!(real(&gone.path), targets[0], "{what}");
                        assert!(gone.reason.starts_with("Gone: "), "{what}: {gone:?}");
                        if is_mounted_again {
                            assert_eq!(std::fs::read(&targets[0]).unwrap(), b"new");
                        }
                        let is_there = elsewhere.exists();
                        assert_eq!(is_there, targets.len() == 1, "{what}: {again:?}");
                        std::fs::remove_dir_all(world.state.join("jobs")).ok();
                    }
                    if is_mounted_again {
                        unmount(&place);
                    }
                }
            }
        }
    }
    unmount(Path::new("/mnt"));

    // On a disk, but formatted at every start.
    let place = world.root.join("anew");
    let [one, two] = ["one", "two"].map(|name| disk.path().join(name));
    for at in [&one, &two] {
        write_file(&at.join("build/x"), b"old");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let made = two.metadata().unwrap().created().unwrap();
    let made = made.duration_since(std::time::UNIX_EPOCH).unwrap();
    let made = made.as_secs() as i64;
    bind(&one, &place);
    let report = left_by(PERMANENT, &[place.join("build/x")], disk.path());
    unmount(&place);
    bind(&two, &place);
    let restarted = with_mounts(&report, |mount| mount["boot"] = "another".into());
    // (Not one that was there before the job, nor without a restart.)
    assert_waits_for_the_drive(&begun_at(&restarted, made));
    assert_waits_for_the_drive(&begun_at(&report, made - 1));
    let named = named_only(&begun_at(&restarted, made - 1));
    assert_eq!(named.len(), 1, "{named:?}");
    // A move to the trash takes nothing of it, and does not call the old one lost.
    unmount(&place);
    bind(&one, &place);
    let report = left_by(
        TO_TRASH,
        &[place.join("build/x")],
        &disk.path().join("data"),
    );
    unmount(&place);
    bind(&two, &place);
    let restarted = with_mounts(&report, |mount| mount["boot"] = "another".into());
    let named = named_only(&begun_at(&restarted, made - 1));
    let [(_, why)] = &named[..] else {
        panic!("{named:?}");
    };
    assert!(why.starts_with("Another drive is there now"), "{why}");
    // Only the trash was there: the file stays where it is.
    write_file(&elsewhere, b"old");
    for folder in ["files", "info"] {
        std::fs::create_dir_all(one.join("data/Trash").join(folder)).unwrap();
    }
    unmount(&place);
    bind(&one, &place);
    let targets = std::slice::from_ref(&elsewhere);
    let report = left_by(TO_TRASH, targets, &place.join("data"));
    unmount(&place);
    bind(&two, &place);
    let restarted = with_mounts(&report, |mount| mount["boot"] = "another".into());
    let named = named_only(&begun_at(&restarted, made - 1));
    assert_eq!(named.len(), 1, "{named:?}");
    assert_eq!(named[0].0, elsewhere);
    assert!(named[0].1.starts_with("Not moved: "), "{named:?}");
    unmount(&place);
}

/// Another folder is in its place: the one a drive was mounted on, say. The journal
/// stays, or nobody could say what was left once the drive is back.
#[test]
fn an_interrupted_delete_waits_for_its_drive() {
    let world = World::new();
    let [drive, disk] = ["drive", "disk"].map(|name| world.root.join(name));
    let (there, here) = (drive.join("f"), disk.join("f"));
    [&there, &here].iter().for_each(|at| write_file(at, b""));
    let report = interrupted(PERMANENT, delete(std::slice::from_ref(&there)));
    let both = interrupted(PERMANENT, delete(&[there.clone(), here.clone()]));
    let away = world.root.join("away");
    std::fs::rename(&drive, &away).unwrap();
    std::fs::create_dir(&drive).unwrap();
    assert_waits_for_the_drive(&report);
    // Of one something can be said, and no drive is missing.
    let named = named_only(&both);
    let of = |at: &PathBuf| &named.iter().find(|(path, _)| path == at).unwrap().1;
    assert_eq!(named.len(), 2, "{named:?}");
    assert!(of(&there).starts_with("Duet can't tell"), "{named:?}");
    assert!(of(&here).starts_with("Still there"), "{named:?}");

    std::fs::remove_dir(&drive).unwrap();
    std::fs::rename(&away, &drive).unwrap();
    let named = named_only(&report);
    assert_eq!(named.len(), 1, "{named:?}");
    assert!(named[0].1.starts_with("Still there"), "{named:?}");
    assert!(there.exists() && here.exists());
}

/// Found by the audit: also if the user had cancelled the job when it panicked, on
/// record or not, its re-run took a new file at a name it had deleted.
#[test]
fn data_safety_a_re_run_of_a_delete_takes_nothing_new_cancelled_or_not() {
    for point in ["step.before_effect@1", "step.after_effect@1"] {
        for cancelled in [None, Some(false), Some(true)] {
            let what = format!("{point}, cancelled {cancelled:?}");
            let world = World::new();
            let files: Vec<PathBuf> = (0..4).map(|i| world.root.join(format!("{i}"))).collect();
            files.iter().for_each(|at| write_file(at, b"old"));
            let plan = delete(&files);
            let mut spec = Scenario::planned(PERMANENT, plan.clone()).spec(&world, Backend::Local);
            spec.concurrency = 1;
            let mut report = panic_at(&world, &spec, point);
            if let Some(is_on_record) = cancelled {
                report = crate::panics::then_cancelled(&world, report, is_on_record);
            }
            for at in &files[..2] {
                let _ = std::fs::remove_file(at);
                write_file(at, b"new");
            }
            let before = world.capture();
            let (_, second) = crate::panics::re_run(&world, PERMANENT, &plan, &report).unwrap();
            assert_eq!(world.capture(), before, "{what}");
            assert!(second.errors.is_empty(), "{what}: {second:?}");
            // What the user cancelled is not news.
            let named = if cancelled.is_some() { 1 } else { 3 };
            assert_eq!(second.skipped.len(), named, "{what}: {second:?}");
            crate::panics::is_closed(&world, JOB);
        }
    }
}

/// Found by the review: "everything it still had to do turned out to be done" was said
/// of a delete the user had cancelled, with most of it left.
#[test]
fn a_re_run_of_a_cancelled_delete_does_not_say_that_all_is_done() {
    let world = World::new();
    let files: Vec<PathBuf> = (0..8).map(|i| world.root.join(format!("{i}"))).collect();
    files.iter().for_each(|at| write_file(at, b"old"));
    let plan = delete(&files);
    let mut spec = Scenario::planned(PERMANENT, plan.clone()).spec(&world, Backend::Local);
    spec.concurrency = 1;
    let report = panic_at(&world, &spec, "step.after_effect@3");
    // Nor is it promised that it goes on.
    let said = &report.errors[0].message;
    assert!(
        said.contains("lists what is left and deletes nothing more"),
        "{said}"
    );
    let report = crate::panics::then_cancelled(&world, report, false);
    let before = world.capture();
    let again = crate::panics::re_run(&world, PERMANENT, &plan, &report);
    assert!(matches!(again, Err(NotAgain::Cancelled)), "{again:?}");
    assert_eq!(world.capture(), before);
    assert!(files[7].exists());
    crate::panics::is_closed(&world, JOB);
}
