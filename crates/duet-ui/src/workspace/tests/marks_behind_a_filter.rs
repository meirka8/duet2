// SPDX-License-Identifier: MIT
//! Marked files that the quick filter hides. No command ever takes the file
//! under the cursor for them, and none leaves them out without a word.

use super::exactly_what_was_chosen::{at, with_policy};
use super::fast_keys::{dialogs, give_it_time, settle, told};
use super::*;

const ALL_HIDDEN: &str = "The marked files are hidden by the filter. Press Esc to see them.";
const ONE_STAYS: &str = "1 marked file is hidden by the filter and stays as it is.";

/// `a.txt`, `b.txt`, `c.log` and `d.log`.
fn folder() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.txt", "b.txt", "c.log", "d.log"] {
        std::fs::write(dir.path().join(name), name).unwrap();
    }
    dir
}

fn notice(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> String {
    table.read_with(vcx, |t, _| {
        t.last_live_notice().unwrap_or_default().to_string()
    })
}

fn footer(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> String {
    vcx.update(|_, cx| panel_footer_text(table.read(cx), cx).to_string())
}

/// The scenario that was found: `a.txt` marked, and a filter that shows
/// `c.log` under the cursor instead.
#[gpui::test]
fn f8_with_all_marks_hidden_deletes_nothing(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        for key in ["f8", "shift-delete"] {
            let dir = folder();
            let table = at(&workspace, vcx, dir.path(), "a.txt");
            vcx.simulate_keystrokes("insert ctrl-p l o g");
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("c.log"));
            assert!(
                footer(vcx, &table).starts_with("1 selected, 1 hidden by the filter \u{2014} "),
                "{}",
                footer(vcx, &table)
            );
            vcx.simulate_keystrokes(key);
            give_it_time(vcx, Duration::from_millis(300));
            assert!(dialogs(&workspace, vcx).is_empty(), "{key}");
            assert_eq!(notice(vcx, &table), ALL_HIDDEN);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4, "{key}");
            // What the notice says to do, and then what was meant.
            vcx.simulate_keystrokes("escape");
            assert!(footer(vcx, &table).starts_with("1 of 4 files selected"));
            vcx.simulate_keystrokes("f8");
            wait_until(vcx, |_| !dir.path().join("a.txt").exists());
            settle(vcx);
            assert!(dir.path().join("c.log").exists());
        }
    });
}

#[gpui::test]
fn no_command_takes_the_cursors_file_for_hidden_marks(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        install_no_applications(vcx);
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "a.txt");
        vcx.simulate_keystrokes("insert insert ctrl-p l o g");
        assert!(footer(vcx, &table).starts_with("2 selected, 2 hidden by the filter"));
        vcx.update(|_, cx| clipboard::write_text(cx, "before".to_string()));
        let actions: [(&str, Box<dyn gpui::Action>); 11] = [
            ("copy", Box::new(CopyDialog)),
            ("move", Box::new(MoveDialog)),
            ("delete", Box::new(DeleteDialog)),
            ("delete for good", Box::new(DeletePermanentDialog)),
            ("attributes", Box::new(AttributesDialog)),
            ("clipboard", Box::new(CopyFiles)),
            ("cut", Box::new(CutFiles)),
            ("paths", Box::new(CopyPaths)),
            ("names", Box::new(CopyNames)),
            ("open", Box::new(OpenDefault)),
            ("open with", Box::new(OpenWith)),
        ];
        for (what, action) in actions {
            table.update(vcx, |t, _| t.forget_live_notice());
            vcx.update(|window, cx| window.dispatch_action(action, cx));
            vcx.run_until_parked();
            assert_eq!(notice(vcx, &table), ALL_HIDDEN, "{what}");
            assert!(dialogs(&workspace, vcx).is_empty(), "{what}");
            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.preparing_dialog.is_none() && ws.open_with.is_none(),
                    "{what}"
                );
            });
            vcx.update(|_, cx| {
                assert!(clipboard::read_files(cx).is_none(), "{what}");
                let item = cx.read_from_clipboard().and_then(|item| item.text());
                assert_eq!(item.as_deref(), Some("before"), "{what}");
            });
        }
        assert_eq!(super::exactly_what_was_chosen::jobs(&workspace, vcx), 0);
    });
}

/// One marked file is shown and one is hidden: the command is about the first,
/// says so, and "never" asks.
#[gpui::test]
fn the_marks_in_view_are_acted_on_and_the_others_named(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "c.log");
        vcx.simulate_keystrokes("insert");
        table.update(vcx, |t, cx| t.select_file_by_name("a.txt", cx));
        vcx.simulate_keystrokes("insert ctrl-p l o g");
        assert!(footer(vcx, &table).starts_with("2 selected, 1 hidden by the filter"));

        for action in [
            Box::new(CopyDialog) as Box<dyn gpui::Action>,
            Box::new(MoveDialog),
        ] {
            vcx.update(|window, cx| window.dispatch_action(action, cx));
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["copy/move"]);
            let state = workspace
                .read_with(vcx, |ws, _| ws.copy_move_dialog.clone())
                .unwrap();
            state.read_with(vcx, |d, _| {
                assert!(d.headline().contains("c.log"));
                assert_eq!(d.why(), [ONE_STAYS]);
            });
            workspace.update_in(vcx, |ws, window, cx| ws.close_copy_move_dialog(window, cx));
            vcx.run_until_parked();
        }

        told(&workspace, vcx);
        vcx.dispatch_action(CopyFiles);
        let paths = vcx.update(|_, cx| clipboard::read_files(cx)).unwrap().paths;
        assert_eq!(paths, [dir.path().join("c.log")]);
        assert_eq!(
            told(&workspace, vcx),
            [
                "Copied 1 item to the clipboard. 1 marked file is hidden by the filter and was \
              left out."
            ]
        );

        vcx.simulate_keystrokes("f8");
        let state = open_delete_dialog_state(&workspace, vcx);
        state.read_with(vcx, |d, _| {
            assert!(d.title_text().contains("c.log"));
            assert_eq!(d.why(), [ONE_STAYS]);
        });
        give_it_time(vcx, Duration::from_millis(100));
        assert!(dir.path().join("c.log").exists(), "asked first");
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |_| !dir.path().join("c.log").exists());
        settle(vcx);
        for name in ["a.txt", "b.txt", "d.log"] {
            assert!(dir.path().join(name).exists(), "{name}");
        }
        // The other mark is still there, and F8 is about nothing else.
        vcx.simulate_keystrokes("escape");
        settle(vcx);
        table.read_with(vcx, |t, cx| {
            assert_eq!(t.file_targets(cx).names(), ["a.txt"]);
        });
    });
}

/// The last mark in view is taken off: the hidden one is what is marked then,
/// not the file that the cursor moved on to.
#[gpui::test]
fn unmarking_the_one_in_view_leaves_the_hidden_one(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "c.log");
        vcx.simulate_keystrokes("insert");
        table.update(vcx, |t, cx| t.select_file_by_name("a.txt", cx));
        vcx.simulate_keystrokes("insert ctrl-p l o g");
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("c.log"));
        vcx.simulate_keystrokes("insert");
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("d.log"));
        assert!(footer(vcx, &table).starts_with("1 selected, 1 hidden by the filter"));
        vcx.simulate_keystrokes("f8");
        give_it_time(vcx, Duration::from_millis(200));
        assert_eq!(notice(vcx, &table), ALL_HIDDEN);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4);
    });
}

/// A branch view that is read again has the marks only once it comes to them.
#[gpui::test]
fn marks_a_branch_view_has_not_come_to_yet(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "a.txt");
        vcx.simulate_keystrokes("ctrl-b");
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, cx| {
                t.state().read(cx).delegate().model().order().len() == 4
            })
        });
        settle(vcx);
        table.update(vcx, |t, cx| t.select_file_by_name("b.txt", cx));
        vcx.simulate_keystrokes("insert");
        table.update(vcx, |t, cx| {
            assert_eq!(t.file_targets(cx).names(), ["b.txt"]);
            t.reread_current_dir(true, cx);
            let targets = t.file_targets(cx);
            assert!(targets.files.is_empty());
            assert!(!targets.are_the_users_choice());
            assert!(targets.why_nothing().unwrap().contains("still being read"));
        });
        settle(vcx);
        table.read_with(vcx, |t, cx| {
            let targets = t.file_targets(cx);
            assert_eq!(targets.names(), ["b.txt"]);
            assert!(targets.are_the_users_choice());
        });
    });
}

/// Where there is little room the footer still has them, before what is typed.
#[gpui::test]
fn a_narrow_footer_still_counts_the_hidden_marks(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        let dir = folder();
        std::fs::write(dir.path().join("e.log"), "").unwrap();
        let table = at(&workspace, vcx, dir.path(), "a.txt");
        vcx.simulate_keystrokes("insert ctrl-p l o g");
        for (width, whole) in [(1600., true), (1024., true), (800., false), (640., false)] {
            vcx.simulate_resize(gpui::size(px(width), px(480.)));
            settle(vcx);
            let _ = vcx.update(|window, cx| window.draw(cx));
            let drawn = DRAWN_FOOTER.with_borrow(|drawn| drawn[&table.entity_id()].to_string());
            assert!(
                drawn.starts_with("1 selected, 1 hidden"),
                "{width}: {drawn}"
            );
            // (The font of the tests is wider than any.)
            assert!(
                !whole || drawn.contains("filter: log (3 matches)"),
                "{width}: {drawn}"
            );
        }
        // Of a long text the latest letters, with the marks as they were.
        vcx.simulate_resize(gpui::size(px(1024.), px(480.)));
        for _ in 0..3 {
            vcx.simulate_keystrokes("a b c d e f g h i j k l m n o p q r s t");
        }
        settle(vcx);
        let _ = vcx.update(|window, cx| window.draw(cx));
        let drawn = DRAWN_FOOTER.with_borrow(|drawn| drawn[&table.entity_id()].to_string());
        assert!(
            drawn.starts_with("1 selected, 1 hidden \u{b7} filter: \u{2026}"),
            "{drawn}"
        );
        assert!(drawn.ends_with("t (0 matches)"), "{drawn}");
        // Only when there are any.
        vcx.simulate_keystrokes("escape");
        vcx.dispatch_action(crate::file_table::DeselectAll);
        vcx.simulate_keystrokes("ctrl-p l o g");
        settle(vcx);
        let _ = vcx.update(|window, cx| window.draw(cx));
        let drawn = DRAWN_FOOTER.with_borrow(|drawn| drawn[&table.entity_id()].to_string());
        assert!(!drawn.contains("hidden"), "{drawn}");
    });
}

/// A dialog ends the filter, and the list behind it is drawn without it.
#[gpui::test]
fn the_list_behind_a_dialog_is_not_drawn_filtered(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        vcx.update(|window, _| window.activate_window());
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "a.txt");
        vcx.simulate_keystrokes("ctrl-p l o g");
        settle(vcx);
        let drawn = || DRAWN_FOOTER.with_borrow(|drawn| drawn[&table.entity_id()].to_string());
        assert!(drawn().contains("filter: log"), "{}", drawn());
        // Drawn by nothing but what the dialog's focus causes. (Which nobody is
        // told of in a window that is not in front.)
        let handle = vcx.update(|_, cx| cx.focus_handle());
        vcx.update(|window, _| window.focus(&handle));
        vcx.run_until_parked();
        assert_eq!(
            table.read_with(vcx, |t, cx| t.quick_search_indicator_text(cx)),
            None
        );
        assert!(!drawn().contains("filter"), "{}", drawn());
    });
}
