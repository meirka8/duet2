// SPDX-License-Identifier: MIT
//! A file that another program puts in the place of the one the user pointed
//! at is not moved, renamed or changed unasked, and coming back to a folder
//! does not make it the user's choice either (FR-SEL-04).

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;

use super::cursor_nobody_placed::question;
use super::exactly_what_was_chosen::{at, folder, jobs, replace, replace_by_a_folder, with_policy};
use super::fast_keys::{asked_about, dialogs, give_it_time, settle, told};
use super::stale_rows::with_no_confirmation;
use super::*;

/// Opens the dialog for `act` on the left panel's cursor.
fn open(act: &str, workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    match act {
        "copy" => vcx.dispatch_action(CopyDialog),
        "move" => vcx.dispatch_action(MoveDialog),
        "rename" => vcx.dispatch_action(RenameDialog),
        _ => vcx.dispatch_action(AttributesDialog),
    }
    wait_until(vcx, |vcx| !dialogs(workspace, vcx).is_empty());
    // One that took a read takes no Enter for a moment.
    vcx.executor().advance_clock(Duration::from_millis(310));
    if act == "rename" {
        open_rename_dialog_state(workspace, vcx)
            .update_in(vcx, |d, window, cx| d.set_stem_value("new", window, cx));
    } else if act == "attributes" {
        open_attributes_dialog_state(workspace, vcx).update_in(vcx, |d, window, cx| {
            d.set_mode_symbolic_value("rwx------", window, cx);
        });
    }
}

/// Enter does nothing yet, and says `said`; at once again it is not taken;
/// then it is for what is there now.
fn asks_first(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, said: &str) {
    let had = jobs(workspace, vcx);
    told(workspace, vcx);
    press_enter(vcx);
    let mut now = Vec::new();
    wait_until(vcx, |vcx| {
        now.extend(told(workspace, vcx));
        !now.is_empty()
    });
    assert_eq!(now, [said]);
    press_enter(vcx);
    give_it_time(vcx, Duration::from_millis(50));
    assert_eq!(
        jobs(workspace, vcx),
        had,
        "the other half of a double Enter"
    );
    assert_eq!(dialogs(workspace, vcx).len(), 1);
    vcx.executor().advance_clock(Duration::from_millis(310));
    press_enter(vcx);
    wait_until(vcx, |vcx| dialogs(workspace, vcx).is_empty());
    assert_eq!(jobs(workspace, vcx), had + 1);
}

fn mode_of(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// `into` on the right, `dir` on the left.
fn beside(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    dir: &Path,
    into: &Path,
    name: &str,
) -> Entity<FileTable> {
    let right = workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx));
    navigate_panel_to(vcx, &right, into.to_path_buf());
    at(workspace, vcx, dir, name)
}

#[gpui::test]
fn a_replaced_file_is_not_moved_renamed_or_changed_unasked(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        for (act, nothing) in [
            (
                "move",
                "Nothing was moved. Press Enter to move what is there now, Esc to cancel.",
            ),
            (
                "rename",
                "Nothing was renamed. Press Enter to rename what is there now, Esc to cancel.",
            ),
            (
                "attributes",
                "Nothing was changed. Press Enter to change what is there now, Esc to cancel.",
            ),
        ] {
            for before_the_key in [true, false] {
                let (dir, into) = (folder(), tempfile::tempdir().unwrap());
                let a = dir.path().join("a");
                let table = beside(&workspace, vcx, dir.path(), into.path(), "a");
                if before_the_key {
                    // The panel does not hear of it.
                    let _held = crate::file_table::listing_gate::hold(dir.path());
                    replace(&a);
                    open(act, &workspace, vcx);
                } else {
                    open(act, &workspace, vcx);
                    replace(&a);
                }
                let what = "\u{201c}a\u{201d} was replaced since the panel showed it.";
                asks_first(&workspace, vcx, &format!("{what} {nothing}"));
                let theirs =
                    |path: PathBuf| std::fs::read(path).is_ok_and(|text| text == b"someone else's");
                wait_until(vcx, |_| match act {
                    "move" => theirs(into.path().join("a")) && !a.exists(),
                    "rename" => theirs(dir.path().join("new")) && !a.exists(),
                    _ => mode_of(&a) == 0o700,
                });
                drop(table);
                settle(vcx);
            }
        }
    });
}

/// Written to, it is the same file, and Esc leaves the other one alone.
#[gpui::test]
fn a_file_that_was_written_to_is_the_same(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        for act in ["copy", "move", "rename", "attributes"] {
            let (dir, into) = (folder(), tempfile::tempdir().unwrap());
            beside(&workspace, vcx, dir.path(), into.path(), "a");
            let had = jobs(&workspace, vcx);
            open(act, &workspace, vcx);
            std::fs::write(dir.path().join("a"), "more than before").unwrap();
            press_enter(vcx);
            wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());
            assert_eq!(jobs(&workspace, vcx), had + 1, "{act}");
        }
        let (dir, into) = (folder(), tempfile::tempdir().unwrap());
        beside(&workspace, vcx, dir.path(), into.path(), "a");
        let had = jobs(&workspace, vcx);
        open("move", &workspace, vcx);
        replace(&dir.path().join("a"));
        told(&workspace, vcx);
        press_enter(vcx);
        wait_until(vcx, |vcx| !told(&workspace, vcx).is_empty());
        press_escape(vcx);
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        give_it_time(vcx, Duration::from_millis(50));
        assert_eq!(jobs(&workspace, vcx), had);
        assert!(dir.path().join("a").exists());
    });
}

/// A copy takes nothing away: the new file is copied, as an editor may just
/// have saved it. Not a folder or a link in its place.
#[gpui::test]
fn a_copy_goes_on_unless_the_kind_is_another(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        for (kind, now) in [("file", ""), ("folder", "a folder"), ("link", "a link")] {
            let (dir, into) = (folder(), tempfile::tempdir().unwrap());
            let a = dir.path().join("a");
            beside(&workspace, vcx, dir.path(), into.path(), "a");
            open("copy", &workspace, vcx);
            match kind {
                "file" => replace(&a),
                "folder" => replace_by_a_folder(&a),
                _ => {
                    std::fs::remove_file(&a).unwrap();
                    std::os::unix::fs::symlink("b", &a).unwrap();
                }
            }
            if kind == "file" {
                press_enter(vcx);
            } else {
                let said = format!(
                    "\u{201c}a\u{201d} was replaced and is {now} now. Nothing was copied. Press \
                     Enter to copy what is there now, Esc to cancel."
                );
                asks_first(&workspace, vcx, &said);
            }
            let copied = into.path().join("a");
            wait_until(vcx, |_| std::fs::symlink_metadata(&copied).is_ok());
            if kind == "file" {
                wait_until(vcx, |_| {
                    std::fs::read(&copied).is_ok_and(|text| text == b"someone else's")
                });
            }
        }
    });
}

#[gpui::test]
fn several_files_of_which_some_were_replaced(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let (dir, into) = (folder(), tempfile::tempdir().unwrap());
        beside(&workspace, vcx, dir.path(), into.path(), "a");
        vcx.simulate_keystrokes("insert insert insert");
        open("move", &workspace, vcx);
        replace(&dir.path().join("a"));
        replace(&dir.path().join("c"));
        asks_first(
            &workspace,
            vcx,
            "2 of the 3 items were replaced or changed since the panel showed them. Nothing was \
             moved. Press Enter to move what is there now, Esc to cancel.",
        );
        wait_until(vcx, |_| {
            ["a", "b", "c"].map(|name| into.path().join(name).exists()) == [true; 3]
        });
    });
}

#[gpui::test]
fn a_file_that_replaced_one_that_was_cut_stays(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (dir, into) = (folder(), tempfile::tempdir().unwrap());
        let a = dir.path().join("a");
        beside(&workspace, vcx, dir.path(), into.path(), "a");
        vcx.update(|window, _| window.activate_window());
        vcx.simulate_keystrokes("ctrl-x");
        replace(&a);
        vcx.simulate_keystrokes("tab");
        told(&workspace, vcx);
        vcx.simulate_keystrokes("ctrl-v");
        let mut said = Vec::new();
        wait_until(vcx, |vcx| {
            said.extend(told(&workspace, vcx));
            !said.is_empty()
        });
        assert_eq!(
            said,
            [
                "Couldn't paste: \u{201c}a\u{201d} was replaced since it was cut. Nothing was \
                 moved. Cut it again to move the one that is there now."
            ]
        );
        assert_eq!(jobs(&workspace, vcx), 0);
        assert!(a.exists());

        // The panel need not know yet: it reads the folder again.
        vcx.simulate_keystrokes("tab f2");
        settle(vcx);
        vcx.simulate_keystrokes("ctrl-x tab ctrl-v");
        wait_until(vcx, |_| into.path().join("a").exists() && !a.exists());
    });
}

/// The history leads back to a file that is another one by now.
#[gpui::test]
fn the_history_knows_its_file(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for forward in [false, true] {
            let (dir, elsewhere) = (folder(), folder());
            let b = dir.path().join("b");
            if forward {
                at(&workspace, vcx, elsewhere.path(), "c");
            }
            let table = at(&workspace, vcx, dir.path(), "b");
            let (away, back) = if forward {
                ("alt-left", "alt-right")
            } else {
                navigate_panel_to(vcx, &table, elsewhere.path().to_path_buf());
                ("alt-right", "alt-left")
            };
            if forward {
                vcx.simulate_keystrokes(away);
                settle(vcx);
            }
            replace(&b);
            vcx.simulate_keystrokes(back);
            settle(vcx);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("b"));
            // It is no more chosen for having been left and come back to.
            vcx.simulate_keystrokes(away);
            settle(vcx);
            vcx.simulate_keystrokes(back);
            settle(vcx);
            vcx.simulate_keystrokes("f8");
            assert_eq!(asked_about(&workspace, vcx), question("b"));
            let dialog = open_delete_dialog_state(&workspace, vcx);
            assert_eq!(
                dialog.read_with(vcx, |d, _| d.why().to_vec()),
                ["\u{201c}b\u{201d} was replaced since the cursor was put on it."]
            );
            vcx.simulate_keystrokes("escape");
            assert!(b.exists());

            // The same file goes without a word.
            table.update(vcx, |t, cx| t.select_file_by_name("a", cx));
            vcx.simulate_keystrokes(away);
            settle(vcx);
            std::fs::write(dir.path().join("a"), "more than before").unwrap();
            vcx.simulate_keystrokes(back);
            settle(vcx);
            vcx.simulate_keystrokes("f8");
            wait_until(vcx, |_| !dir.path().join("a").exists());
            assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
            settle(vcx);
        }
    });
}

/// The file is gone, and the cursor on the folder that leads to where the tab
/// was: that is not what the user had it on.
#[gpui::test]
fn the_history_says_that_its_file_is_gone(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        navigate_panel_to(vcx, &table, dir.path().join("full"));
        std::fs::remove_file(dir.path().join("b")).unwrap();
        vcx.simulate_keystrokes("alt-left");
        settle(vcx);
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("full"));
        vcx.simulate_keystrokes("f8");
        wait_until(vcx, |vcx| !dialogs(&workspace, vcx).is_empty());
        assert_eq!(asked_about(&workspace, vcx), question("full"));
        assert!(dir.path().join("full/in").exists());
    });
}

/// Up from a folder leads to it, unless another one has its place.
#[gpui::test]
fn going_up_knows_the_folder(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for replaced in [true, false] {
            let dir = folder();
            let full = dir.path().join("full");
            let table = at(&workspace, vcx, dir.path(), "full");
            vcx.simulate_keystrokes("enter");
            settle(vcx);
            assert_eq!(
                table.read_with(vcx, |t, _| t.current_dir().to_path_buf()),
                full
            );
            if replaced {
                let away = tempfile::tempdir().unwrap();
                navigate_panel_to(vcx, &table, away.path().to_path_buf());
                std::fs::rename(&full, dir.path().join("old")).unwrap();
                std::fs::create_dir(&full).unwrap();
                navigate_panel_to(vcx, &table, full.clone());
            }
            vcx.simulate_keystrokes("ctrl-pageup");
            settle(vcx);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("full"));
            vcx.simulate_keystrokes("f8");
            if replaced {
                wait_until(vcx, |vcx| !dialogs(&workspace, vcx).is_empty());
                assert_eq!(asked_about(&workspace, vcx), question("full"));
                assert!(full.exists());
                vcx.simulate_keystrokes("escape");
            } else {
                wait_until(vcx, |_| !full.exists());
            }
        }
    });
}

/// Marks do not come back: F8 would be about a file that was not marked.
#[gpui::test]
fn marks_that_were_left_behind_are_asked_about(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "a");
        vcx.simulate_keystrokes("insert");
        let elsewhere = tempfile::tempdir().unwrap();
        navigate_panel_to(vcx, &table, elsewhere.path().to_path_buf());
        vcx.simulate_keystrokes("alt-left");
        settle(vcx);
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("b"));
        vcx.simulate_keystrokes("f8");
        assert_eq!(asked_about(&workspace, vcx), question("b"));
        let dialog = open_delete_dialog_state(&workspace, vcx);
        assert_eq!(
            dialog.read_with(vcx, |d, _| d.why().to_vec()),
            [
                "The marks were dropped when this folder was left, so this is about the item \
              under the cursor."
            ]
        );
    });
}

const REAL: &str = "m\u{FFFD}m";

fn broken(name: &[u8]) -> &OsStr {
    OsStr::from_bytes(name)
}

/// The auditor's cases for names that look the same.
#[gpui::test]
fn a_mark_on_a_look_alike_that_was_left_deletes_nothing(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for broken_first in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut names = [broken(b"m\xffm"), OsStr::new(REAL)];
            if !broken_first {
                names.reverse();
            }
            for name in names {
                std::fs::write(dir.path().join(name), "").unwrap();
            }
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table = left_active_table(&workspace, vcx);
            let key = crate::entry_key::os_key(broken(b"m\xffm"));
            table.update(vcx, |t, cx| t.select_file_by_name(&key, cx));
            vcx.simulate_keystrokes("insert");
            let elsewhere = tempfile::tempdir().unwrap();
            navigate_panel_to(vcx, &table, elsewhere.path().to_path_buf());
            vcx.simulate_keystrokes("alt-left");
            settle(vcx);
            vcx.simulate_keystrokes("f8");
            give_it_time(vcx, Duration::from_millis(100));
            assert_eq!(jobs(&workspace, vcx), 0);
            assert!(dir.path().join(REAL).exists());
            vcx.simulate_keystrokes("escape");
        }
    });
}

#[gpui::test]
fn the_other_of_two_broken_names_goes_while_the_tab_is_away(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for real_first in [true, false] {
            for row in 1..4 {
                let dir = tempfile::tempdir().unwrap();
                let mut names = [OsStr::new(REAL), broken(b"m\xffm"), broken(b"m\xfem")];
                if !real_first {
                    names.reverse();
                }
                for name in names {
                    std::fs::write(dir.path().join(name), "").unwrap();
                }
                focus_left_panel_at(&workspace, vcx, dir.path());
                let table = left_active_table(&workspace, vcx);
                vcx.simulate_keystrokes("home");
                for _ in 0..row {
                    vcx.simulate_keystrokes("down");
                }
                let on = table.read_with(vcx, |t, cx| t.cursor_key(cx)).unwrap();
                if on == REAL {
                    continue;
                }
                let elsewhere = tempfile::tempdir().unwrap();
                navigate_panel_to(vcx, &table, elsewhere.path().to_path_buf());
                std::fs::remove_file(dir.path().join(broken(b"m\xffm"))).unwrap();
                vcx.simulate_keystrokes("alt-left");
                settle(vcx);
                vcx.simulate_keystrokes("f8");
                give_it_time(vcx, Duration::from_millis(100));
                assert_eq!(jobs(&workspace, vcx), 0);
                assert!(dir.path().join(REAL).exists());
                assert!(dir.path().join(broken(b"m\xfem")).exists());
                vcx.simulate_keystrokes("escape");
            }
        }
    });
}

#[gpui::test]
fn up_from_a_folder_with_a_look_alike_is_onto_it(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for broken_first in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().join("d\u{FFFD}");
            let other = dir.path().join(broken(b"d\xff"));
            let mut both = [&other, &real];
            if !broken_first {
                both.reverse();
            }
            for path in both {
                std::fs::create_dir(path).unwrap();
                std::fs::write(path.join("in"), "").unwrap();
            }
            let table = at(&workspace, vcx, dir.path(), "d\u{FFFD}");
            vcx.simulate_keystrokes("enter");
            settle(vcx);
            vcx.simulate_keystrokes("ctrl-pageup");
            settle(vcx);
            let on = table.read_with(vcx, |t, cx| t.cursor_key(cx));
            assert_eq!(on.as_deref(), Some("d\u{FFFD}"));
            vcx.simulate_keystrokes("f8");
            wait_until(vcx, |_| !real.exists());
            assert!(other.join("in").exists());
            settle(vcx);
        }
    });
}

/// `d\xff/f` marked in search results, read again: F8 is about nothing else
/// without a question.
#[gpui::test]
fn a_marked_result_in_a_broken_folder_is_not_another(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        for with_real in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let in_broken = dir.path().join(broken(b"d\xff")).join("f");
            let in_real = dir.path().join("d\u{FFFD}").join("f");
            let plain = dir.path().join("f");
            for file in [&in_broken, &in_real, &plain] {
                if with_real || *file != in_real {
                    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                    std::fs::write(file, "").unwrap();
                }
            }
            focus_left_panel_at(&workspace, vcx, dir.path());
            let dialog = open_search_dialog_state(&workspace, vcx);
            run_search(vcx, &dialog, "f", "");
            vcx.dispatch_action(crate::search_dialog::SearchFeedToPanel);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.search_dialog.is_none())
            });
            settle(vcx);
            let table = left_active_table(&workspace, vcx);
            let row = crate::entry_key::entry_key("d\u{FFFD}/f", true).into_owned();
            table.update(vcx, |t, cx| t.select_file_by_name(&row, cx));
            assert_eq!(table.read_with(vcx, |t, cx| t.cursor_key(cx)), Some(row));
            vcx.simulate_keystrokes("insert");
            vcx.simulate_keystrokes("f2");
            settle(vcx);
            vcx.simulate_keystrokes("f8");
            give_it_time(vcx, Duration::from_millis(100));
            assert_eq!(jobs(&workspace, vcx), 0);
            for file in [&in_broken, &plain] {
                assert!(file.exists(), "{file:?}");
            }
            assert_eq!(in_real.exists(), with_real);
            vcx.simulate_keystrokes("escape");
        }
    });
}

/// Enter on what a search found in a folder whose name is not valid leads to
/// that folder in the one it is in, F3 names the folder, and the session is
/// saved from there, and from the folder itself too.
#[gpui::test]
fn a_result_in_a_broken_folder(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        let below = dir.path().join("x").join(broken(b"d\xff"));
        std::fs::create_dir_all(below.join("e")).unwrap();
        std::fs::write(below.join("e/f.txt"), "").unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        let dialog = open_search_dialog_state(&workspace, vcx);
        run_search(vcx, &dialog, "f.txt", "");
        vcx.simulate_keystrokes("f3");
        vcx.run_until_parked();
        assert!(workspace.read_with(vcx, |ws, _| ws.viewer.is_none()));
        let said = dialog.read_with(vcx, |d, _| d.form_error().map(str::to_string));
        assert_eq!(
            said.as_deref(),
            Some(
                "The name of the folder \u{201c}d\u{FFFD}\u{201d} is not valid text (UTF-8), so \
                 Duet can\u{2019}t view what is in it."
            )
        );
        told(&workspace, vcx);
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.search_dialog.is_none())
        });
        settle(vcx);
        assert_eq!(
            told(&workspace, vcx),
            [
                "The name of the folder \u{201c}d\u{FFFD}\u{201d} is not valid text (UTF-8), so \
                 Duet can\u{2019}t open it. Rename it in a terminal first."
            ]
        );
        let table = left_active_table(&workspace, vcx);
        let place = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, cx| {
                (t.current_dir().to_path_buf(), t.cursor_key(cx))
            })
        };
        let there = (
            dir.path().join("x"),
            Some(crate::entry_key::os_key(broken(b"d\xff"))),
        );
        assert_eq!(place(vcx), there);

        table.update_in(vcx, |t, window, cx| {
            t.navigate_to_path(below.join("e"), window, cx);
        });
        let left = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        let tab = left.read_with(vcx, |panel, cx| panel.snapshot(cx).tabs.remove(0));
        assert_eq!((tab.dir, tab.cursor_name), there);
    });
}

#[test]
fn which_name_is_not_valid() {
    use crate::file_table::refused_name;
    for (name, said) in [
        ("m\u{FFFD}", "The name of \u{201c}m\u{FFFD}\u{201d} "),
        ("d/m\u{FFFD}", "The name of \u{201c}d/m\u{FFFD}\u{201d} "),
        ("d\u{FFFD}/m\u{FFFD}", "The name of \u{201c}d\u{FFFD}/m"),
        (
            "a/d\u{FFFD}/m",
            "The name of the folder \u{201c}d\u{FFFD}\u{201d} ",
        ),
    ] {
        assert!(refused_name(name).starts_with(said), "{name}");
    }
}

/// The cursor moved, and the app closed or quit at once: the session has it.
#[gpui::test]
fn the_last_move_of_the_cursor_is_saved(cx: &mut TestAppContext) {
    for close in [true, false] {
        with_workspace(cx, |workspace, vcx| {
            let dir = folder();
            at(&workspace, vcx, dir.path(), "a");
            let (writer, path) = workspace.read_with(vcx, |ws, _| {
                (ws.state_writer.clone().unwrap(), ws.session_path.clone())
            });
            vcx.simulate_keystrokes("end");
            if close {
                assert!(vcx.simulate_close());
            } else {
                vcx.cx.update(|cx| cx.shutdown());
            }
            assert!(writer.flush_timeout(Duration::from_secs(5)));
            let saved = std::fs::read_to_string(path.unwrap()).unwrap();
            assert!(saved.contains("\"cursor_name\": \"c\""), "{saved}");
        });
    }
}

/// Down goes on from the row that was clicked, or from the cursor's, after a
/// middle click as after a left one.
#[gpui::test]
fn the_cursor_keys_work_after_a_middle_click(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = folder();
        for button in [gpui::MouseButton::Left, gpui::MouseButton::Middle] {
            let table = at(&workspace, vcx, dir.path(), "a");
            let _ = vcx.update(|window, cx| window.draw(cx));
            let panel = vcx.debug_bounds("workspace-left-panel").unwrap();
            let on_list = gpui::point(panel.left() + px(60.), panel.top() + panel.size.height / 2.);
            vcx.simulate_mouse_down(on_list, button, gpui::Modifiers::default());
            vcx.simulate_mouse_up(on_list, button, gpui::Modifiers::default());
            let _ = vcx.update(|window, cx| window.draw(cx));
            table.update(vcx, |t, cx| t.select_file_by_name("a", cx));
            vcx.simulate_keystrokes("down");
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("b"), "{button:?}");
            vcx.simulate_keystrokes("down");
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("c"), "{button:?}");
        }
    });
}
