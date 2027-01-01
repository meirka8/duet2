// SPDX-License-Identifier: MIT
//! What the user chose is what a job takes away (`docs/crash-safety.md`, "Another file
//! at the path when the job gets there"): out of the trash, on drives that keep no times
//! of birth, and in jobs that take long.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use duet_ops::{
    CancelToken, ConflictPolicy, JobKind, Plan, PlanOptions, Step, StepFailure, TrashEntry,
    plan_delete, plan_from_report, plan_move, plan_trash_purge, plan_trash_restore,
};
use duet_platform::trash::entry_now;
use duet_vfs::LocalFs;

use crate::harness::{
    Backend, Child, ChildEnd, JOB, World, block_on, crash_at, resume, vp, write_file,
};
use crate::left_deletes::{ANOTHER, CHANGED, delete, replace, run, run_on, skipped, waited};
use crate::model::{Tree, real};
use crate::scenarios::Scenario;
use crate::source_changed::{MeanwhileFs, Numbers};

const PERMANENT: JobKind = JobKind::Delete { permanent: true };

fn a_moment() {
    std::thread::sleep(Duration::from_millis(20));
}

/// `name`, trashed from `home` at 10:00 and `second`, as the list of the trash has it.
fn trashed(trash: &Path, home: &Path, name: &str, second: u32, text: &[u8]) -> TrashEntry {
    let shown = TrashEntry {
        content_path: trash.join("files").join(name),
        info_path: trash.join("info").join(format!("{name}.trashinfo")),
        original_path: home.join(name),
        deleted_at: std::time::SystemTime::now(),
    };
    write_file(&shown.content_path, text);
    let from = shown.original_path.display();
    let date = format!("2026-12-26T10:00:{second:02}");
    let note = format!("[Trash Info]\nPath={from}\nDeletionDate={date}\n");
    write_file(&shown.info_path, note.as_bytes());
    entry_now(&shown).unwrap()
}

fn restore(entry: &TrashEntry, default_conflict: ConflictPolicy) -> Plan {
    let options = PlanOptions {
        default_conflict,
        ..PlanOptions::default()
    };
    let entries = std::slice::from_ref(entry);
    block_on(plan_trash_restore(
        &LocalFs,
        entries,
        options,
        &CancelToken::new(),
    ))
    .unwrap()
}

fn purge(entry: &TrashEntry) -> Plan {
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let entries = std::slice::from_ref(entry);
    block_on(plan_trash_purge(&LocalFs, entries, options, &cancel)).unwrap()
}

/// Found by the audit: a restore waits, another program restores the item and trashes
/// another one of that name. That one was "restored" over the user's file.
#[test]
fn data_safety_a_waiting_restore_brings_back_no_other_item() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum New {
        ContentAndNote,
        /// (By a program that writes the same note: only the content is another.)
        Content,
        /// Only just being trashed: its note comes first.
        Note,
    }
    for new in [New::ContentAndNote, New::Content, New::Note] {
        for conflict in [ConflictPolicy::Skip, ConflictPolicy::Overwrite] {
            for seconds in [0, 60] {
                let what = format!("{new:?}, {conflict:?}, {seconds} s");
                let world = World::new();
                let home = world.root.join("home");
                std::fs::create_dir(&home).unwrap();
                let trash = world.root.join("Trash");
                let entry = trashed(&trash, &home, "x", 0, b"old");
                let plan = waited(&restore(&entry, conflict), seconds);
                a_moment();
                if new != New::Note {
                    std::fs::rename(&entry.content_path, home.join("x")).unwrap();
                    write_file(&entry.content_path, b"another");
                }
                if new != New::Content {
                    let other = world.root.join("elsewhere");
                    let text = std::fs::read(&entry.content_path).unwrap();
                    std::fs::remove_file(&entry.info_path).unwrap();
                    let kept = entry.content_path.with_extension("kept");
                    std::fs::rename(&entry.content_path, &kept).unwrap();
                    trashed(&trash, &other, "x", 1, &text);
                    std::fs::rename(&kept, &entry.content_path).unwrap();
                }
                let before = Tree::capture(std::slice::from_ref(&world.root));
                let report = run(&world, JobKind::RestoreFromTrash, &plan);
                assert_eq!(
                    skipped(&report),
                    [(entry.content_path.clone(), ANOTHER)],
                    "{what}"
                );
                let why = &report.skipped[0].reason;
                assert!(why.contains("restore it again"), "{what}: {why}");
                let after = Tree::capture(std::slice::from_ref(&world.root));
                assert_eq!(after, before, "{what}");
                assert!(plan_from_report(&plan, &report).steps.is_empty(), "{what}");
            }
        }
    }
}

/// What was written to it in the trash comes along, as with a move.
#[test]
fn a_waiting_restore_brings_back_what_was_chosen() {
    for note_is_gone in [false, true] {
        let world = World::new();
        let home = world.root.join("home");
        let entry = trashed(&world.root.join("Trash"), &home, "x", 0, b"old");
        let plan = waited(&restore(&entry, ConflictPolicy::Skip), 60);
        a_moment();
        write_file(&entry.content_path, b"written to");
        if note_is_gone {
            std::fs::remove_file(&entry.info_path).unwrap();
        }
        let report = run(&world, JobKind::RestoreFromTrash, &plan);
        // (That there was no note to remove is said.)
        let notes = report.errors.iter().filter_map(|e| e.path.as_ref());
        assert!(notes.eq(note_is_gone.then_some(&vp(&entry.info_path))));
        assert_eq!(report.skipped, []);
        assert_eq!(std::fs::read(home.join("x")).unwrap(), b"written to");
        assert!(!entry.content_path.exists() && !entry.info_path.exists());
    }
}

/// Found by the audit: the list of the trash stood open, and an entry's name was
/// another item's by the time the user pressed the key, or its turn came.
#[test]
fn data_safety_an_entry_that_was_replaced_since_it_was_listed_stays() {
    for (from, second) in [("elsewhere", 0), ("home", 1), ("home", 0)] {
        let is_same = (from, second) == ("home", 0);
        for purges in [false, true] {
            let what = format!("{from}, {second}, purges {purges}");
            let world = World::new();
            let trash = world.root.join("Trash");
            let shown = trashed(&trash, &world.root.join("home"), "x", 0, b"old");
            std::fs::remove_file(&shown.content_path).unwrap();
            trashed(&trash, &world.root.join(from), "x", second, b"another");
            let before = Tree::capture(std::slice::from_ref(&trash));
            let (kind, plan) = match purges {
                true => (JobKind::PurgeTrash, purge(&shown)),
                false => {
                    let plan = restore(&shown, ConflictPolicy::Overwrite);
                    (JobKind::RestoreFromTrash, plan)
                }
            };
            let report = run(&world, kind, &plan);
            if is_same {
                // (Nothing tells those two apart.)
                assert_eq!(skipped(&report), [], "{what}");
                assert!(!shown.content_path.exists(), "{what}");
                continue;
            }
            let expected = [(shown.content_path.clone(), ANOTHER)];
            assert_eq!(skipped(&report), expected, "{what}");
            let after = Tree::capture(std::slice::from_ref(&trash));
            assert_eq!(after, before, "{what}");
        }
    }
}

/// On a drive that keeps no times of birth (NTFS through ntfs-3g, ext2) nor numbers
/// that say anything.
fn birthless() -> MeanwhileFs {
    let mut fs = MeanwhileFs::new(Numbers::Changing);
    fs.no_births = true;
    fs
}

/// Found by the audit: there a file or folder that took the place of the chosen one was
/// deleted. All that is known has to be as it was, at once and in a re-run as well.
#[test]
fn data_safety_without_births_what_is_not_as_it_was_stays() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum When {
        AtOnce,
        Waited,
        ReRun,
    }
    for when in [When::AtOnce, When::Waited, When::ReRun] {
        for is_move in [false, true] {
            let what = format!("{when:?}, move {is_move}");
            let world = World::new();
            let at = |name: &str| world.root.join("src").join(name);
            let files = ["kept", "same size", "same time", "written to"].map(at);
            let folders = ["folder kept", "folder replaced"].map(at);
            files.iter().for_each(|at| write_file(at, b"old"));
            folders
                .iter()
                .for_each(|at| write_file(&at.join("in"), b"old"));
            let all: Vec<PathBuf> = files.iter().chain(&folders).cloned().collect();
            let targets: Vec<_> = all.iter().map(|at| vp(at)).collect();
            let (options, cancel) = (PlanOptions::default(), CancelToken::new());
            let to = world.root.join("dst");
            std::fs::create_dir(&to).unwrap();
            let to = vp(&to);
            let fs = Arc::new(birthless());
            let (kind, plan) = match is_move {
                true => {
                    let plan = plan_move(&*fs, &targets, &to, options, &cancel);
                    (JobKind::Move, block_on(plan).unwrap())
                }
                false => {
                    let mode = duet_ops::DeleteMode::Permanent;
                    let plan = plan_delete(&*fs, &targets, mode, options, &cancel);
                    (PERMANENT, block_on(plan).unwrap())
                }
            };
            let plan = match when {
                When::AtOnce => plan,
                When::Waited => waited(&plan, 60),
                When::ReRun => {
                    let failed = |step_index| StepFailure {
                        step_index,
                        path: None,
                        kind: duet_types::ErrorKind::Permission,
                        message: "no".to_string(),
                    };
                    let report = duet_ops::JobReport {
                        errors: (0..plan.steps.len() as u32).map(failed).collect(),
                        ..duet_ops::JobReport::default()
                    };
                    plan_from_report(&plan, &report)
                }
            };
            a_moment();
            let time = files[2].metadata().unwrap().modified().unwrap();
            for file in &files[1..3] {
                std::fs::remove_file(file).unwrap();
                write_file(file, b"new");
            }
            let file = std::fs::File::options().write(true).open(&files[2]);
            file.unwrap().set_modified(time).unwrap();
            write_file(&files[3], b"longer than before");
            std::fs::remove_dir_all(&folders[1]).unwrap();
            write_file(&folders[1].join("in"), b"new");

            let report = run_on(fs, &world, kind, &plan);
            let mut named = skipped(&report);
            named.sort();
            let mut expected: Vec<_> = [&files[1], &files[2], &files[3], &folders[1]]
                .map(|at| (at.clone(), CHANGED))
                .into();
            expected.sort();
            assert_eq!(named, expected, "{what}");
            for at in &all {
                let stays = expected.iter().any(|(named, _)| named == at);
                assert_eq!(at.exists(), stays, "{what}: {at:?}");
            }
        }
    }
}

/// One that has a time of birth where there was none is another one, and the reverse.
#[test]
fn data_safety_a_birth_on_one_side_only_is_another_item() {
    for births_before in [false, true] {
        let world = World::new();
        let targets = ["file", "folder"].map(|name| world.root.join(name));
        write_file(&targets[0], b"old");
        write_file(&targets[1].join("in"), b"old");
        let with = |has_births: bool| match has_births {
            true => MeanwhileFs::new(Numbers::Changing),
            false => birthless(),
        };
        let paths = targets.clone().map(|at| vp(&at));
        let (options, cancel) = (PlanOptions::default(), CancelToken::new());
        let mode = duet_ops::DeleteMode::Permanent;
        let fs = with(births_before);
        let plan = block_on(plan_delete(&fs, &paths, mode, options, &cancel)).unwrap();
        let report = run_on(Arc::new(with(!births_before)), &world, PERMANENT, &plan);
        assert_eq!(skipped(&report), targets.map(|at| (at, ANOTHER)));
    }
}

/// What the job does itself is no reason to leave the rest: taking a file out of a
/// chosen folder, or one name of a file.
#[test]
fn without_births_a_delete_is_not_stopped_by_itself() {
    let world = World::new();
    let folder = world.root.join("folder");
    let inside = folder.join("in it");
    let names = ["a", "b"].map(|name| world.root.join(name));
    write_file(&inside, b"old");
    write_file(&folder.join("more"), b"old");
    write_file(&names[0], b"old");
    std::fs::hard_link(&names[0], &names[1]).unwrap();
    let targets = [&folder, &inside, &names[0], &names[1]].map(|at| vp(at));
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let mode = duet_ops::DeleteMode::Permanent;
    let mut fs = MeanwhileFs::new(Numbers::Kept);
    fs.no_births = true;
    let plan = block_on(plan_delete(&fs, &targets, mode, options, &cancel)).unwrap();
    a_moment();
    let report = run_on(Arc::new(fs), &world, PERMANENT, &plan);
    assert_eq!(skipped(&report), []);
    assert!(!folder.exists() && names.iter().all(|at| !at.exists()));
}

/// Found by the audit: a file in a chosen folder was chosen as well, and replaced. It
/// was said to be left alone, and then deleted with the folder.
#[test]
fn data_safety_what_is_left_alone_is_not_taken_with_its_folder() {
    const HOLDS_ONE: &str = "Something in it was left alone, so the folder stays too";
    // (A shorter path than the folder's has no meaning for the order.)
    for link in [None, Some("link"), Some("a/b/c/d/link")] {
        let what = format!("link {link:?}");
        let world = World::new();
        let outer = world.root.join("outer");
        let folder = outer.join("folder");
        let beside = outer.join("beside");
        let other = world.root.join("other");
        write_file(&folder.join("f"), b"old");
        write_file(&folder.join("kept"), b"old");
        write_file(&beside.join("f"), b"old");
        write_file(&other.join("f"), b"old");
        let through = match link {
            Some(link) => {
                let link = world.root.join(link);
                std::fs::create_dir_all(link.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(&folder, &link).unwrap();
                link
            }
            None => folder.clone(),
        };
        let file = through.join("f");
        let targets = [&outer, &folder, &beside, &file, &other].map(PathBuf::clone);
        let plan = delete(&targets);
        replace(&file);
        let report = run(&world, PERMANENT, &plan);
        let mut named = skipped(&report);
        named.sort();
        let mut expected = vec![
            (file.clone(), ANOTHER),
            (folder.clone(), HOLDS_ONE),
            (outer.clone(), HOLDS_ONE),
        ];
        expected.sort();
        assert_eq!(named, expected, "{what}");
        assert!(file.exists() && folder.join("kept").exists(), "{what}");
        // What was chosen beside it goes.
        assert!(!other.exists() && !beside.exists(), "{what}");
        assert!(plan_from_report(&plan, &report).steps.is_empty(), "{what}");
    }
}

/// Found by the review: a link leads back up to the folder that holds the chosen ones, so
/// that each is in the other by some way. In some orders the outer one went first, with a
/// new file in it that was never compared.
#[test]
fn data_safety_round_in_a_circle_nothing_goes_uncompared() {
    let orders = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    for order in orders {
        for replaced in ["file", "folder", "nothing"] {
            for is_trash in [false, true] {
                let what = format!("{order:?}, {replaced}, trash {is_trash}");
                let world = World::new();
                let top = world.root.join("top");
                let inner = top.join("d/r");
                write_file(&inner.join("x"), b"old");
                std::os::unix::fs::symlink(&top, inner.join("up")).unwrap();
                let chosen = [inner.join("up/d"), inner.clone(), inner.join("x")];
                let targets = order.map(|i: usize| vp(&chosen[i]));
                let mode = match is_trash {
                    true => duet_ops::DeleteMode::Trash {
                        data_home: vp(&world.root.join("data")),
                    },
                    false => duet_ops::DeleteMode::Permanent,
                };
                let kind = JobKind::Delete {
                    permanent: !is_trash,
                };
                let (options, cancel) = (PlanOptions::default(), CancelToken::new());
                let plan = plan_delete(&LocalFs, &targets, mode, options, &cancel);
                let plan = block_on(plan).unwrap();
                match replaced {
                    "file" => replace(&inner.join("x")),
                    "folder" => {
                        std::fs::rename(&inner, world.root.join("aside")).unwrap();
                        write_file(&inner.join("x"), b"new");
                        std::os::unix::fs::symlink(&top, inner.join("up")).unwrap();
                    }
                    _ => {}
                }
                let report = run(&world, kind, &plan);
                if replaced == "nothing" {
                    assert!(!inner.exists(), "{what}: {report:?}");
                    continue;
                }
                let is_step = |step: &Step| match step {
                    Step::Remove { target, .. } | Step::Rename { source: target, .. } => {
                        real(target) == inner.join("x")
                    }
                    _ => false,
                };
                // (The trash gets a file with its folder: then it is not compared.)
                if replaced == "file" && !plan.steps.iter().any(is_step) {
                    assert!(is_trash, "{what}");
                    continue;
                }
                assert!(inner.join("x").exists(), "{what}: {report:?}");
            }
        }
    }
}

/// Found by the review: a folder that was only passed on the way up from the first item
/// that stays was not looked up when the second one named it. So the same folder, chosen
/// through a link, went to the trash with that in it.
#[test]
fn data_safety_a_folder_that_stays_is_known_by_all_its_paths() {
    // A resumed job does not have what the plan knew of links.
    for is_from_the_journal in [false, true] {
        let world = World::new();
        let folder = world.root.join("real/a");
        let elsewhere = world.root.join("elsewhere");
        let alias = world.root.join("alias");
        write_file(&folder.join("y"), b"old");
        write_file(&elsewhere.join("k"), b"old");
        std::os::unix::fs::symlink(&elsewhere, folder.join("to")).unwrap();
        std::os::unix::fs::symlink(folder.parent().unwrap(), &alias).unwrap();
        let first = folder.join("to/k");
        let second = folder.join("y");
        let by_alias = alias.join("a");
        let targets = [&first, &second, &elsewhere, &by_alias].map(|at| vp(at));
        let mode = duet_ops::DeleteMode::Trash {
            data_home: vp(&world.root.join("data")),
        };
        let kind = JobKind::Delete { permanent: false };
        let (options, cancel) = (PlanOptions::default(), CancelToken::new());
        let plan = plan_delete(&LocalFs, &targets, mode, options, &cancel);
        let mut plan = block_on(plan).unwrap();
        let taken = plan.steps.iter().filter_map(|step| match step {
            Step::Rename { source, .. } => Some(real(source)),
            _ => None,
        });
        let expected = [&first, &second, &elsewhere, &by_alias].map(PathBuf::clone);
        assert_eq!(taken.collect::<Vec<_>>(), expected);
        if is_from_the_journal {
            let text = serde_json::to_string(&plan).unwrap();
            plan = serde_json::from_str(&text).unwrap();
        }
        replace(&first);
        replace(&second);
        let report = run(&world, kind, &plan);
        let named: Vec<_> = report.skipped.iter().map(|s| real(&s.path)).collect();
        assert_eq!(named, expected, "{is_from_the_journal}: {report:?}");
        assert!(second.exists() && first.exists());
    }
}

const HOLDS_A_FAILED_ONE: &str = "Something in it failed, so the folder stays too";

/// Found by the audit: the folder went with a file in it that the job had just failed to
/// remove. Once that is solved, both are run again.
#[test]
fn data_safety_what_failed_is_not_taken_with_its_folder() {
    use std::os::unix::fs::PermissionsExt as _;
    let world = World::new();
    let folder = world.root.join("folder");
    let locked = folder.join("locked");
    let file = locked.join("f");
    let more = folder.join("more");
    let beside = world.root.join("beside");
    for at in [&file, &more, &beside.join("x")] {
        write_file(at, b"old");
    }
    let mode = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&locked, mode).unwrap();
    };
    mode(0o555);
    let plan = delete(&[folder.clone(), beside.clone(), file.clone()]);
    let report = run(&world, PERMANENT, &plan);
    mode(0o755);
    let failed: Vec<_> = report.errors.iter().map(|e| e.path.clone()).collect();
    assert_eq!(failed, [Some(vp(&file))]);
    let named: Vec<_> = report.skipped.iter().map(|s| real(&s.path)).collect();
    assert_eq!(named, std::slice::from_ref(&folder));
    assert!(report.skipped[0].reason.starts_with(HOLDS_A_FAILED_ONE));
    assert!(file.exists() && more.exists() && !beside.exists());

    let again = plan_from_report(&plan, &report);
    assert_eq!(again.steps.len(), 2, "{again:?}");
    assert_eq!(skipped(&run(&world, PERMANENT, &again)), []);
    assert!(!folder.exists());
}

/// The file was chosen through a link that leads elsewhere by the time its turn comes,
/// or nowhere: it is not looked at any more, and so stays with its folder. If it is gone
/// itself, nothing keeps the folder.
#[test]
fn data_safety_a_folder_stays_with_what_was_not_found_in_it() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Now {
        LeadsElsewhere,
        LeadsNowhere,
        FileIsGone,
    }
    let all = [Now::LeadsElsewhere, Now::LeadsNowhere, Now::FileIsGone];
    // Also in the plan with the user's answer about another, write-protected file.
    for (now, answered) in all.into_iter().flat_map(|now| [(now, false), (now, true)]) {
        let world = World::new();
        let folder = world.root.join("folder");
        let other = world.root.join("other");
        let link = world.root.join("link");
        write_file(&folder.join("f"), b"old");
        write_file(&other.join("f"), b"other");
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        let mut chosen = vec![folder.clone(), link.join("f")];
        let protected = world.root.join("protected");
        if answered {
            write_file(&protected, b"old");
            chosen.push(protected.clone());
        }
        let mut plan = delete(&chosen);
        if answered {
            plan = duet_ops::skip_write_protected(plan, &[vp(&protected)]);
        }
        match now {
            Now::FileIsGone => std::fs::remove_file(folder.join("f")).unwrap(),
            _ => std::fs::remove_file(&link).unwrap(),
        }
        if now == Now::LeadsElsewhere {
            std::os::unix::fs::symlink(&other, &link).unwrap();
        }
        // (A re-run knows it as well.)
        for nth in 0..2 {
            let mut report = run(&world, PERMANENT, &plan);
            report.skipped.retain(|skip| real(&skip.path) != protected);
            assert_eq!(report.errors.len(), 1, "{now:?} {nth}: {report:?}");
            assert_eq!(std::fs::read(other.join("f")).unwrap(), b"other", "{now:?}");
            if now == Now::FileIsGone {
                assert!(report.skipped.is_empty() && !folder.exists());
                break;
            }
            let [kept] = &report.skipped[..] else {
                panic!("{now:?} {nth}: {report:?}");
            };
            assert_eq!(real(&kept.path), folder, "{now:?} {nth}");
            assert!(kept.reason.starts_with(HOLDS_A_FAILED_ONE), "{now:?} {nth}");
            assert!(folder.join("f").exists(), "{now:?} {nth}");
            plan = plan_from_report(&plan, &report);
            assert_eq!(plan.steps.len(), 2, "{now:?} {nth}");
        }
    }
}

/// Found by the audit: a file was chosen through a link, with the link and its real
/// folder, and replaced. The job was killed when the link had gone: by its path the file
/// was not found any more, and the resumed job trashed the folder with the new one in it.
#[test]
fn data_safety_a_resumed_trashing_knows_what_was_chosen_through_a_link() {
    for link_is_relative in [false, true] {
        for point in ["step.after_effect@3", "step.before_effect@4"] {
            let what = format!("relative {link_is_relative}, {point}");
            let world = World::new();
            let folder = world.root.join("A");
            let link = world.root.join("la");
            write_file(&folder.join("h"), b"old");
            let to = match link_is_relative {
                true => PathBuf::from("A"),
                false => folder.clone(),
            };
            std::os::unix::fs::symlink(to, &link).unwrap();
            let file = link.join("h");
            let targets = [&link, &folder, &file].map(|at| vp(at));
            let mode = duet_ops::DeleteMode::Trash {
                data_home: vp(&world.root.join("data")),
            };
            let (options, cancel) = (PlanOptions::default(), CancelToken::new());
            let plan = plan_delete(&LocalFs, &targets, mode, options, &cancel);
            let plan = block_on(plan).unwrap();
            // (A note and a move of each: the file, the link, the folder.)
            assert_eq!(plan.steps.len(), 6);
            replace(&file);
            let kind = JobKind::Delete { permanent: false };
            let mut spec = Scenario::planned(kind, plan).spec(&world, Backend::Local);
            spec.concurrency = 1;
            crash_at(&world, &spec, point);
            assert!(
                link.symlink_metadata().is_err() && folder.exists(),
                "{what}"
            );

            let left = world.scan(JOB).unwrap();
            let report = resume(&world, Backend::Local, &left).report.unwrap();
            assert!(folder.join("h").exists(), "{what}: {report:?}");
            let named: Vec<_> = report.skipped.iter().map(|s| real(&s.path)).collect();
            assert!(named.contains(&folder), "{what}: {report:?}");
        }
    }
}

/// A plan that waits may be saved and read again: what it knew of links has to come
/// along.
#[test]
fn data_safety_a_plan_that_was_saved_still_knows_the_folders() {
    for permanent in [true, false] {
        let world = World::new();
        let folder = world.root.join("outer/folder");
        let link = world.root.join("link");
        write_file(&folder.join("f"), b"old");
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        let outer = folder.parent().unwrap().to_path_buf();
        let targets = [&outer, &folder, &link.join("f")].map(|at| vp(at));
        let mode = match permanent {
            true => duet_ops::DeleteMode::Permanent,
            false => duet_ops::DeleteMode::Trash {
                data_home: vp(&world.root.join("data")),
            },
        };
        let (options, cancel) = (PlanOptions::default(), CancelToken::new());
        let plan = plan_delete(&LocalFs, &targets, mode, options, &cancel);
        let plan = block_on(plan).unwrap();
        let text = serde_json::to_string(&plan).unwrap();
        let saved: Plan = serde_json::from_str(&text).unwrap();
        std::fs::remove_file(&link).unwrap();
        // Not found by its path, but still there.
        let kind = JobKind::Delete { permanent };
        let report = run(&world, kind, &saved);
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(folder.join("f").exists(), "{report:?}");
        // Also in a re-run of what was read, saved once more.
        let again = plan_from_report(&saved, &report);
        let text = serde_json::to_string(&again).unwrap();
        let report = run(&world, kind, &serde_json::from_str(&text).unwrap());
        assert!(folder.join("f").exists(), "{report:?}");
    }
}

/// What is only in others by its path needs nothing in the journal.
#[test]
fn a_plan_without_links_saves_nothing_of_its_folders() {
    let world = World::new();
    let folder = world.root.canonicalize().unwrap().join("folder");
    write_file(&folder.join("f"), b"old");
    let plan = delete(&[folder.clone(), folder.join("f")]);
    let saved = serde_json::to_value(&plan).unwrap();
    assert!(saved.get("inside").is_none(), "{saved}");
}

/// Nor does it go to the trash with it.
#[test]
fn a_folder_is_not_trashed_with_what_was_not_found_in_it() {
    let world = World::new();
    let folder = world.root.join("folder");
    let link = world.root.join("link");
    write_file(&folder.join("f"), b"old");
    std::os::unix::fs::symlink(&folder, &link).unwrap();
    let targets = [&folder, &link.join("f")].map(|at| vp(at));
    let mode = duet_ops::DeleteMode::Trash {
        data_home: vp(&world.root.join("data")),
    };
    let (options, cancel) = (PlanOptions::default(), CancelToken::new());
    let plan = block_on(plan_delete(&LocalFs, &targets, mode, options, &cancel)).unwrap();
    std::fs::remove_file(&link).unwrap();
    let report = run(&world, JobKind::Delete { permanent: false }, &plan);
    let failed: Vec<_> = report.errors.iter().map(|e| e.path.clone()).collect();
    assert_eq!(failed.len(), 1, "{report:?}");
    let [kept] = &report.skipped[..] else {
        panic!("{report:?}");
    };
    assert_eq!(real(&kept.path), folder);
    assert!(kept.reason.starts_with(HOLDS_A_FAILED_ONE), "{kept:?}");
    assert!(folder.join("f").exists());
}

/// The same, and nothing was replaced: all goes, each by its own step, in the trash too.
#[test]
fn a_file_chosen_through_a_link_goes_before_the_folder_it_is_in() {
    for kind in [PERMANENT, JobKind::Delete { permanent: false }] {
        let world = World::new();
        let folder = world.root.join("outer/folder");
        write_file(&folder.join("in/f"), b"old");
        let link = world.root.join("link");
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        // The link itself, too: once it is gone, nothing is reached through it.
        let file = link.join("in/f");
        let targets = [&folder, &link, &file].map(|at| vp(at));
        let mode = match kind {
            PERMANENT => duet_ops::DeleteMode::Permanent,
            _ => duet_ops::DeleteMode::Trash {
                data_home: vp(&world.root.join("data")),
            },
        };
        let (options, cancel) = (PlanOptions::default(), CancelToken::new());
        let plan = block_on(plan_delete(&LocalFs, &targets, mode, options, &cancel)).unwrap();
        let report = run(&world, kind, &plan);
        assert_eq!(skipped(&report), [], "{kind:?}");
        assert!(!folder.exists() && link.symlink_metadata().is_err());
        let taken = plan.steps.iter().filter_map(|step| match step {
            Step::Remove { target, .. } | Step::Rename { source: target, .. } => Some(real(target)),
            _ => None,
        });
        assert_eq!(taken.collect::<Vec<_>>(), [file, folder, link], "{kind:?}");
    }
}

/// What the job took out of a folder excuses only that: not what another program does
/// to it before, between or after.
#[test]
fn data_safety_without_births_a_folder_is_compared_after_the_job_took_from_it() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Meanwhile {
        Nothing,
        AddedBefore,
        AddedBetween,
        ReplacedAfter,
    }
    use Meanwhile::*;
    for meanwhile in [Nothing, AddedBefore, AddedBetween, ReplacedAfter] {
        let world = World::new();
        let folder = world.root.join("folder");
        let [one, two] = ["one", "two"].map(|name| folder.join(name));
        let between = world.root.join("elsewhere/between");
        let after = world.root.join("after");
        for at in [&one, &two, &between, &after, &folder.join("more")] {
            write_file(at, b"old");
        }
        // (What is in another one goes first, then the others, each in this order.)
        let elsewhere = between.parent().unwrap().to_path_buf();
        let targets = [&after, &folder, &elsewhere, &one, &between, &two].map(|at| vp(at));
        let (options, cancel) = (PlanOptions::default(), CancelToken::new());
        let mode = duet_ops::DeleteMode::Permanent;
        let mut fs = birthless();
        let new = folder.join("new");
        for (moment, acts) in [
            ("removing between", meanwhile == AddedBetween),
            ("removing after", meanwhile == ReplacedAfter),
        ] {
            let (folder, new) = (folder.clone(), new.clone());
            fs = fs.then(moment, move || {
                a_moment();
                if acts && meanwhile == ReplacedAfter {
                    std::fs::remove_dir_all(&folder).unwrap();
                }
                if acts {
                    write_file(&new, b"new");
                }
                a_moment();
            });
        }
        let plan = block_on(plan_delete(&fs, &targets, mode, options, &cancel)).unwrap();
        a_moment();
        if meanwhile == AddedBefore {
            write_file(&new, b"new");
            a_moment();
        }
        let report = run_on(Arc::new(fs), &world, PERMANENT, &plan);
        let expected = [(folder.clone(), CHANGED)];
        let expected = match meanwhile {
            Nothing => &[],
            _ => &expected[..],
        };
        assert_eq!(skipped(&report), expected, "{meanwhile:?}");
        assert_eq!(new.exists(), meanwhile != Nothing, "{meanwhile:?}");
        for gone in [&one, &two, &between, &after] {
            assert!(!gone.exists(), "{meanwhile:?}: {gone:?}");
        }
    }
}

/// Found by the audit: exFAT shows a change time only as long as the file is in the
/// cache. Another one is no change.
#[test]
fn a_change_time_that_is_only_made_up_says_nothing() {
    for seconds in [0, 60] {
        let world = World::new();
        let files = ["kept", "written to"].map(|name| world.root.join(name));
        files.iter().for_each(|at| write_file(at, b"old"));
        let mut fs = birthless();
        fs.lent = true;
        let targets = files.clone().map(|at| vp(&at));
        let (options, cancel) = (PlanOptions::default(), CancelToken::new());
        let mode = duet_ops::DeleteMode::Permanent;
        let plan = block_on(plan_delete(&fs, &targets, mode, options, &cancel)).unwrap();
        let plan = waited(&plan, seconds);
        write_file(&files[1], b"longer than before");
        let report = run_on(Arc::new(fs), &world, PERMANENT, &plan);
        assert_eq!(skipped(&report), [(files[1].clone(), CHANGED)]);
        assert!(!files[0].exists());
    }
}

/// It is the wait for its turn that counts, not how long the job itself takes.
#[test]
fn a_log_goes_with_a_job_that_takes_long() {
    let world = World::new();
    let files = ["first", "log"].map(|name| world.root.join(name));
    files.iter().for_each(|at| write_file(at, b"old"));
    let plan = waited(&delete(&files), 8);
    let mut spec = Scenario::planned(PERMANENT, plan).spec(&world, Backend::Local);
    spec.concurrency = 1;
    let hold = world.state.join("hold");
    std::fs::create_dir(&hold).unwrap();
    let child = Child::spawn_holding(&world, &spec, Some("step.before_effect@1"), Some(&hold));
    let began = std::time::Instant::now();
    while !hold.join("reached").exists() {
        assert!(began.elapsed() < Duration::from_secs(60), "never got there");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(2_500));
    write_file(&files[1], b"it grows");
    std::fs::write(hold.join("release"), b"").unwrap();
    let ChildEnd::Finished(report) = child.wait() else {
        panic!("it was not to die");
    };
    assert_eq!(skipped(&report), []);
    assert!(files.iter().all(|at| !at.exists()));
    crate::harness::assert_nothing_left_to_recover(&world);
}

/// But a pause is a wait as well.
#[test]
fn data_safety_what_was_written_while_the_job_was_paused_stays() {
    for seconds in [8, 0] {
        let world = World::new();
        let files = ["first", "log"].map(|name| world.root.join(name));
        files.iter().for_each(|at| write_file(at, b"old"));
        let plan = waited(&delete(&files), seconds);
        let control = duet_ops::ExecutionControl::new();
        let pauses = control.clone();
        let fs = MeanwhileFs::new(Numbers::Kept).then("removing first", move || pauses.pause());
        let journal = duet_ops::Journal::create(duet_ops::JobId(1), &world.state).unwrap();
        let (events, _told) = tokio::sync::mpsc::unbounded_channel();
        let goes_on = std::thread::spawn({
            let (control, files) = (control.clone(), files.clone());
            move || {
                let began = std::time::Instant::now();
                while files[0].exists() {
                    assert!(began.elapsed() < Duration::from_secs(60), "never got there");
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_millis(2_500));
                write_file(&files[1], b"it grows");
                control.resume();
            }
        });
        let report = block_on(duet_ops::execute(
            Arc::new(fs),
            duet_ops::JobId(1),
            PERMANENT,
            plan,
            journal,
            1,
            events,
            control,
            None,
        ));
        goes_on.join().unwrap();
        // (Not if it is all a matter of seconds.)
        let expected = [(files[1].clone(), CHANGED)];
        let expected = if seconds > 0 { &expected[..] } else { &[] };
        assert_eq!(skipped(&report), expected, "{seconds} s");
        assert_eq!(files[1].exists(), seconds > 0, "{seconds} s");
    }
}

/// Two jobs with one name of a file each: the first gives the other name another change
/// time, and the second can't know who did that.
#[test]
fn a_waiting_job_leaves_the_other_name_of_a_file_another_job_deleted() {
    let world = World::new();
    let names = ["a", "b"].map(|name| world.root.join(name));
    write_file(&names[0], b"old");
    std::fs::hard_link(&names[0], &names[1]).unwrap();
    let plans = [&names[0], &names[1]].map(|at| waited(&delete(std::slice::from_ref(at)), 60));
    a_moment();
    assert_eq!(skipped(&run(&world, PERMANENT, &plans[0])), []);
    let report = run(&world, PERMANENT, &plans[1]);
    assert_eq!(skipped(&report), [(names[1].clone(), CHANGED)]);
    assert_eq!(real(&report.skipped[0].path), names[1]);
    // Without a wait it goes.
    let plan = delete(std::slice::from_ref(&names[1]));
    assert_eq!(skipped(&run(&world, PERMANENT, &plan)), []);
    assert!(names.iter().all(|at| !at.exists()));
}
