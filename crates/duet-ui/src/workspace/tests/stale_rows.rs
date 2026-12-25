// SPDX-License-Identifier: MIT
//! No action may pair a row with a folder it was not listed from.
//!
//! Every test here holds the new folder's listing back
//! ([`listing_gate`]), acts in the window between the navigation and the
//! rows arriving, and then checks both that nothing was picked up and that
//! the files on disk -- same names in both folders -- are as they were.

use std::collections::BTreeMap;

use crate::file_table::listing_gate;

use super::archives::{archives, stall, tar_gz, wait_at, where_is, zip};
use super::*;

/// Every key that acts on the cursor row or the selection. Shift+F8 is
/// first: with `confirm_delete = "never"` it deletes without asking.
const FILE_KEYS: &[&str] = &[
    "shift-f8",
    "f8",
    "delete",
    "f5",
    "f6",
    "shift-f6",
    "ctrl-a",
    "ctrl-x",
    "ctrl-c",
    "ctrl-shift-s",
    "ctrl-shift-h",
    "f3",
    "ctrl-enter",
    "ctrl-shift-enter",
];

/// The files under `root`, by path, with their contents.
pub(super) fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.insert(path.clone(), Vec::new());
                dirs.push(path);
            } else {
                found.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    found
}

/// `root/a.txt`, `root/sub/a.txt`, `root/other/a.txt`: the same name with
/// different contents, plus a `z-last.txt` in each to delete on purpose.
pub(super) fn same_names_everywhere() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let (sub, other) = (root.path().join("sub"), root.path().join("other"));
    for dir in [root.path(), &sub, &other] {
        std::fs::create_dir_all(dir).unwrap();
        for name in ["a.txt", "z-last.txt"] {
            std::fs::write(dir.join(name), format!("{name} of {}", dir.display())).unwrap();
        }
    }
    (root, sub, other)
}

fn select_all_files(vcx: &mut VisualTestContext, table: &Entity<FileTable>) {
    table.update(vcx, |t, cx| {
        t.with_selection(cx, |d| {
            let mask = duet_search::NameMask::parse_exact("a.txt", false).unwrap();
            d.select_by_mask(&mask, false);
        });
    });
    assert_eq!(selected_names_of(vcx, table), ["a.txt"]);
}

/// Whatever dialog or viewer is open, by name; closes it.
fn take_open_dialog(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> Option<&'static str> {
    workspace.update(vcx, |ws, _| {
        if ws.copy_move_dialog.take().is_some() {
            Some("copy/move dialog")
        } else if ws.delete_dialog.take().is_some() {
            Some("delete dialog")
        } else if ws.rename_dialog.take().is_some() {
            Some("rename dialog")
        } else if ws.link_dialog.take().is_some() {
            Some("link dialog")
        } else if ws.attributes_dialog.take().is_some() {
            Some("attributes dialog")
        } else if ws.viewer.take().is_some() {
            Some("viewer")
        } else {
            None
        }
    })
}

/// Presses every file key in the left panel, and returns what each one
/// picked up.
pub(super) fn what_file_keys_do(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> Vec<String> {
    let mut acted = Vec::new();
    for key in FILE_KEYS {
        vcx.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(String::new())));
        focus_left_panel(workspace, vcx);
        vcx.simulate_keystrokes(key);
        // The attributes dialog opens after a stat on the core runtime,
        // whose answer a held-back listing does not delay.
        if *key == "ctrl-a" {
            std::thread::sleep(Duration::from_millis(50));
            vcx.run_until_parked();
        }
        if let Some(dialog) = take_open_dialog(workspace, vcx) {
            acted.push(format!("{key}: {dialog}"));
        }
        if vcx
            .update(|_, cx| crate::clipboard::read_files(cx))
            .is_some()
        {
            acted.push(format!("{key}: files on the clipboard"));
        }
        let typed = workspace.read_with(vcx, |ws, cx| ws.command_line.read(cx).value(cx));
        if !typed.is_empty() {
            acted.push(format!("{key}: \"{typed}\" in the command line"));
        }
    }
    acted
}

/// [`what_file_keys_do`] while the listing is held back, and the rows there
/// are for them. Must be nothing.
pub(super) fn press_file_keys(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    table: &Entity<FileTable>,
) -> Vec<String> {
    let mut acted = what_file_keys_do(workspace, vcx);
    table.read_with(vcx, |t, cx| {
        for (what, found) in [
            ("open", !t.open_targets(cx).is_empty()),
            ("clipboard", !t.clipboard_targets(cx).is_empty()),
            ("cursor file", t.cursor_file_path(cx).is_some()),
            ("cursor entry", t.cursor_entry_name(cx).is_some()),
            ("viewer siblings", !t.sibling_file_names(cx).is_empty()),
            ("transfer", t.transfer_dir(cx) != *t.location()),
        ] {
            if found {
                acted.push(format!("{what}: a stale row"));
            }
        }
    });
    acted
}

/// From `from` (with `a.txt` selected) `navigate` leads to `to`, whose
/// listing is held back while every file key is pressed. Then the listing
/// arrives, one file is deleted on purpose, and it alone is gone.
fn check_navigation(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    root: &Path,
    from: &Path,
    to: &Path,
    navigate: impl FnOnce(&mut VisualTestContext),
) {
    focus_left_panel_at(workspace, vcx, from);
    check_leaving(workspace, vcx, root, to, navigate);
}

/// [`check_navigation`] from where the panel is.
fn check_leaving(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    root: &Path,
    to: &Path,
    navigate: impl FnOnce(&mut VisualTestContext),
) {
    let table = left_active_table(workspace, vcx);
    let from = where_is(vcx, &table);
    select_all_files(vcx, &table);
    let mut expected = tree(root);

    let held = listing_gate::hold(to);
    navigate(vcx);
    let table = left_active_table(workspace, vcx);
    // The hotlist and `cd` look the place up first; until then the panel is
    // where it was, with its rows.
    wait_until(vcx, |vcx| where_is(vcx, &table) == to.to_string_lossy());
    let acted = press_file_keys(workspace, vcx, &table);
    // Selection keys in the window must not select in the new listing.
    vcx.simulate_keystrokes("ctrl-add insert space multiply shift-down enter");

    drop(held);
    wait_until(vcx, |vcx| {
        table.read_with(vcx, |t, cx| !t.state().read(cx).delegate().loading(cx))
    });
    let carried = selected_names_of(vcx, &table);

    // The keys work again; and anything the window had queued is done by
    // the time this later job is.
    table.update(vcx, |t, cx| t.select_file_by_name("z-last.txt", cx));
    table.update(vcx, |t, cx| {
        t.with_selection(cx, crate::file_table::FileTableDelegate::deselect_all)
    });
    let doomed = to.join("z-last.txt");
    vcx.simulate_keystrokes("shift-f8");
    wait_until(vcx, |_| !doomed.exists());
    expected.remove(&doomed);

    assert_eq!(tree(root), expected, "only the last delete changed files");
    assert_eq!(acted, Vec::<String>::new(), "acted on rows of {from:?}");
    assert_eq!(carried, Vec::<String>::new(), "selection carried over");
}

pub(super) fn with_no_confirmation(
    cx: &mut TestAppContext,
    f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext),
) {
    let settings = delete_settings("permanent", "never", true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| f(workspace, vcx));
}

#[gpui::test]
fn file_keys_do_nothing_while_enter_loads(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        check_navigation(&workspace, vcx, root.path(), root.path(), &sub, |vcx| {
            let table = left_active_table(&workspace, vcx);
            table.update(vcx, |t, cx| t.select_file_by_name("sub", cx));
            vcx.simulate_keystrokes("enter");
        });
    });
}

#[gpui::test]
fn file_keys_do_nothing_while_backspace_loads(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        check_navigation(&workspace, vcx, root.path(), &sub, root.path(), |vcx| {
            vcx.simulate_keystrokes("backspace");
        });
    });
}

#[gpui::test]
fn file_keys_do_nothing_while_alt_left_loads(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, other) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &other);
        check_navigation(&workspace, vcx, root.path(), &sub, &other, |vcx| {
            vcx.simulate_keystrokes("alt-left");
        });
    });
}

#[gpui::test]
fn file_keys_do_nothing_while_a_breadcrumb_loads(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        let target = root.path().to_path_buf();
        // What a click on a segment runs (`Workspace::panel_header`).
        check_navigation(&workspace, vcx, root.path(), &sub, root.path(), |vcx| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.navigate_panel_to_path(PanelSide::Left, target, window, cx);
            });
        });
    });
}

#[gpui::test]
fn file_keys_do_nothing_while_a_hotlist_entry_loads(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, other) = same_names_everywhere();
        let entry = other.to_string_lossy().into_owned();
        check_navigation(&workspace, vcx, root.path(), &sub, &other, |vcx| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.hotlist_target_panel = PanelSide::Left;
                ws.navigate_to_hotlist_entry(entry, window, cx);
            });
        });
    });
}

#[gpui::test]
fn file_keys_do_nothing_while_cd_loads(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, other) = same_names_everywhere();
        check_navigation(&workspace, vcx, root.path(), &sub, &other, |vcx| {
            let _ = type_into_command_line(&workspace, vcx, "cd ../other");
            vcx.simulate_keystrokes("enter");
            focus_left_panel(&workspace, vcx);
        });
    });
}

/// A tab locked with directory changes allowed goes back to its folder
/// when it is left (FR-NAV-03): coming back at once finds it loading.
#[gpui::test]
fn file_keys_do_nothing_while_a_switched_to_tab_loads(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, other) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &other);
        let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        panel.update_in(vcx, |panel, _, cx| panel.toggle_lock_dir_change(cx));
        check_navigation(&workspace, vcx, root.path(), &sub, &other, |vcx| {
            panel.update_in(vcx, |panel, window, cx| {
                panel.new_tab(window, cx);
                panel.switch_to(0, window, cx);
            });
        });
    });
}

/// The new folder cannot be listed: the old rows go, the panel says why,
/// `..` still leads out, and F2 brings the rows once it can be read.
#[gpui::test]
fn a_folder_that_cannot_be_listed_shows_no_rows_and_says_why(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, other) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        select_all_files(vcx, &table);
        let before = tree(root.path());

        let mode = |mode| {
            std::fs::set_permissions(&other, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o300);
        if std::fs::read_dir(&other).is_ok() {
            mode(0o755);
            eprintln!("skipped: running with permission to read a mode-0300 directory");
            return;
        }
        let target = other.clone();
        table.update_in(vcx, |t, window, cx| t.navigate_to_path(target, window, cx));
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.last_live_notice().is_some())
        });
        let acted = press_file_keys(&workspace, vcx, &table);
        mode(0o755);
        assert_eq!(acted, Vec::<String>::new());
        assert_eq!(table_names(vcx, &table), Vec::<String>::new());
        assert_eq!(tree(root.path()), before);
        table.read_with(vcx, |t, cx| {
            let notice = t.last_live_notice().unwrap_or_default();
            assert!(notice.contains("permission"), "{notice}");
            assert!(!t.state().read(cx).delegate().loading(cx));
            assert!(t.state().read(cx).delegate().cursor_on_parent());
        });
        let footer = table.read_with(vcx, panel_footer_text);
        assert!(footer.contains("cannot be read"), "{footer}");

        vcx.simulate_keystrokes("f2");
        wait_until(vcx, |vcx| {
            table_names(vcx, &table) == ["a.txt", "z-last.txt"]
        });
        let footer = table.read_with(vcx, panel_footer_text);
        assert!(!footer.contains("cannot be read"), "{footer}");
        wait_for_watch(vcx, &table, &other);
    });
}

/// Any other failure (here `ENAMETOOLONG`; `EIO` takes the same path).
#[gpui::test]
fn any_other_listing_failure_clears_the_rows_too(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        let target = root.path().join("x".repeat(300));
        table.update_in(vcx, |t, window, cx| t.navigate_to_path(target, window, cx));
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.last_live_notice().is_some())
        });
        assert_eq!(table_names(vcx, &table), Vec::<String>::new());
        assert_eq!(
            press_file_keys(&workspace, vcx, &table),
            Vec::<String>::new()
        );
    });
}

/// The shown folder is deleted and the panel moves up by itself just as a
/// key is pressed: neither while the parent loads nor once it is there may
/// that key hit a file of the parent.
#[gpui::test]
fn a_key_pressed_as_the_panel_moves_up_by_itself_hits_nothing(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        select_all_files(vcx, &table);
        std::fs::remove_dir_all(&sub).unwrap();
        let before = tree(root.path());

        let held = listing_gate::hold(root.path());
        table.update(vcx, |t, cx| t.relocate_for_test(cx));
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.current_dir() == root.path())
        });
        let mut acted = press_file_keys(&workspace, vcx, &table);
        drop(held);
        wait_until(vcx, |vcx| !table_names(vcx, &table).is_empty());
        // A reread, once the rows are there and with them.
        table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.no_reread_in_flight())
        });
        acted.extend(press_file_keys(&workspace, vcx, &table));
        // The rows are there now, only the cursor is on none of them.
        acted.retain(|what| what != "viewer siblings: a stale row");
        assert_eq!(acted, Vec::<String>::new());
        assert_eq!(tree(root.path()), before);

        // Insert on `..` marks nothing, only moves on to the first file:
        // the panel is an ordinary one again.
        focus_left_panel(&workspace, vcx);
        vcx.simulate_keystrokes("insert");
        assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
        assert!(cursor_of(vcx, &table).is_some());
    });
}

/// The shown folder is deleted, the panel moves up, and the folder is made
/// again before the parent is listed (a clean build, a git checkout): the
/// cursor is on `..`, not on the new folder of that name. Backspace, which
/// the user pressed, still puts it on the folder just left.
#[gpui::test]
fn a_folder_made_again_as_the_panel_moves_up_is_not_hit(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);

        let held = listing_gate::hold(root.path());
        std::fs::remove_dir_all(&sub).unwrap();
        table.update(vcx, |t, cx| t.relocate_for_test(cx));
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.current_dir() == root.path())
        });
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("a.txt"), "made again").unwrap();
        let before = tree(root.path());
        drop(held);
        wait_until(vcx, |vcx| !table_names(vcx, &table).is_empty());
        assert_eq!(cursor_of(vcx, &table), None);
        table.read_with(vcx, |t, cx| {
            assert!(t.state().read(cx).delegate().cursor_on_parent());
        });
        let mut acted = press_file_keys(&workspace, vcx, &table);
        acted.retain(|what| what != "viewer siblings: a stale row");
        assert_eq!(acted, Vec::<String>::new());
        assert_eq!(tree(root.path()), before);

        focus_left_panel_at(&workspace, vcx, &sub);
        vcx.simulate_keystrokes("backspace");
        wait_until(vcx, |vcx| cursor_of(vcx, &table).as_deref() == Some("sub"));
    });
}

/// On `..` there is no entry to mark. A reread puts the cursor back on
/// `..`, and must not leave it on the first file underneath.
#[gpui::test]
fn on_the_parent_row_after_a_reread_no_key_marks_a_file(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, sub, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        let mut marked = Vec::new();
        for (i, key) in [
            "insert",
            "space",
            "shift-up",
            "shift-home",
            "shift-pageup",
            "alt-add",
            "alt-shift-add",
        ]
        .into_iter()
        .enumerate()
        {
            table.update(vcx, |t, cx| {
                t.with_selection(cx, |d| {
                    d.deselect_all();
                    d.move_cursor_to(0);
                });
            });
            std::fs::write(sub.join(format!("new-{i}.txt")), "").unwrap();
            table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
            wait_until(vcx, |vcx| table_names(vcx, &table).len() == 3 + i);
            table.read_with(vcx, |t, cx| {
                assert!(t.state().read(cx).delegate().cursor_on_parent(), "{key}");
            });
            vcx.simulate_keystrokes(key);
            for name in selected_names_of(vcx, &table) {
                marked.push(format!("{key}: {name}"));
            }
        }
        assert_eq!(marked, Vec::<String>::new());

        // Shift+Down from `..` takes in the first file and moves onto it.
        table.update(vcx, |t, cx| {
            t.with_selection(cx, |d| {
                d.move_cursor_to(0);
            });
        });
        vcx.simulate_keystrokes("shift-down");
        assert_eq!(selected_names_of(vcx, &table), ["a.txt"]);
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("a.txt"));
        // Shift+End from there takes in everything.
        table.update(vcx, |t, cx| {
            t.with_selection(cx, |d| {
                d.deselect_all();
                d.move_cursor_to(0);
            });
        });
        vcx.simulate_keystrokes("shift-end");
        assert_eq!(selected_names_of(vcx, &table).len(), 9);
    });
}

/// Opening the quick filter on `..` and cancelling it leaves the cursor
/// there; a typed query still goes to its first match.
#[gpui::test]
fn cancelling_the_quick_filter_stays_on_the_parent_row(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, sub, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        table.update(vcx, |t, cx| {
            t.with_selection(cx, |d| {
                d.move_cursor_to(0);
            })
        });

        vcx.simulate_keystrokes("ctrl-p");
        table.read_with(vcx, |t, cx| {
            let state = t.state().read(cx);
            assert!(state.delegate().quick_search_mode().is_some());
            assert!(state.delegate().cursor_on_parent(), "filter open");
        });
        vcx.simulate_keystrokes("escape insert");
        assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());

        table.update(vcx, |t, cx| {
            t.with_selection(cx, |d| {
                d.move_cursor_to(0);
            })
        });
        vcx.simulate_keystrokes("ctrl-p a");
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("a.txt"));
    });
}

/// The same for F2 in a branch view, which lists from scratch.
#[gpui::test]
fn a_branch_view_reread_keeps_the_cursor_on_the_parent_row(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, _, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, root.path());
        let table = left_active_table(&workspace, vcx);
        table.update(vcx, |t, cx| t.toggle_branch_view(cx));
        wait_until(vcx, |vcx| table_names(vcx, &table).len() == 6);
        table.update(vcx, |t, cx| {
            t.with_selection(cx, |d| {
                d.move_cursor_to(0);
            });
        });
        std::fs::write(root.path().join("new.txt"), "").unwrap();
        table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
        wait_until(vcx, |vcx| table_names(vcx, &table).len() == 7);
        assert_eq!(cursor_of(vcx, &table), None);
    });
}

/// A mask typed for one folder is not applied to the next.
#[gpui::test]
fn a_mask_dialog_does_not_outlive_its_listing(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, sub, other) = same_names_everywhere();
        let table = left_active_table(&workspace, vcx);
        for (key, selected) in [("add", 0), ("subtract", 2)] {
            focus_left_panel_at(&workspace, vcx, &sub);
            vcx.simulate_keystrokes(key);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.mask_dialog.is_some())
            });
            table.update_in(vcx, |t, window, cx| {
                t.navigate_to_path(other.clone(), window, cx)
            });
            wait_until(vcx, |vcx| table_names(vcx, &table).len() == 2);
            if selected > 0 {
                table.update(vcx, |t, cx| t.with_selection(cx, |d| d.select_all()));
            }
            // The dialog's own Enter.
            vcx.simulate_keystrokes("enter");
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.mask_dialog.is_none())
            });
            // A match, if one was started, runs on another thread.
            std::thread::sleep(Duration::from_millis(50));
            vcx.run_until_parked();
            assert_eq!(selected_names_of(vcx, &table).len(), selected, "{key}");
        }
    });
}

/// Another folder took the shown one's place under the same name: the
/// cursor is not left on one of its files, whatever they are called.
#[gpui::test]
fn a_folder_replaced_by_another_of_its_name_parks_the_cursor(cx: &mut TestAppContext) {
    let settings = "schema_version = 1\n\n[panels]\nauto_refresh = false\n\n\
                    [operations]\nconfirm_delete = \"never\"\n";
    for names in [["a.txt", "b.txt", "c.txt"], ["k.txt", "l.txt", "m.txt"]] {
        with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
            let root = tempfile::tempdir().unwrap();
            let sub = root.path().join("sub");
            std::fs::create_dir(&sub).unwrap();
            for name in ["a.txt", "b.txt"] {
                std::fs::write(sub.join(name), "old").unwrap();
            }
            focus_left_panel_at(&workspace, vcx, &sub);
            let table = left_active_table(&workspace, vcx);
            table.update(vcx, |t, cx| {
                t.with_selection(cx, |d| {
                    d.move_cursor_to(2);
                })
            });
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("b.txt"));

            std::fs::rename(&sub, root.path().join("sub.old")).unwrap();
            std::fs::create_dir(&sub).unwrap();
            for name in names {
                std::fs::write(sub.join(name), "new").unwrap();
            }
            table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
            wait_until(vcx, |vcx| table_names(vcx, &table) == names);
            table.read_with(vcx, |t, cx| {
                assert!(t.state().read(cx).delegate().cursor_on_parent());
            });
            vcx.simulate_keystrokes("shift-f8");
            vcx.run_until_parked();
            for name in names {
                assert!(sub.join(name).exists(), "{name}");
            }
        });
    }
}

/// A file appearing in an empty folder does not get the cursor.
#[gpui::test]
fn a_file_appearing_in_an_empty_folder_does_not_get_the_cursor(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let root = tempfile::tempdir().unwrap();
        let empty = root.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        focus_left_panel_at(&workspace, vcx, &empty);
        let table = left_active_table(&workspace, vcx);
        std::fs::write(empty.join("fresh"), "").unwrap();
        table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
        wait_until(vcx, |vcx| table_names(vcx, &table) == ["fresh"]);
        assert_eq!(cursor_of(vcx, &table), None);
        vcx.simulate_keystrokes("insert");
        assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
    });
}

/// Another folder took the shown one's place under the same name: its
/// files are not the ones that were marked.
#[gpui::test]
fn a_folder_replaced_by_another_of_its_name_loses_the_selection(cx: &mut TestAppContext) {
    // Without live refresh, which would move the panel up instead.
    let settings = "schema_version = 1\n\n[panels]\nauto_refresh = false\n";
    with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
        let (root, sub, other) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        let reread = |vcx: &mut VisualTestContext, count| {
            std::fs::write(sub.join(format!("new-{count}.txt")), "").unwrap();
            table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
            wait_until(vcx, |vcx| table_names(vcx, &table).len() == count);
        };
        select_all_files(vcx, &table);
        reread(vcx, 3);
        assert_eq!(selected_names_of(vcx, &table), ["a.txt"], "the same folder");
        let state = table.read_with(vcx, |t, _| t.state().clone());
        let menu = state.update(vcx, |s, cx| {
            crate::file_table::MenuListing::of(s.delegate(), cx)
        });

        std::fs::rename(&sub, root.path().join("sub.old")).unwrap();
        std::fs::rename(&other, &sub).unwrap();
        std::fs::write(sub.join("one-more.txt"), "").unwrap();
        reread(vcx, 4);
        assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
        assert!(!vcx.update(|window, cx| menu.is_shown(window, cx)));
    });
}

/// A reread (F2, a finished job) that overtakes the listing must not carry
/// the old folder's selection over to the new folder's files by name.
#[gpui::test]
fn a_reread_while_loading_carries_no_selection_over(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, sub, other) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        select_all_files(vcx, &table);
        let held = listing_gate::hold(&other);
        table.update_in(vcx, |t, window, cx| {
            t.navigate_to_path(other.clone(), window, cx)
        });
        table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
        drop(held);
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, cx| !t.state().read(cx).delegate().loading(cx))
        });
        assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
    });
}

/// Backspace, then F2 (or a job's reread) before the parent is listed: the
/// cursor is still on the folder just left. When the panel moved up by
/// itself, it is still on `..`.
#[gpui::test]
fn a_reread_while_loading_keeps_the_place_for_the_cursor(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        let held = listing_gate::hold(root.path());
        vcx.simulate_keystrokes("backspace");
        table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
        drop(held);
        wait_until(vcx, |vcx| !table_names(vcx, &table).is_empty());
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("sub"));

        focus_left_panel_at(&workspace, vcx, &sub);
        let held = listing_gate::hold(root.path());
        table.update(vcx, |t, cx| t.relocate_for_test(cx));
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.current_dir() == root.path())
        });
        table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
        drop(held);
        wait_until(vcx, |vcx| !table_names(vcx, &table).is_empty());
        assert_eq!(cursor_of(vcx, &table), None);
        table.read_with(vcx, |t, cx| {
            assert!(t.state().read(cx).delegate().cursor_on_parent());
        });
    });
}

/// A listing whose task dies without an answer, on either path, does not
/// leave the panel "Reading this folder" for ever.
#[gpui::test]
fn a_lost_listing_ends_the_loading_state(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, sub, other) = same_names_everywhere();
        let table = left_active_table(&workspace, vcx);
        for reread in [false, true] {
            focus_left_panel_at(&workspace, vcx, &sub);
            let held = listing_gate::hold(&other);
            table.update_in(vcx, |t, window, cx| {
                t.navigate_to_path(other.clone(), window, cx)
            });
            if reread {
                table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
            }
            held.lose();
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| !t.state().read(cx).delegate().loading(cx))
            });
            let footer = table.read_with(vcx, panel_footer_text);
            assert!(footer.contains("cannot be read"), "{footer}");
        }
    });
}

/// Characters typed for a quick search in the window are dropped, not
/// applied to the new rows later.
#[gpui::test]
fn typing_and_the_quick_filter_do_nothing_while_loading(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, sub, other) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        let held = listing_gate::hold(&other);
        table.update_in(vcx, |t, window, cx| {
            t.navigate_to_path(other.clone(), window, cx)
        });
        vcx.simulate_keystrokes("ctrl-p");
        vcx.simulate_input("z");
        drop(held);
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, cx| !t.state().read(cx).delegate().loading(cx))
        });
        table.read_with(vcx, |t, cx| {
            assert_eq!(t.state().read(cx).delegate().quick_search_mode(), None);
        });
        assert_eq!(table_names(vcx, &table), ["a.txt", "z-last.txt"]);
    });
}

/// Middle-click carries the name painted in the row: it opens nothing once
/// the panel shows another folder.
#[gpui::test]
fn a_middle_click_on_an_old_row_opens_no_tab(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        std::fs::create_dir(sub.join("other")).unwrap();
        focus_left_panel_at(&workspace, vcx, root.path());
        let table = left_active_table(&workspace, vcx);
        let handler = table.read_with(vcx, |t, cx| {
            t.state().read(cx).delegate().new_tab_handler().unwrap()
        });
        let held = listing_gate::hold(&sub);
        table.update_in(vcx, |t, window, cx| {
            t.navigate_to_path(sub.clone(), window, cx)
        });
        vcx.update(|window, cx| handler("other".to_string(), window, cx));
        vcx.run_until_parked();
        assert_eq!(left_active_table(&workspace, vcx), table, "no new tab");
        drop(held);
    });
}

/// Ctrl+clicks all over the left panel: whether that ever selected a row.
fn clicking_selects(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> bool {
    let mut selected = false;
    for y in (60..500).step_by(12) {
        for x in [60., 180., 300.] {
            let at = gpui::point(px(x), px(y as f32));
            vcx.simulate_click(at, gpui::Modifiers::control());
            selected |= !selected_names_of(vcx, table).is_empty();
        }
    }
    selected
}

/// Brief and Thumbnails go on painting the old rows until the new ones are
/// there; a click on one selects, opens and moves nothing.
#[gpui::test]
fn rows_still_painted_while_loading_take_no_clicks(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, other) = same_names_everywhere();
        for mode in [
            crate::view_mode::ViewMode::Brief,
            crate::view_mode::ViewMode::Thumbnails,
        ] {
            focus_left_panel_at(&workspace, vcx, &sub);
            let table = left_active_table(&workspace, vcx);
            table.update(vcx, |t, cx| t.set_view_mode(mode, cx));
            draw(vcx);
            assert!(clicking_selects(vcx, &table), "{mode:?}: missed the rows");
            let held = listing_gate::hold(&other);
            table.update_in(vcx, |t, window, cx| {
                t.navigate_to_path(other.clone(), window, cx)
            });
            draw(vcx);
            table.read_with(vcx, |t, cx| {
                let state = t.state().read(cx);
                assert_eq!(state.delegate().painted_rows_count(), 3, "{mode:?}");
                assert_eq!(state.delegate().model().order().len(), 0);
            });
            assert!(!clicking_selects(vcx, &table), "{mode:?}: a live row");
            assert_eq!(left_active_table(&workspace, vcx), table, "no new tab");
            table.read_with(vcx, |t, cx| {
                assert_eq!(t.cursor_entry_name(cx), None);
                assert!(t.clipboard_targets(cx).is_empty());
            });
            drop(held);
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| !t.state().read(cx).delegate().loading(cx))
            });
            assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
            table.read_with(vcx, |t, cx| {
                // The rows of `other`, plus "..".
                assert_eq!(t.state().read(cx).delegate().painted_rows_count(), 3);
            });
        }
        drop(root);
    });
}

/// A menu opened on one listing does nothing on the next one.
#[gpui::test]
fn a_row_menu_does_not_outlive_its_listing(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, sub, other) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        let state = table.read_with(vcx, |t, _| t.state().clone());
        let menu = state.update(vcx, |s, cx| {
            crate::file_table::MenuListing::of(s.delegate(), cx)
        });
        assert!(vcx.update(|window, cx| menu.is_shown(window, cx)));
        // A live refresh is still the same listing.
        std::fs::write(sub.join("new.txt"), "").unwrap();
        table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
        wait_until(vcx, |vcx| table_names(vcx, &table).len() == 3);
        assert!(vcx.update(|window, cx| menu.is_shown(window, cx)));

        table.update_in(vcx, |t, window, cx| {
            t.navigate_to_path(other.clone(), window, cx)
        });
        assert!(!vcx.update(|window, cx| menu.is_shown(window, cx)));
        wait_until(vcx, |vcx| table_names(vcx, &table).len() == 2);
        assert!(!vcx.update(|window, cx| menu.is_shown(window, cx)));
    });
}

/// How long the window is: the time from the navigation to the new rows
/// being there. Not a check, a measurement:
/// `cargo nextest run -p duet-ui --release --run-ignored only --no-capture inert_window`
#[gpui::test]
#[ignore = "a measurement, not a check"]
fn measure_the_inert_window(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let root = tempfile::tempdir().unwrap();
        let empty = root.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        for count in [10, 1_000, 10_000, 100_000] {
            let dir = root.path().join(count.to_string());
            std::fs::create_dir(&dir).unwrap();
            for i in 0..count {
                std::fs::File::create(dir.join(format!("file-{i:06}.txt"))).unwrap();
            }
            let mut times = Vec::new();
            for _ in 0..9 {
                focus_left_panel_at(&workspace, vcx, &empty);
                let table = left_active_table(&workspace, vcx);
                let started = std::time::Instant::now();
                table.update_in(vcx, |t, window, cx| {
                    t.navigate_to_path(dir.clone(), window, cx)
                });
                while table_names_len(vcx, &table) != count {
                    vcx.run_until_parked();
                }
                times.push(started.elapsed());
            }
            times.sort();
            eprintln!(
                "{count} files: median {:?}, worst {:?}",
                times[times.len() / 2],
                times[times.len() - 1]
            );
        }
    });
}

fn table_names_len(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> usize {
    table.read_with(vcx, |t, cx| {
        t.state().read(cx).delegate().model().order().len()
    })
}

// -- archives ---------------------------------------------------------------

/// `root/a.txt`, `root/z-last.txt` and `root/box.zip` with an `a.txt` of its
/// own, in it and in a folder in it.
pub(super) fn box_beside_same_names() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    for name in ["a.txt", "z-last.txt"] {
        std::fs::write(dir.join(name), format!("the real {name}")).unwrap();
    }
    let file = dir.join("box.zip");
    let members: &[(&str, &[u8])] = &[
        ("a.txt", b"in the box"),
        ("in/a.txt", b"deep in the box"),
        ("in/only-in.txt", b"x"),
    ];
    std::fs::write(&file, zip(members)).unwrap();
    (root, dir, file)
}

/// The left panel in `place`, a folder of an archive (as typed).
pub(super) fn left_in(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    place: &Path,
) -> Entity<FileTable> {
    focus_left_panel(workspace, vcx);
    let to = place.to_path_buf();
    workspace.update_in(vcx, |ws, window, cx| {
        ws.go_to_typed_path(PanelSide::Left, to, |_, _, _| {}, window, cx);
    });
    let table = left_active_table(workspace, vcx);
    wait_at(vcx, &table, place);
    table
}

/// Every way the user leaves an archive for the folder it is in.
#[gpui::test]
fn file_keys_do_nothing_while_an_archive_is_left(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for how in ["backspace", "alt-left", "breadcrumb"] {
            let (_root, dir, file) = box_beside_same_names();
            focus_left_panel_at(&workspace, vcx, &dir);
            let from = match how {
                "breadcrumb" => file.join("in"),
                _ => file.clone(),
            };
            left_in(&workspace, vcx, &from);
            check_leaving(&workspace, vcx, &dir, &dir, |vcx| match how {
                "breadcrumb" => workspace.update_in(vcx, |ws, window, cx| {
                    ws.navigate_panel_to_path(PanelSide::Left, dir.clone(), window, cx);
                }),
                key => vcx.simulate_keystrokes(key),
            });
        }
    });
}

/// Within an archive, and back into it: the rows are those of the place
/// shown, or none.
#[gpui::test]
fn file_keys_do_nothing_while_a_folder_in_an_archive_loads(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, file) = box_beside_same_names();
        let table = left_in(&workspace, vcx, &file);
        let before = tree(&dir);
        for (key, to) in [("enter", file.join("in")), ("backspace", file.clone())] {
            select_all_files(vcx, &table);
            table.update(vcx, |t, cx| t.select_file_by_name("in", cx));
            let held = listing_gate::hold(&to);
            vcx.simulate_keystrokes(key);
            assert_eq!(where_is(vcx, &table), to.to_string_lossy(), "{key}");
            assert_eq!(table_names(vcx, &table), Vec::<String>::new());
            let acted = press_file_keys(&workspace, vcx, &table);
            assert_eq!(acted, Vec::<String>::new(), "{key}");
            drop(held);
            wait_at(vcx, &table, &to);
            assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
        }
        assert_eq!(tree(&dir), before);
    });
}

/// While an archive is being opened the panel is still in the old folder,
/// with its rows: the two agree throughout. Given up, nothing changes.
#[gpui::test]
fn rows_and_place_agree_while_an_archive_opens(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, file) = box_beside_same_names();
        let tar = dir.join("box.tar.gz");
        std::fs::write(&tar, tar_gz(&[("a.txt", b"in the tar")])).unwrap();
        focus_left_panel_at(&workspace, vcx, &dir);
        let table = left_active_table(&workspace, vcx);
        let rows = table_names(vcx, &table);
        for archive in ["box.zip", "box.tar.gz"] {
            stall(&workspace, vcx);
            table.update(vcx, |t, cx| t.select_file_by_name(archive, cx));
            vcx.simulate_keystrokes("enter");
            table.read_with(vcx, |t, cx| {
                assert!(t.is_opening());
                assert_eq!(*t.location(), dir);
                assert_eq!(t.cursor_file_path(cx), Some(dir.join(archive)));
            });
            assert_eq!(table_names(vcx, &table), rows);
            vcx.simulate_keystrokes("escape");
            // What was opened after all is not gone into.
            archives(&workspace, vcx)
                .table()
                .register_root(duet_types::MountId::local(), Arc::new(LocalFs));
            for _ in 0..20 {
                vcx.run_until_parked();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(where_is(vcx, &table), dir.to_string_lossy());
            assert_eq!(table_names(vcx, &table), rows);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some(archive));
        }
        drop(file);
    });
}

/// The panel leaves the archive by itself -- it is deleted, or its drive is
/// unmounted -- as a key is pressed for a file in it: neither while the
/// folder loads nor once it is there does the key hit a real file, the
/// archive included. The same when that folder cannot be listed.
#[gpui::test]
fn a_key_pressed_as_the_panel_leaves_an_archive_by_itself_hits_nothing(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    with_no_confirmation(cx, |workspace, vcx| {
        for (how, listable) in [
            ("gone", true),
            ("unmount", true),
            ("gone", false),
            ("unmount", false),
            ("backspace", false),
        ] {
            let what = format!("{how}, listable: {listable}");
            let (root, dir, file) = box_beside_same_names();
            // Where the walk up from an unreadable folder ends.
            let folder = dir.join("folder");
            std::fs::create_dir(&folder).unwrap();
            std::fs::rename(&file, folder.join("box.zip")).unwrap();
            let file = folder.join("box.zip");
            for name in ["a.txt", "z-last.txt"] {
                std::fs::write(folder.join(name), "in the folder").unwrap();
            }
            focus_left_panel(&workspace, vcx);
            let table = left_in(&workspace, vcx, &file);
            select_all_files(vcx, &table);
            if how == "gone" {
                std::fs::remove_file(&file).unwrap();
            }
            let mode = |mode| {
                std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            let before = tree(&dir);
            if !listable {
                mode(0o300);
                if std::fs::read_dir(&folder).is_ok() {
                    mode(0o755);
                    eprintln!("skipped: running with permission to read a mode-0300 directory");
                    return;
                }
            }
            let to = match (how, listable) {
                ("gone", false) => dir.clone(),
                _ => folder.clone(),
            };
            let held = listing_gate::hold(&to);
            match how {
                "gone" => vcx.simulate_keystrokes("f2"),
                "backspace" => vcx.simulate_keystrokes("backspace"),
                _ => {
                    let mount = folder.to_str();
                    let volume = crate::drive_menu::fake::stick("sdb1", "STICK", mount);
                    install_fake_drives(&workspace, vcx, vec![volume]);
                    workspace.update_in(vcx, |ws, window, cx| {
                        let id = duet_platform::mounts::VolumeId::new("sdb1");
                        let unmount = DriveAction::Unmount;
                        ws.start_drive_action(unmount, id, "STICK".into(), None, window, cx);
                    });
                }
            }
            wait_until(vcx, |vcx| where_is(vcx, &table) == to.to_string_lossy());
            assert_eq!(table_names(vcx, &table), Vec::<String>::new(), "{what}");
            let mut acted = press_file_keys(&workspace, vcx, &table);
            drop(held);
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| !t.state().read(cx).delegate().loading(cx))
            });
            acted.extend(press_file_keys(&workspace, vcx, &table));
            acted.retain(|what| what != "viewer siblings: a stale row");
            if !listable {
                mode(0o755);
            }
            assert_eq!(acted, Vec::<String>::new(), "{what}");
            assert_eq!(tree(&dir), before, "{what}");
            table.read_with(vcx, |t, cx| {
                assert!(t.state().read(cx).delegate().cursor_on_parent(), "{what}");
            });
            drop(root);
        }
    });
}

/// The archive is replaced by one without the folder shown: rows and place
/// change together, and the cursor is on no file of the old name.
#[gpui::test]
fn a_reopened_archive_never_shows_old_rows_at_a_new_place(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for branch in [false, true] {
            let (_root, dir, file) = box_beside_same_names();
            let table = left_in(&workspace, vcx, &file.join("in"));
            if branch {
                vcx.simulate_keystrokes("ctrl-b");
                wait_until(vcx, |vcx| table_names(vcx, &table).len() == 2);
            }
            table.update(vcx, |t, cx| t.select_file_by_name("a.txt", cx));
            let wrong = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let seen = wrong.clone();
            let deep = file.join("in").to_string_lossy().into_owned();
            let state = table.read_with(vcx, |t, _| t.state().clone());
            let weak = table.downgrade();
            let _watching = vcx.update(|_, cx| {
                cx.observe(&state, move |state, cx| {
                    let Some(table) = weak.upgrade() else { return };
                    let place = table.read(cx).location().path_text();
                    let model = state.read(cx).delegate().model();
                    let old = model.ordered_names().any(|(_, n)| n == "only-in.txt");
                    if old && place != deep {
                        seen.borrow_mut().push(place);
                    }
                })
            });
            std::fs::write(&file, zip(&[("a.txt", b"another"), ("b.txt", b"b")])).unwrap();
            vcx.simulate_keystrokes("f2");
            wait_until(vcx, |vcx| {
                where_is(vcx, &table) == file.to_string_lossy()
                    && table_names(vcx, &table) == ["a.txt", "b.txt"]
            });
            assert_eq!(*wrong.borrow(), Vec::<String>::new());
            if !branch {
                table.read_with(vcx, |t, cx| {
                    assert!(t.state().read(cx).delegate().cursor_on_parent());
                    assert_eq!(t.cursor_file_name(cx), None);
                });
            }
            drop(dir);
        }
    });
}

pub(super) fn on_parent_row(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> bool {
    table.read_with(vcx, |t, cx| {
        t.state().read(cx).delegate().cursor_on_parent() && t.cursor_file_name(cx).is_none()
    })
}

/// Backspace out of an archive, then F2 before the folder is listed: the
/// cursor is on the archive. When the archive was deleted and the panel left
/// by itself, it is on `..`, also when a file of its name is there again.
#[gpui::test]
fn a_reread_as_an_archive_is_left_keeps_the_place_for_the_cursor(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, file) = box_beside_same_names();
        for reread in [false, true] {
            let table = left_in(&workspace, vcx, &file);
            let held = listing_gate::hold(&dir);
            vcx.simulate_keystrokes("backspace");
            if reread {
                vcx.simulate_keystrokes("f2");
            }
            drop(held);
            wait_until(vcx, |vcx| !table_names(vcx, &table).is_empty());
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("box.zip"));
        }
        for reread in [false, true] {
            let table = left_in(&workspace, vcx, &file);
            let bytes = std::fs::read(&file).unwrap();
            let held = listing_gate::hold(&dir);
            std::fs::remove_file(&file).unwrap();
            vcx.simulate_keystrokes("f2");
            wait_until(vcx, |vcx| where_is(vcx, &table) == dir.to_string_lossy());
            std::fs::write(&file, bytes).unwrap();
            if reread {
                vcx.simulate_keystrokes("f2");
            }
            drop(held);
            wait_until(vcx, |vcx| table_names(vcx, &table).len() == 3);
            assert!(on_parent_row(vcx, &table), "reread: {reread}");
        }
    });
}

/// The history leads to an archive that is gone: the folder it was in is
/// shown, and a key pressed for a file in the archive hits nothing there.
#[gpui::test]
fn the_history_leading_to_a_deleted_archive_lands_on_no_file(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for reread in [false, true] {
            let (_root, dir, file) = box_beside_same_names();
            let table = left_in(&workspace, vcx, &file);
            let elsewhere = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, elsewhere.path());
            std::fs::remove_file(&file).unwrap();
            let before = tree(&dir);
            let held = listing_gate::hold(&dir);
            vcx.simulate_keystrokes("alt-left");
            wait_until(vcx, |vcx| where_is(vcx, &table) == dir.to_string_lossy());
            if reread {
                vcx.simulate_keystrokes("f2");
            }
            let mut acted = press_file_keys(&workspace, vcx, &table);
            drop(held);
            wait_until(vcx, |vcx| table_names(vcx, &table).len() == 2);
            assert!(on_parent_row(vcx, &table), "reread: {reread}");
            acted.extend(press_file_keys(&workspace, vcx, &table));
            acted.retain(|what| what != "viewer siblings: a stale row");
            assert_eq!(acted, Vec::<String>::new());
            assert_eq!(tree(&dir), before);
        }
    });
}

/// A folder in an archive whose listing fails: no rows, the footer says so,
/// no key hits anything, and F2 lists it after all -- with the cursor where
/// the navigation wanted it.
#[gpui::test]
fn a_folder_in_an_archive_that_cannot_be_listed_has_no_rows(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, file) = box_beside_same_names();
        let table = left_in(&workspace, vcx, &file);
        let before = tree(&dir);
        for (key, to, rows, cursor) in [
            ("enter", file.join("in"), 2, "a.txt"),
            ("backspace", file.clone(), 2, "in"),
        ] {
            select_all_files(vcx, &table);
            if key == "enter" {
                table.update(vcx, |t, cx| t.select_file_by_name("in", cx));
            }
            let held = listing_gate::hold(&to);
            vcx.simulate_keystrokes(key);
            held.lose();
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| !t.state().read(cx).delegate().loading(cx))
            });
            drop(held);
            assert_eq!(where_is(vcx, &table), to.to_string_lossy());
            assert_eq!(table_names(vcx, &table), Vec::<String>::new());
            let footer = table.read_with(vcx, panel_footer_text);
            assert!(footer.contains("cannot be read"), "{footer}");
            assert!(on_parent_row(vcx, &table), "{key}");
            let acted = press_file_keys(&workspace, vcx, &table);
            assert_eq!(acted, Vec::<String>::new(), "{key}");

            vcx.simulate_keystrokes("f2");
            wait_until(vcx, |vcx| table_names(vcx, &table).len() == rows);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some(cursor), "{key}");
            assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
            let footer = table.read_with(vcx, panel_footer_text);
            assert!(!footer.contains("cannot be read"), "{footer}");
        }
        assert_eq!(tree(&dir), before);
    });
}

/// An archive replaced by another of its name is another listing: nothing
/// marked carries over, an open menu and mask dialog do nothing. A new mode
/// alone changes none of that. In a branch view too.
#[gpui::test]
fn a_replaced_archive_loses_the_selection_and_its_menus(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    // Without live refresh: F2 alone looks at the archive again.
    let settings = "schema_version = 1\n\n[panels]\nauto_refresh = false\n";
    with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
        for branch in [false, true] {
            let (_root, dir, file) = box_beside_same_names();
            let table = left_in(&workspace, vcx, &file.join("in"));
            if branch {
                vcx.simulate_keystrokes("ctrl-b");
                wait_until(vcx, |vcx| table_names(vcx, &table).len() == 2);
            }
            select_all_files(vcx, &table);
            table.update(vcx, |t, cx| t.select_file_by_name("only-in.txt", cx));
            let menu = |vcx: &mut VisualTestContext| {
                let state = table.read_with(vcx, |t, _| t.state().clone());
                state.update(vcx, |s, cx| {
                    crate::file_table::MenuListing::of(s.delegate(), cx)
                })
            };
            let lease = |vcx: &mut VisualTestContext| {
                table.read_with(vcx, |t, _| {
                    Arc::as_ptr(t.mount().unwrap().fs()).cast::<()>()
                })
            };
            let reopen = |vcx: &mut VisualTestContext| {
                let was = lease(vcx);
                vcx.simulate_keystrokes("f2");
                wait_until(vcx, |vcx| {
                    lease(vcx) != was && table_names(vcx, &table).len() == 2
                });
            };

            let open = menu(vcx);
            // Kept, so that the new one is not at the same address.
            let old = table.read_with(vcx, |t, _| t.mount().cloned());
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
            reopen(vcx);
            assert_eq!(selected_names_of(vcx, &table), ["a.txt"], "a new mode");
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("only-in.txt"));
            if !branch {
                assert!(vcx.update(|_, cx| open.is_current(cx)));
            }

            let open = menu(vcx);
            let old = (old, table.read_with(vcx, |t, _| t.mount().cloned()));
            let part = dir.join("part");
            let other: &[(&str, &[u8])] =
                &[("in/a.txt", b"deep in the box"), ("in/only-in.txt", b"y")];
            std::fs::write(&part, zip(other)).unwrap();
            if !branch {
                vcx.simulate_keystrokes("add");
                wait_until(vcx, |vcx| {
                    workspace.read_with(vcx, |ws, _| ws.mask_dialog.is_some())
                });
            }
            std::fs::rename(&part, &file).unwrap();
            let was = lease(vcx);
            table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
            wait_until(vcx, |vcx| {
                lease(vcx) != was && table_names(vcx, &table).len() == 2
            });
            assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("only-in.txt"));
            assert!(!vcx.update(|_, cx| open.is_current(cx)));
            if !branch {
                vcx.simulate_keystrokes("enter");
                wait_until(vcx, |vcx| {
                    workspace.read_with(vcx, |ws, _| ws.mask_dialog.is_none())
                });
                std::thread::sleep(Duration::from_millis(50));
                vcx.run_until_parked();
                assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
            }
            drop(old);
        }
    });
}

/// F2 finds the archive replaced while a folder in it is still being listed:
/// the old version's listing, arriving later, does not take the new one's
/// place, and the cursor is where the navigation wanted it.
#[gpui::test]
fn a_listing_of_the_old_archive_does_not_replace_the_new_one(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, _dir, file) = box_beside_same_names();
        let table = left_in(&workspace, vcx, &file.join("in"));
        let held = listing_gate::hold(&file);
        vcx.simulate_keystrokes("backspace");
        let new: &[(&str, &[u8])] = &[("a.txt", b"1"), ("b.txt", b"2"), ("in/c.txt", b"3")];
        std::fs::write(&file, zip(new)).unwrap();
        vcx.simulate_keystrokes("f2");
        wait_until(vcx, |vcx| table_names(vcx, &table).len() == 3);
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("in"));
        drop(held);
        for _ in 0..20 {
            vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(table_names(vcx, &table), ["a.txt", "b.txt", "in"]);
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("in"));
    });
}

/// The archive shown becomes a folder of its name, with the same names in
/// it, or is cut short, as by a copy over it that fails: F8, while the
/// panel finds out and after, deletes nothing.
#[gpui::test]
fn f8_as_an_archive_becomes_a_folder_or_is_cut_short_hits_nothing(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        // Kept to the end: a panel whose archive vanishes goes up by itself,
        // and drops what it is opening (known_issues.md, "Browsing
        // archives in the panels").
        let mut roots = Vec::new();
        for how in ["folder", "cut short"] {
            let (root, dir, file) = box_beside_same_names();
            roots.push(root);
            focus_left_panel(&workspace, vcx);
            let table = left_in(&workspace, vcx, &file);
            table.update(vcx, |t, cx| t.move_cursor_to(usize::MAX, cx));
            let names = table_names(vcx, &table);
            if how == "folder" {
                std::fs::remove_file(&file).unwrap();
                std::fs::create_dir(&file).unwrap();
                for name in &names {
                    std::fs::write(file.join(name), "real").unwrap();
                }
            } else {
                let bytes = std::fs::read(&file).unwrap();
                std::fs::write(&file, &bytes[..bytes.len() / 2]).unwrap();
            }
            let before = tree(&dir);
            for key in ["f8", "f2", "f8", "shift-f8"] {
                vcx.simulate_keystrokes(key);
            }
            for _ in 0..20 {
                wait_until(vcx, |vcx| {
                    table.read_with(vcx, |t, cx| !t.state().read(cx).delegate().loading(cx))
                });
                vcx.simulate_keystrokes("f8");
                std::thread::sleep(Duration::from_millis(20));
                vcx.background_executor
                    .advance_clock(Duration::from_millis(100));
            }
            assert_eq!(tree(&dir), before, "{how}");
            // It shows the archive as it was, where nothing can be deleted.
            assert!(table.read_with(vcx, |t, _| t.location().is_virtual()));
        }
    });
}
