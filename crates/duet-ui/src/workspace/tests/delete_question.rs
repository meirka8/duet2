// SPDX-License-Identifier: MIT
//! The delete question that comes late, or that is about a file which is
//! no longer the one it was asked about: no Enter meant for something else
//! deletes anything.

use super::cursor_nobody_placed::question;
use super::fast_keys::{
    asked_about, dialogs, give_it_time, told, write_protected_question_too_late,
};
use super::stale_rows::with_no_confirmation;
use super::*;

/// `sub` with a file in it, the empty folder `empty`, and `a` and `z`.
fn folder() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    std::fs::create_dir(dir.path().join("empty")).unwrap();
    for name in ["sub/in", "a", "z"] {
        std::fs::write(dir.path().join(name), name).unwrap();
    }
    dir
}

fn with_policy(
    cx: &mut TestAppContext,
    policy: &str,
    f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext),
) {
    let settings = delete_settings("permanent", policy, true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| f(workspace, vcx));
}

/// Esc before the question about write-protected files: it does not come,
/// and nothing is deleted.
#[gpui::test]
fn esc_stops_a_delete_that_would_have_to_ask(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        let (free, guarded) = select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());
        told(&workspace, vcx);
        workspace.update_in(vcx, |ws, window, cx| {
            ws.open_delete_dialog(true, window, cx);
            assert!(ws.give_up_preparing(cx));
            assert!(!ws.give_up_preparing(cx), "Esc is the panel's again");
        });
        let mut said = Vec::new();
        wait_until(vcx, |vcx| {
            said.extend(told(&workspace, vcx));
            !said.is_empty()
        });
        assert_eq!(said, ["The delete was given up; nothing was deleted."]);
        give_it_time(vcx, Duration::from_millis(50));
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        assert!(free.exists() && guarded.exists());
    });
}

/// The user went on before that question could come.
#[gpui::test]
fn the_write_protected_question_does_not_follow_the_cursor(cx: &mut TestAppContext) {
    write_protected_question_too_late(
        cx,
        |ws, _, _, cx| {
            let table = ws.table_on(PanelSide::Left, cx);
            table.update(cx, |t, cx| t.select_file_by_name("guarded.txt", cx));
        },
        |workspace, vcx, _| assert_eq!(dialogs(workspace, vcx), Vec::<&str>::new()),
    );
}

/// The same for the confirmation of a folder on a slow disk.
#[gpui::test]
fn a_late_dialog_does_not_open_over_what_the_user_does_now(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        type Act = fn(&mut Workspace, &mut Window, &mut Context<Workspace>);
        let acts: [(&str, Act); 5] = [
            ("nothing", |_, _, _| {}),
            ("cursor", |ws, _, cx| {
                let table = ws.table_on(PanelSide::Left, cx);
                table.update(cx, |t, cx| t.select_file_by_name("z", cx));
            }),
            ("marks", |ws, _, cx| {
                let state = ws.table_on(PanelSide::Left, cx).read(cx).state().clone();
                state.update(cx, |state, _| state.delegate_mut().select_all());
            }),
            ("panel", |ws, window, cx| {
                window.focus(&ws.right_panel.read(cx).active_focus_handle(cx));
            }),
            ("command line", |ws, window, cx| {
                ws.focus_command_line(false, window, cx);
            }),
        ];
        for (what, act) in acts {
            let dir = folder();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table = left_active_table(&workspace, vcx);
            table.update(vcx, |t, cx| t.select_file_by_name("sub", cx));
            told(&workspace, vcx);
            workspace.update_in(vcx, |ws, window, cx| {
                ws.open_delete_dialog(true, window, cx);
                act(ws, window, cx);
            });
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.preparing_dialog.is_none())
            });
            if what == "nothing" {
                assert_eq!(asked_about(&workspace, vcx), question("sub"));
                vcx.simulate_keystrokes("escape");
                continue;
            }
            assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new(), "{what}");
            assert_eq!(
                told(&workspace, vcx),
                [
                    "The cursor, the marks or the active panel changed before the dialog could \
                  open; nothing was done."
                ],
                "{what}"
            );
        }
    });
}

/// Where no question is needed the delete goes on: what it is for was
/// settled by the key.
#[gpui::test]
fn an_empty_folder_goes_though_the_cursor_moved_on(cx: &mut TestAppContext) {
    with_policy(cx, "non_empty_dirs", |workspace, vcx| {
        let dir = folder();
        focus_left_panel_at(&workspace, vcx, dir.path());
        let table = left_active_table(&workspace, vcx);
        table.update(vcx, |t, cx| t.select_file_by_name("empty", cx));
        workspace.update_in(vcx, |ws, window, cx| {
            ws.open_delete_dialog(false, window, cx);
            table.update(cx, |t, cx| t.select_file_by_name("z", cx));
        });
        wait_until(vcx, |_| !dir.path().join("empty").exists());
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        assert!(dir.path().join("z").exists());
    });
}

/// An Enter pressed as a late question opens was not an answer to it.
#[gpui::test]
fn a_late_question_takes_no_enter_at_first(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        let sub = dir.path().join("sub");
        focus_left_panel_at(&workspace, vcx, dir.path());
        let table = left_active_table(&workspace, vcx);
        table.update(vcx, |t, cx| t.select_file_by_name("sub", cx));
        workspace.update_in(vcx, |ws, window, cx| {
            ws.open_delete_dialog(false, window, cx);
            // The disk took its time.
            let preparing = ws.preparing_dialog.as_mut().unwrap();
            preparing.shown.since -= Duration::from_millis(200);
        });
        let dialog = open_delete_dialog_state(&workspace, vcx);
        let confirm = |vcx: &mut VisualTestContext| {
            dialog.update_in(vcx, |dialog, window, cx| {
                dialog.confirm_for_test(window, cx).is_some()
            })
        };
        assert!(!confirm(vcx), "taken at once");
        vcx.executor().advance_clock(Duration::from_millis(250));
        assert!(!confirm(vcx), "taken too soon");
        vcx.executor().advance_clock(Duration::from_millis(60));
        assert!(confirm(vcx));
        wait_until(vcx, |_| !sub.exists());
    });
}

/// Another file takes the name while the dialog is open: Enter asks again.
/// One that was only written to is still the one asked about.
#[gpui::test]
fn a_file_replaced_behind_the_dialog_is_asked_about_again(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        let (file, new) = (dir.path().join("a"), dir.path().join("new"));
        focus_left_panel_at(&workspace, vcx, dir.path());
        let table = left_active_table(&workspace, vcx);
        let ask = |vcx: &mut VisualTestContext, name: &str| {
            table.update(vcx, |t, cx| t.select_file_by_name(name, cx));
            vcx.simulate_keystrokes("f8");
            let dialog = open_delete_dialog_state(&workspace, vcx);
            wait_until(vcx, |vcx| dialog.read_with(vcx, |d, _| d.has_looked()));
            dialog
        };
        let dialog = ask(vcx, "a");
        std::fs::write(&new, "someone else's").unwrap();
        std::fs::rename(&new, &file).unwrap();
        vcx.dispatch_action(ConfirmDelete);
        let said = |vcx: &mut VisualTestContext| dialog.read_with(vcx, |d, _| d.replaced_text());
        wait_until(vcx, |vcx| said(vcx).is_some());
        assert_eq!(
            said(vcx).unwrap(),
            "\u{201c}a\u{201d} was replaced by another file while this question was open. \
             Enter now goes for the new one."
        );
        assert_eq!(dialogs(&workspace, vcx), ["delete"]);
        assert_eq!(std::fs::read(&file).unwrap(), b"someone else's");
        wait_until(vcx, |vcx| dialog.read_with(vcx, |d, _| d.has_looked()));
        vcx.dispatch_action(ConfirmDelete);
        wait_until(vcx, |_| !file.exists());

        ask(vcx, "z");
        let grown = dir.path().join("z");
        if std::fs::metadata(&grown).unwrap().created().is_ok() {
            std::fs::write(&grown, "z and more").unwrap();
        }
        vcx.dispatch_action(ConfirmDelete);
        wait_until(vcx, |_| !grown.exists());
    });
}
