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
        assert_eq!(said, ["Delete cancelled; nothing was deleted."]);
        give_it_time(vcx, Duration::from_millis(50));
        assert_eq!(told(&workspace, vcx), Vec::<String>::new(), "only once");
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
            assert_eq!(told(&workspace, vcx), [PANEL_CHANGED], "{what}");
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
        let hint = |vcx: &mut VisualTestContext| dialog.read_with(vcx, |d, _| d.hint());
        assert_eq!(hint(vcx), "Enter to confirm, Esc to cancel");
        let confirm = |vcx: &mut VisualTestContext| {
            dialog.update_in(vcx, |dialog, window, cx| {
                dialog.confirm_for_test(window, cx).is_some()
            })
        };
        assert!(!confirm(vcx), "taken at once");
        assert_eq!(hint(vcx), "Press Enter again to confirm, Esc to cancel");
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
            "\u{201c}a\u{201d} was replaced in the meantime. Press Enter \
             to delete the new one, Esc to keep it."
        );
        assert_eq!(dialogs(&workspace, vcx), ["delete"]);
        // The second half of a double Enter, however fast the check was.
        vcx.dispatch_action(ConfirmDelete);
        dialog.read_with(vcx, |d, _| {
            assert!(!d.is_busy());
            assert_eq!(d.hint(), "Press Enter again to confirm, Esc to cancel");
        });
        give_it_time(vcx, Duration::from_millis(50));
        assert_eq!(std::fs::read(&file).unwrap(), b"someone else's");
        wait_until(vcx, |vcx| dialog.read_with(vcx, |d, _| d.has_looked()));
        vcx.executor().advance_clock(Duration::from_millis(310));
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

/// A file replaced by a folder: what it says is about the folder.
#[gpui::test]
fn a_file_replaced_by_a_folder_is_said_to_be_one(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        focus_left_panel_at(&workspace, vcx, dir.path());
        let table = left_active_table(&workspace, vcx);
        table.update(vcx, |t, cx| t.select_file_by_name("a", cx));
        vcx.simulate_keystrokes("f8");
        let dialog = open_delete_dialog_state(&workspace, vcx);
        let looked = |vcx: &mut VisualTestContext| {
            wait_until(vcx, |vcx| dialog.read_with(vcx, |d, _| d.has_looked()));
        };
        let a = dir.path().join("a");
        let ask_again = |vcx: &mut VisualTestContext| {
            let before = dialog.read_with(vcx, |d, _| d.replaced_text());
            questions_take_keys(vcx);
            vcx.dispatch_action(ConfirmDelete);
            wait_until(vcx, |vcx| {
                dialog.read_with(vcx, |d, _| !d.is_busy() && d.replaced_text() != before)
            });
            dialog.read_with(vcx, |d, _| (d.replaced_text().unwrap(), d.warning_text()))
        };
        looked(vcx);
        std::fs::remove_file(&a).unwrap();
        std::fs::create_dir(&a).unwrap();
        std::fs::write(a.join("in"), "").unwrap();
        let (said, warning) = ask_again(vcx);
        assert_eq!(
            said,
            "\u{201c}a\u{201d} is now a folder. Deleting it removes everything in it. Press \
             Enter to delete it, Esc to keep it."
        );
        assert!(warning.unwrap().contains("\u{201c}a\u{201d} is not empty"));

        // And back: the warning goes.
        looked(vcx);
        std::fs::remove_dir_all(&a).unwrap();
        std::fs::write(&a, "").unwrap();
        let (said, warning) = ask_again(vcx);
        assert!(said.contains("was replaced"), "{said}");
        assert_eq!(warning, None);
        assert!(a.exists());
    });
}

/// "Was replaced" and Esc: the user has declined, and F8 asks again though
/// it asks about nothing else.
#[gpui::test]
fn a_declined_file_is_asked_about_again(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        focus_left_panel_at(&workspace, vcx, dir.path());
        let table = left_active_table(&workspace, vcx);
        wait_for_watch(vcx, &table, dir.path());
        std::fs::write(dir.path().join("y"), "y").unwrap();
        wait_until_live(vcx, |vcx| {
            table_names(vcx, &table).contains(&"y".to_string())
        });
        table.update(vcx, |t, cx| t.select_file_by_name("y", cx));
        std::fs::remove_file(dir.path().join("y")).unwrap();
        wait_until_live(vcx, |vcx| cursor_of(vcx, &table).as_deref() == Some("z"));

        vcx.simulate_keystrokes("f8");
        assert_eq!(asked_about(&workspace, vcx), question("z"));
        let dialog = open_delete_dialog_state(&workspace, vcx);
        wait_until(vcx, |vcx| dialog.read_with(vcx, |d, _| d.has_looked()));
        let new = dir.path().join(".new");
        std::fs::write(&new, "new").unwrap();
        std::fs::rename(&new, dir.path().join("z")).unwrap();
        vcx.dispatch_action(ConfirmDelete);
        wait_until(vcx, |vcx| {
            dialog.read_with(vcx, |d, _| d.replaced_text().is_some())
        });
        vcx.simulate_keystrokes("escape f8");
        assert_eq!(asked_about(&workspace, vcx), question("z"));
        assert!(dir.path().join("z").exists());
    });
}

/// Enter right after F8, before the question is there: it opens nothing in
/// the panel, answers nothing, and the question says so.
#[gpui::test]
fn enter_typed_ahead_of_the_question_opens_nothing(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        focus_left_panel_at(&workspace, vcx, dir.path());
        let table = left_active_table(&workspace, vcx);
        table.update(vcx, |t, cx| t.select_file_by_name("sub", cx));
        told(&workspace, vcx);
        // The answer cannot come before the test lets it.
        workspace.update_in(vcx, |ws, window, cx| {
            let shown = ShownThen::of(ws, &table, window, cx);
            ws.prepare_dialog(shown, Some("sub".into()), cx);
        });
        vcx.simulate_keystrokes("enter");
        assert_eq!(told(&workspace, vcx), Vec::<String>::new(), "not at once");
        vcx.executor().advance_clock(Duration::from_millis(310));
        vcx.simulate_keystrokes("enter");
        assert_eq!(
            told(&workspace, vcx),
            ["Still reading \u{201c}sub\u{201d}; nothing was done. Esc gives up."]
        );
        table.read_with(vcx, |t, _| {
            assert_eq!(*t.location(), dir.path().to_path_buf())
        });
        vcx.simulate_keystrokes("escape");

        workspace.update_in(vcx, |ws, window, cx| {
            ws.open_delete_dialog(false, window, cx);
            assert!(ws.enter_is_early(window, cx));
        });
        let dialog = open_delete_dialog_state(&workspace, vcx);
        dialog.update_in(vcx, |dialog, window, cx| {
            assert_eq!(dialog.hint(), "Press Enter again to confirm, Esc to cancel");
            assert!(dialog.confirm_for_test(window, cx).is_none(), "taken");
        });
        // Afterwards it is the panel's again.
        vcx.simulate_keystrokes("escape");
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| *t.location() == dir.path().join("sub"))
        });
    });
}

/// Ctrl+A and Enter at once: the attributes dialog says that the Enter was
/// not taken, as the delete question does.
#[gpui::test]
fn enter_typed_ahead_of_the_attributes_dialog_is_not_taken(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        focus_left_panel_at(&workspace, vcx, dir.path());
        let table = left_active_table(&workspace, vcx);
        table.update(vcx, |t, cx| t.select_file_by_name("a", cx));
        let open = |vcx: &mut VisualTestContext, early: bool| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.open_attributes_dialog(window, cx);
                if early {
                    assert!(ws.enter_is_early(window, cx));
                }
            });
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["attributes"]);
            let dialog = workspace.read_with(vcx, |ws, _| ws.attributes_dialog.clone().unwrap());
            dialog.read_with(vcx, |d, _| d.hint())
        };
        let enter = |vcx: &mut VisualTestContext| {
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
        };
        assert_eq!(
            open(vcx, false),
            "A field you do not edit, or leave blank, is left unchanged. Enter to confirm, Esc to cancel."
        );
        vcx.simulate_keystrokes("escape");
        assert_eq!(
            open(vcx, true),
            "A field you do not edit, or leave blank, is left unchanged. Press Enter again to confirm, Esc to cancel."
        );
        enter(vcx);
        assert_eq!(dialogs(&workspace, vcx), ["attributes"], "taken at once");
        vcx.executor().advance_clock(Duration::from_millis(310));
        enter(vcx);
        wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());
    });
}

/// The attributes dialog shows a time without its seconds: Enter does not
/// write that back, and one that was on its way as the dialog opened late
/// is not taken.
#[gpui::test]
fn attributes_nobody_edited_are_not_written(cx: &mut TestAppContext) {
    use std::time::SystemTime;
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        let file = dir.path().join("a");
        let then = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_047);
        let handle = std::fs::File::options().write(true).open(&file).unwrap();
        handle.set_modified(then).unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        let table = left_active_table(&workspace, vcx);
        table.update(vcx, |t, cx| t.select_file_by_name("a", cx));
        let open = |vcx: &mut VisualTestContext| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.open_attributes_dialog(window, cx);
                let preparing = ws.preparing_dialog.as_mut().unwrap();
                preparing.shown.since -= Duration::from_millis(250);
            });
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["attributes"]);
            workspace.read_with(vcx, |ws, _| ws.attributes_dialog.clone().unwrap())
        };
        let enter = |vcx: &mut VisualTestContext| {
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
        };
        let dialog = open(vcx);
        enter(vcx);
        assert_eq!(dialogs(&workspace, vcx), ["attributes"], "came late");
        assert!(dialog.read_with(vcx, |d, _| d.hint().contains("Press Enter again")));
        vcx.executor().advance_clock(Duration::from_millis(310));
        enter(vcx);
        wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());
        let jobs = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, _| ws.queue.snapshot().len())
        };
        assert_eq!(jobs(vcx), 0, "nothing edited");

        // Another field edited: still not the time.
        let dialog = open(vcx);
        dialog.update_in(vcx, |d, window, cx| {
            d.set_mode_octal_value("600", window, cx)
        });
        vcx.executor().advance_clock(Duration::from_millis(310));
        enter(vcx);
        wait_until(vcx, |_| {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777 == 0o600
        });
        assert_eq!(jobs(vcx), 1);
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), then);
    });
}
