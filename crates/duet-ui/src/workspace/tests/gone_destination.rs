// SPDX-License-Identifier: MIT
//! F5, F6 and Ctrl+V into the folder the other panel shows, when that is gone by
//! then: it is not made again, and no file is called like it.

use super::fast_keys::told;
use super::*;

/// `from` with the file `a` on the left, the cursor on it, and `to/photos` on the
/// right.
fn panels(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let (from, photos) = (dir.path().join("from"), dir.path().join("to/photos"));
    std::fs::create_dir_all(&from).unwrap();
    std::fs::create_dir_all(&photos).unwrap();
    std::fs::write(from.join("a"), "a").unwrap();
    let right = workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
    navigate_panel_to(vcx, &right, photos.clone());
    focus_left_panel_at(workspace, vcx, &from);
    left_active_table(workspace, vcx).update(vcx, |t, cx| t.select_file_by_name("a", cx));
    (dir, photos)
}

fn wait_for_a_notice(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Vec<String> {
    let mut said = Vec::new();
    wait_until(vcx, |vcx| {
        said.extend(told(workspace, vcx));
        !said.is_empty()
    });
    said
}

/// What was in `to` after it, and the file still in its place.
#[track_caller]
fn nothing_happened(photos: &Path, left: &[&str]) {
    let to = photos.parent().unwrap();
    let there: Vec<_> = std::fs::read_dir(to)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(there, left);
    assert!(to.with_file_name("from").join("a").exists());
}

/// As the dialog filled it in, and with a name typed after it.
#[gpui::test]
fn the_dialog_makes_only_what_was_typed(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for (key, done) in [("f5", "copied"), ("f6", "moved")] {
            for typed in ["", "/", "/new", "/new/"] {
                let (_dir, photos) = panels(&workspace, vcx);
                vcx.simulate_keystrokes(key);
                vcx.simulate_keystrokes("end");
                vcx.simulate_input(typed);
                std::fs::remove_dir(&photos).unwrap();
                told(&workspace, vcx);
                vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
                let said = wait_for_a_notice(&workspace, vcx);
                let expected = format!(
                    "The folder \u{201c}{}\u{201d} is no longer there. Nothing was {done}.",
                    photos.display()
                );
                assert!(said.contains(&expected), "{key} {typed}: {said:?}");
                nothing_happened(&photos, &[]);
                // It can be put right in the dialog, which stays.
                assert!(workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_some()));
                vcx.simulate_keystrokes("escape");
            }
        }
    });
}

/// Another folder at its path is another folder, as the empty one a drive was
/// mounted on.
#[gpui::test]
fn the_dialog_tells_another_folder_at_the_same_path(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, photos) = panels(&workspace, vcx);
        vcx.simulate_keystrokes("f6");
        std::fs::rename(&photos, photos.with_file_name("before")).unwrap();
        std::fs::create_dir(&photos).unwrap();
        std::fs::remove_dir(photos.with_file_name("before")).unwrap();
        told(&workspace, vcx);
        vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
        let said = wait_for_a_notice(&workspace, vcx);
        let expected = "is not the one that was shown";
        assert!(said.iter().any(|said| said.contains(expected)), "{said:?}");
        nothing_happened(&photos, &["photos"]);
        assert_eq!(std::fs::read_dir(&photos).unwrap().count(), 0);
    });
}

#[gpui::test]
fn a_paste_makes_no_folder(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for cut in [false, true] {
            let (_dir, photos) = panels(&workspace, vcx);
            if cut {
                vcx.dispatch_action(CutFiles);
            } else {
                vcx.dispatch_action(CopyFiles);
            }
            told(&workspace, vcx);
            // (Before the panel hears of it.)
            std::fs::remove_dir(&photos).unwrap();
            workspace.update_in(vcx, |ws, window, cx| {
                ws.paste_files_from_clipboard(PanelSide::Right, window, cx);
            });
            let said = wait_for_a_notice(&workspace, vcx);
            let done = if cut { "moved" } else { "copied" };
            let expected = format!("is no longer there. Nothing was {done}.");
            assert!(said.iter().any(|said| said.contains(&expected)), "{said:?}");
            nothing_happened(&photos, &[]);
        }
    });
}
