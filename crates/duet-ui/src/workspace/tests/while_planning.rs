// SPDX-License-Identifier: MIT
//! A dialog between Enter and its job being in the queue, which takes a
//! while on a slow drive.

use super::fast_keys::{settle, told};
use super::stale_rows::with_no_confirmation;
use super::*;
use crate::dialog_job::planning_gate::{Held, Where, hold};

/// The dialogs with fields, and what each says when that takes a while.
const DIALOGS: [(&str, &str); 7] = [
    ("copy", "Preparing the copy\u{2026} (Esc cancels)"),
    ("move", "Preparing the move\u{2026} (Esc cancels)"),
    ("mkdir", "Preparing the new folder\u{2026} (Esc cancels)"),
    ("rename", "Preparing the rename\u{2026} (Esc cancels)"),
    ("symlink", "Preparing the link\u{2026} (Esc cancels)"),
    ("hardlink", "Preparing the link\u{2026} (Esc cancels)"),
    (
        "attributes",
        "Preparing the new attributes\u{2026} (Esc cancels)",
    ),
];

/// Panels at two new folders; the left one has `a.txt`.
pub(super) fn two_folders(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> (tempfile::TempDir, tempfile::TempDir) {
    let (left, right) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(left.path().join("a.txt"), b"a").unwrap();
    let table = workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
    navigate_panel_to(vcx, &table, right.path().to_path_buf());
    focus_left_panel_at(workspace, vcx, left.path());
    let table = left_active_table(workspace, vcx);
    table.update(vcx, |t, cx| t.select_file_by_name("a.txt", cx));
    (left, right)
}

/// Opens the dialog `which` and fills it in.
fn open(which: &str, workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, left: &Path) {
    match which {
        "copy" => vcx.dispatch_action(CopyDialog),
        "move" => vcx.dispatch_action(MoveDialog),
        "mkdir" => {
            vcx.dispatch_action(MkdirDialog);
            let path = left.join("new");
            open_mkdir_dialog_state(workspace, vcx).update_in(vcx, |d, window, cx| {
                d.set_destination_value(path.to_str().unwrap(), window, cx)
            });
        }
        "rename" => {
            vcx.dispatch_action(RenameDialog);
            open_rename_dialog_state(workspace, vcx)
                .update_in(vcx, |d, window, cx| d.set_name_value("b.txt", window, cx));
        }
        "symlink" => vcx.dispatch_action(SymlinkDialog),
        "hardlink" => vcx.dispatch_action(HardlinkDialog),
        "attributes" => {
            vcx.dispatch_action(AttributesDialog);
            open_attributes_dialog_state(workspace, vcx).update_in(vcx, |d, window, cx| {
                d.set_mode_octal_value("600", window, cx)
            });
        }
        _ => unreachable!(),
    }
    vcx.run_until_parked();
    draw(vcx);
}

/// What the open dialog's fields and switches say; `None` without one.
pub(super) fn chosen(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Option<String> {
    vcx.run_until_parked();
    workspace.read_with(vcx, |ws, cx| {
        let copy_move = ws.copy_move_dialog.as_ref();
        let mkdir = ws.mkdir_dialog.as_ref();
        let rename = ws.rename_dialog.as_ref();
        let link = ws.link_dialog.as_ref();
        let attributes = ws.attributes_dialog.as_ref();
        None.or(copy_move.map(|d| d.read(cx).chosen(cx)))
            .or(mkdir.map(|d| d.read(cx).destination_value(cx)))
            .or(rename.map(|d| d.read(cx).name_value(cx)))
            .or(link.map(|d| d.read(cx).link_path_value(cx)))
            .or(attributes.map(|d| {
                let d = d.read(cx);
                let (octal, symbolic) = (d.mode_octal_value(cx), d.mode_symbolic_value(cx));
                let modified = d.modified_value(cx);
                format!("{octal} {symbolic} {modified} inside {}", d.recursive())
            }))
    })
}

fn draw(vcx: &mut VisualTestContext) {
    let _ = vcx.update(|window, cx| window.draw(cx));
}

/// Whether the open dialog's job is being prepared, and whether it says so.
fn planning(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Option<bool> {
    fn of<D: Plans>(dialog: &Option<Entity<D>>, cx: &mut App) -> Option<bool> {
        let dialog = dialog.as_ref()?;
        dialog.update(cx, |d, _| {
            let planning = d.planning();
            planning.is_running().then(|| planning.said())
        })
    }
    vcx.run_until_parked();
    workspace.update(vcx, |ws, cx| {
        None.or(of(&ws.copy_move_dialog, cx))
            .or(of(&ws.mkdir_dialog, cx))
            .or(of(&ws.rename_dialog, cx))
            .or(of(&ws.link_dialog, cx))
            .or(of(&ws.attributes_dialog, cx))
            .or(of(&ws.delete_dialog, cx))
            .or(of(&ws.job_report_dialog, cx))
    })
}

/// What the open dialog says of a job that could not be prepared.
pub(super) fn failure(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> Option<String> {
    fn of<D: Plans>(dialog: &Option<Entity<D>>, cx: &mut App) -> Option<String> {
        let dialog = dialog.as_ref()?;
        dialog.update(cx, |d, _| d.planning().failure().map(str::to_string))
    }
    vcx.run_until_parked();
    workspace.update(vcx, |ws, cx| {
        None.or(of(&ws.copy_move_dialog, cx))
            .or(of(&ws.mkdir_dialog, cx))
            .or(of(&ws.rename_dialog, cx))
            .or(of(&ws.link_dialog, cx))
            .or(of(&ws.attributes_dialog, cx))
            .or(of(&ws.delete_dialog, cx))
            .or(of(&ws.job_report_dialog, cx))
    })
}

/// Where the cover of the open dialog, whose job is being prepared, lies.
/// (An element that is gone keeps its bounds here.)
fn cover(vcx: &mut VisualTestContext) -> gpui::Bounds<Pixels> {
    draw(vcx);
    vcx.debug_bounds("dialog-planning").expect("covered")
}

/// The dialog says `text`, within itself.
#[track_caller]
fn assert_says(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    text: &'static str,
    dialog: gpui::Bounds<Pixels>,
) {
    assert_eq!(planning(workspace, vcx), Some(true), "{text}");
    draw(vcx);
    let at = vcx.debug_bounds(text).expect(text);
    assert!(at.is_contained_within(&dialog), "{text}: {at:?} {dialog:?}");
}

/// Lets what `held` holds back go on, to its end.
pub(super) fn let_go(vcx: &mut VisualTestContext, held: Held) {
    held.open();
    wait_until(vcx, |_| held.is_over());
    vcx.run_until_parked();
}

pub(super) fn jobs(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> usize {
    let (queue, _, _) = queue_state_dir_and_handle(workspace, vcx);
    queue.snapshot().len()
}

/// The folder's names, and the mode of `a.txt`.
pub(super) fn on_disk(dir: &Path) -> (Vec<String>, Option<u32>) {
    let entries = std::fs::read_dir(dir).unwrap();
    let mut names: Vec<String> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let file = dir.join("a.txt");
    (names, file.exists().then(|| mode_of(&file)))
}

/// Keys and clicks change nothing in the dialog; it says what it is doing,
/// but only once that takes a while, and nothing moves for it; Esc gives the
/// job up. Without Esc the job is what was asked for at Enter.
#[gpui::test]
fn a_dialog_whose_job_is_prepared_takes_nothing_but_esc(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for (which, text) in DIALOGS {
            let (left, right) = two_folders(&workspace, vcx);
            let before = (on_disk(left.path()), on_disk(right.path()));
            let had = jobs(&workspace, vcx);
            open(which, &workspace, vcx, left.path());
            let asked = chosen(&workspace, vcx).expect(which);

            let held = hold(Where::Waiting);
            press_enter(vcx);
            assert_eq!(held.waiting(), 1, "{which}");
            assert_eq!(planning(&workspace, vcx), Some(false), "{which}: at once");
            let over = cover(vcx);

            let everything = "x backspace delete ctrl-a ctrl-x ctrl-v ctrl-z tab shift-tab \
                              ctrl-0 ctrl-1 ctrl-2 ctrl-3 ctrl-k ctrl-j ctrl-r enter space";
            let mouse = |vcx: &mut VisualTestContext| {
                // Down the dialog, over every field.
                let mut at = over.origin + gpui::point(px(200.), px(4.));
                while over.contains(&at) {
                    vcx.simulate_click(at, gpui::Modifiers::none());
                    vcx.simulate_input("y");
                    at.y += px(24.);
                }
            };
            for _ in 0..2 {
                vcx.simulate_keystrokes(everything);
                vcx.simulate_input("typed");
                mouse(vcx);
                assert_eq!(chosen(&workspace, vcx).as_ref(), Some(&asked), "{which}");
                assert_eq!(held.waiting(), 1, "{which}: one job");
                vcx.executor().advance_clock(Duration::from_millis(150));
                vcx.run_until_parked();
                assert_says(&workspace, vcx, text, over);
                assert_eq!(cover(vcx), over, "{which}: nothing moves");
            }

            vcx.simulate_keystrokes("escape");
            assert_eq!(chosen(&workspace, vcx), None, "{which}");
            let_go(vcx, held);
            assert_eq!(jobs(&workspace, vcx), had, "{which}: given up");
            let after = (on_disk(left.path()), on_disk(right.path()));
            assert_eq!(after, before, "{which}");

            // The keyboard is the panel's again.
            open(which, &workspace, vcx, left.path());
            assert_eq!(chosen(&workspace, vcx).as_ref(), Some(&asked), "{which}");
            let held = hold(Where::Waiting);
            press_enter(vcx);
            vcx.simulate_keystrokes(everything);
            drop(held);
            wait_until(vcx, |vcx| {
                let after = (on_disk(left.path()), on_disk(right.path()));
                chosen(&workspace, vcx).is_none() && after != before
            });
            assert_eq!(jobs(&workspace, vcx), had + 1, "{which}");
            let (names, mode) = on_disk(left.path());
            let there = on_disk(right.path()).0;
            match which {
                "copy" | "symlink" | "hardlink" => assert_eq!(there, ["a.txt"], "{which}"),
                "move" => assert_eq!((names.len(), there), (0, vec!["a.txt".to_string()])),
                "mkdir" => assert_eq!(names, ["a.txt", "new"]),
                "rename" => assert_eq!(names, ["b.txt"]),
                _ => assert_eq!(mode, Some(0o600)),
            }
            told(&workspace, vcx);
        }
    });
}

/// A click beside the dialog closes it, which gives the job up as Esc does.
#[gpui::test]
fn a_click_beside_the_dialog_gives_the_job_up(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for (which, _) in DIALOGS {
            let (left, right) = two_folders(&workspace, vcx);
            let before = (on_disk(left.path()), on_disk(right.path()));
            open(which, &workspace, vcx, left.path());
            let held = hold(Where::Waiting);
            press_enter(vcx);
            assert_eq!(planning(&workspace, vcx), Some(false), "{which}");
            vcx.simulate_click(gpui::point(px(3.), px(3.)), gpui::Modifiers::none());
            assert_eq!(chosen(&workspace, vcx), None, "{which}");
            let_go(vcx, held);
            assert_eq!(jobs(&workspace, vcx), 0, "{which}");
            let after = (on_disk(left.path()), on_disk(right.path()));
            assert_eq!(after, before, "{which}");
        }
    });
}

/// The source is gone by the time the job is prepared: the dialog says so,
/// is as it was, and takes keys again where the cursor was.
#[gpui::test]
fn a_dialog_whose_job_cannot_be_prepared_is_as_it_was(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for (which, text) in [DIALOGS[0], DIALOGS[1], DIALOGS[5]] {
            let (left, _right) = two_folders(&workspace, vcx);
            open(which, &workspace, vcx, left.path());
            let asked = chosen(&workspace, vcx).expect(which);
            told(&workspace, vcx);
            let held = hold(Where::Waiting);
            press_enter(vcx);
            vcx.simulate_input("lost");
            vcx.executor().advance_clock(Duration::from_millis(150));
            vcx.run_until_parked();
            let over = cover(vcx);
            assert_says(&workspace, vcx, text, over);
            std::fs::remove_file(left.path().join("a.txt")).unwrap();
            drop(held);
            wait_until(vcx, |vcx| planning(&workspace, vcx).is_none());
            let said = failure(&workspace, vcx).expect(which);
            assert!(said.starts_with("Couldn't plan the operation"), "{said}");
            assert_eq!(told(&workspace, vcx), Vec::<String>::new(), "{which}");
            draw(vcx);
            let at = vcx.debug_bounds("dialog-not-prepared").expect(which);
            assert!(at.size.height > px(0.) && at.left() >= over.left());
            assert!(at.right() <= over.right(), "{which}: {at:?} {over:?}");
            assert_eq!(chosen(&workspace, vcx).as_ref(), Some(&asked), "{which}");
            vcx.simulate_keystrokes("end");
            vcx.simulate_input("~");
            let now = chosen(&workspace, vcx).unwrap();
            assert_ne!(now, asked, "{which} takes keys again");
            assert_eq!(now.replacen('~', "", 1), asked, "{which}");
            vcx.simulate_keystrokes("escape");
            assert_eq!(chosen(&workspace, vcx), None, "{which}");
            assert_eq!(jobs(&workspace, vcx), 0, "{which}");
        }
    });
}

/// The delete dialog, and its question about write-protected files.
#[gpui::test]
fn a_delete_that_takes_long_to_prepare(cx: &mut TestAppContext) {
    let settings = delete_settings("permanent", "always", true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| {
        let dir = tempfile::tempdir().unwrap();
        let (free, guarded) = select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());
        let text = "Preparing the delete\u{2026} (Esc cancels)";
        let height = |vcx: &mut VisualTestContext| {
            draw(vcx);
            vcx.debug_bounds("delete-dialog").expect("open").size.height
        };
        for ask_first in [false, true] {
            vcx.dispatch_action(DeleteDialog);
            let dialog = open_delete_dialog_state(&workspace, vcx);
            if ask_first {
                vcx.dispatch_action(ConfirmDelete);
                let _ = wait_for_write_protected_prompt(&workspace, vcx);
                vcx.simulate_keystrokes("tab shift-tab");
            }
            let focused = dialog.read_with(vcx, |d, _| d.focused_write_protected_choice());
            let held = hold(Where::Waiting);
            vcx.dispatch_action(ConfirmDelete);
            assert_eq!(held.waiting(), 1);
            assert_eq!(planning(&workspace, vcx), Some(false));
            let was = height(vcx);
            vcx.simulate_keystrokes("tab ctrl-t left enter alt-s alt-d");
            vcx.executor().advance_clock(Duration::from_millis(150));
            vcx.run_until_parked();
            let dialog_at = vcx.debug_bounds("delete-dialog").expect("open");
            assert_says(&workspace, vcx, text, dialog_at);
            assert_eq!(height(vcx), was, "nothing moves");
            dialog.read_with(vcx, |d, _| {
                assert!(d.permanent());
                assert_eq!(d.focused_write_protected_choice(), focused);
            });
            assert_eq!(held.waiting(), 1);
            vcx.simulate_keystrokes("escape");
            assert!(workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none()));
            drop(dialog);
            let_go(vcx, held);
            assert_eq!(jobs(&workspace, vcx), 0);
            assert!(free.exists() && guarded.exists());
        }
    });
}

/// "Re-run" in a job's report.
#[gpui::test]
fn a_re_run_that_takes_long_to_prepare(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        let (locked, files) = locked_dir_with_files(dir.path(), 1);
        let (queue, state_dir, runtime) = queue_state_dir_and_handle(&workspace, vcx);
        let targets = vec![crate::file_table::local_vpath(&files[0]).unwrap()];
        let job = enqueue_permanent_delete(&runtime, queue.clone(), targets, state_dir);
        assert_eq!(wait_for_terminal(vcx, &queue, job), JobOutcome::Failed);
        open_report_via_the_manager(&workspace, vcx, job);
        let _ = job_report_state(&workspace, vcx);
        unlock_dir(&locked);
        let held = hold(Where::Waiting);
        questions_take_keys(vcx);
        vcx.dispatch_action(RerunFailedItems);
        assert_eq!(held.waiting(), 1);
        let over = cover(vcx);
        vcx.simulate_keystrokes("r enter");
        vcx.executor().advance_clock(Duration::from_millis(150));
        vcx.run_until_parked();
        assert_says(
            &workspace,
            vcx,
            "Preparing the new job\u{2026} (Esc cancels)",
            over,
        );
        assert_eq!(cover(vcx), over);
        assert_eq!(held.waiting(), 1);
        vcx.simulate_keystrokes("escape");
        assert!(workspace.read_with(vcx, |ws, _| ws.job_report_dialog.is_none()));
        let_go(vcx, held);
        assert_eq!(jobs(&workspace, vcx), 1, "only the first job");
        assert!(files[0].exists());
    });
}

/// "Re-run" for a job that a mistake in Duet stopped: the first one is gone on with,
/// and closed. Where that can't be, the dialog says so and nothing begins.
#[gpui::test]
fn a_re_run_goes_on_with_a_job_that_was_left_open(cx: &mut TestAppContext) {
    use crate::dialog_job::Plans as _;
    use duet_ops::{Interrupted, Journal, JournalRecord, NotTaken};
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        let (locked, files) = locked_dir_with_files(dir.path(), 2);
        let (queue, state_dir, runtime) = queue_state_dir_and_handle(&workspace, vcx);
        let at = |file: &PathBuf| crate::file_table::local_vpath(file).unwrap();
        let targets = files.iter().map(at).collect();
        let id = enqueue_permanent_delete(&runtime, queue.clone(), targets, state_dir.clone());
        assert_eq!(wait_for_terminal(vcx, &queue, id), JobOutcome::Failed);
        unlock_dir(&locked);
        // As if it had stopped before its first step, with nothing to say but that.
        let mut job = queue.job(id).unwrap();
        let first = duet_ops::JobId(id.0 + 1_000);
        let mut journal = Journal::create(first, &state_dir).unwrap();
        let started = JournalRecord::JobStarted {
            job_id: first,
            started_at: duet_types::Timestamp::new(1, 0),
            plan: (*job.plan).clone(),
            kind: job.kind,
        };
        journal.append(&started).unwrap();
        let duet_ops::JobState::Terminal { report, .. } = &mut job.state else {
            panic!("{:?}", job.state);
        };
        report.left_open = Some(first);
        report.errors.truncate(1);
        report.errors[0].step_index = u32::MAX;
        let open = |vcx: &mut VisualTestContext| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.open_job_report_dialog(job.clone(), window, cx);
            });
            settle(vcx);
            vcx.simulate_keystrokes("r");
        };
        let refused = |vcx: &mut VisualTestContext| {
            let dialog = job_report_state(&workspace, vcx);
            wait_until(vcx, |vcx| {
                dialog.update(vcx, |d, _| d.planning().failure().is_some())
            });
            let why = dialog.update(vcx, |d, _| d.planning().failure().unwrap().to_string());
            vcx.simulate_keystrokes("escape");
            settle(vcx);
            why
        };
        // Somebody has it: `journal` does.
        open(vcx);
        let why = refused(vcx);
        assert!(why.contains("the next time it starts"), "{why}");
        assert_eq!(jobs(&workspace, vcx), 1);
        assert!(files.iter().all(|file| file.exists()));

        drop(journal);
        open(vcx);
        let is_closed = || {
            let taken = Interrupted::take(first, &state_dir);
            matches!(taken, Err(NotTaken::Closed))
        };
        wait_until(vcx, |_| is_closed());
        // A delete that was cut short only names what is left.
        let second = duet_ops::JobId(id.0 + 1);
        wait_for_terminal(vcx, &queue, second);
        assert!(files.iter().all(|file| file.exists()));
        assert_eq!(jobs(&workspace, vcx), 2);

        open(vcx);
        let why = refused(vcx);
        assert!(why.contains("already continued"), "{why}");
        assert_eq!(jobs(&workspace, vcx), 2);
    });
}

/// Something that prepares a job: opens it in the left folder, and starts it.
type Start = fn(&Entity<Workspace>, &mut VisualTestContext, &Path);

/// The dialogs with fields.
fn starts() -> Vec<(&'static str, Start)> {
    fn start<const N: usize>(ws: &Entity<Workspace>, vcx: &mut VisualTestContext, left: &Path) {
        open(DIALOGS[N].0, ws, vcx, left);
        press_enter(vcx);
    }
    vec![
        (DIALOGS[0].0, start::<0>),
        (DIALOGS[1].0, start::<1>),
        (DIALOGS[2].0, start::<2>),
        (DIALOGS[3].0, start::<3>),
        (DIALOGS[4].0, start::<4>),
        (DIALOGS[5].0, start::<5>),
        (DIALOGS[6].0, start::<6>),
        ("delete", |ws, vcx, _| {
            vcx.dispatch_action(DeletePermanentDialog);
            let _ = open_delete_dialog_state(ws, vcx);
            vcx.dispatch_action(ConfirmDelete);
        }),
    ]
}

fn no_dialog_is_open(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
    workspace.read_with(vcx, |ws, _| !ws.a_dialog_is_open())
}

/// The planner sits in a system call, where nothing stops it, when Esc comes:
/// the job is not queued once the call returns.
#[gpui::test]
fn esc_while_the_planner_is_in_a_system_call(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for (which, start) in starts() {
            for beside in [false, true] {
                let (left, right) = two_folders(&workspace, vcx);
                let before = (on_disk(left.path()), on_disk(right.path()));
                let held = hold(Where::InASystemCall);
                start(&workspace, vcx, left.path());
                wait_until(vcx, |_| held.reached());
                told(&workspace, vcx);
                if beside {
                    vcx.simulate_click(gpui::point(px(3.), px(3.)), gpui::Modifiers::none());
                } else {
                    vcx.simulate_keystrokes("escape");
                }
                assert!(no_dialog_is_open(&workspace, vcx), "{which}");
                let_go(vcx, held);
                assert_eq!(jobs(&workspace, vcx), 0, "{which}");
                let after = (on_disk(left.path()), on_disk(right.path()));
                assert_eq!(after, before, "{which}");
                assert_eq!(told(&workspace, vcx), Vec::<String>::new(), "{which}");
            }
        }
    });
}

/// The same for a delete that asks nothing first.
#[gpui::test]
fn esc_while_a_delete_without_a_question_is_in_a_system_call(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (left, _right) = two_folders(&workspace, vcx);
        told(&workspace, vcx);
        let held = hold(Where::InASystemCall);
        vcx.dispatch_action(DeletePermanentDialog);
        wait_until(vcx, |_| held.reached());
        vcx.simulate_keystrokes("escape");
        let said = told(&workspace, vcx);
        assert_eq!(said, ["Delete cancelled; nothing was deleted."], "at once");
        let_go(vcx, held);
        assert_eq!(jobs(&workspace, vcx), 0);
        assert!(left.path().join("a.txt").exists());
        assert_eq!(told(&workspace, vcx), Vec::<String>::new(), "only once");
    });
}

/// Esc a moment after the job was handed over: it is stopped, and as it had
/// begun, or was even done, that is said.
#[gpui::test]
fn esc_after_the_job_was_handed_over(cx: &mut TestAppContext) {
    fn check(
        which: &str,
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        start: Start,
    ) {
        let (left, _right) = two_folders(workspace, vcx);
        let had = jobs(workspace, vcx);
        told(workspace, vcx);
        let held = hold(Where::HandedOver);
        start(workspace, vcx, left.path());
        wait_until(vcx, |_| held.reached());
        vcx.simulate_keystrokes("escape");
        assert!(no_dialog_is_open(workspace, vcx), "{which}");
        assert_eq!(told(workspace, vcx), Vec::<String>::new(), "{which}");
        let_go(vcx, held);
        let mut said = Vec::new();
        wait_until(vcx, |vcx| {
            said.extend(told(workspace, vcx));
            !said.is_empty()
        });
        assert_eq!(said.len(), 1, "{which}: {said:?}");
        assert!(
            said[0].starts_with("Too late to cancel: "),
            "{which}: {said:?}"
        );
        assert!(said[0].contains("Ctrl+O shows"), "{which}: {said:?}");
        let (queue, _, _) = queue_state_dir_and_handle(workspace, vcx);
        let all = queue.snapshot();
        assert_eq!(all.len(), had + 1, "{which}");
        let job = all.iter().map(|job| job.id).max_by_key(|id| id.0).unwrap();
        let _ = wait_for_terminal(vcx, &queue, job);
    }
    with_workspace(cx, |workspace, vcx| {
        for (which, start) in starts() {
            check(which, &workspace, vcx, start);
        }
    });
    with_no_confirmation(cx, |workspace, vcx| {
        let start: Start = |_, vcx, _| vcx.dispatch_action(DeletePermanentDialog);
        check("delete without a question", &workspace, vcx, start);
    });
}

/// What can open over a dialog whose job is being prepared.
const OVER_IT: [&str; 2] = ["a conflict dialog", "the operation manager"];

fn open_over(what: &str, workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, dir: &Path) {
    if what == OVER_IT[0] {
        let at = |name| crate::file_table::local_vpath(&dir.join(name)).unwrap();
        let prompt = sample_conflict_prompt(at("one"), at("two"), 1, 2);
        // As another job's conflict opens it.
        workspace.update(vcx, |ws, cx| {
            let request = ConflictRequest {
                prompt,
                response_tx: std::sync::mpsc::channel().0,
            };
            ws.open_conflict_dialog_deferred(request, cx);
        });
        draw(vcx);
        let handle = workspace.read_with(vcx, |ws, cx| {
            ws.conflict_dialog
                .as_ref()
                .unwrap()
                .read(cx)
                .focus_handle(cx)
        });
        assert!(vcx.update(|window, _| handle.is_focused(window)));
    } else {
        // As a click on the jobs in the status bar does it; Ctrl+O is not the
        // dialog's.
        workspace.update_in(vcx, |ws, window, cx| ws.open_operation_manager(window, cx));
        assert!(workspace.read_with(vcx, |ws, _| ws.operation_manager.is_some()));
    }
    draw(vcx);
}

fn close_what_is_over(what: &str, workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    if what == OVER_IT[0] {
        workspace.update_in(vcx, |ws, window, cx| ws.close_conflict_dialog(window, cx));
    } else {
        // It still has the keyboard.
        vcx.simulate_keystrokes("escape");
        assert!(workspace.read_with(vcx, |ws, _| ws.operation_manager.is_none()));
    }
    // The test window draws by itself whatever is dirty.
    vcx.run_until_parked();
}

/// It saved where the keyboard was: at the cover, which is gone when it
/// closes. The dialog whose job could not be prepared has the keyboard then.
#[gpui::test]
fn the_keyboard_comes_back_from_what_opened_over_the_dialog(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        // Nothing is told about the focus in a window that is not in front.
        vcx.update(|window, _| window.activate_window());
        for what in OVER_IT {
            for fails_first in [true, false] {
                let (left, _right) = two_folders(&workspace, vcx);
                open("copy", &workspace, vcx, left.path());
                let asked = chosen(&workspace, vcx).unwrap();
                let held = hold(Where::Waiting);
                press_enter(vcx);
                draw(vcx);
                open_over(what, &workspace, vcx, left.path());
                std::fs::remove_file(left.path().join("a.txt")).unwrap();
                if fails_first {
                    let_go(vcx, held);
                    wait_until(vcx, |vcx| planning(&workspace, vcx).is_none());
                    close_what_is_over(what, &workspace, vcx);
                } else {
                    close_what_is_over(what, &workspace, vcx);
                    vcx.simulate_input("lost");
                    let_go(vcx, held);
                    wait_until(vcx, |vcx| planning(&workspace, vcx).is_none());
                }
                assert_eq!(chosen(&workspace, vcx).as_ref(), Some(&asked), "{what}");
                // Not what is typed on right after a question.
                questions_take_keys(vcx);
                vcx.simulate_keystrokes("end");
                vcx.simulate_input("~");
                let now = chosen(&workspace, vcx).unwrap();
                assert_eq!(now.replacen('~', "", 1), asked, "{what}");
                assert_ne!(now, asked, "{what}");
                vcx.simulate_keystrokes("escape");
                assert_eq!(chosen(&workspace, vcx), None, "{what}");
                assert_eq!(jobs(&workspace, vcx), 0);
            }
        }
    });
}

/// The dialog closes because its job is queued: what lies over it keeps the
/// keyboard, and the panel has it after that.
#[gpui::test]
fn a_dialog_that_closes_takes_no_keyboard_from_what_is_over_it(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        // Nothing is told about the focus in a window that is not in front.
        vcx.update(|window, _| window.activate_window());
        for what in OVER_IT {
            for (which, start) in [starts()[0], starts()[7]] {
                let (left, _right) = two_folders(&workspace, vcx);
                let panel = workspace
                    .read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
                let held = hold(Where::Waiting);
                start(&workspace, vcx, left.path());
                draw(vcx);
                open_over(what, &workspace, vcx, left.path());
                let has_it = vcx.update(|window, cx| window.focused(cx)).unwrap();
                let_go(vcx, held);
                wait_until(vcx, |vcx| {
                    let ws = workspace.read_with(vcx, |ws, _| {
                        ws.copy_move_dialog.is_none() && ws.delete_dialog.is_none()
                    });
                    ws && planning(&workspace, vcx).is_none()
                });
                draw(vcx);
                let now = vcx.update(|window, cx| window.focused(cx));
                assert_eq!(now, Some(has_it), "{what} over {which}");
                close_what_is_over(what, &workspace, vcx);
                vcx.update(|window, _| assert!(panel.is_focused(window), "{what} over {which}"));
                told(&workspace, vcx);
            }
        }
    });
}

/// The window closes, which quits, while the planner is in a system call: the
/// job is not queued while the rest is taken down.
#[gpui::test]
fn closing_the_window_gives_the_job_up(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (left, right) = two_folders(&workspace, vcx);
        let before = (on_disk(left.path()), on_disk(right.path()));
        let (queue, _, _) = queue_state_dir_and_handle(&workspace, vcx);
        let held = hold(Where::InASystemCall);
        open("copy", &workspace, vcx, left.path());
        press_enter(vcx);
        wait_until(vcx, |_| held.reached());
        vcx.update(|window, _| window.remove_window());
        vcx.cx.update(|cx| cx.shutdown());
        held.open();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(queue.snapshot().len(), 0);
        let after = (on_disk(left.path()), on_disk(right.path()));
        assert_eq!(after, before);
    });
}

#[gpui::test]
fn closing_the_window_gives_a_delete_without_a_question_up(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (left, _right) = two_folders(&workspace, vcx);
        let (queue, _, _) = queue_state_dir_and_handle(&workspace, vcx);
        let held = hold(Where::InASystemCall);
        vcx.dispatch_action(DeletePermanentDialog);
        wait_until(vcx, |_| held.reached());
        vcx.update(|window, _| window.remove_window());
        vcx.cx.update(|cx| cx.shutdown());
        held.open();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(queue.snapshot().len(), 0);
        assert!(left.path().join("a.txt").exists());
    });
}

/// What is no name is said in the dialog, not in a notice beside it, until
/// the text is another one.
#[gpui::test]
fn a_name_that_is_none_is_refused_in_the_dialog(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (left, _right) = two_folders(&workspace, vcx);
        std::fs::create_dir(left.path().join("sub")).unwrap();
        open("rename", &workspace, vcx, left.path());
        let dialog = open_rename_dialog_state(&workspace, vcx);
        told(&workspace, vcx);
        for (name, why) in [
            ("../a.txt", "can\u{2019}t contain \u{201c}/\u{201d}"),
            ("sub/x", "can\u{2019}t contain \u{201c}/\u{201d}"),
            ("..", "can\u{2019}t be names"),
            ("", "A new name is required."),
        ] {
            dialog.update_in(vcx, |d, window, cx| d.set_name_value(name, window, cx));
            vcx.run_until_parked();
            assert_eq!(failure(&workspace, vcx), None, "{name}: typed anew");
            press_enter(vcx);
            let said = failure(&workspace, vcx).expect(name);
            assert!(said.contains(why), "{name}: {said}");
            vcx.executor().advance_clock(Duration::from_millis(310));
        }
        assert_eq!(told(&workspace, vcx), Vec::<String>::new());
        assert_eq!(jobs(&workspace, vcx), 0);
        // While the next one is prepared the old failure is no more.
        dialog.update_in(vcx, |d, window, cx| d.set_name_value("..", window, cx));
        vcx.run_until_parked();
        press_enter(vcx);
        vcx.executor().advance_clock(Duration::from_millis(310));
        dialog.update_in(vcx, |d, window, cx| {
            d.set_name_value("b.txt", window, cx);
        });
        let held = hold(Where::Waiting);
        press_enter(vcx);
        assert_eq!(failure(&workspace, vcx), None);
        let_go(vcx, held);
        wait_until(vcx, |_| left.path().join("b.txt").exists());
    });
}

/// The answer about write-protected files comes to nothing: the dialog says
/// so, a second press right after is not taken, and Enter plans it again. The
/// file skipped stays, though nothing protects it any more.
#[gpui::test]
fn a_failed_answer_leaves_a_dialog_that_works(cx: &mut TestAppContext) {
    use crate::dialog_job::Plans as _;
    let settings = delete_settings("permanent", "always", true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| {
        let dir = tempfile::tempdir().unwrap();
        let (free, guarded) = select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());
        vcx.dispatch_action(DeleteDialog);
        press_enter_in_the_delete_dialog(vcx);
        let dialog = wait_for_write_protected_prompt(&workspace, vcx);
        // Nobody can say any more what they were.
        let nobody = tokio::sync::watch::channel(None).1;
        let seen = dialog.update(vcx, |d, _| d.exchange_seen(Some(nobody)));
        vcx.simulate_keystrokes("enter");
        let failure = |vcx: &mut VisualTestContext| {
            dialog.update(vcx, |d, _| d.planning().failure().map(str::to_string))
        };
        wait_until(vcx, |vcx| failure(vcx).is_some());
        vcx.simulate_keystrokes("enter");
        assert!(failure(vcx).is_some() && !dialog.read_with(vcx, |d, _| d.is_busy()));
        assert!(dialog.read_with(vcx, |d, _| d.write_protected_paths().is_none()));
        assert!(free.exists() && guarded.exists());

        assert_eq!(
            dialog.read_with(vcx, |d, _| d.skipped_line()).as_deref(),
            Some("The write-protected file you skipped stays.")
        );

        let writable = std::os::unix::fs::PermissionsExt::from_mode(0o644);
        std::fs::set_permissions(&guarded, writable).unwrap();
        dialog.update(vcx, |d, _| d.exchange_seen(seen));
        vcx.executor().advance_clock(Duration::from_millis(310));
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |_| !free.exists());
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none())
        });
        fast_keys::settle(vcx);
        assert!(guarded.exists(), "skipped");
    });
}

fn press_enter_in_the_delete_dialog(vcx: &mut VisualTestContext) {
    vcx.executor().advance_clock(Duration::from_millis(310));
    vcx.simulate_keystrokes("enter");
}

/// "Skip" for the write-protected file, and nothing deleted for another
/// reason: the ordinary question again. What was selected is in `dir`.
fn a_skip_that_failed(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> Entity<DeleteDialogState> {
    vcx.dispatch_action(DeleteDialog);
    open_delete_dialog_state(workspace, vcx);
    press_enter_in_the_delete_dialog(vcx);
    let dialog = wait_for_write_protected_prompt(workspace, vcx);
    let nobody = tokio::sync::watch::channel(None).1;
    let seen = dialog.update(vcx, |d, _| d.exchange_seen(Some(nobody)));
    press_enter_in_the_delete_dialog(vcx);
    wait_until(vcx, |vcx| {
        dialog.update(vcx, |d, _| d.planning().failure().is_some())
    });
    dialog.update(vcx, |d, _| d.exchange_seen(seen));
    vcx.executor().advance_clock(Duration::from_millis(310));
    dialog
}

/// Skipped stays skipped: in the trash mode, and whatever has the name now.
/// The dialog is about the rest, and says so once.
#[gpui::test]
fn a_skipped_file_is_no_target_any_more(cx: &mut TestAppContext) {
    let settings = delete_settings("permanent", "always", true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| {
        for (trash, now) in [
            (false, "as it was"),
            (true, "as it was"),
            (false, "a file"),
            (false, "a folder"),
            (true, "a folder"),
        ] {
            let case = format!("trash {trash}, {now}");
            let dir = tempfile::tempdir().unwrap();
            let (free, guarded) =
                select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());
            let dialog = a_skip_that_failed(&workspace, vcx);
            match now {
                "a file" => exactly_what_was_chosen::replace(&guarded),
                "a folder" => exactly_what_was_chosen::replace_by_a_folder(&guarded),
                _ => {}
            }
            if trash {
                vcx.simulate_keystrokes("ctrl-t");
            }
            dialog.read_with(vcx, |d, _| {
                assert_eq!(d.permanent(), !trash);
                let title = d.title_text();
                assert!(title.contains("free.txt"), "{case}: {title}");
                assert_eq!(
                    d.skipped_line().as_deref(),
                    Some("The write-protected file you skipped stays."),
                    "{case}"
                );
            });
            vcx.simulate_keystrokes("enter");
            wait_until(vcx, |vcx| {
                !free.exists() && workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none())
            });
            fast_keys::settle(vcx);
            assert!(guarded.exists(), "{case}");
        }
    });
}

/// With everything skipped Enter closes the dialog.
#[gpui::test]
fn nothing_is_left_when_all_was_skipped(cx: &mut TestAppContext) {
    let settings = delete_settings("permanent", "always", true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| {
        let dir = tempfile::tempdir().unwrap();
        let (free, guarded) = select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());
        vcx.dispatch_action(DeleteDialog);
        let dialog = open_delete_dialog_state(&workspace, vcx);
        dialog.update(vcx, |d, _| {
            let all = d.targets().to_vec();
            d.skip(&all, &Default::default());
            assert_eq!(d.title_text(), "Nothing is left to delete");
        });
        press_enter_in_the_delete_dialog(vcx);
        fast_keys::settle(vcx);
        workspace.read_with(vcx, |ws, _| {
            assert!(ws.delete_dialog.is_none());
            assert!(ws.queue.snapshot().is_empty());
        });
        assert!(free.exists() && guarded.exists());
    });
}

/// A folder goes as a whole: with a skipped file in it, it stays, at once or
/// when the delete is planned again, and the user is told before and after.
#[gpui::test]
fn the_folders_of_a_skipped_file_stay_with_it(cx: &mut TestAppContext) {
    let settings = delete_settings("permanent", "always", true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| {
        for (fails, trash) in [(false, false), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("note");
            std::fs::create_dir(&folder).unwrap();
            let kept = folder.join("note-kept");
            let (inside, beside) = (folder.join("note-goes"), dir.path().join("note-beside"));
            for file in [&kept, &inside, &beside] {
                std::fs::write(file, "mine").unwrap();
            }
            let read_only = std::os::unix::fs::PermissionsExt::from_mode(0o444);
            std::fs::set_permissions(&kept, read_only).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let search = open_search_dialog_state(&workspace, vcx);
            run_search(vcx, &search, "note*", "");
            vcx.dispatch_action(crate::search_dialog::SearchFeedToPanel);
            fast_keys::settle(vcx);
            vcx.dispatch_action(crate::file_table::SelectAll);
            if fails {
                let dialog = a_skip_that_failed(&workspace, vcx);
                if trash {
                    vcx.simulate_keystrokes("ctrl-t");
                }
                dialog.read_with(vcx, |d, _| {
                    assert_eq!(d.targets().len(), 2);
                    assert_eq!(d.warning_text(), None, "of the folder that stays");
                    assert_eq!(
                        d.kept_folders_line().as_deref(),
                        Some(
                            "The folder \u{201c}note\u{201d} stays too: a file you skipped is in it."
                        )
                    );
                });
                vcx.simulate_keystrokes("enter");
            } else {
                vcx.dispatch_action(DeleteDialog);
                open_delete_dialog_state(&workspace, vcx);
                press_enter_in_the_delete_dialog(vcx);
                let dialog = wait_for_write_protected_prompt(&workspace, vcx);
                assert_eq!(
                    dialog
                        .read_with(vcx, |d, _| d.kept_if_skipped_line())
                        .as_deref(),
                    Some(
                        "If you skip, the folder \u{201c}note\u{201d} stays too: a write-protected \
                         file is in it."
                    )
                );
                press_enter_in_the_delete_dialog(vcx);
            }
            wait_until(vcx, |_| !inside.exists() && !beside.exists());
            fast_keys::settle(vcx);
            assert!(kept.exists(), "fails {fails}, trash {trash}");
            if workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_some()) {
                panic!("the dialog is still open");
            }
            vcx.simulate_keystrokes("ctrl-w");
        }
    });
}
