// SPDX-License-Identifier: MIT
//! The second of two presses or clicks, or a key held down, starts no program
//! and answers no command, 0, 150 and 290 ms after the first; after 400 ms it
//! is one of its own.

use super::exactly_what_was_chosen::{at, with_policy};
use super::fast_keys::{dialogs, give_it_time};
use super::keyboard_at_start::{ask_over_it, hold_down};
use super::*;

const EARLY: [u64; 3] = [0, 150, 290];
const LATER: u64 = 400;

fn in_a_folder(
    cx: &mut TestAppContext,
    f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext, OpenerFixture, &Path),
) {
    with_configured_workspace(cx, None, |workspace, vcx, data| {
        count_no_draws();
        let opener = OpenerFixture::install(data, vcx);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        for name in ["a.txt", "b.txt"] {
            std::fs::write(path.join(name), "").unwrap();
        }
        f(workspace, vcx, opener, &path);
    });
}

/// What is on the screen now has been there for `ms`.
fn seen_for(vcx: &mut VisualTestContext, ms: u64) {
    run_until_idle(vcx);
    let _ = vcx.update(|window, cx| window.draw(cx));
    run_until_idle(vcx);
    vcx.executor().advance_clock(Duration::from_millis(ms));
}

fn started(vcx: &mut VisualTestContext, opener: &OpenerFixture) -> usize {
    give_it_time(vcx, Duration::from_millis(150));
    opener.launches()
}

/// `start` starts a file. An Enter at each of the times after that does not.
fn starts_one_each_time(
    vcx: &mut VisualTestContext,
    opener: &OpenerFixture,
    start: impl Fn(&mut VisualTestContext),
) {
    for (before, ms) in EARLY.into_iter().enumerate() {
        seen_for(vcx, 1000);
        start(vcx);
        seen_for(vcx, ms);
        vcx.simulate_keystrokes("enter");
        hold_down(vcx, "enter");
        assert_eq!(started(vcx, opener), before + 1, "after {ms} ms");
        seen_for(vcx, 1000);
        hold_down(vcx, "enter");
        assert_eq!(started(vcx, opener), before + 1, "held");
    }
    seen_for(vcx, 1000);
    start(vcx);
    seen_for(vcx, LATER);
    vcx.simulate_keystrokes("enter");
    assert_eq!(started(vcx, opener), EARLY.len() + 2, "a press of its own");
}

#[gpui::test]
fn a_double_enter_starts_a_file_once(cx: &mut TestAppContext) {
    in_a_folder(cx, |workspace, vcx, opener, dir| {
        at(&workspace, vcx, dir, "a.txt");
        starts_one_each_time(vcx, &opener, |vcx| vcx.simulate_keystrokes("enter"));
    });
}

#[gpui::test]
fn a_double_enter_in_the_menu_starts_a_file_once(cx: &mut TestAppContext) {
    in_a_folder(cx, |workspace, vcx, opener, dir| {
        at(&workspace, vcx, dir, "a.txt");
        starts_one_each_time(vcx, &opener, |vcx| {
            vcx.simulate_keystrokes("shift-f10");
            seen_for(vcx, 1000);
            vcx.simulate_keystrokes("down enter");
        });
    });
}

#[gpui::test]
fn a_double_enter_in_the_palette_starts_a_file_once(cx: &mut TestAppContext) {
    in_a_folder(cx, |workspace, vcx, opener, dir| {
        at(&workspace, vcx, dir, "a.txt");
        starts_one_each_time(vcx, &opener, |vcx| {
            run_palette_entry(&workspace, vcx, "file.open_default");
        });
    });
}

/// Enter goes into a folder: the next one starts nothing in it, but goes on
/// into another folder at once.
#[gpui::test]
fn enter_into_a_folder_starts_nothing_there(cx: &mut TestAppContext) {
    in_a_folder(cx, |workspace, vcx, opener, dir| {
        let deep = dir.join("sub").join("deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("a.txt"), "").unwrap();
        for ms in EARLY {
            let table = at(&workspace, vcx, dir, "sub");
            seen_for(vcx, 1000);
            let is_in = |vcx: &mut VisualTestContext, dir: &Path, name: &str| {
                wait_until(vcx, |vcx| {
                    table.read_with(vcx, |t, cx| {
                        t.current_dir() == dir && !t.state().read(cx).delegate().awaiting_listing()
                    })
                });
                table.update(vcx, |t, cx| t.select_file_by_name(name, cx));
            };
            vcx.simulate_keystrokes("enter");
            is_in(vcx, &dir.join("sub"), "deep");
            // At once.
            vcx.simulate_keystrokes("enter");
            is_in(vcx, &deep, "a.txt");
            seen_for(vcx, ms);
            vcx.simulate_keystrokes("enter");
            assert_eq!(started(vcx, &opener), 0, "after {ms} ms");
        }
        seen_for(vcx, LATER);
        vcx.simulate_keystrokes("enter");
        assert_eq!(started(vcx, &opener), 1);
    });
}

/// The list of programs waits, whatever brought it up.
#[gpui::test]
fn the_key_that_opens_the_list_of_programs_starts_none(cx: &mut TestAppContext) {
    in_a_folder(cx, |workspace, vcx, opener, dir| {
        at(&workspace, vcx, dir, "a.txt");
        for ms in EARLY.into_iter().chain([LATER]) {
            seen_for(vcx, 1000);
            vcx.dispatch_action(OpenWith);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.open_with.is_some())
            });
            seen_for(vcx, ms);
            hold_down(vcx, "enter");
            vcx.simulate_keystrokes("enter");
            let is_later = ms == LATER;
            assert_eq!(started(vcx, &opener), usize::from(is_later), "{ms} ms");
            workspace.read_with(vcx, |ws, _| {
                assert_eq!(ws.open_with.is_none(), is_later);
            });
            if !is_later {
                vcx.simulate_keystrokes("escape");
            }
        }
    });
}

/// The Enter that starts a command, pressed twice or held, does not answer what
/// the command asks; nor does the one that sent an answer.
#[gpui::test]
fn a_command_is_not_answered_by_its_own_enter(cx: &mut TestAppContext) {
    in_a_folder(cx, |workspace, vcx, _, dir| {
        at(&workspace, vcx, dir, "a.txt");
        let line = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
        let focus = line.read_with(vcx, |line, cx| line.focus_handle(cx));
        vcx.update(|window, _| window.focus(&focus));
        // Of the shell itself: tests start no program.
        vcx.simulate_input("printf 'All? [Y/n] '; read x; : > one; read x; : > two");
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| {
            line.read_with(vcx, |line, cx| line.answer_value(cx).is_some())
        });
        for (file, next) in [("one", "two"), ("two", "none")] {
            let mut so_far = 0;
            for ms in EARLY {
                seen_for(vcx, ms - so_far);
                so_far = ms;
                vcx.simulate_keystrokes("enter");
                hold_down(vcx, "enter");
                give_it_time(vcx, Duration::from_millis(150));
                assert!(!dir.join(file).exists(), "{file} after {ms} ms");
            }
            seen_for(vcx, 1000);
            hold_down(vcx, "enter");
            give_it_time(vcx, Duration::from_millis(150));
            assert!(!dir.join(file).exists(), "{file}: held");
            vcx.simulate_keystrokes("enter");
            wait_until(vcx, |_| dir.join(file).exists());
            assert!(!dir.join(next).exists());
        }
    });
}

/// What is typed ahead is sent at once.
#[gpui::test]
fn an_answer_typed_ahead_does_not_wait(cx: &mut TestAppContext) {
    in_a_folder(cx, |workspace, vcx, _, dir| {
        at(&workspace, vcx, dir, "a.txt");
        let line = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
        let focus = line.read_with(vcx, |line, cx| line.focus_handle(cx));
        vcx.update(|window, _| window.focus(&focus));
        vcx.simulate_input("read x; : > \"$x\"");
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| {
            line.read_with(vcx, |line, cx| line.answer_value(cx).is_some())
        });
        vcx.simulate_input("yes");
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |_| dir.join("yes").exists());
    });
}

fn click(vcx: &mut VisualTestContext, position: gpui::Point<Pixels>, click_count: usize) {
    let (modifiers, button) = (gpui::Modifiers::default(), gpui::MouseButton::Left);
    vcx.simulate_event(gpui::MouseDownEvent {
        position,
        modifiers,
        button,
        click_count,
        first_mouse: false,
    });
    vcx.simulate_event(gpui::MouseUpEvent {
        position,
        modifiers,
        button,
        click_count,
    });
}

/// A double click on the button of a question, or on an entry of a menu, is not
/// for the file that comes to light under it. A double click on a file is.
#[gpui::test]
fn a_double_click_does_not_fall_through(cx: &mut TestAppContext) {
    in_a_folder(cx, |workspace, vcx, opener, dir| {
        for i in 0..60 {
            std::fs::write(dir.join(format!("f{i:02}.txt")), "").unwrap();
        }
        at(&workspace, vcx, dir, "f00.txt");
        let right = active_table_on(&workspace, vcx, PanelSide::Right);
        navigate_panel_to(vcx, &right, dir.to_path_buf());
        seen_for(vcx, 1000);

        let _answered = ask_over_it(&workspace, vcx);
        let skip = debug_center(vcx, "conflict-skip-0".into());
        click(vcx, skip, 1);
        workspace.read_with(vcx, |ws, _| assert!(ws.conflict_dialog.is_none()));
        seen_for(vcx, 350);
        click(vcx, skip, 2);
        assert_eq!(started(vcx, &opener), 0, "a question");
        click(vcx, skip, 1);
        click(vcx, skip, 2);
        assert_eq!(started(vcx, &opener), 1, "the file itself");

        let size = vcx.update(|window, _| window.viewport_size());
        let row = gpui::point(size.width * 0.2, size.height * 0.4);
        seen_for(vcx, 1000);
        let right = gpui::MouseButton::Right;
        vcx.simulate_mouse_down(row, right, gpui::Modifiers::default());
        vcx.simulate_mouse_up(row, right, gpui::Modifiers::default());
        seen_for(vcx, 1000);
        let open = row + gpui::point(px(30.), px(16.));
        click(vcx, open, 1);
        assert_eq!(started(vcx, &opener), 2, "the menu's Open");
        seen_for(vcx, 350);
        click(vcx, open, 2);
        assert_eq!(started(vcx, &opener), 2, "a menu");
    });
}

/// Esc, Enter: the Enter may still be for the dialog.
#[gpui::test]
fn an_enter_after_a_dialog_was_left_starts_nothing(cx: &mut TestAppContext) {
    in_a_folder(cx, |workspace, vcx, opener, dir| {
        at(&workspace, vcx, dir, "a.txt");
        for key in ["f5", "f7", "shift-f8"] {
            seen_for(vcx, 1000);
            vcx.simulate_keystrokes(key);
            wait_until(vcx, |vcx| dialogs(&workspace, vcx).len() == 1);
            seen_for(vcx, 1000);
            vcx.simulate_keystrokes("escape");
            seen_for(vcx, 150);
            vcx.simulate_keystrokes("enter");
            assert_eq!(started(vcx, &opener), 0, "{key}");
        }
        seen_for(vcx, LATER);
        vcx.simulate_keystrokes("enter");
        assert_eq!(started(vcx, &opener), 1);
    });
}

/// Ctrl+V held down is one paste.
#[gpui::test]
fn a_held_paste_is_one_job(cx: &mut TestAppContext) {
    in_a_folder(cx, |workspace, vcx, _, dir| {
        let to = dir.join("to");
        std::fs::create_dir(&to).unwrap();
        at(&workspace, vcx, dir, "a.txt");
        vcx.simulate_keystrokes("ctrl-c");
        focus_left_panel_at(&workspace, vcx, &to);
        seen_for(vcx, 1000);
        vcx.simulate_keystrokes("ctrl-v");
        for _ in 0..5 {
            hold_down(vcx, "ctrl-v");
            give_it_time(vcx, Duration::from_millis(40));
        }
        wait_until(vcx, |_| to.join("a.txt").exists());
        let jobs = workspace.read_with(vcx, |ws, _| ws.queue.snapshot().len());
        assert_eq!(jobs, 1);
    });
}

/// A key that waited while a slow frame was drawn was pressed too early, also
/// if that was not the first frame. But a window that is always being drawn
/// takes one in the end.
#[gpui::test]
fn what_waited_for_a_slow_frame_came_too_early(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        std::fs::write(&file, "").unwrap();
        at(&workspace, vcx, dir.path(), "a");
        let slow_frame = |vcx: &mut VisualTestContext| {
            let before = SLOW_DRAWS.replace(Duration::from_millis(350));
            let _ = vcx.update(|window, cx| window.draw(cx));
            SLOW_DRAWS.set(before);
        };
        count_no_draws();
        vcx.dispatch_action(DeletePermanentDialog);
        let delete = open_delete_dialog_state(&workspace, vcx);
        seen_for(vcx, 1000);
        vcx.update(|_, cx| delete.update(cx, |d, cx| d.hold_enter(cx)));
        seen_for(vcx, 100);
        slow_frame(vcx);
        vcx.simulate_keystrokes("enter");
        give_it_time(vcx, Duration::from_millis(100));
        assert!(file.exists());
        assert_eq!(dialogs(&workspace, vcx), ["delete"]);
        for _ in 0..5 {
            slow_frame(vcx);
            run_until_idle(vcx);
        }
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |_| !file.exists());
    });
}
