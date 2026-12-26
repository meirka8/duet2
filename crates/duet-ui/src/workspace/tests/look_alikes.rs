// SPDX-License-Identifier: MIT
//! A name that is not valid UTF-8 is listed with `U+FFFD` in it, and another
//! file can have just that name. Whatever finds a row again finds the one it
//! was, never the look-alike.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use super::fast_keys::{branch_view_at, dialogs, give_it_time, walked};
use super::stale_rows::with_no_confirmation;
use super::*;
use crate::location::PanelLocation;

const BROKEN: &[u8] = b"m\xffm";
const REAL: &str = "m\u{FFFD}m";

/// `a`, the two look-alikes made by `make` in either order, and `z`.
fn look_alikes(broken_first: bool, make: impl Fn(&Path)) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), "a").unwrap();
    let mut both = [OsStr::from_bytes(BROKEN), OsStr::new(REAL)];
    if !broken_first {
        both.reverse();
    }
    for name in both {
        make(&dir.path().join(name));
    }
    std::fs::write(dir.path().join("z"), "z").unwrap();
    dir
}

fn file(path: &Path) {
    std::fs::write(path, path.as_os_str().as_bytes()).unwrap();
}

fn folder(path: &Path) {
    std::fs::create_dir(path).unwrap();
}

fn left_at(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    dir: &Path,
) -> Entity<FileTable> {
    focus_left_panel_at(workspace, vcx, dir);
    left_active_table(workspace, vcx)
}

/// The key of the look-alike that is meant.
fn key(broken: bool) -> String {
    crate::entry_key::entry_key(REAL, broken).into_owned()
}

fn put_on(vcx: &mut VisualTestContext, table: &Entity<FileTable>, broken: bool) {
    table.update(vcx, |t, cx| t.select_file_by_name(&key(broken), cx));
    assert_on(vcx, table, broken);
}

#[track_caller]
fn assert_on(vcx: &mut VisualTestContext, table: &Entity<FileTable>, broken: bool) {
    let at = table.read_with(vcx, |t, cx| t.cursor_key(cx));
    assert_eq!(at, Some(key(broken)));
}

/// F8 deletes `REAL`, or nothing if the broken one is meant.
#[track_caller]
fn f8_reaches(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    dir: &Path,
    broken: bool,
) {
    vcx.simulate_keystrokes("f8");
    if broken {
        give_it_time(vcx, Duration::from_millis(100));
        assert_eq!(dialogs(workspace, vcx), Vec::<&str>::new());
        assert!(dir.join(REAL).exists());
    } else {
        wait_until(vcx, |_| !dir.join(REAL).exists());
    }
    for kept in [OsStr::from_bytes(BROKEN), OsStr::new("a"), OsStr::new("z")] {
        assert!(dir.join(kept).exists(), "{kept:?}");
    }
}

fn each(mut f: impl FnMut(bool, bool)) {
    for broken_first in [true, false] {
        for broken in [true, false] {
            f(broken_first, broken);
        }
    }
}

/// F2, and a change that another program makes to the folder.
#[gpui::test]
fn the_cursor_and_the_marks_stay_on_the_file_over_a_reread(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        each(|broken_first, broken| {
            for mark in [false, true] {
                let dir = look_alikes(broken_first, file);
                let table = left_at(&workspace, vcx, dir.path());
                put_on(vcx, &table, broken);
                if mark {
                    vcx.simulate_keystrokes("insert");
                }
                std::fs::write(dir.path().join("new"), "").unwrap();
                vcx.simulate_keystrokes("f2");
                wait_until(vcx, |vcx| {
                    table_names(vcx, &table).contains(&"new".to_string())
                });
                if mark {
                    assert_eq!(selected_names_of(vcx, &table), [key(broken)]);
                } else {
                    assert_on(vcx, &table, broken);
                }
                f8_reaches(&workspace, vcx, dir.path(), broken);
            }
        });
    });
}

/// The file under the cursor goes: the cursor does not take its look-alike
/// for it, and a marked one is not marked in its place.
#[gpui::test]
fn a_look_alike_does_not_take_the_place_of_a_file_that_is_gone(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        each(|broken_first, broken| {
            let dir = look_alikes(broken_first, file);
            let table = left_at(&workspace, vcx, dir.path());
            put_on(vcx, &table, broken);
            vcx.simulate_keystrokes("insert");
            put_on(vcx, &table, broken);
            let gone = if broken {
                OsStr::from_bytes(BROKEN)
            } else {
                OsStr::new(REAL)
            };
            std::fs::remove_file(dir.path().join(gone)).unwrap();
            vcx.simulate_keystrokes("f2");
            wait_until(vcx, |vcx| table_names(vcx, &table).len() == 3);
            assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());
            let targets = table.read_with(vcx, |t, cx| t.file_targets(cx));
            assert!(!targets.are_the_users_choice());
            let why = targets.why().join(" ");
            assert!(why.contains(REAL) && !why.contains('\0'), "{why:?}");
        });
    });
}

/// Back in the history, a tab opened again, and one that is duplicated.
#[gpui::test]
fn the_cursor_is_on_the_file_again_after_coming_back(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        each(|broken_first, broken| {
            for how in ["history", "closed tab", "duplicate"] {
                let dir = look_alikes(broken_first, file);
                let table = left_at(&workspace, vcx, dir.path());
                put_on(vcx, &table, broken);
                let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
                if how == "history" {
                    let elsewhere = tempfile::tempdir().unwrap();
                    navigate_panel_to(vcx, &table, elsewhere.path().to_path_buf());
                    vcx.simulate_keystrokes("alt-left");
                } else {
                    panel.update_in(vcx, |panel, window, cx| panel.duplicate_active(window, cx));
                }
                if how == "closed tab" {
                    let copy = left_active_table(&workspace, vcx);
                    wait_until(vcx, |vcx| table_names(vcx, &copy).len() == 4);
                    panel.update_in(vcx, |panel, window, cx| {
                        panel.close_active(window, cx);
                        panel.reopen_closed(window, cx);
                    });
                }
                let table = left_active_table(&workspace, vcx);
                wait_until(vcx, |vcx| table_names(vcx, &table).len() == 4);
                assert_on(vcx, &table, broken);
                focus_left_panel(&workspace, vcx);
                f8_reaches(&workspace, vcx, dir.path(), broken);
            }
        });
    });
}

/// Up from a folder: onto it.
#[gpui::test]
fn going_up_leads_to_the_folder_itself(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        each(|broken_first, broken| {
            let dir = look_alikes(broken_first, folder);
            let name = if broken {
                OsStr::from_bytes(BROKEN)
            } else {
                OsStr::new(REAL)
            };
            let up = PanelLocation::Local(dir.path().join(name)).up().unwrap();
            assert_eq!(up.1, Some(key(broken)));
            let table = left_at(&workspace, vcx, dir.path());
            let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
            panel.update_in(vcx, |panel, window, cx| {
                panel.go_to_found(up.0, up.1.unwrap(), window, cx);
            });
            wait_until(vcx, |vcx| table_names(vcx, &table).len() == 4);
            assert_on(vcx, &table, broken);
        });
    });
}

/// A middle click opens the folder that was clicked, or none.
#[gpui::test]
fn a_middle_click_opens_no_look_alike(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        each(|broken_first, broken| {
            let dir = look_alikes(broken_first, folder);
            let table = left_at(&workspace, vcx, dir.path());
            let click = table.read_with(vcx, |t, cx| {
                t.state().read(cx).delegate().new_tab_handler().unwrap()
            });
            let tabs = |vcx: &mut VisualTestContext| {
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).snapshot(cx).tabs.len())
            };
            let had = tabs(vcx);
            vcx.update(|window, cx| click(key(broken), window, cx));
            vcx.run_until_parked();
            assert_eq!(tabs(vcx), had + usize::from(!broken));
        });
    });
}

/// A folder whose path is not valid is not saved, copied or inserted as the
/// path of another one.
#[gpui::test]
fn the_path_of_a_folder_is_not_given_away_as_another(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = look_alikes(true, folder);
        let broken = dir.path().join(OsStr::from_bytes(BROKEN));
        let table = left_at(&workspace, vcx, dir.path());
        table.update_in(vcx, |t, window, cx| {
            t.navigate_to_path(broken.clone(), window, cx);
        });
        give_it_time(vcx, Duration::from_millis(100));
        assert_eq!(
            table.read_with(vcx, |t, _| t.current_dir().to_path_buf()),
            broken
        );
        workspace.update_in(vcx, |ws, window, cx| {
            let had = ws.hotlist_entries.len();
            ws.add_dir_to_hotlist_for_panel(PanelSide::Left, window, cx);
            assert_eq!(ws.hotlist_entries.len(), had);
            ws.dispatch_palette_command(
                &CommandId::new("cmdline.insert_current_path").unwrap(),
                "",
                window,
                cx,
            );
            assert_eq!(ws.command_line.read(cx).value(cx), "");
        });
    });
}

/// The same in a branch view, whose rows are paths.
#[gpui::test]
fn a_branch_view_keeps_the_cursor_and_the_marks_on_the_file(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        each(|broken_first, broken| {
            for mark in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let made = look_alikes(broken_first, file);
                std::fs::rename(made.path(), root.path().join("b")).unwrap();
                let table = branch_view_at(&workspace, vcx, root.path());
                let row = crate::entry_key::entry_key(&format!("b/{REAL}"), broken).into_owned();
                table.update(vcx, |t, cx| t.select_file_by_name(&row, cx));
                if mark {
                    vcx.simulate_keystrokes("insert");
                }
                vcx.simulate_keystrokes("f2");
                walked(vcx, &table);
                if mark {
                    assert_eq!(selected_names_of(vcx, &table), [row]);
                } else {
                    assert_eq!(table.read_with(vcx, |t, cx| t.cursor_key(cx)), Some(row));
                }
            }
        });
    });
}

/// Ctrl+B again leaves the cursor on the file. (A folder with such a name is
/// not in a branch view.)
#[gpui::test]
fn leaving_a_branch_view_keeps_the_cursor_on_the_file(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        each(|broken_first, broken| {
            let root = look_alikes(broken_first, file);
            let table = branch_view_at(&workspace, vcx, root.path());
            put_on(vcx, &table, broken);
            vcx.simulate_keystrokes("ctrl-b");
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, _| !t.is_branch_view() && t.no_reread_in_flight())
            });
            assert_on(vcx, &table, broken);
        });
    });
}

/// `session.json` tells them apart too.
#[gpui::test]
fn the_session_remembers_which_of_them_the_cursor_was_on(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        each(|broken_first, broken| {
            let dir = look_alikes(broken_first, file);
            let table = left_at(&workspace, vcx, dir.path());
            put_on(vcx, &table, broken);
            let left = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
            let tab = left.read_with(vcx, |panel, cx| panel.snapshot(cx).tabs.remove(0));
            assert_eq!(tab.cursor_name, Some(key(broken)));
        });
    });
}

/// Whatever shows a name in a narrow window shows it as it is listed, and
/// not the key the row is found again by.
#[gpui::test]
fn no_key_is_shown_as_a_name(cx: &mut TestAppContext) {
    const LONG: &str = "IMG_20251224_183012_ho\u{FFFD}lid.jpeg";
    const RESULT: &str = "search-path-IMG_20251224_183012_ho\u{FFFD}lid.jpeg";
    let broken = OsStr::from_bytes(b"IMG_20251224_183012_ho\xfflid.jpeg");
    with_workspace(cx, |workspace, vcx| {
        vcx.simulate_resize(gpui::size(px(640.), px(480.)));
        let dir = tempfile::tempdir().unwrap();
        for name in [broken, OsStr::new(LONG)] {
            file(&dir.path().join(name));
        }
        let table = left_at(&workspace, vcx, dir.path());
        for is_broken in [true, false] {
            let key = crate::entry_key::entry_key(LONG, is_broken).into_owned();
            table.update(vcx, |t, cx| t.select_file_by_name(&key, cx));
            vcx.run_until_parked();
            let _ = vcx.update(|window, cx| window.draw(cx));
            vcx.update(|window, cx| {
                let table = table.read(cx);
                assert_eq!(table.cursor_key(cx), Some(key.clone()));
                // Its row has cut it, and the footer has all of it.
                let whole = table.state().read(cx).delegate().cut_name_at_cursor();
                assert_eq!(whole, Some(LONG.into()));
                let long = panel_footer_text(table, cx);
                let (text, _) = footer_text(long.clone(), table, px(2000.), window, cx);
                assert!(text.starts_with(&format!("{LONG} \u{b7} ")), "{text:?}");
                // Just the name, where there is room for no more.
                let room = line_width(&LONG.into(), window);
                let (text, _) = footer_text(long, table, room, window, cx);
                assert_eq!(text, LONG);
            });
        }

        let dialog = open_search_dialog_state(&workspace, vcx);
        dialog.update_in(vcx, |dialog, window, cx| {
            dialog.set_field(0, "IMG*", window, cx);
            dialog.focus_name_field(window, cx);
        });
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| {
            dialog.read_with(vcx, |d, _| d.results().len() == 2)
        });
        vcx.run_until_parked();
        let _ = vcx.update(|window, cx| window.draw(cx));
        assert!(vcx.debug_bounds(RESULT).is_some());
    });
}

/// The header, whose segments are kept from frame to frame, follows from one
/// folder to its look-alike.
#[gpui::test]
fn the_header_leads_to_the_folder_itself(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = look_alikes(true, folder);
        let table = left_at(&workspace, vcx, dir.path());
        for name in [OsStr::from_bytes(BROKEN), OsStr::new(REAL)] {
            let to = dir.path().join(name);
            table.update_in(vcx, |t, window, cx| {
                t.navigate_to_path(to.clone(), window, cx);
            });
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, _| t.local_dir() == Some(to.as_path()))
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            workspace.read_with(vcx, |ws, _| {
                let crumbs = ws.crumbs.borrow()[0].clone().unwrap();
                assert_eq!(crumbs.last(), (REAL, &PanelLocation::Local(to.clone())));
            });
        }
    });
}

/// Two that look the same are one name to a reread, but never the valid one.
#[gpui::test]
fn a_mark_on_one_of_two_broken_names_never_goes_to_the_valid_one(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let names: [&[u8]; 3] = [b"a\xffb", b"a\xfeb", "a\u{FFFD}b".as_bytes()];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            for make in [file, folder] {
                for row in 0..3 {
                    let dir = tempfile::tempdir().unwrap();
                    for ix in order {
                        make(&dir.path().join(OsStr::from_bytes(names[ix])));
                    }
                    let table = left_at(&workspace, vcx, dir.path());
                    vcx.simulate_keystrokes("home down");
                    for _ in 0..row {
                        vcx.simulate_keystrokes("down");
                    }
                    let chosen = table.read_with(vcx, |t, cx| t.cursor_key(cx)).unwrap();
                    vcx.simulate_keystrokes("insert");
                    std::fs::write(dir.path().join("new"), "").unwrap();
                    vcx.simulate_keystrokes("f2");
                    wait_until(vcx, |vcx| {
                        table_names(vcx, &table).contains(&"new".to_string())
                    });
                    // Their keys: both broken ones have the same.
                    assert_eq!(selected_names_of(vcx, &table), [chosen], "{order:?}");
                }
            }
        }
    });
}
