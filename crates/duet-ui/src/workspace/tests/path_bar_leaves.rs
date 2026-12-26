// SPDX-License-Identifier: MIT
//! When the path bar goes, and what Ctrl+L does to one that is open.

use super::*;

const NOWHERE: &str = "/no/such/folder";

/// The left panel at a folder with `sub`, its bar open after a path that
/// leads nowhere.
fn after_a_failed_path(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> (tempfile::TempDir, Entity<crate::path_bar::PathBarState>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    focus_left_panel_at(workspace, vcx, dir.path());
    let bar = open_path_bar_state(workspace, vcx);
    bar.update_in(vcx, |bar, window, cx| {
        bar.set_value_for_test(NOWHERE, window, cx);
    });
    vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
    wait_until(vcx, |vcx| {
        bar.read_with(vcx, |bar, _| bar.error().is_some())
    });
    draw(vcx);
    assert!(is_open(workspace, vcx), "it stays, to be corrected");
    assert_eq!(bar.read_with(vcx, |bar, cx| bar.value(cx)), NOWHERE);
    assert!(vcx.update(|window, cx| bar.read(cx).is_focused(window, cx)));
    (dir, bar)
}

fn draw(vcx: &mut VisualTestContext) {
    for _ in 0..2 {
        let _ = vcx.update(|window, cx| window.draw(cx));
        vcx.run_until_parked();
    }
}

fn is_open(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
    workspace.read_with(vcx, |ws, _| ws.path_bar.is_some())
}

fn panel_focus(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, left: bool) {
    workspace.update_in(vcx, |ws, window, cx| {
        let panel = if left {
            &ws.left_panel
        } else {
            &ws.right_panel
        };
        window.focus(&panel.read(cx).active_focus_handle(cx));
    });
    draw(vcx);
}

/// Clicking either panel closes the bar, and the click keeps the focus.
#[gpui::test]
fn the_path_bar_closes_when_a_panel_takes_the_focus(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for left in [true, false] {
            let (_dir, _bar) = after_a_failed_path(&workspace, vcx);
            panel_focus(&workspace, vcx, left);
            assert!(!is_open(&workspace, vcx), "left: {left}");
            workspace.update_in(vcx, |ws, window, cx| {
                let panel = if left {
                    &ws.left_panel
                } else {
                    &ws.right_panel
                };
                let focus = panel.read(cx).active_focus_handle(cx);
                assert!(focus.is_focused(window), "left: {left}");
            });
        }
    });
}

/// Esc closes it too.
#[gpui::test]
fn escape_closes_the_path_bar_after_a_failure(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (dir, _bar) = after_a_failed_path(&workspace, vcx);
        vcx.dispatch_action(duet_widgets::input::Escape);
        draw(vcx);
        assert!(!is_open(&workspace, vcx));
        let table = left_active_table(&workspace, vcx);
        assert_eq!(
            table.read_with(vcx, |t, _| t.current_dir().to_path_buf()),
            dir.path()
        );
    });
}

/// The panel goes elsewhere while the bar has the focus (the drive menu, a
/// favourite): the bar closes and the panel has the keyboard.
#[gpui::test]
fn the_path_bar_closes_when_its_panel_navigates(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (dir, _bar) = after_a_failed_path(&workspace, vcx);
        let table = left_active_table(&workspace, vcx);
        let sub = dir.path().join("sub");
        workspace.update_in(vcx, |ws, window, cx| {
            ws.navigate_panel_to_path(PanelSide::Left, sub.clone(), window, cx);
        });
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.current_dir() == sub)
        });
        draw(vcx);
        assert!(!is_open(&workspace, vcx));
        workspace.update_in(vcx, |ws, window, cx| {
            let focus = ws.left_panel.read(cx).active_focus_handle(cx);
            assert!(focus.is_focused(window));
        });
        // And opens at the new place.
        let bar = open_path_bar_state(&workspace, vcx);
        let value = bar.read_with(vcx, |bar, cx| bar.value(cx));
        assert_eq!(Path::new(&value), sub);
    });
}

/// Ctrl+L on an open bar: focused, its text kept and selected, so that
/// typing replaces it.
#[gpui::test]
fn ctrl_l_on_an_open_path_bar_focuses_it_and_selects_its_text(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, bar) = after_a_failed_path(&workspace, vcx);
        for after_the_drive_menu in [false, true] {
            if after_the_drive_menu {
                // It does not close the bar, and only its own keys act in it.
                workspace.update_in(vcx, |ws, window, cx| {
                    ws.toggle_drive_menu(PanelSide::Left, window, cx);
                });
                draw(vcx);
                vcx.simulate_keystrokes("ctrl-l");
                draw(vcx);
                assert!(!vcx.update(|window, cx| bar.read(cx).is_focused(window, cx)));
                vcx.simulate_keystrokes("escape");
                draw(vcx);
            }
            let before = bar.read_with(vcx, |bar, cx| bar.value(cx));
            vcx.simulate_keystrokes("ctrl-l");
            draw(vcx);
            let now = workspace.read_with(vcx, |ws, _| ws.path_bar.clone());
            assert_eq!(now.as_ref(), Some(&bar), "the same bar");
            assert!(vcx.update(|window, cx| bar.read(cx).is_focused(window, cx)));
            assert_eq!(bar.read_with(vcx, |bar, cx| bar.value(cx)), before);
            vcx.simulate_input("x");
            assert_eq!(bar.read_with(vcx, |bar, cx| bar.value(cx)), "x");
            bar.update_in(vcx, |bar, window, cx| {
                bar.set_value_for_test(NOWHERE, window, cx);
            });
        }
    });
}

/// Another window in front is not another place in this one: the text is
/// there when the user comes back with what to paste.
#[gpui::test]
fn the_path_bar_stays_while_another_window_is_in_front(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, bar) = after_a_failed_path(&workspace, vcx);
        vcx.deactivate_window();
        draw(vcx);
        assert!(is_open(&workspace, vcx));
        vcx.update(|window, _| window.activate_window());
        draw(vcx);
        assert!(is_open(&workspace, vcx));
        assert!(vcx.update(|window, cx| bar.read(cx).is_focused(window, cx)));
    });
}

/// The panel is clicked while the path is still being looked at: the bar
/// goes, and that it led nowhere is said all the same.
#[gpui::test]
fn a_path_that_fails_after_its_bar_closed_is_told(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        let bar = open_path_bar_state(&workspace, vcx);
        workspace.update_in(vcx, |ws, window, cx| {
            window.clear_notifications(cx);
            bar.update(cx, |bar, cx| {
                bar.set_value_for_test(NOWHERE, window, cx);
                bar.confirm(window, cx);
            });
            // At once: before the answer can come.
            window.focus(&ws.left_panel.read(cx).active_focus_handle(cx));
            ws.path_bar = None;
        });
        drop(bar);
        wait_until(vcx, |vcx| {
            draw(vcx);
            vcx.update(|window, cx| !window.notifications(cx).is_empty())
        });
    });
}
