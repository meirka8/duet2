// SPDX-License-Identifier: MIT
//! A second press is one the user made after seeing what the first one did:
//! no repeat of a key held down, no second half of a double press, and
//! nothing pressed for what was there before.

use super::exactly_what_was_chosen::{at, with_policy};
use super::fast_keys::{dialogs, give_it_time, settle};
use super::keyboard_at_start::{ask_over_it, hold_down};
use super::*;

fn trash_with_three(
    cx: &mut TestAppContext,
    f: impl FnOnce(&mut VisualTestContext, Entity<TrashDialogState>),
) {
    let settings = delete_settings("trash", "always", true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            seed_trashed_file(&workspace, vcx, dir.path(), name);
        }
        vcx.dispatch_action(OpenTrashDialog);
        let state = trash_dialog_state(&workspace, vcx);
        f(vcx, state);
    });
}

fn left_in_it(vcx: &mut VisualTestContext, state: &Entity<TrashDialogState>) -> usize {
    give_it_time(vcx, Duration::from_millis(300));
    state.read_with(vcx, |s, _| s.entries().len())
}

/// "Press E again" is not for the repeats of the E that brought it up, however
/// long it is held, nor for the second half of a double press.
#[gpui::test]
fn one_held_key_destroys_nothing_in_the_trash(cx: &mut TestAppContext) {
    for key in ["d", "e"] {
        trash_with_three(cx, |vcx, state| {
            vcx.simulate_keystrokes(key);
            for _ in 0..3 {
                hold_down(vcx, key);
            }
            questions_take_keys(vcx);
            for _ in 0..3 {
                hold_down(vcx, key);
            }
            assert_eq!(left_in_it(vcx, &state), 3, "{key} held");
            assert!(state.read_with(vcx, |s, _| s.confirm_armed()));
            vcx.simulate_keystrokes("up");
            for _ in 0..3 {
                vcx.simulate_keystrokes(key);
            }
            assert_eq!(left_in_it(vcx, &state), 3, "{key} twice at once");
            questions_take_keys(vcx);
            vcx.simulate_keystrokes(key);
            let left = if key == "d" { 2 } else { 0 };
            wait_until(vcx, |vcx| {
                state.read_with(vcx, |s, _| s.entries().len()) == left
            });
        });
    }
}

/// Nor does Enter bring back one entry after the other, or one the user has
/// not seen under the cursor yet.
#[gpui::test]
fn one_enter_restores_one_entry(cx: &mut TestAppContext) {
    count_no_draws();
    trash_with_three(cx, |vcx, state| {
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| {
            state.read_with(vcx, |s, _| s.entries().len()) == 2
        });
        vcx.simulate_keystrokes("enter");
        assert_eq!(left_in_it(vcx, &state), 2, "a double press");
        questions_take_keys(vcx);
        hold_down(vcx, "enter");
        assert_eq!(left_in_it(vcx, &state), 2, "held");
    });
}

/// The list stood open while another program put something else under the name of an
/// entry: that is neither deleted nor restored, and the row stays.
#[gpui::test]
fn an_entry_that_is_another_item_by_now_stays_in_the_list(cx: &mut TestAppContext) {
    for key in ["d", "enter"] {
        trash_with_three(cx, |vcx, state| {
            let entry = state.read_with(vcx, |s, _| s.entries()[s.cursor()].clone());
            let note = "[Trash Info]\nPath=/elsewhere/x\nDeletionDate=2026-01-02T03:04:05\n";
            std::fs::write(&entry.info_path, note).unwrap();
            std::fs::write(&entry.content_path, "another").unwrap();
            questions_take_keys(vcx);
            vcx.simulate_keystrokes(key);
            if key == "d" {
                questions_take_keys(vcx);
                vcx.simulate_keystrokes(key);
            }
            wait_until(vcx, |vcx| !state.read_with(vcx, |s, _| s.busy()));
            assert_eq!(left_in_it(vcx, &state), 3, "{key}");
            assert_eq!(std::fs::read(&entry.content_path).unwrap(), b"another");
            assert_eq!(std::fs::read_to_string(&entry.info_path).unwrap(), note);
            assert!(!entry.original_path.exists(), "{key}");
        });
    }
}

/// The Enter that opens the report of a failed permanent delete does not run
/// it again.
#[gpui::test]
fn the_enter_that_opens_a_report_runs_nothing_again(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    for (key, held) in [("enter", true), ("enter", false), ("r", false)] {
        with_policy(cx, "always", |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let locked = dir.path().join("locked");
            let file = locked.join("x");
            std::fs::create_dir(&locked).unwrap();
            std::fs::write(&file, "").unwrap();
            let mode = |mode| {
                let mode = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(&locked, mode).unwrap();
            };
            mode(0o555);
            at(&workspace, vcx, dir.path(), "locked");
            vcx.dispatch_action(DeletePermanentDialog);
            let _ = open_delete_dialog_state(&workspace, vcx);
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("enter");
            wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());
            let queue = workspace.read_with(vcx, |ws, _| ws.queue.clone());
            let is_over = |job: &duet_ops::Job| matches!(job.state, JobState::Terminal { .. });
            wait_until(vcx, |_| queue.snapshot().iter().all(is_over));
            mode(0o755);
            let jobs = queue.snapshot().len();

            focus_left_panel(&workspace, vcx);
            vcx.dispatch_action(OpenOperationManager);
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("enter");
            let report = |vcx: &mut VisualTestContext| {
                workspace.read_with(vcx, |ws, _| ws.job_report_dialog.is_some())
            };
            assert!(report(vcx));
            if held {
                hold_down(vcx, key);
                questions_take_keys(vcx);
                hold_down(vcx, key);
            } else {
                vcx.simulate_keystrokes(key);
            }
            give_it_time(vcx, Duration::from_millis(200));
            assert_eq!(queue.snapshot().len(), jobs, "{key}, held: {held}");
            assert!(file.exists() && report(vcx));

            questions_take_keys(vcx);
            vcx.simulate_keystrokes(key);
            wait_until(vcx, |_| !file.exists());
        });
    }
}

/// The time to see a question begins once it is on the screen, however long
/// that takes.
#[gpui::test]
fn a_slow_frame_is_no_time_to_read(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        std::fs::write(&file, "").unwrap();
        at(&workspace, vcx, dir.path(), "a");
        // The key was pressed while the frame was drawn.
        let slow_frame_then_enter = |vcx: &mut VisualTestContext| {
            let before = SLOW_DRAWS.replace(Duration::from_millis(350));
            let _ = vcx.update(|window, cx| window.draw(cx));
            SLOW_DRAWS.set(before);
            vcx.simulate_keystrokes("enter");
            give_it_time(vcx, Duration::from_millis(100));
        };

        vcx.dispatch_action(DeletePermanentDialog);
        let delete = open_delete_dialog_state(&workspace, vcx);
        settle(vcx);
        vcx.update(|_, cx| delete.update(cx, |d, cx| d.hold_enter(cx)));
        slow_frame_then_enter(vcx);
        assert_eq!(dialogs(&workspace, vcx), ["delete"]);
        assert!(file.exists());
        vcx.simulate_keystrokes("escape");

        questions_take_keys(vcx);
        vcx.simulate_keystrokes("ctrl-a");
        wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["attributes"]);
        let attributes = workspace.read_with(vcx, |ws, _| ws.attributes_dialog.clone().unwrap());
        vcx.update(|_, cx| attributes.update(cx, |d, cx| d.hold_enter(cx)));
        slow_frame_then_enter(vcx);
        assert_eq!(dialogs(&workspace, vcx), ["attributes"]);
        assert!(attributes.read_with(vcx, |d, _| d.hint().contains("Press Enter again")));
    });
}

/// A question over the attributes, and over the delete dialog: Enter, and the
/// key that turns "to the trash" into "permanently", wait again.
#[gpui::test]
fn after_a_question_neither_enter_nor_the_mode_key_is_taken(cx: &mut TestAppContext) {
    let settings = delete_settings("trash", "always", true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "").unwrap();
        at(&workspace, vcx, dir.path(), "a");
        vcx.simulate_keystrokes("ctrl-a");
        wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["attributes"]);
        questions_take_keys(vcx);
        let _answered = ask_over_it(&workspace, vcx);
        vcx.simulate_keystrokes("alt-n enter");
        run_until_idle(vcx);
        assert_eq!(dialogs(&workspace, vcx), ["attributes"]);
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());

        vcx.dispatch_action(DeleteDialog);
        let delete = open_delete_dialog_state(&workspace, vcx);
        questions_take_keys(vcx);
        let permanent = |vcx: &mut VisualTestContext| {
            run_until_idle(vcx);
            delete.read_with(vcx, |d, _| d.permanent())
        };
        let _answered = ask_over_it(&workspace, vcx);
        let hint = |vcx: &mut VisualTestContext| delete.read_with(vcx, |d, _| d.hint());
        vcx.simulate_keystrokes("alt-n ctrl-t");
        assert!(!permanent(vcx));
        let too_early = "Too early: the delete mode didn't change. Press Ctrl+T again.";
        assert_eq!(hint(vcx), too_early);
        questions_take_keys(vcx);
        hold_down(vcx, "ctrl-t");
        assert!(!permanent(vcx));
        assert_eq!(hint(vcx), too_early);
        vcx.simulate_keystrokes("ctrl-t");
        assert!(permanent(vcx));
        // It did change: the repeats of the same press say nothing else.
        hold_down(vcx, "ctrl-t");
        assert!(permanent(vcx));
        assert_eq!(hint(vcx), "Enter to confirm, Esc to cancel");
    });
}

/// A job's question with nothing below it: a key too many does not run what is
/// in the command line. What the user types on there is not lost, as the rest of
/// a command is another command.
#[gpui::test]
fn after_a_question_no_enter_runs_the_command_line(cx: &mut TestAppContext) {
    for answer in ["alt-n", "escape", "alt-r q enter"] {
        with_policy(cx, "always", |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let made = dir.path().join("made");
            focus_left_panel_at(&workspace, vcx, dir.path());
            let line = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
            let focus = line.read_with(vcx, |line, cx| line.focus_handle(cx));
            vcx.update(|window, _| window.focus(&focus));
            // Of the shell itself: tests start no program.
            let typed = ": > made";
            vcx.simulate_input(": > ma");
            let _answered = ask_over_it(&workspace, vcx);
            vcx.simulate_keystrokes(answer);
            vcx.simulate_keystrokes("enter d enter e");
            hold_down(vcx, "enter");
            questions_take_keys(vcx);
            hold_down(vcx, "enter");
            give_it_time(vcx, Duration::from_millis(300));
            assert!(!made.exists(), "{answer}");
            assert_eq!(line.read_with(vcx, |line, cx| line.value(cx)), typed);
            vcx.update(|window, _| window.focus(&focus));
            vcx.simulate_keystrokes("enter");
            wait_until(vcx, |_| made.exists());
        });
    }
}

/// In a panel nothing is taken in that time.
#[gpui::test]
fn after_a_question_no_key_is_for_the_panel(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "").unwrap();
        at(&workspace, vcx, dir.path(), "a");
        let _answered = ask_over_it(&workspace, vcx);
        vcx.simulate_keystrokes("alt-n f7");
        run_until_idle(vcx);
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("f7");
        wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["mkdir"]);
    });
}

/// The same for the Enter that a dialog took: it does not go into the folder
/// under the cursor.
#[gpui::test]
fn a_double_enter_in_a_dialog_is_not_for_the_panel(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let table = at(&workspace, vcx, dir.path(), "sub");
        let here = |vcx: &mut VisualTestContext| {
            give_it_time(vcx, Duration::from_millis(100));
            table.read_with(vcx, |t, _| t.current_dir().to_path_buf()) == dir.path()
        };
        vcx.simulate_keystrokes("shift-f6");
        let _ = open_rename_dialog_state(&workspace, vcx);
        questions_take_keys(vcx);
        // Nothing was changed: it only closes.
        vcx.simulate_keystrokes("enter");
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        vcx.simulate_keystrokes("enter");
        assert!(here(vcx), "a double press");
        hold_down(vcx, "enter");
        questions_take_keys(vcx);
        hold_down(vcx, "enter");
        assert!(here(vcx), "held");
        vcx.simulate_keystrokes("enter");
        assert!(!here(vcx), "a press of its own");
    });
}

/// A dialog that a question lay over: a key that is held down is not for its
/// field either, also when the time to see it is over.
#[gpui::test]
fn a_held_key_types_nothing_after_a_question(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        vcx.simulate_keystrokes("f7");
        let state = open_mkdir_dialog_state(&workspace, vcx);
        questions_take_keys(vcx);
        let typed = |vcx: &mut VisualTestContext| {
            run_until_idle(vcx);
            state.read_with(vcx, |state, cx| state.destination_value(cx).to_string())
        };
        let before = typed(vcx);
        let _answered = ask_over_it(&workspace, vcx);
        // The key of the answer stays down.
        vcx.simulate_keystrokes("alt-n");
        hold_down(vcx, "n");
        questions_take_keys(vcx);
        hold_down(vcx, "n");
        assert_eq!(typed(vcx), before);

        // What is typed on is for the field at once, unlike Enter and Esc.
        let _answered = ask_over_it(&workspace, vcx);
        vcx.simulate_keystrokes("alt-n e enter escape f");
        assert_eq!(dialogs(&workspace, vcx), ["mkdir"]);
        assert_eq!(typed(vcx), format!("{before}ef"));
    });
}

/// The Enter that chose a command in the palette is not the answer to the
/// dialog the command opens.
#[gpui::test]
fn the_enter_of_the_palette_is_not_for_the_dialog(cx: &mut TestAppContext) {
    for held in [false, true] {
        with_policy(cx, "always", |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a"), "").unwrap();
            at(&workspace, vcx, dir.path(), "a");
            run_palette_entry(&workspace, vcx, "ops.rename_in_place");
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["rename"]);
            if held {
                hold_down(vcx, "enter");
                questions_take_keys(vcx);
                hold_down(vcx, "enter");
            } else {
                vcx.simulate_keystrokes("enter");
            }
            give_it_time(vcx, Duration::from_millis(100));
            assert_eq!(dialogs(&workspace, vcx), ["rename"], "held: {held}");
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("enter");
            wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());
        });
    }
}

/// Delete held down in the hotlist takes one entry off it.
#[gpui::test]
fn delete_held_in_the_hotlist_removes_one_entry(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
        for dir in &dirs {
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.simulate_keystrokes("ctrl-shift-d");
        }
        let entries = |vcx: &mut VisualTestContext| {
            run_until_idle(vcx);
            workspace.read_with(vcx, |ws, _| ws.hotlist_entries.len())
        };
        assert_eq!(entries(vcx), 3);
        vcx.simulate_keystrokes("ctrl-d");
        questions_take_keys(vcx);
        // The first row need not be selected yet.
        vcx.simulate_keystrokes("down delete");
        for _ in 0..3 {
            hold_down(vcx, "delete");
        }
        assert_eq!(entries(vcx), 2);
        vcx.simulate_keystrokes("delete");
        assert_eq!(entries(vcx), 2, "a double press");
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("delete");
        assert_eq!(entries(vcx), 1);
    });
}
