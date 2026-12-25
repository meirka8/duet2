// SPDX-License-Identifier: MIT
//! What is deleted is exactly what the user saw and chose (FR-SEL-04): not
//! behind something that covers the panels, not another file under the same
//! name, not what is listed under a name that is not its own, and not more
//! files because a key was held down.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use super::cursor_nobody_placed::{after_tab_change, question};
use super::fast_keys::{asked_about, dialogs, give_it_time, settle, told};
use super::stale_rows::with_no_confirmation;
use super::*;

const FILE_KEYS: [&str; 8] = [
    "f8",
    "delete",
    "shift-delete",
    "shift-f8",
    "f5",
    "f6",
    "shift-f6",
    "ctrl-a",
];

/// The files `a` to `c`, a folder `full` with something in it, and `empty`.
pub(super) fn folder() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("empty")).unwrap();
    std::fs::create_dir(dir.path().join("full")).unwrap();
    for name in ["full/in", "a", "b", "c"] {
        std::fs::write(dir.path().join(name), name).unwrap();
    }
    dir
}

/// `dir` on the left, the cursor on `name`.
pub(super) fn at(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    dir: &Path,
    name: &str,
) -> Entity<FileTable> {
    focus_left_panel_at(workspace, vcx, dir);
    let table = left_active_table(workspace, vcx);
    table.update(vcx, |t, cx| t.select_file_by_name(name, cx));
    assert_eq!(cursor_of(vcx, &table).as_deref(), Some(name));
    table
}

pub(super) fn with_policy(
    cx: &mut TestAppContext,
    policy: &str,
    f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext),
) {
    let settings = delete_settings("permanent", policy, true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| f(workspace, vcx));
}

pub(super) fn jobs(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> usize {
    workspace.read_with(vcx, |ws, _| ws.queue.snapshot().len())
}

/// `file` is another one, of the same name.
pub(super) fn replace(file: &Path) {
    let new = file.with_file_name(".new");
    std::fs::write(&new, "someone else's").unwrap();
    std::fs::rename(&new, file).unwrap();
}

/// `file` becomes a folder with something in it.
pub(super) fn replace_by_a_folder(file: &Path) {
    std::fs::remove_file(file).unwrap();
    std::fs::create_dir(file).unwrap();
    std::fs::write(file.join("in"), "").unwrap();
}

fn hold(vcx: &mut VisualTestContext, key: &str) {
    vcx.simulate_event(gpui::KeyDownEvent {
        keystroke: gpui::Keystroke::parse(key).unwrap(),
        is_held: true,
    });
}

fn replaced_text(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Option<String> {
    let dialog = workspace.read_with(vcx, |ws, _| ws.delete_dialog.clone())?;
    dialog.read_with(vcx, |d, _| d.replaced_text())
}

/// Something covers the panels: the file keys do nothing to what is behind.
#[gpui::test]
fn file_keys_do_not_reach_behind_what_covers_the_panels(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "a");
        for (name, open) in [
            ("the operation manager", "ctrl-o"),
            ("the hotlist", "ctrl-d"),
            ("the palette", "ctrl-shift-p"),
            ("the viewer", "f3"),
        ] {
            vcx.simulate_keystrokes(open);
            let covered = |vcx: &mut VisualTestContext| {
                workspace.read_with(vcx, |ws, _| ws.an_overlay_is_open())
            };
            assert!(covered(vcx), "{name} opens");
            for key in FILE_KEYS {
                vcx.simulate_keystrokes(key);
                let mut open = dialogs(&workspace, vcx);
                open.retain(|dialog| *dialog != "viewer");
                assert_eq!(open, Vec::<&str>::new(), "{name}, {key}");
            }
            give_it_time(vcx, Duration::from_millis(50));
            assert_eq!(jobs(&workspace, vcx), 0, "{name}");
            assert!(dir.path().join("a").exists(), "{name}");
            if covered(vcx) {
                vcx.simulate_keystrokes("escape");
            }
            wait_until(vcx, |vcx| !covered(vcx));
        }
        // And without one they do.
        vcx.simulate_keystrokes("f8");
        wait_until(vcx, |_| !dir.path().join("a").exists());
    });
}

/// The same for "Open with", which looks its programs up first.
#[gpui::test]
fn file_keys_do_not_reach_behind_open_with(cx: &mut TestAppContext) {
    let settings = delete_settings("permanent", "never", true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, data_dir| {
        let _fixture = OpenerFixture::install(data_dir, vcx);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "x").unwrap();
        at(&workspace, vcx, dir.path(), "note.txt");
        vcx.dispatch_action(OpenWith);
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.open_with.is_some())
        });
        for key in FILE_KEYS {
            vcx.simulate_keystrokes(key);
        }
        give_it_time(vcx, Duration::from_millis(50));
        assert_eq!(jobs(&workspace, vcx), 0);
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        assert!(dir.path().join("note.txt").exists());
    });
}

/// Shift+Delete is "cut" in a text field, and Delete is the field's too. F8
/// from the command line is about the panel, as in Total Commander.
#[gpui::test]
fn delete_in_the_command_line_is_not_for_the_panel(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "a");
        workspace.update_in(vcx, |ws, window, cx| {
            ws.focus_command_line(false, window, cx)
        });
        vcx.simulate_input("ls");
        for key in ["shift-delete", "delete", "home", "shift-delete"] {
            vcx.simulate_keystrokes(key);
        }
        give_it_time(vcx, Duration::from_millis(50));
        assert_eq!(jobs(&workspace, vcx), 0);
        assert!(dir.path().join("a").exists());
        vcx.simulate_keystrokes("f8");
        wait_until(vcx, |_| !dir.path().join("a").exists());
    });
}

/// The panel has not heard yet that the file is a folder now, or another
/// file: no policy lets it go without a word about that.
#[gpui::test]
fn what_the_panel_has_not_heard_of_yet_is_not_deleted_unasked(cx: &mut TestAppContext) {
    for policy in ["never", "non_empty_dirs"] {
        with_policy(cx, policy, |workspace, vcx| {
            let dir = folder();
            let a = dir.path().join("a");
            at(&workspace, vcx, dir.path(), "a");
            // At once: the panel gets no chance to hear of it.
            workspace.update_in(vcx, |ws, window, cx| {
                replace_by_a_folder(&a);
                ws.open_delete_dialog(false, window, cx);
            });
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["delete"]);
            assert_eq!(asked_about(&workspace, vcx), question("a"));
            assert_eq!(
                replaced_text(&workspace, vcx).unwrap(),
                "\u{201c}a\u{201d} is now a folder. Deleting it removes everything in it. Press \
                 Enter to delete it, Esc to keep it."
            );
            // An Enter on its way is not the answer.
            vcx.dispatch_action(ConfirmDelete);
            give_it_time(vcx, Duration::from_millis(50));
            assert!(a.join("in").exists(), "{policy}");
            vcx.executor().advance_clock(Duration::from_millis(310));
            vcx.dispatch_action(ConfirmDelete);
            wait_until(vcx, |_| !a.exists());

            let b = dir.path().join("b");
            at(&workspace, vcx, dir.path(), "b");
            workspace.update_in(vcx, |ws, window, cx| {
                replace(&b);
                ws.open_delete_dialog(false, window, cx);
            });
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["delete"]);
            assert!(
                replaced_text(&workspace, vcx)
                    .unwrap()
                    .contains("was replaced")
            );
            assert!(b.exists());
        });
    }
}

/// The question itself is about what the panel showed.
#[gpui::test]
fn the_question_is_about_the_file_the_panel_showed(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        let a = dir.path().join("a");
        at(&workspace, vcx, dir.path(), "a");
        workspace.update_in(vcx, |ws, window, cx| {
            replace_by_a_folder(&a);
            ws.open_delete_dialog(false, window, cx);
        });
        vcx.dispatch_action(ConfirmDelete);
        wait_until(vcx, |vcx| replaced_text(&workspace, vcx).is_some());
        let said = replaced_text(&workspace, vcx).unwrap();
        assert!(said.contains("is now a folder"), "{said}");
        assert!(a.join("in").exists());
    });
}

/// A folder that was empty when the question was asked, and is not when it
/// is answered.
#[gpui::test]
fn a_folder_filled_behind_the_dialog_is_asked_about_again(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        let empty = dir.path().join("empty");
        at(&workspace, vcx, dir.path(), "empty");
        vcx.simulate_keystrokes("f8");
        let dialog = open_delete_dialog_state(&workspace, vcx);
        assert_eq!(dialog.read_with(vcx, |d, _| d.warning_text()), None);
        std::fs::write(empty.join("in"), "").unwrap();
        vcx.dispatch_action(ConfirmDelete);
        wait_until(vcx, |vcx| replaced_text(&workspace, vcx).is_some());
        assert_eq!(
            replaced_text(&workspace, vcx).unwrap(),
            "\u{201c}empty\u{201d} is no longer empty. Press Enter to delete it with everything \
             in it, Esc to keep it."
        );
        assert!(empty.join("in").exists());
        vcx.executor().advance_clock(Duration::from_millis(310));
        vcx.dispatch_action(ConfirmDelete);
        wait_until(vcx, |_| !empty.exists());

        // One said to be full at once goes with one Enter.
        at(&workspace, vcx, dir.path(), "full");
        vcx.simulate_keystrokes("f8");
        let dialog = open_delete_dialog_state(&workspace, vcx);
        assert!(dialog.read_with(vcx, |d, _| d.warning_text()).is_some());
        vcx.dispatch_action(ConfirmDelete);
        wait_until(vcx, |_| !dir.path().join("full").exists());
    });
    with_policy(cx, "never", |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "full");
        vcx.simulate_keystrokes("f8");
        wait_until(vcx, |_| !dir.path().join("full").exists());
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
    });
}

/// The panel has read the folder again since the file was replaced: the
/// name under the cursor is the same, the file is not.
#[gpui::test]
fn a_replaced_file_the_panel_shows_already_is_asked_about(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        wait_for_watch(vcx, &table, dir.path());
        // Written to, it is the same file.
        std::fs::write(dir.path().join("b"), "more than before").unwrap();
        settle(vcx);
        let chosen = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, cx| t.file_targets(cx).are_the_users_choice())
        };
        assert!(chosen(vcx));
        replace(&dir.path().join("b"));
        wait_until_live(vcx, |vcx| !chosen(vcx));
        vcx.simulate_keystrokes("f8");
        assert_eq!(asked_about(&workspace, vcx), question("b"));
        let why = open_delete_dialog_state(&workspace, vcx).read_with(vcx, |d, _| d.why().to_vec());
        assert_eq!(
            why,
            ["\u{201c}b\u{201d} was replaced since the cursor was put on it."]
        );
        vcx.simulate_keystrokes("escape");

        // The same for a marked one; the tab opened again keeps it for the
        // cursor.
        table.update(vcx, |t, cx| t.select_file_by_name("c", cx));
        vcx.simulate_keystrokes("space");
        replace(&dir.path().join("c"));
        wait_until_live(vcx, |vcx| !chosen(vcx));
        vcx.simulate_keystrokes("f8");
        assert_eq!(asked_about(&workspace, vcx), question("c"));
        assert!(dir.path().join("c").exists());
    });
}

/// A tab closed, and the file under its cursor replaced before it is opened
/// again.
#[gpui::test]
fn a_reopened_tab_knows_its_file(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "b");
        after_tab_change(&workspace, vcx, |p, window, cx| {
            p.duplicate_active(window, cx);
        });
        after_tab_change(&workspace, vcx, |p, window, cx| p.close_active(window, cx));
        replace(&dir.path().join("b"));
        let table = after_tab_change(&workspace, vcx, |p, window, cx| {
            p.reopen_closed(window, cx);
        });
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("b"));
        vcx.simulate_keystrokes("f8");
        assert_eq!(asked_about(&workspace, vcx), question("b"));
        assert!(dir.path().join("b").exists());
    });
}

/// A name that is not UTF-8 is listed as another one, which may even be
/// there: no command acts on either by mistake.
#[gpui::test]
fn files_with_undecodable_names_are_left_alone(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let bytes = dir.path().join(OsStr::from_bytes(b"x\xff"));
        let literal = dir.path().join("x\u{FFFD}");
        std::fs::write(&bytes, "bytes").unwrap();
        std::fs::write(&literal, "literal").unwrap();
        let table = at(&workspace, vcx, dir.path(), "x\u{FFFD}");
        let rows: Vec<(usize, bool)> = table.read_with(vcx, |t, cx| {
            let delegate = t.state().read(cx).delegate();
            (0..delegate.display_rows_count())
                .filter(|row| delegate.display_row_name(*row).as_deref() == Some("x\u{FFFD}"))
                .map(|row| {
                    let model = delegate.model();
                    let ix = model.order()[delegate.model_row(row).unwrap()];
                    let id = duet_types::EntryId::new(ix);
                    (row, model.entries().flags(id).name_lossy())
                })
                .collect()
        });
        assert_eq!(rows.len(), 2);
        let row = |lossy| rows.iter().find(|row| row.1 == lossy).unwrap().0;

        table.update(vcx, |t, cx| t.move_cursor_to(row(true), cx));
        for key in FILE_KEYS
            .into_iter()
            .chain(["f3", "enter", "ctrl-pagedown"])
        {
            vcx.simulate_keystrokes(key);
            assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new(), "{key}");
            assert!(
                !workspace.read_with(vcx, |ws, _| ws.an_overlay_is_open()),
                "{key}"
            );
        }
        let said = table.read_with(vcx, |t, cx| t.refuse_lossy_names(false, cx));
        assert_eq!(
            said.unwrap(),
            "The name of \u{201c}x\u{FFFD}\u{201d} is not valid text (UTF-8), so Duet can\u{2019}t \
             work with it; nothing was done. Rename it in a terminal first."
        );
        // Marked with others.
        table.update(vcx, |t, cx| {
            t.state().update(cx, |s, _| s.delegate_mut().select_all())
        });
        vcx.simulate_keystrokes("f8");
        give_it_time(vcx, Duration::from_millis(50));
        assert_eq!(jobs(&workspace, vcx), 0);
        table.update(vcx, |t, cx| {
            t.state().update(cx, |s, _| s.delegate_mut().deselect_all())
        });

        // One that is really called so is a file like any other.
        table.update(vcx, |t, cx| t.move_cursor_to(row(false), cx));
        vcx.simulate_keystrokes("f8");
        wait_until(vcx, |_| !literal.exists());
        assert_eq!(std::fs::read(&bytes).unwrap(), b"bytes");
    });
}

/// F8 held down deletes one file; released and pressed again, the next one.
#[gpui::test]
fn f8_held_down_is_one_f8(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "a");
        wait_for_watch(vcx, &table, dir.path());
        vcx.simulate_keystrokes("f8");
        for key in ["f8", "delete", "shift-f8", "shift-delete"] {
            for _ in 0..5 {
                hold(vcx, key);
                settle(vcx);
            }
        }
        assert!(!dir.path().join("a").exists());
        assert!(dir.path().join("b").exists() && dir.path().join("c").exists());
        assert_eq!(jobs(&workspace, vcx), 1);
        assert_eq!(told(&workspace, vcx), Vec::<String>::new());
        vcx.simulate_keystrokes("f8");
        wait_until(vcx, |_| !dir.path().join("b").exists());
    });
}

/// Enter held down answers no question, however long.
#[gpui::test]
fn enter_held_down_answers_nothing(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "a");
        vcx.simulate_keystrokes("f8");
        let dialog = open_delete_dialog_state(&workspace, vcx);
        wait_until(vcx, |vcx| dialog.read_with(vcx, |d, _| d.has_looked()));
        replace(&dir.path().join("a"));
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| replaced_text(&workspace, vcx).is_some());
        for _ in 0..20 {
            vcx.executor().advance_clock(Duration::from_millis(100));
            hold(vcx, "enter");
        }
        give_it_time(vcx, Duration::from_millis(50));
        assert!(dir.path().join("a").exists());
        assert_eq!(
            dialog.read_with(vcx, |d, _| d.hint()),
            "Press Enter again to confirm, Esc to cancel"
        );
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |_| !dir.path().join("a").exists());
    });
}

/// Ctrl+Q does nothing behind a dialog, and works again after it.
#[gpui::test]
fn quick_view_does_not_change_behind_a_dialog(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "a");
        let on =
            |vcx: &mut VisualTestContext| workspace.read_with(vcx, |ws, _| ws.quick_view.is_some());
        for expected in [false, true] {
            vcx.simulate_keystrokes("f8");
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["delete"]);
            vcx.simulate_keystrokes("ctrl-q");
            assert_eq!(on(vcx), expected);
            vcx.simulate_keystrokes("escape");
            assert_eq!(on(vcx), expected);
            vcx.simulate_keystrokes("ctrl-q");
            assert_eq!(on(vcx), !expected);
        }
    });
}

/// The folder a name that is not UTF-8 stands for is not its neighbour that
/// is really called so.
#[gpui::test]
fn an_undecodable_folder_is_not_opened_in_the_other_panel(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = folder();
        std::fs::create_dir(dir.path().join(OsStr::from_bytes(b"x\xff"))).unwrap();
        let table = at(&workspace, vcx, dir.path(), "a");
        let key = crate::entry_key::entry_key("x\u{FFFD}", true).into_owned();
        table.update(vcx, |t, cx| t.select_file_by_name(&key, cx));
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("x\u{FFFD}"));
        let right = workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx));
        let before = right.read_with(vcx, |t, _| t.location().clone());
        // Appears only now, so that there is one row of the name.
        std::fs::create_dir(dir.path().join("x\u{FFFD}")).unwrap();
        vcx.simulate_keystrokes("ctrl-right");
        assert!(right.read_with(vcx, |t, _| *t.location() == before));
        table.update(vcx, |t, cx| t.select_file_by_name("full", cx));
        vcx.simulate_keystrokes("ctrl-right");
        assert_eq!(
            right.read_with(vcx, |t, _| t.location().path_text()),
            dir.path().join("full").to_string_lossy()
        );
    });
}

/// The user copies `new/a` over the `a` under the other panel's cursor, or
/// marked there: the new one is theirs, and goes unasked.
#[gpui::test]
fn what_the_user_copied_there_is_their_choice(cx: &mut TestAppContext) {
    let settings = delete_settings("permanent", "never", true).replace(
        "[trash]",
        "default_conflict_policy = \"overwrite\"\n\n[trash]",
    );
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| {
        for (marked, branch) in [(false, false), (true, false), (false, true), (true, true)] {
            let what = format!("marked {marked}, branch view {branch}");
            let dir = folder();
            let new = tempfile::tempdir().unwrap();
            std::fs::write(new.path().join("a"), "the user's own").unwrap();
            let right = workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx));
            navigate_panel_to(vcx, &right, new.path().to_path_buf());
            let table = at(&workspace, vcx, dir.path(), "a");
            if branch {
                vcx.simulate_keystrokes("ctrl-b");
                settle(vcx);
                table.update(vcx, |t, cx| t.select_file_by_name("a", cx));
            }
            if marked {
                vcx.simulate_keystrokes("insert");
            }
            vcx.simulate_keystrokes("tab");
            right.update(vcx, |t, cx| t.select_file_by_name("a", cx));
            vcx.simulate_keystrokes("f5");
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["copy/move"]);
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            let a = dir.path().join("a");
            wait_until(vcx, |_| std::fs::read(&a).unwrap() == b"the user's own");
            settle(vcx);
            vcx.simulate_keystrokes("tab");
            let why = table.read_with(vcx, |t, cx| t.file_targets(cx).why());
            assert_eq!(why, Vec::<String>::new(), "{what}");
            // Another program's is not.
            replace(&a);
            vcx.simulate_keystrokes("f2");
            settle(vcx);
            let why = table.read_with(vcx, |t, cx| t.file_targets(cx).why());
            assert_eq!(why.len(), 1, "{what}");
            if branch {
                vcx.simulate_keystrokes("ctrl-b");
                settle(vcx);
            }
        }
    });
}

/// Text in the symbolic field that is no mode is refused, whether or not the
/// octal field above it says what it said when the dialog opened.
#[gpui::test]
fn a_mode_that_makes_no_sense_is_refused(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "a");
        for several in [false, true] {
            if several {
                vcx.simulate_keystrokes("insert insert");
            }
            vcx.simulate_keystrokes("ctrl-a");
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["attributes"]);
            vcx.executor().advance_clock(Duration::from_millis(310));
            let dialog = workspace.read_with(vcx, |ws, _| ws.attributes_dialog.clone().unwrap());
            let mode = |vcx: &mut VisualTestContext, text: &str| {
                dialog.update_in(vcx, |d, window, cx| {
                    d.set_mode_symbolic_value(text, window, cx);
                });
            };
            mode(vcx, "rwxr-xr");
            told(&workspace, vcx);
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            assert_eq!(
                dialogs(&workspace, vcx),
                ["attributes"],
                "several: {several}"
            );
            assert_eq!(told(&workspace, vcx), Vec::<String>::new());
            assert_eq!(
                dialog.update(vcx, |d, _| d.planning().failure().map(str::to_string)),
                Some(
                    "\u{201c}rwxr-xr\u{201d} isn't a valid symbolic permission value (nine \
                     characters, e.g. rwxr-xr-x)."
                        .to_string()
                )
            );
            assert_eq!(jobs(&workspace, vcx), usize::from(several));

            mode(vcx, "rwxr-x---");
            vcx.run_until_parked();
            assert!(dialog.update(vcx, |d, _| d.planning().failure().is_none()));
            vcx.executor().advance_clock(Duration::from_millis(310));
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());
            wait_until(vcx, |_| {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = |name| {
                    std::fs::metadata(dir.path().join(name))
                        .unwrap()
                        .permissions()
                };
                mode("a").mode() & 0o777 == 0o750 && (!several || mode("b").mode() & 0o777 == 0o750)
            });
            settle(vcx);
        }
    });
}

/// F8, then Esc: the cursor's next file is what it is when it comes to it.
#[gpui::test]
fn a_cancelled_question_leaves_no_expectation(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "a");
        let expects = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, cx| t.state().read(cx).delegate().expects_next())
        };
        for key in ["f8", "f6"] {
            vcx.simulate_keystrokes(key);
            wait_until(vcx, |vcx| !dialogs(&workspace, vcx).is_empty());
            assert!(expects(vcx), "{key}");
            vcx.simulate_keystrokes("escape");
            wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());
            assert!(!expects(vcx), "{key}");
        }
    });
}

/// Nor in a dialog with text fields. (Several files, so that the fields are
/// empty: a key press in one with text in it panics in gpui's test platform.)
#[gpui::test]
fn enter_held_down_in_a_text_field_answers_nothing(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "a");
        vcx.simulate_keystrokes("insert insert ctrl-a");
        wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["attributes"]);
        vcx.executor().advance_clock(Duration::from_millis(310));
        for _ in 0..3 {
            hold(vcx, "enter");
            assert_eq!(dialogs(&workspace, vcx), ["attributes"]);
        }
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());
        assert_eq!(jobs(&workspace, vcx), 0, "nothing edited");
    });
}

/// The user's copy is there, and another program replaces it before the panel
/// has read the folder again: that one is not theirs, whatever its time.
#[gpui::test]
fn what_replaced_the_users_copy_is_not_their_choice(cx: &mut TestAppContext) {
    let settings = delete_settings("permanent", "never", true).replace(
        "[trash]",
        "default_conflict_policy = \"overwrite\"\n\n[trash]",
    );
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| {
        for (marked, old) in [(false, false), (false, true), (true, false), (true, true)] {
            let dir = folder();
            let new = tempfile::tempdir().unwrap();
            std::fs::write(new.path().join("a"), "the user's own").unwrap();
            let right = workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx));
            navigate_panel_to(vcx, &right, new.path().to_path_buf());
            let table = at(&workspace, vcx, dir.path(), "a");
            if marked {
                vcx.simulate_keystrokes("insert");
            }
            vcx.simulate_keystrokes("tab");
            right.update(vcx, |t, cx| t.select_file_by_name("a", cx));
            let held = crate::file_table::listing_gate::hold(dir.path());
            vcx.simulate_keystrokes("f5");
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["copy/move"]);
            let before = jobs(&workspace, vcx);
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            wait_until(vcx, |vcx| {
                let jobs = workspace.read_with(vcx, |ws, _| ws.queue.snapshot());
                let over =
                    |job: &duet_ops::Job| matches!(job.state, duet_ops::JobState::Terminal { .. });
                jobs.len() > before && jobs.iter().all(over)
            });
            let a = dir.path().join("a");
            assert_eq!(std::fs::read(&a).unwrap(), b"the user's own");
            let foreign = new.path().join("foreign");
            std::fs::write(&foreign, "PRECIOUS").unwrap();
            if old {
                let then = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
                let file = std::fs::File::open(&foreign).unwrap();
                file.set_modified(then).unwrap();
            }
            std::fs::rename(&foreign, &a).unwrap();
            drop(held);
            settle(vcx);
            vcx.simulate_keystrokes("tab");
            let why = table.read_with(vcx, |t, cx| t.file_targets(cx).why());
            assert_eq!(why.len(), 1, "marked {marked}, old {old}: {why:?}");
            vcx.simulate_keystrokes("f8");
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["delete"]);
            assert_eq!(std::fs::read(&a).unwrap(), b"PRECIOUS");
            vcx.simulate_keystrokes("escape");
        }
    });
}

/// The user's copy over `a` would skip it, and has not come to it yet: what
/// another program puts there is not the user's.
#[gpui::test]
fn a_job_that_has_not_written_a_file_does_not_make_it_the_users(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let new = tempfile::tempdir().unwrap();
        std::fs::write(new.path().join("a"), "own").unwrap();
        let big = std::fs::File::create(new.path().join("big")).unwrap();
        big.set_len(512 << 20).unwrap();
        let table = at(&workspace, vcx, dir.path(), "a");
        let a = dir.path().join("a");
        let vpath = |path: &Path| crate::file_table::local_vpath(path).unwrap();
        let copy = |name: &str, dest: &Path, size| duet_ops::Step::CopyFile {
            source: vpath(&new.path().join(name)),
            dest: vpath(dest),
            size,
            conflict: None,
        };
        let steps = vec![
            copy("big", &new.path().join("big 2"), 512 << 20),
            copy("a", &a, 3),
        ];
        let options = duet_ops::PlanOptions {
            default_conflict: duet_ops::ConflictPolicy::Skip,
            ..Default::default()
        };
        let queue = workspace.read_with(vcx, |ws, _| ws.queue.clone());
        let job = queue.enqueue(
            duet_ops::JobKind::Copy,
            duet_ops::Plan::new(steps, options),
            0,
            Arc::new(duet_vfs::LocalFs),
            new.path().join("state"),
            1,
            None,
        );
        let over = |queue: &QueueManager| {
            matches!(
                queue.job(job).unwrap().state,
                duet_ops::JobState::Terminal { .. }
            )
        };
        // Should it be over already, it has skipped `a`: the same again.
        wait_until(vcx, |_| queue.pause(job).is_ok() || over(&queue));
        replace(&a);
        vcx.simulate_keystrokes("f2");
        settle(vcx);
        let why = table.read_with(vcx, |t, cx| t.file_targets(cx).why());
        assert_eq!(why.len(), 1, "{why:?}");
        vcx.simulate_keystrokes("f8");
        wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["delete"]);
        assert!(a.exists());
        let _ = queue.cancel(job);
        wait_until(vcx, |_| over(&queue));
    });
}

/// A folder and all that is in it, only the time edited: a private file
/// inside stays private. With nothing edited the dialog says so.
#[gpui::test]
fn permissions_that_were_not_edited_stay_as_they_are(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        let inside = dir.path().join("full");
        let secret = inside.join("secret");
        std::fs::write(&secret, "k").unwrap();
        let set = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        set(&inside, 0o755);
        set(&secret, 0o600);
        at(&workspace, vcx, dir.path(), "full");
        let open = |vcx: &mut VisualTestContext| {
            vcx.simulate_keystrokes("ctrl-a");
            wait_until(vcx, |vcx| dialogs(&workspace, vcx) == ["attributes"]);
            vcx.executor().advance_clock(Duration::from_millis(310));
            vcx.dispatch_action(crate::attributes_dialog::ToggleRecursiveApply);
            workspace.read_with(vcx, |ws, _| ws.attributes_dialog.clone().unwrap())
        };
        let enter = duet_widgets::input::Enter { secondary: false };
        let dialog = open(vcx);
        told(&workspace, vcx);
        vcx.dispatch_action(enter.clone());
        assert_eq!(dialogs(&workspace, vcx), ["attributes"]);
        let said = dialog.update(vcx, |d, _| d.planning().failure().map(str::to_string));
        assert!(said.unwrap().starts_with("Nothing was edited"));
        assert_eq!(told(&workspace, vcx), Vec::<String>::new());
        vcx.executor().advance_clock(Duration::from_millis(310));
        assert_eq!(jobs(&workspace, vcx), 0);

        dialog.update_in(vcx, |d, window, cx| {
            d.set_modified_value("2001-02-03 04:05", window, cx);
        });
        vcx.dispatch_action(enter.clone());
        let is_old = |path: &Path| {
            let age = std::fs::metadata(path)
                .unwrap()
                .modified()
                .unwrap()
                .elapsed();
            age.is_ok_and(|age| age > Duration::from_secs(1_000_000))
        };
        wait_until(vcx, |vcx| {
            dialogs(&workspace, vcx).is_empty() && is_old(&secret)
        });
        settle(vcx);
        assert_eq!((mode(&inside), mode(&secret)), (0o755, 0o600));

        // Typed as the message says, they go to everything inside.
        for shown in ["755", "2755", "1777"] {
            let bits = u32::from_str_radix(shown, 8).unwrap();
            set(&inside, bits);
            set(&secret, 0o600);
            at(&workspace, vcx, dir.path(), "full");
            let dialog = open(vcx);
            let value = dialog.read_with(vcx, |d, cx| d.mode_octal_value(cx));
            assert_eq!(value, shown);
            vcx.dispatch_action(enter.clone());
            let advice = dialog.update(vcx, |d, _| d.planning().failure().map(str::to_string));
            let advice = advice.unwrap();
            let typed = advice.split("type ").nth(1).unwrap();
            let typed = typed.split(' ').next().unwrap();
            assert_eq!(typed, format!("0{shown}"), "{advice}");
            dialog.update_in(vcx, |d, window, cx| {
                d.set_mode_octal_value(typed, window, cx)
            });
            vcx.executor().advance_clock(Duration::from_millis(310));
            vcx.dispatch_action(enter.clone());
            wait_until(vcx, |vcx| {
                mode(&secret) == bits && dialogs(&workspace, vcx).is_empty()
            });
            settle(vcx);
            assert_eq!(mode(&inside), bits);
        }
    });
}
