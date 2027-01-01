// SPDX-License-Identifier: MIT
//! Keys pressed faster than the panel follows: what the cursor is on after
//! a navigation, and what a file key does while a dialog, a listing or an
//! archive is on its way.

use crate::file_table::listing_gate;

use super::archives::{press_on, wait_all_closed, wait_at, where_is, zip};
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
        panel.feed_listing(root, "found".into(), Default::default(), window, cx);
    });
}

pub(super) fn dialogs(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> Vec<&'static str> {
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
pub(super) fn give_it_time(vcx: &mut VisualTestContext, time: Duration) {
    let until = std::time::Instant::now() + time;
    while std::time::Instant::now() < until {
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
    run_until_idle(vcx);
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
        let (_root, dir, file) = box_beside_same_names();
        focus_left_panel_at(&workspace, vcx, &dir);
        let table = left_active_table(&workspace, vcx);
        let held = listing_gate::hold(&listing_gate::opening(&file));
        press_on(vcx, &table, "box.zip", "enter");
        table.read_with(vcx, |t, _| assert!(t.is_opening()));
        feed(&workspace, vcx, &dir);
        table.read_with(vcx, |t, _| assert!(!t.is_opening()));
        drop(held);
        give_it_time(vcx, Duration::from_millis(200));
        table.read_with(vcx, |t, _| {
            assert!(t.fed_listing().is_some());
            assert_eq!(*t.location(), dir);
        });
    });
}

/// The panel in `shown`, a folder or an archive, asked for the archive
/// `wanted`; `shown` goes away before that is open, and the panel moves on
/// its own to the folder that was around it, still opening.
fn shown_goes_while_opening(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    table: &Entity<FileTable>,
    (shown, wanted): (&Path, &Path),
) {
    assert_eq!(Path::new(&where_is(vcx, table)), shown);
    let to = wanted.to_path_buf();
    workspace.update_in(vcx, |ws, window, cx| {
        ws.go_to_typed_path(PanelSide::Left, to, |_, _, _| {}, window, cx);
    });
    assert!(table.read_with(vcx, |t, _| t.is_opening()));
    goes(vcx, table, shown);
    assert!(table.read_with(vcx, |t, _| t.is_opening()));
}

/// `shown` goes away and the panel goes to the folder around it.
fn goes(vcx: &mut VisualTestContext, table: &Entity<FileTable>, shown: &Path) {
    if shown.is_dir() {
        std::fs::remove_dir_all(shown).unwrap();
    } else {
        std::fs::remove_file(shown).unwrap();
    }
    vcx.simulate_keystrokes("f2");
    let around = shown.parent().unwrap().to_string_lossy().into_owned();
    wait_until_live(vcx, |vcx| where_is(vcx, table) == around);
}

/// The user asked for an archive; what the panel shows meanwhile goes away.
/// The archive is still opened, and Alt+Left leads from it to where
/// the panel had gone.
#[gpui::test]
fn an_archive_is_opened_though_the_shown_place_goes(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for shows_archive in [true, false] {
            let (_root, dir, file) = box_beside_same_names();
            let (_root2, _dir2, wanted) = box_beside_same_names();
            let sub = dir.join("sub");
            std::fs::create_dir(&sub).unwrap();
            focus_left_panel_at(&workspace, vcx, &dir);
            let (table, shown) = if shows_archive {
                (left_in(&workspace, vcx, &file), file)
            } else {
                (left_in(&workspace, vcx, &sub), sub)
            };
            let held = listing_gate::hold(&listing_gate::opening(&wanted));
            shown_goes_while_opening(&workspace, vcx, &table, (&shown, &wanted));
            drop(held);
            wait_at(vcx, &table, &wanted);
            vcx.simulate_keystrokes("alt-left");
            wait_at(vcx, &table, &dir);
        }
        wait_all_closed(&workspace, vcx);
    });
}

/// Once the panel has moved on its own, Esc and going elsewhere still give
/// up the archive.
#[gpui::test]
fn an_opening_kept_when_the_shown_place_goes_can_be_given_up(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for (key, up) in [("escape", false), ("backspace", true)] {
            let (_root, dir, file) = box_beside_same_names();
            let (_root2, _dir2, wanted) = box_beside_same_names();
            let table = left_in(&workspace, vcx, &file);
            let held = listing_gate::hold(&listing_gate::opening(&wanted));
            shown_goes_while_opening(&workspace, vcx, &table, (&file, &wanted));
            // Until the footer says so, Esc and file keys leave it alone.
            vcx.executor().advance_clock(Duration::from_secs(1));
            run_until_idle(vcx);
            vcx.simulate_keystrokes(key);
            assert!(!table.read_with(vcx, |t, _| t.is_opening()));
            drop(held);
            let end = if up { dir.parent().unwrap() } else { &dir };
            wait_at(vcx, &table, end);
            give_it_time(vcx, Duration::from_millis(200));
            assert_eq!(Path::new(&where_is(vcx, &table)), end);
        }
        wait_all_closed(&workspace, vcx);
    });
}

/// A second archive asked for after the panel has moved on its own takes the
/// place of the first, which was kept.
#[gpui::test]
fn the_last_archive_asked_for_wins_though_the_shown_place_goes(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, file) = box_beside_same_names();
        let (_root2, _dir2, first) = box_beside_same_names();
        let (_root3, _dir3, second) = box_beside_same_names();
        let table = left_in(&workspace, vcx, &file);
        let held = listing_gate::hold(&listing_gate::opening(&first));
        let held_too = listing_gate::hold(&listing_gate::opening(&second));
        shown_goes_while_opening(&workspace, vcx, &table, (&file, &first));
        let to = second.clone();
        workspace.update_in(vcx, |ws, window, cx| {
            ws.go_to_typed_path(PanelSide::Left, to, |_, _, _| {}, window, cx);
        });
        drop(held);
        give_it_time(vcx, Duration::from_millis(200));
        assert_eq!(Path::new(&where_is(vcx, &table)), dir, "not the first");
        assert!(table.read_with(vcx, |t, _| t.is_opening()));
        drop(held_too);
        wait_at(vcx, &table, &second);
        vcx.simulate_keystrokes("alt-left");
        wait_at(vcx, &table, &dir);
        wait_all_closed(&workspace, vcx);
    });
}

/// The tab is closed while its opening goes on without the place it was
/// asked for in: nothing stays open, and the other tab is left alone.
#[gpui::test]
fn closing_the_tab_gives_up_an_opening_that_was_kept(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, file) = box_beside_same_names();
        let (_root2, _dir2, wanted) = box_beside_same_names();
        focus_left_panel_at(&workspace, vcx, &dir);
        let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        panel.update_in(vcx, |panel, window, cx| panel.new_tab(window, cx));
        let table = left_in(&workspace, vcx, &file);
        let held = listing_gate::hold(&listing_gate::opening(&wanted));
        shown_goes_while_opening(&workspace, vcx, &table, (&file, &wanted));
        panel.update_in(vcx, |panel, window, cx| panel.close_active(window, cx));
        drop(table);
        drop(held);
        give_it_time(vcx, Duration::from_millis(200));
        let left = left_active_table(&workspace, vcx);
        assert_eq!(Path::new(&where_is(vcx, &left)), dir);
        assert!(!left.read_with(vcx, |t, _| t.is_opening()));
        wait_all_closed(&workspace, vcx);
    });
}

/// Enter on `fake.zip`, which only has an archive's name, in `shown`, a
/// folder or an archive; it is read, but the answer is held back.
fn enter_on_fake(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    shown: &Path,
) -> (Entity<FileTable>, listing_gate::Held) {
    let table = left_in(workspace, vcx, shown);
    let held = listing_gate::hold(&listing_gate::opening(&shown.join("fake.zip")));
    focus_left_panel(workspace, vcx);
    press_on(vcx, &table, "fake.zip", "enter");
    assert!(table.read_with(vcx, |t, _| t.is_opening()));
    give_it_time(vcx, Duration::from_millis(300));
    (table, held)
}

/// The user hears that `fake.zip` is gone, and nothing was launched.
fn fake_is_gone(vcx: &mut VisualTestContext, table: &Entity<FileTable>) {
    wait_until_live(vcx, |vcx| !table.read_with(vcx, |t, _| t.is_opening()));
    let said = table.read_with(vcx, |t, _| t.last_live_notice().map(str::to_string));
    let said = said.unwrap_or_default();
    assert_eq!(said, "\u{201c}fake.zip\u{201d} no longer exists.");
    give_it_time(vcx, Duration::from_millis(100));
    assert!(crate::launcher::fake::started().is_empty());
}

/// Enter on a file that only has an archive's name would launch it. Gone
/// with its folder or archive, it is not launched, and the user hears that
/// it is gone -- also when a new file has its name by then.
#[gpui::test]
fn a_file_that_went_with_its_folder_is_not_launched(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for what in ["folder", "archive", "made again"] {
            let (_root, dir, _) = box_beside_same_names();
            let shown = dir.join("shown.zip");
            if what == "archive" {
                std::fs::write(&shown, zip(&[("fake.zip", b"no archive")])).unwrap();
            } else {
                std::fs::create_dir(&shown).unwrap();
                std::fs::write(shown.join("fake.zip"), "no archive").unwrap();
            }
            let (table, held) = enter_on_fake(&workspace, vcx, &shown);
            goes(vcx, &table, &shown);
            if what == "made again" {
                std::fs::create_dir(&shown).unwrap();
                std::fs::write(shown.join("fake.zip"), "another one").unwrap();
            }
            drop(held);
            fake_is_gone(vcx, &table);
            assert_eq!(Path::new(&where_is(vcx, &table)), dir, "{what}");
        }
        wait_all_closed(&workspace, vcx);
    });
}

/// The same when the answer comes after the folder was found gone and before
/// the panel has left it.
#[gpui::test]
fn a_file_whose_folder_is_being_left_is_not_launched(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, dir, _) = box_beside_same_names();
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("fake.zip"), "no archive").unwrap();
        let (table, held) = enter_on_fake(&workspace, vcx, &sub);
        std::fs::remove_dir_all(&sub).unwrap();
        // Its answer is there first, and is heard after the walk up began.
        drop(held);
        std::thread::sleep(Duration::from_millis(200));
        table.update(vcx, |t, cx| t.relocate_for_test(cx));
        assert!(table.read_with(vcx, |t, _| t.is_opening()));
        wait_at(vcx, &table, &dir);
        give_it_time(vcx, Duration::from_millis(500));
        assert!(crate::launcher::fake::started().is_empty());
        // Nor was it tried: that no program opens it would be said last.
        let said = table.read_with(vcx, |t, _| t.last_live_notice().map(str::to_string));
        let said = said.unwrap_or_default();
        assert!(said.contains("no longer exists"), "{said}");
    });
}

/// The archive asked for is replaced by another of its name while the shown
/// one goes: what the panel comes to show is the new one.
#[gpui::test]
fn an_archive_replaced_while_the_shown_place_goes_is_the_new_one(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, _dir, file) = box_beside_same_names();
        let (_root2, dir2, wanted) = box_beside_same_names();
        let table = left_in(&workspace, vcx, &file);
        let held = listing_gate::hold(&listing_gate::opening(&wanted));
        shown_goes_while_opening(&workspace, vcx, &table, (&file, &wanted));
        give_it_time(vcx, Duration::from_millis(200));
        let new = dir2.join("new");
        std::fs::write(&new, zip(&[("new.txt", b"new")])).unwrap();
        std::fs::rename(&new, &wanted).unwrap();
        drop(held);
        wait_at(vcx, &table, &wanted);
        wait_until_live(vcx, |vcx| table_names(vcx, &table) == ["new.txt"]);
        assert_eq!(Path::new(&where_is(vcx, &table)), wanted);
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

pub(super) fn branch_view_at(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    root: &Path,
) -> Entity<FileTable> {
    let table = left_in(workspace, vcx, root);
    vcx.simulate_keystrokes("ctrl-b");
    walked(vcx, &table);
    table
}

pub(super) fn walked(vcx: &mut VisualTestContext, table: &Entity<FileTable>) {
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

/// After a breadcrumb click F8 waits for the rows, and is then about the
/// entry the tab came from.
#[gpui::test]
fn f8_after_a_breadcrumb_is_about_the_entry_on_the_way_back(cx: &mut TestAppContext) {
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
        vcx.simulate_keystrokes("f8");
        let dialog = open_delete_dialog_state(&workspace, vcx);
        let sub = crate::file_table::local_vpath(&sub).unwrap();
        dialog.read_with(vcx, |d, _| assert_eq!(d.targets(), [sub]));
    });
}

/// A dialog being prepared from the listing of `side`, whose read never
/// answers, as on a mount that hangs.
fn prepare_forever(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, side: PanelSide) {
    workspace.update_in(vcx, |ws, window, cx| {
        let shown = ShownThen::of(ws, &ws.table_on(side, cx), window, cx);
        ws.prepare_dialog(shown, Some("sub".to_string()), cx);
    });
}

pub(super) fn told(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Vec<String> {
    workspace.update(vcx, |ws, _| std::mem::take(&mut ws.told))
}

/// While a dialog is being prepared its own panel's keys wait, and say so
/// when it takes long; Esc gives it up, and they work again.
#[gpui::test]
fn esc_gives_up_a_dialog_whose_read_hangs(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, _, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, root.path());
        prepare_forever(&workspace, vcx, PanelSide::Left);
        told(&workspace, vcx);
        vcx.simulate_keystrokes("f7 f5");
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        assert_eq!(told(&workspace, vcx), Vec::<String>::new(), "not at once");
        vcx.executor().advance_clock(Duration::from_millis(301));
        vcx.simulate_keystrokes("f7 f7 f7");
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        let text = "Still reading \u{201c}sub\u{201d}; nothing was done. Esc gives up.";
        assert_eq!(told(&workspace, vcx), [text], "once for a key held down");
        vcx.simulate_keystrokes("escape f7");
        assert_eq!(dialogs(&workspace, vcx), ["mkdir"]);
    });
}

/// Esc keeps that promise wherever the keyboard is, and gives up one thing
/// at a time.
#[gpui::test]
fn esc_gives_up_a_dialog_from_the_command_line_and_quick_view(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, _, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, root.path());
        let preparing = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, _| ws.preparing_dialog.is_some())
        };

        workspace.update_in(vcx, |ws, window, cx| {
            ws.focus_command_line(false, window, cx);
        });
        vcx.simulate_input("ls");
        prepare_forever(&workspace, vcx, PanelSide::Left);
        let typed = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| ws.command_line.read(cx).value(cx))
        };
        vcx.simulate_keystrokes("escape");
        assert!(!preparing(vcx), "command line");
        assert_eq!(typed(vcx), "ls");
        vcx.simulate_keystrokes("escape");
        assert_eq!(typed(vcx), "");

        focus_left_panel(&workspace, vcx);
        vcx.simulate_keystrokes("ctrl-q");
        workspace.update_in(vcx, |ws, window, cx| {
            let quick_view = ws.quick_view.as_ref().unwrap().viewer.clone();
            window.focus(&quick_view.read(cx).focus_handle(cx));
        });
        let _ = vcx.update(|window, cx| window.draw(cx));
        prepare_forever(&workspace, vcx, PanelSide::Left);
        let open =
            |vcx: &mut VisualTestContext| workspace.read_with(vcx, |ws, _| ws.quick_view.is_some());
        vcx.simulate_keystrokes("escape");
        assert!(!preparing(vcx), "quick view");
        assert!(open(vcx));
        prepare_forever(&workspace, vcx, PanelSide::Left);
        vcx.simulate_keystrokes("f3");
        assert!(preparing(vcx) && !open(vcx), "F3 closes the quick view");
    });
}

/// Esc is the panel's again once the listing the dialog was for is gone.
#[gpui::test]
fn esc_is_not_taken_by_a_dialog_for_a_listing_that_is_gone(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, root.path());
        prepare_forever(&workspace, vcx, PanelSide::Left);
        focus_left_panel_at(&workspace, vcx, &sub);
        let table = left_active_table(&workspace, vcx);
        vcx.simulate_keystrokes("ctrl-p");
        assert!(table.read_with(vcx, |t, cx| t.quick_search_indicator_text(cx).is_some()));
        vcx.simulate_keystrokes("escape");
        assert!(table.read_with(vcx, |t, cx| t.quick_search_indicator_text(cx).is_none()));
    });
}

/// A key in the other panel gives up the dialog on its way only when it
/// opens one itself, and says so.
#[gpui::test]
fn a_dialog_on_its_way_is_not_dropped_in_silence(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, _, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, root.path());
        let table = left_active_table(&workspace, vcx);
        table.update(vcx, |t, cx| t.move_cursor_to(0, cx));
        let given_up = "Cancelled the dialog for \u{201c}sub\u{201d}; nothing was done.";
        let preparing = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, _| ws.preparing_dialog.is_some())
        };
        prepare_forever(&workspace, vcx, PanelSide::Right);
        told(&workspace, vcx);
        // Nothing to act on on "..".
        vcx.simulate_keystrokes("f3 f5 f8 shift-f6 ctrl-a");
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        assert!(preparing(vcx), "it is still on its way");
        assert!(!told(&workspace, vcx).iter().any(|said| said == given_up));
        vcx.simulate_keystrokes("f7");
        assert_eq!(dialogs(&workspace, vcx), ["mkdir"]);
        assert!(!preparing(vcx));
        assert_eq!(told(&workspace, vcx), [given_up]);
        vcx.simulate_keystrokes("escape");

        // One prepared after it takes its place as well.
        prepare_forever(&workspace, vcx, PanelSide::Right);
        prepare_forever(&workspace, vcx, PanelSide::Left);
        assert_eq!(told(&workspace, vcx), [given_up]);
        assert!(preparing(vcx));
    });
}

/// The other panel's keys work meanwhile.
#[gpui::test]
fn a_hanging_read_leaves_the_other_panel_alone(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, _, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, root.path());
        prepare_forever(&workspace, vcx, PanelSide::Right);
        vcx.simulate_keystrokes("f7");
        assert_eq!(dialogs(&workspace, vcx), ["mkdir"]);
    });
}

/// A dialog being prepared for a listing that is gone holds nothing up.
#[gpui::test]
fn a_preparation_for_a_listing_that_is_gone_blocks_nothing(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        focus_left_panel_at(&workspace, vcx, root.path());
        prepare_forever(&workspace, vcx, PanelSide::Left);
        vcx.simulate_keystrokes("f7");
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        focus_left_panel_at(&workspace, vcx, &sub);
        assert!(workspace.read_with(vcx, |ws, _| ws.preparing_dialog.is_some()));
        vcx.simulate_keystrokes("f7");
        assert_eq!(dialogs(&workspace, vcx), ["mkdir"]);
    });
}

/// An answer that comes after Esc, or after the other panel asked for a
/// dialog of its own, opens nothing.
#[gpui::test]
fn a_late_answer_opens_nothing(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, _, _) = same_names_everywhere();
        let (root2, sub2, _) = same_names_everywhere();
        let right = workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx));
        navigate_panel_to(vcx, &right, root2.path().to_path_buf());
        focus_left_panel_at(&workspace, vcx, root.path());
        let table = left_active_table(&workspace, vcx);
        for t in [&table, &right] {
            t.update(vcx, |t, cx| t.select_file_by_name("sub", cx));
        }
        for key in ["f8", "ctrl-a"] {
            workspace.update_in(vcx, |ws, window, cx| {
                match key {
                    "f8" => ws.open_delete_dialog(false, window, cx),
                    _ => ws.open_attributes_dialog(window, cx),
                }
                assert!(ws.give_up_preparing(cx), "{key}");
            });
            give_it_time(vcx, Duration::from_millis(100));
            assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new(), "{key}");
        }
        // Two at once, of different kinds: the later one opens, alone.
        workspace.update_in(vcx, |ws, window, cx| {
            ws.open_attributes_dialog(window, cx);
            window.focus(&ws.right_panel.read(cx).active_focus_handle(cx));
            ws.open_delete_dialog(false, window, cx);
        });
        let dialog = open_delete_dialog_state(&workspace, vcx);
        give_it_time(vcx, Duration::from_millis(100));
        assert_eq!(dialogs(&workspace, vcx), ["delete"]);
        let sub2 = crate::file_table::local_vpath(&sub2).unwrap();
        dialog.read_with(vcx, |d, _| assert_eq!(d.targets(), [sub2]));
    });
}

/// Shift+F8 without confirmation on a write-protected file, and `meanwhile`
/// before the question about it can come: it does not, and says so.
pub(super) fn write_protected_question_too_late(
    cx: &mut TestAppContext,
    meanwhile: impl FnOnce(&mut Workspace, &Path, &mut Window, &mut Context<Workspace>),
    after: impl FnOnce(&Entity<Workspace>, &mut VisualTestContext, &Path),
) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let (free, guarded) = select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());
        told(&workspace, vcx);
        workspace.update_in(vcx, |ws, window, cx| {
            ws.open_delete_dialog(true, window, cx);
            meanwhile(ws, dir.path(), window, cx);
        });
        let mut said = Vec::new();
        wait_until(vcx, |vcx| {
            said.extend(told(&workspace, vcx));
            said.iter().any(|s| s.starts_with("Nothing was deleted: "))
        });
        assert!(free.exists() && guarded.exists());
        after(&workspace, vcx, dir.path());
    });
}

#[gpui::test]
fn the_write_protected_question_does_not_follow_to_another_folder(cx: &mut TestAppContext) {
    write_protected_question_too_late(
        cx,
        |ws, dir, window, cx| {
            ws.navigate_panel_to_path(PanelSide::Left, dir.join("sub"), window, cx);
        },
        |workspace, vcx, _| assert_eq!(dialogs(workspace, vcx), Vec::<&str>::new()),
    );
}

#[gpui::test]
fn the_write_protected_question_does_not_open_over_another_dialog(cx: &mut TestAppContext) {
    write_protected_question_too_late(
        cx,
        |ws, _, window, cx| ws.open_mkdir_dialog(window, cx),
        |workspace, vcx, _| assert_eq!(dialogs(workspace, vcx), ["mkdir"]),
    );
}

#[gpui::test]
fn the_write_protected_question_leaves_another_delete_dialog_as_it_is(cx: &mut TestAppContext) {
    let target = |dir: &Path| crate::file_table::local_vpath(&dir.join("sub")).unwrap();
    write_protected_question_too_late(
        cx,
        |ws, dir, window, cx| {
            ws.show_delete_dialog(
                file_keys::DeleteOf {
                    targets: vec![target(dir)],
                    listed: Arc::default(),
                    permanent: false,
                    permanent_forced: false,
                    flat: None,
                    panel: None,
                    full_unsaid: false,
                },
                vec![],
                vec![],
                window,
                cx,
            );
        },
        |workspace, vcx, dir| {
            let dialog = workspace.read_with(vcx, |ws, _| ws.delete_dialog.clone());
            dialog.unwrap().read_with(vcx, |d, _| {
                assert_eq!(d.targets(), [target(dir)]);
                assert!(d.write_protected_paths().is_none(), "another plan's files");
                assert!(!d.permanent());
            });
        },
    );
}

/// The archive's folder disappears while a filter is typed: it ends with
/// the rows it was for.
#[gpui::test]
fn a_filter_ends_with_the_archive_folder_it_was_typed_in(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, _dir, file) = box_beside_same_names();
        let table = left_in(&workspace, vcx, &file.join("in"));
        std::fs::write(&file, zip(&[("k", b"k"), ("m", b"m"), ("zz", b"z")])).unwrap();
        let held = listing_gate::hold(&listing_gate::opening(&file));
        vcx.simulate_keystrokes("f2 ctrl-p a");
        assert_eq!(table_names(vcx, &table), ["a.txt"]);
        drop(held);
        wait_at(vcx, &table, &file);
        assert_eq!(table_names(vcx, &table), ["k", "m", "zz"]);
        let said = table.read_with(vcx, |t, cx| t.quick_search_indicator_text(cx));
        assert_eq!(said, None);
    });
}

/// Up from a locked tab: the new tab's cursor is on the way back.
#[gpui::test]
fn a_breadcrumb_in_a_locked_tab_lands_on_the_way_back_in_the_new_one(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (root, sub, _) = same_names_everywhere();
        let deep = sub.join("mid/deep");
        std::fs::create_dir_all(&deep).unwrap();
        focus_left_panel_at(&workspace, vcx, &deep);
        let locked = left_active_table(&workspace, vcx);
        let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        panel.update(vcx, |panel, cx| panel.toggle_lock(cx));
        workspace.update_in(vcx, |ws, window, cx| {
            ws.navigate_panel_to_path(PanelSide::Left, root.path().to_path_buf(), window, cx);
        });
        wait_until(vcx, |vcx| left_active_table(&workspace, vcx) != locked);
        let table = left_active_table(&workspace, vcx);
        wait_at(vcx, &table, root.path());
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("sub"));
        assert_eq!(where_is(vcx, &locked), deep.to_string_lossy());
    });
}

/// Keys that need an entry say why nothing happens while there is none, and
/// a key held down says it once.
#[gpui::test]
fn keys_pressed_while_a_folder_is_read_say_so(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_root, sub, other) = same_names_everywhere();
        let table = left_active_table(&workspace, vcx);
        for keys in ["enter", "insert", "space", "ctrl-add", "f8", "add"] {
            focus_left_panel_at(&workspace, vcx, &sub);
            let held = listing_gate::hold(&other);
            table.update_in(vcx, |t, window, cx| {
                t.navigate_to_path(other.clone(), window, cx)
            });
            vcx.executor().advance_clock(Duration::from_secs(10));
            table.update(vcx, |t, _| t.forget_live_notice());
            vcx.simulate_keystrokes(keys);
            if keys == "add" {
                // Its dialog opens; the mask is for nothing.
                press_enter(vcx);
            }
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

/// A job that did everything says nothing, unless somebody may miss a copy.
#[test]
fn a_job_says_that_fewer_people_can_read_a_copy() {
    let entry = || duet_ops::SkipEntry {
        step_index: 0,
        path: VPath::local(UnixPathBuf::new("/a").unwrap()),
        reason: String::new(),
    };
    let failed = |message: String| duet_ops::StepFailure {
        step_index: 0,
        path: None,
        kind: duet_types::ErrorKind::Fatal,
        message,
    };
    let report = |noted: usize, closed: usize| duet_ops::JobReport {
        noted: (0..noted).map(|_| entry()).collect(),
        errors: (0..closed)
            .map(|_| failed(format!("{}why", duet_ops::PERMISSIONS_NOT_SET)))
            .collect(),
        ..Default::default()
    };
    let said = |kind, outcome, report: &_| summarize_job_finished(kind, outcome, report);
    let (copy, done) = (JobKind::Copy, JobOutcome::Completed);
    let cancelled = JobOutcome::Cancelled;
    assert_eq!(said(copy, done, &report(0, 0)), None);
    assert_eq!(said(copy, cancelled, &report(0, 0)), None);
    for (kind, outcome, report, text) in [
        (
            copy,
            done,
            report(1, 0),
            "Finished. Fewer people can read 1 copy than its original. Ctrl+O, then Enter, shows \
             which.",
        ),
        (
            JobKind::Move,
            done,
            report(2, 0),
            "Finished. Fewer people can read 2 moved items than before. Ctrl+O, then Enter, shows \
             which.",
        ),
        (
            copy,
            cancelled,
            report(0, 471),
            "Cancelled. Only you may be able to read 471 items. Ctrl+O, then Enter, shows which.",
        ),
        (
            copy,
            JobOutcome::Failed,
            duet_ops::JobReport {
                errors: vec![failed("a drive is gone".into())],
                ..report(3, 0)
            },
            "Failed: a drive is gone. Fewer people can read 3 copies than their originals. \
             Ctrl+O, then Enter, shows which.",
        ),
    ] {
        assert_eq!(said(kind, outcome, &report).unwrap().1, text);
    }
    let remarked = duet_ops::JobReport {
        remarks: vec![entry()],
        ..Default::default()
    };
    let (level, text) = said(copy, done, &remarked).unwrap();
    assert_eq!(level, NoticeLevel::Warning);
    assert!(text.contains("Others may need access"), "{text}");
}

/// The cursor's file goes and comes back in a second batch, as when a
/// folder is emptied and copied again: F8 in between or after acts on that
/// file, after a question, or on nothing. `replace`: the folder itself goes too.
fn file_that_goes_and_comes_back(cx: &mut TestAppContext, replace: bool, f8_between: bool) {
    with_no_confirmation(cx, |workspace, vcx| {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("dir");
        let make = |range: std::ops::Range<usize>| {
            for i in range {
                std::fs::write(dir.join(format!("f{i:02}")), "x").unwrap();
            }
        };
        std::fs::create_dir(&dir).unwrap();
        make(0..20);
        focus_left_panel_at(&workspace, vcx, &dir);
        let table = left_active_table(&workspace, vcx);
        wait_for_watch(vcx, &table, &dir);
        table.update(vcx, |t, cx| t.select_file_by_name("f10", cx));
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("f10"));

        if replace {
            std::fs::remove_dir_all(&dir).unwrap();
            std::fs::create_dir(&dir).unwrap();
            make(0..3);
        } else {
            for i in 3..20 {
                std::fs::remove_file(dir.join(format!("f{i:02}"))).unwrap();
            }
        }
        settle(vcx);
        let gone = || -> Vec<String> {
            (0..20)
                .map(|i| format!("f{i:02}"))
                .filter(|name| !dir.join(name).exists())
                .collect()
        };
        if f8_between {
            let left = gone();
            vcx.simulate_keystrokes("f8");
            settle(vcx);
            assert_eq!(gone(), left, "F8 on a file nobody pointed at");
            if !replace {
                let named = cursor_of(vcx, &table).unwrap();
                assert_eq!(
                    asked_about(&workspace, vcx),
                    format!("Delete \u{201c}{named}\u{201d} permanently?")
                );
                vcx.simulate_keystrokes("escape");
            }
            assert!(dialogs(&workspace, vcx).is_empty());
        }
        make(3..20);
        settle(vcx);
        if !replace {
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("f10"), "it is back");
        }
        vcx.simulate_keystrokes("f8");
        if !replace {
            // Another file of that name: asked about.
            assert_eq!(
                asked_about(&workspace, vcx),
                super::cursor_nobody_placed::question("f10")
            );
            assert_eq!(gone(), Vec::<String>::new());
            vcx.dispatch_action(ConfirmDelete);
            wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());
        }
        settle(vcx);
        assert!(dialogs(&workspace, vcx).is_empty());
        let gone = gone();
        if replace {
            assert!(gone.is_empty(), "deleted {gone:?}");
        } else {
            assert_eq!(gone, ["f10"]);
        }
    });
}

/// The wait: whatever the panel does about a change, it has done.
pub(super) fn settle(vcx: &mut VisualTestContext) {
    for _ in 0..60 {
        vcx.background_executor
            .advance_clock(Duration::from_millis(100));
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    run_until_idle(vcx);
}

/// The delete dialog's question.
pub(super) fn asked_about(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> String {
    assert_eq!(dialogs(workspace, vcx), ["delete"]);
    open_delete_dialog_state(workspace, vcx).read_with(vcx, |d, _| d.title_text())
}

#[gpui::test]
fn f8_after_a_folder_was_replaced_in_two_batches_deletes_no_other_file(cx: &mut TestAppContext) {
    file_that_goes_and_comes_back(cx, true, false);
}

#[gpui::test]
fn f8_while_a_folder_is_replaced_in_two_batches_deletes_no_other_file(cx: &mut TestAppContext) {
    file_that_goes_and_comes_back(cx, true, true);
}

#[gpui::test]
fn f8_after_files_were_replaced_in_two_batches_deletes_no_other_file(cx: &mut TestAppContext) {
    file_that_goes_and_comes_back(cx, false, false);
}

#[gpui::test]
fn f8_while_files_are_replaced_in_two_batches_deletes_no_other_file(cx: &mut TestAppContext) {
    file_that_goes_and_comes_back(cx, false, true);
}
