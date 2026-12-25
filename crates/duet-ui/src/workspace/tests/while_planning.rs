// SPDX-License-Identifier: MIT
//! A dialog between Enter and its job being in the queue, which takes a
//! while on a slow drive.

use super::fast_keys::{give_it_time, told};
use super::*;
use crate::dialog_job::planning_gate;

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
fn two_folders(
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
                .update_in(vcx, |d, window, cx| d.set_stem_value("b", window, cx));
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
fn chosen(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Option<String> {
    vcx.run_until_parked();
    workspace.read_with(vcx, |ws, cx| {
        let copy_move = ws.copy_move_dialog.as_ref();
        let mkdir = ws.mkdir_dialog.as_ref();
        let rename = ws.rename_dialog.as_ref();
        let link = ws.link_dialog.as_ref();
        let attributes = ws.attributes_dialog.as_ref();
        None.or(copy_move.map(|d| d.read(cx).chosen(cx)))
            .or(mkdir.map(|d| d.read(cx).destination_value(cx)))
            .or(rename.map(|d| d.read(cx).stem_value(cx)))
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
        dialog.update(cx, |d, _| d.planning().as_ref().map(|p| p.said()))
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

fn jobs(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> usize {
    let (queue, _, _) = queue_state_dir_and_handle(workspace, vcx);
    queue.snapshot().len()
}

/// The folder's names, and the mode of `a.txt`.
fn on_disk(dir: &Path) -> (Vec<String>, Option<u32>) {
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

            let held = planning_gate::hold();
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
            wait_until(vcx, |_| held.waiting() == 0);
            drop(held);
            give_it_time(vcx, Duration::from_millis(50));
            assert_eq!(jobs(&workspace, vcx), had, "{which}: given up");
            let after = (on_disk(left.path()), on_disk(right.path()));
            assert_eq!(after, before, "{which}");

            // The keyboard is the panel's again.
            open(which, &workspace, vcx, left.path());
            assert_eq!(chosen(&workspace, vcx).as_ref(), Some(&asked), "{which}");
            let held = planning_gate::hold();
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
            let held = planning_gate::hold();
            press_enter(vcx);
            assert_eq!(planning(&workspace, vcx), Some(false), "{which}");
            vcx.simulate_click(gpui::point(px(3.), px(3.)), gpui::Modifiers::none());
            assert_eq!(chosen(&workspace, vcx), None, "{which}");
            wait_until(vcx, |_| held.waiting() == 0);
            drop(held);
            give_it_time(vcx, Duration::from_millis(50));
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
            let held = planning_gate::hold();
            press_enter(vcx);
            vcx.simulate_input("lost");
            vcx.executor().advance_clock(Duration::from_millis(150));
            vcx.run_until_parked();
            let over = cover(vcx);
            assert_says(&workspace, vcx, text, over);
            std::fs::remove_file(left.path().join("a.txt")).unwrap();
            drop(held);
            wait_until(vcx, |vcx| planning(&workspace, vcx).is_none());
            let said = told(&workspace, vcx);
            assert_eq!(said.len(), 1, "{which}: {said:?}");
            assert!(
                said[0].starts_with("Couldn't plan the operation"),
                "{said:?}"
            );
            assert_eq!(chosen(&workspace, vcx).as_ref(), Some(&asked), "{which}");
            vcx.simulate_input("Q");
            let now = chosen(&workspace, vcx).unwrap();
            assert_ne!(now, asked, "{which} takes keys again");
            assert_eq!(now.replacen('Q', "", 1), asked, "{which}");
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
            let held = planning_gate::hold();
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
            drop(held);
            give_it_time(vcx, Duration::from_millis(100));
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
        let held = planning_gate::hold();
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
        drop(held);
        give_it_time(vcx, Duration::from_millis(50));
        assert_eq!(jobs(&workspace, vcx), 1, "only the first job");
        assert!(files[0].exists());
    });
}
