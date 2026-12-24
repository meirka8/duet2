// SPDX-License-Identifier: MIT
//! Keys pressed faster than the panel follows: what the cursor is on after
//! a navigation, and what a file key does while a dialog, a listing or an
//! archive is on its way.

use crate::file_table::listing_gate;

use super::archives::{archives, press_on, wait_all_closed, wait_at, where_is, zip};
use super::stale_rows::{
    box_beside_same_names, left_in, on_parent_row, same_names_everywhere, with_no_confirmation,
};
use super::*;

fn feed(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, root: &Path) {
    let (panel, root) = (
        workspace.read_with(vcx, |ws, _| ws.left_panel.clone()),
        root.to_path_buf(),
    );
    panel.update_in(vcx, |panel, window, cx| {
        panel.feed_listing(root, "found".into(), Vec::new(), window, cx);
    });
}

fn dialogs(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Vec<&'static str> {
    workspace.read_with(vcx, |ws, _| {
        let open = [
            ("copy/move", ws.copy_move_dialog.is_some()),
            ("delete", ws.delete_dialog.is_some()),
            ("mkdir", ws.mkdir_dialog.is_some()),
            ("mask", ws.mask_dialog.is_some()),
            ("rename", ws.rename_dialog.is_some()),
            ("link", ws.link_dialog.is_some()),
            ("attributes", ws.attributes_dialog.is_some()),
            ("trash", ws.trash_dialog.is_some()),
            ("search", ws.search_dialog.is_some()),
            ("viewer", ws.viewer.is_some()),
        ];
        open.iter().filter(|(_, is)| *is).map(|(n, _)| *n).collect()
    })
}

/// Lets what runs on other threads end.
fn give_it_time(vcx: &mut VisualTestContext, time: Duration) {
    let until = std::time::Instant::now() + time;
    while std::time::Instant::now() < until {
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Search results shown in a tab that was in an archive: the archive is
/// closed, or its drive could not be unmounted.
#[gpui::test]
fn search_results_let_go_of_the_archive(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, file) = box_beside_same_names();
        let table = left_in(&workspace, vcx, &file);
        feed(&workspace, vcx, &dir);
        table.read_with(vcx, |t, _| {
            assert!(t.mount().is_none());
            assert!(t.archive_files().next().is_none());
        });
        wait_all_closed(&workspace, vcx);
    });
}

/// Search results shown while an archive is being opened stay.
#[gpui::test]
fn an_archive_opened_late_does_not_replace_search_results(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, _file) = box_beside_same_names();
        focus_left_panel_at(&workspace, vcx, &dir);
        let table = left_active_table(&workspace, vcx);
        let slow = SlowLocalFs {
            inner: LocalFs,
            delay: Duration::from_millis(100),
        };
        archives(&workspace, vcx)
            .table()
            .register_root(duet_types::MountId::local(), Arc::new(slow));
        press_on(vcx, &table, "box.zip", "enter");
        table.read_with(vcx, |t, _| assert!(t.is_opening()));
        feed(&workspace, vcx, &dir);
        table.read_with(vcx, |t, _| assert!(!t.is_opening()));
        give_it_time(vcx, Duration::from_millis(900));
        table.read_with(vcx, |t, _| {
            assert!(t.fed_listing().is_some());
            assert_eq!(*t.location(), dir);
        });
    });
}

/// A quick filter typed while the folder is read again still filters the
/// new rows, and what the footer says of it is true.
#[gpui::test]
fn a_quick_filter_typed_during_a_reread_stays(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, sub, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        let footer = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, cx| t.quick_search_indicator_text(cx))
        };
        let reread = |vcx: &mut VisualTestContext, name: &str, keys: &str| {
            let held = listing_gate::hold(&sub);
            std::fs::write(sub.join(name), "").unwrap();
            vcx.simulate_keystrokes("f2");
            vcx.simulate_keystrokes(keys);
            drop(held);
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| {
                    let model = t.state().read(cx).delegate().model();
                    let entries = model.entries();
                    let mut ids = model
                        .full_order()
                        .iter()
                        .map(|&ix| duet_types::EntryId::new(ix));
                    ids.any(|id| entries.name(id) == name)
                })
            });
        };
        reread(vcx, "last.txt", "ctrl-p l a s t");
        assert_eq!(table_names(vcx, &table), ["last.txt", "z-last.txt"]);
        let said = footer(vcx).unwrap();
        assert!(said.starts_with("filter: last (2 matches)"), "{said}");
        vcx.simulate_keystrokes("escape");
        assert_eq!(table_names(vcx, &table).len(), 3);

        // On `..`, with nothing typed yet: no file gets the cursor.
        table.update(vcx, |t, cx| {
            t.with_selection(cx, |d| {
                d.move_cursor_to(0);
            });
        });
        reread(vcx, "new.txt", "ctrl-p");
        assert!(on_parent_row(vcx, &table));
        vcx.simulate_keystrokes("escape");
        assert!(on_parent_row(vcx, &table));

        // A quick search keeps its match, by name.
        reread(vcx, "aa.txt", "z");
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("z-last.txt"));
        assert_eq!(footer(vcx).as_deref(), Some("find: z (1/1)"));
    });
}

fn branch_view_at(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    root: &Path,
) -> Entity<FileTable> {
    let table = left_in(workspace, vcx, root);
    vcx.simulate_keystrokes("ctrl-b");
    walked(vcx, &table);
    table
}

fn walked(vcx: &mut VisualTestContext, table: &Entity<FileTable>) {
    wait_until(vcx, |vcx| {
        table.read_with(vcx, |t, _| t.is_branch_view() && t.branch_done())
    });
}

/// F2 in a branch view ends a quick filter that hides everything, and the
/// cursor is on the file it was on -- as in a plain folder.
#[gpui::test]
fn a_filter_that_hides_all_does_not_lose_the_cursor(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("s")).unwrap();
        for name in ["a.txt", "b.txt", "s/a.txt", "s/b.txt"] {
            std::fs::write(root.path().join(name), "").unwrap();
        }
        for (branch, on) in [(false, "b.txt"), (true, "s/b.txt")] {
            let table = if branch {
                branch_view_at(&workspace, vcx, root.path())
            } else {
                // Only files: a filter leaves folders visible.
                left_in(&workspace, vcx, &root.path().join("s"))
            };
            table.update(vcx, |t, cx| t.select_file_by_name(on, cx));
            vcx.simulate_keystrokes("ctrl-p q q");
            assert_eq!(table_names(vcx, &table), Vec::<String>::new());
            vcx.simulate_keystrokes("f2");
            if branch {
                walked(vcx, &table);
            } else {
                wait_until(vcx, |vcx| {
                    table.read_with(vcx, |t, _| t.no_reread_in_flight())
                });
            }
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some(on));
        }
    });
}

/// The first file to appear in an empty branch view does not get the
/// cursor.
#[gpui::test]
fn a_file_appearing_in_an_empty_branch_view_does_not_get_the_cursor(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("s")).unwrap();
        let table = branch_view_at(&workspace, vcx, root.path());
        assert_eq!(table_names(vcx, &table), Vec::<String>::new());
        std::fs::write(root.path().join("s/fresh"), "").unwrap();
        vcx.simulate_keystrokes("f2");
        wait_until(vcx, |vcx| table_names(vcx, &table) == ["s/fresh"]);
        assert!(on_parent_row(vcx, &table));
        vcx.simulate_keystrokes("insert");
        assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
    });
}

/// Up by more than one level: onto the entry on the way back, on disk and
/// out of an archive.
#[gpui::test]
fn a_breadcrumb_lands_on_the_way_back(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, file) = box_beside_same_names();
        let deep = dir.join("mid/deep");
        std::fs::create_dir_all(&deep).unwrap();
        let in_box = file.join("in");
        for (from, to, on) in [
            (deep.clone(), dir.clone(), "mid"),
            (in_box, dir.clone(), "box.zip"),
        ] {
            let table = left_in(&workspace, vcx, &from);
            workspace.update_in(vcx, |ws, window, cx| {
                ws.navigate_panel_to_path(PanelSide::Left, to.clone(), window, cx);
            });
            wait_at(vcx, &table, &to);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some(on));
        }
        // Not up: the first entry, as ever.
        let table = left_in(&workspace, vcx, &deep);
        std::fs::create_dir(dir.join("beside")).unwrap();
        std::fs::write(dir.join("beside/one"), "").unwrap();
        workspace.update_in(vcx, |ws, window, cx| {
            ws.navigate_panel_to_path(PanelSide::Left, dir.join("beside"), window, cx);
        });
        wait_at(vcx, &table, &dir.join("beside"));
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("one"));
    });
}

/// The history puts the cursor back on what it was on there; when that is
/// gone, on the entry on the way to where the tab was, else on `..`.
#[gpui::test]
fn the_history_restores_the_cursor(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, file) = box_beside_same_names();
        let table = left_in(&workspace, vcx, &dir);
        let point_at = |vcx: &mut VisualTestContext, name: &str| {
            table.update(vcx, |t, cx| t.select_file_by_name(name, cx));
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some(name));
        };
        // Elsewhere, not below: only the memory can say.
        let elsewhere = tempfile::tempdir().unwrap();
        let other = elsewhere.path().canonicalize().unwrap();
        std::fs::write(other.join("1"), "").unwrap();
        std::fs::write(other.join("2"), "").unwrap();
        for place in [dir.clone(), file.clone(), file.join("in")] {
            left_in(&workspace, vcx, &place);
            let there = if place == file.join("in") {
                "only-in.txt"
            } else {
                "a.txt"
            };
            point_at(vcx, there);
            left_in(&workspace, vcx, &other);
            point_at(vcx, "2");
            vcx.simulate_keystrokes("alt-left");
            wait_at(vcx, &table, &place);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some(there), "{place:?}");
            vcx.simulate_keystrokes("alt-right");
            wait_at(vcx, &table, &other);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("2"));
        }

        // What it was on is gone: `..`.
        left_in(&workspace, vcx, &dir);
        point_at(vcx, "z-last.txt");
        left_in(&workspace, vcx, &other);
        std::fs::remove_file(dir.join("z-last.txt")).unwrap();
        vcx.simulate_keystrokes("alt-left");
        wait_at(vcx, &table, &dir);
        assert!(on_parent_row(vcx, &table));

        // Gone, but the tab comes from below: the way back.
        let below = dir.join("mid/deep");
        std::fs::create_dir_all(&below).unwrap();
        std::fs::write(dir.join("gone.txt"), "").unwrap();
        left_in(&workspace, vcx, &other);
        left_in(&workspace, vcx, &dir);
        point_at(vcx, "gone.txt");
        left_in(&workspace, vcx, &below);
        std::fs::remove_file(dir.join("gone.txt")).unwrap();
        vcx.simulate_keystrokes("alt-left");
        wait_at(vcx, &table, &dir);
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("mid"));
    });
}

/// Two steps back at once, over a folder that was never listed: it is still
/// known what the cursor was on there.
#[gpui::test]
fn the_history_remembers_the_cursor_of_a_folder_passed_through(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, other) = same_names_everywhere();
        let table = left_in(&workspace, vcx, root.path());
        left_in(&workspace, vcx, &sub);
        table.update(vcx, |t, cx| t.select_file_by_name("z-last.txt", cx));
        left_in(&workspace, vcx, &other);
        let held = listing_gate::hold(&sub);
        vcx.simulate_keystrokes("alt-left alt-left");
        drop(held);
        wait_at(vcx, &table, root.path());
        vcx.simulate_keystrokes("alt-right");
        wait_at(vcx, &table, &sub);
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("z-last.txt"));
    });
}

const FILE_DIALOG_KEYS: &str =
    "f8 f5 f6 shift-f6 f7 shift-f8 ctrl-a f3 ctrl-shift-s ctrl-shift-h alt-f7 add";

/// Dialogs do not stack, whichever came first and however fast the keys.
#[gpui::test]
fn a_second_file_key_does_nothing_while_a_dialog_is_open(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, _, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, root.path());
        let table = left_active_table(&workspace, vcx);
        for (key, dialog) in [
            // A folder that is not empty: looked at first.
            ("f8", "delete"),
            ("f5", "copy/move"),
            ("shift-f6", "rename"),
            ("f7", "mkdir"),
            ("ctrl-a", "attributes"),
        ] {
            table.update(vcx, |t, cx| t.select_file_by_name("sub", cx));
            vcx.simulate_keystrokes(&format!("{key} {FILE_DIALOG_KEYS}"));
            give_it_time(vcx, Duration::from_millis(60));
            wait_until(vcx, |vcx| !dialogs(&workspace, vcx).is_empty());
            vcx.simulate_keystrokes(FILE_DIALOG_KEYS);
            give_it_time(vcx, Duration::from_millis(60));
            assert_eq!(dialogs(&workspace, vcx), [dialog], "{key}");
            vcx.simulate_keystrokes("escape");
            assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new(), "{key}");
        }
    });
}

/// The panel moved on while the dialog's facts were being read: it does not
/// open over the other folder, and the next key works there.
#[gpui::test]
fn a_dialog_prepared_for_another_listing_does_not_open(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, sub, other) = same_names_everywhere();
        let table = left_active_table(&workspace, vcx);
        for key in ["f8", "ctrl-a"] {
            focus_left_panel_at(&workspace, vcx, root.path());
            table.update(vcx, |t, cx| t.select_file_by_name("sub", cx));
            // At once: before what was read can come back.
            workspace.update_in(vcx, |ws, window, cx| {
                match key {
                    "f8" => ws.open_delete_dialog(false, window, cx),
                    _ => ws.open_attributes_dialog(window, cx),
                }
                assert!(ws.preparing_dialog.is_some());
                ws.navigate_panel_to_path(PanelSide::Left, other.clone(), window, cx);
            });
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.preparing_dialog.is_none())
            });
            give_it_time(vcx, Duration::from_millis(30));
            assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new(), "{key}");
            assert!(sub.exists());
            wait_at(vcx, &table, &other);
            vcx.simulate_keystrokes("f7");
            assert_eq!(dialogs(&workspace, vcx), ["mkdir"]);
            vcx.simulate_keystrokes("escape");
        }
    });
}

/// The breadcrumb, then F8 at once: nothing, or a dialog about the folder
/// shown, for the entry the tab came from.
#[gpui::test]
fn a_file_key_right_after_a_breadcrumb_is_about_the_folder_shown(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        let held = listing_gate::hold(root.path());
        workspace.update_in(vcx, |ws, window, cx| {
            ws.navigate_panel_to_path(PanelSide::Left, root.path().to_path_buf(), window, cx);
        });
        vcx.simulate_keystrokes("f8 f5 shift-f6");
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        drop(held);
        wait_at(vcx, &table, root.path());
        give_it_time(vcx, Duration::from_millis(30));
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("sub"));
        vcx.simulate_keystrokes("f8");
        wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["delete"]);
    });
}

/// Keys that need an entry say why nothing happens while there is none, and
/// a key held down says it once.
#[gpui::test]
fn keys_pressed_while_a_folder_is_read_say_so(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, sub, other) = same_names_everywhere();
        let table = left_active_table(&workspace, vcx);
        for keys in ["enter", "insert", "space", "ctrl-add", "f8", "add enter"] {
            focus_left_panel_at(&workspace, vcx, &sub);
            let held = listing_gate::hold(&other);
            table.update_in(vcx, |t, window, cx| {
                t.navigate_to_path(other.clone(), window, cx)
            });
            vcx.executor().advance_clock(Duration::from_secs(10));
            table.update(vcx, |t, _| t.forget_live_notice());
            vcx.simulate_keystrokes(keys);
            let said = |vcx: &mut VisualTestContext| {
                table.read_with(vcx, |t, _| t.last_live_notice().map(str::to_string))
            };
            let text = "Still reading this folder; nothing was done.";
            assert_eq!(said(vcx).as_deref(), Some(text), "{keys}");
            table.update(vcx, |t, _| t.forget_live_notice());
            vcx.simulate_keystrokes("insert insert insert");
            assert_eq!(said(vcx), None, "{keys}, then a key held down");
            // Typing may stay silent, and does nothing.
            vcx.simulate_keystrokes("z");
            assert_eq!(said(vcx), None);
            drop(held);
            wait_at(vcx, &table, &other);
            assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
            assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new(), "{keys}");
        }
    });
}

/// What the user asked for and did not get stays until dismissed.
#[gpui::test]
fn failures_to_open_stay_on_the_screen(cx: &mut TestAppContext) {
    use crate::file_table::Notice;
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, file) = box_beside_same_names();
        std::fs::write(dir.join("bad.zip"), b"PK\x03\x04 and no more").unwrap();
        focus_left_panel_at(&workspace, vcx, &dir);
        let table = left_active_table(&workspace, vcx);
        press_on(vcx, &table, "bad.zip", "ctrl-pagedown");
        let kind = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, _| t.last_notice_kind_for_test())
        };
        wait_until(vcx, |vcx| kind(vcx) == Some(Notice::Error));
        assert_eq!(where_is(vcx, &table), dir.to_string_lossy());

        // Marks go with the archive they were made in, and that is said.
        left_in(&workspace, vcx, &file);
        press_on(vcx, &table, "a.txt", "insert");
        std::fs::write(&file, zip(&[("a.txt", b"another one"), ("b", b"b")])).unwrap();
        vcx.simulate_keystrokes("f2");
        wait_until(vcx, |vcx| table_names(vcx, &table) == ["a.txt", "b"]);
        let said = table.read_with(vcx, |t, _| t.last_live_notice().map(str::to_string));
        let text = "\u{201c}box.zip\u{201d} was replaced; marks cleared.";
        assert_eq!(said.as_deref(), Some(text));
        assert_eq!(kind(vcx), Some(Notice::Info));
    });
}

#[test]
fn a_job_that_skipped_items_is_summed_up_in_whole_words() {
    for (files, skipped, text) in [
        (0, 1, "Finished, but 1 item was skipped."),
        (0, 2, "Finished, but 2 items were skipped."),
        (1, 1, "Finished: 1 file completed, 1 item skipped."),
        (4, 3, "Finished: 4 files completed, 3 items skipped."),
    ] {
        assert_eq!(finished_with_skips(files, skipped), text);
    }
}
