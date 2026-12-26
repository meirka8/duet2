// SPDX-License-Identifier: MIT
//! A delete deletes what the user chose, and only that: not what has got its name
//! while the job waited, and nothing at all once the job was interrupted
//! (`docs/crash-safety.md`, "Remove").

use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_ops::{
    CancelToken, DeleteMode, JobKind, JobReport, NotAgain, Plan, PlanOptions, RecoveryReport, Step,
    TrashEntry, plan_delete, plan_from_report, plan_move, plan_trash_purge, plan_trash_restore,
    run_again,
};
use duet_vfs::{FileSystem, LocalFs};

use crate::drive_trash::{interrupted, named_only, plan_trashing};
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
                            true => "May be partly deleted",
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
                    of("Still in the trash") + of("May be partly") + of("Leftover trash note"),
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
            false => "Can't check: its folder is not there, or its drive",
            true => "Can't check: it isn't at its path, and the job didn't note",
        };
        assert!(reason.starts_with(why), "{reason}");
    }
    // The empty folder a drive was mounted on. (It has another number.)
    std::fs::create_dir(&folder).unwrap();
    let mut no_number = plan.clone();
    no_number.roots[0].identity = None;
    for plan in [&plan, &no_number, &old] {
        let named = named_only(&interrupted(PERMANENT, plan.clone()));
        let [(path, reason)] = &named[..] else {
            panic!("{named:?}");
        };
        assert_eq!(*path, folder.join("f"));
        assert!(reason.starts_with("Can't check: "), "{reason}");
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
        let note = "Leftover trash note. Delete it if no other program is using the trash";
        assert_eq!(named, [(entries[1].info_path.clone(), note.to_string())]);
        assert!(entries[1].info_path.exists());
    }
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
