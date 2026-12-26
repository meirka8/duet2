// SPDX-License-Identifier: MIT
//! Where typing goes in the fields of a dialog that has just opened, and what
//! opens over a dialog.

use super::fast_keys::dialogs;
use super::*;

/// The left panel at a folder with `a.txt` under the cursor.
fn at_a_file(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
    focus_left_panel_at(workspace, vcx, dir.path());
    let table = left_active_table(workspace, vcx);
    table.update(vcx, |t, cx| t.select_file_by_name("a.txt", cx));
    dir
}

fn draw(vcx: &mut VisualTestContext) {
    let _ = vcx.update(|window, cx| window.draw(cx));
    vcx.run_until_parked();
}

/// What the dialog's field says after `keys` and then `~`.
fn typed(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    open: &str,
    keys: &str,
) -> String {
    vcx.simulate_keystrokes(open);
    wait_until(vcx, |vcx| !dialogs(workspace, vcx).is_empty());
    draw(vcx);
    if !keys.is_empty() {
        vcx.simulate_keystrokes(keys);
    }
    vcx.simulate_input("~");
    let text = workspace.read_with(vcx, |ws, cx| {
        let copy_move = ws.copy_move_dialog.as_ref();
        let mkdir = ws.mkdir_dialog.as_ref();
        let rename = ws.rename_dialog.as_ref();
        let link = ws.link_dialog.as_ref();
        let attributes = ws.attributes_dialog.as_ref();
        None.or(copy_move.map(|d| d.read(cx).destination_value(cx)))
            .or(mkdir.map(|d| d.read(cx).destination_value(cx)))
            .or(rename.map(|d| d.read(cx).name_value(cx)))
            .or(link.map(|d| d.read(cx).link_path_value(cx)))
            .or(attributes.map(|d| d.read(cx).mode_octal_value(cx)))
    });
    vcx.simulate_keystrokes("escape");
    assert_eq!(dialogs(workspace, vcx), Vec::<&str>::new());
    text.expect(open)
}

/// It replaces a text that is there to be replaced, as in Total Commander,
/// and goes after one that is there to be added to. End and Home place the
/// cursor in both.
#[gpui::test]
fn typing_in_a_new_dialog(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = at_a_file(&workspace, vcx);
        let there = workspace
            .read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx))
            .read_with(vcx, |t, _| t.location().path_text());
        let here = dir.path().to_str().unwrap();
        let mode = format!("{:o}", mode_of(&dir.path().join("a.txt")) & 0o777);
        let in_there = format!("{}/a.txt", there.trim_end_matches('/'));
        for (key, text, replaced) in [
            ("f5", there.clone(), true),
            ("f6", there.clone(), true),
            ("ctrl-a", mode, true),
            ("f7", format!("{here}/"), false),
            ("ctrl-shift-s", in_there.clone(), false),
            ("ctrl-shift-h", in_there, false),
        ] {
            let after = format!("{text}~");
            let at_once = if replaced { "~" } else { &after };
            let typed = |vcx: &mut VisualTestContext, keys| typed(&workspace, vcx, key, keys);
            assert_eq!(typed(vcx, ""), at_once, "{key}");
            assert_eq!(typed(vcx, "end"), after, "{key}");
            assert_eq!(typed(vcx, "home"), format!("~{text}"), "{key}");
        }
        for (keys, text) in [("", "~.txt"), ("end", "a.txt~"), ("home", "~a.txt")] {
            assert_eq!(typed(&workspace, vcx, "shift-f6", keys), text);
        }
    });
}

/// The new name in a question about a taken one: all but its extension is
/// typed over, and what was typed is still there when the key comes again.
#[gpui::test]
fn typing_a_new_name_for_a_taken_one(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let at = |name: &str| crate::file_table::local_vpath(&Path::new("/t").join(name)).unwrap();
        let prompt = sample_conflict_prompt(at("from.txt"), at("into.tar"), 1, 2);
        workspace.update(vcx, |ws, cx| {
            let request = ConflictRequest {
                prompt,
                response_tx: std::sync::mpsc::channel().0,
            };
            ws.open_conflict_dialog_deferred(request, cx);
        });
        draw(vcx);
        let name = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| {
                let dialog = ws.conflict_dialog.as_ref().unwrap().read(cx);
                dialog.rename_input().unwrap().read(cx).value().to_string()
            })
        };
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("alt-r");
        draw(vcx);
        assert_eq!(name(vcx), "into.tar");
        vcx.simulate_input("new");
        assert_eq!(name(vcx), "new.tar");
        vcx.simulate_keystrokes("alt-r");
        vcx.simulate_input("er");
        assert_eq!(name(vcx), "newer.tar");
    });
}

/// What is for the panels does not open while a dialog is: it would lie under
/// it with the keyboard. Nor does the operation manager, which lies over it.
#[gpui::test]
fn nothing_opens_under_a_dialog(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let _dir = at_a_file(&workspace, vcx);
        let covered = |vcx: &mut VisualTestContext| {
            vcx.run_until_parked();
            workspace.read_with(vcx, |ws, _| ws.an_overlay_is_open())
        };
        for (dialog, name) in [("f5", "copy/move"), ("f7", "mkdir"), ("f9", "search")] {
            vcx.simulate_keystrokes(dialog);
            draw(vcx);
            for key in ["ctrl-shift-p", "ctrl-d", "alt-f1", "alt-f2", "ctrl-o"] {
                let focused = vcx.update(|window, cx| window.focused(cx));
                vcx.simulate_keystrokes(key);
                assert!(!covered(vcx), "{key} over {name}");
                assert_eq!(vcx.update(|window, cx| window.focused(cx)), focused);
            }
            // A click on the jobs opens it.
            workspace.update_in(vcx, |ws, window, cx| ws.open_operation_manager(window, cx));
            assert!(covered(vcx), "{name}");
            draw(vcx);
            for key in ["ctrl-shift-p", "ctrl-d", "alt-f1"] {
                vcx.simulate_keystrokes(key);
            }
            workspace.read_with(vcx, |ws, _| {
                assert!(ws.command_palette.is_none() && ws.hotlist.is_none());
                assert!(ws.drive_menu.is_none());
            });
            vcx.simulate_keystrokes("escape");
            assert!(!covered(vcx));
            // The same Esc twice does not close both. (The search is no such
            // dialog: it keeps what was typed.)
            if name != "search" {
                vcx.simulate_keystrokes("escape");
                assert!(workspace.read_with(vcx, |ws, _| ws.a_dialog_is_open()));
            }
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("escape");
            assert!(workspace.read_with(vcx, |ws, _| !ws.a_dialog_is_open()));
            draw(vcx);
        }
        for key in ["ctrl-shift-p", "ctrl-d", "alt-f1"] {
            vcx.simulate_keystrokes(key);
            assert!(covered(vcx), "{key} without one");
            vcx.simulate_keystrokes("escape");
            assert!(!covered(vcx), "{key}");
        }
    });
}
