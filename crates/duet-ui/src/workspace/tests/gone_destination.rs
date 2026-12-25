// SPDX-License-Identifier: MIT
//! F5, F6 and Ctrl+V into the folder the other panel shows, when that is gone by
//! then: it is not made again, and no file is called like it.

use super::fast_keys::told;
use super::while_planning::failure;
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

/// What the dialog says once the job could not be prepared.
fn refused(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> String {
    vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
    wait_until(vcx, |vcx| failure(workspace, vcx).is_some());
    failure(workspace, vcx).unwrap()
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
                let said = refused(&workspace, vcx);
                let expected = format!(
                    "The folder \u{201c}{}\u{201d} is no longer there. Nothing was {done}.",
                    photos.display()
                );
                assert_eq!(said, expected, "{key} {typed}");
                assert_eq!(told(&workspace, vcx), Vec::<String>::new(), "once");
                nothing_happened(&photos, &[]);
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
        let said = refused(&workspace, vcx);
        assert!(said.contains("is not the one that was shown"), "{said}");
        assert!(said.ends_with("Nothing was moved."), "{said}");
        nothing_happened(&photos, &["photos"]);
        assert_eq!(std::fs::read_dir(&photos).unwrap().count(), 0);
    });
}

/// The drive is back, say: the next Enter goes on.
#[gpui::test]
fn enter_tries_again_once_the_folder_is_back(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, photos) = panels(&workspace, vcx);
        vcx.simulate_keystrokes("f6");
        let away = photos.with_file_name("away");
        std::fs::rename(&photos, &away).unwrap();
        refused(&workspace, vcx);
        std::fs::rename(&away, &photos).unwrap();
        vcx.executor()
            .advance_clock(crate::delete_dialog::ENTER_HELD);
        vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
        wait_until(vcx, |_| photos.join("a").exists());
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
        });
    });
}

/// What was cut stays so, and can be pasted once the folder is back.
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
            std::fs::rename(&photos, photos.with_file_name("away")).unwrap();
            workspace.update_in(vcx, |ws, window, cx| {
                ws.paste_files_from_clipboard(PanelSide::Right, window, cx);
            });
            let said = wait_for_a_notice(&workspace, vcx);
            let done = if cut { "moved" } else { "copied" };
            let expected = format!(
                "The folder \u{201c}{}\u{201d} is no longer there. Nothing was {done}.",
                photos.display()
            );
            assert_eq!(said, [expected]);
            nothing_happened(&photos, &["away"]);
            let from = photos.parent().unwrap().with_file_name("from");
            let marked = vcx.update(|_, cx| CutMarks::names_for(cx, &from).is_some());
            assert_eq!(marked, cut);
            let files = vcx.update(|_, cx| clipboard::read_files(cx)).expect("kept");
            assert_eq!((files.cut, files.paths), (cut, vec![from.join("a")]));

            std::fs::rename(photos.with_file_name("away"), &photos).unwrap();
            let right =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &right, photos.clone());
            workspace.update_in(vcx, |ws, window, cx| {
                ws.paste_files_from_clipboard(PanelSide::Right, window, cx);
            });
            wait_until(vcx, |_| photos.join("a").exists());
            wait_until(vcx, |_| from.join("a").exists() != cut);
            vcx.run_until_parked();
        }
    });
}

/// Another folder of that name, before the panel hears of it.
#[gpui::test]
fn a_paste_does_not_fill_a_folder_that_took_the_place(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, photos) = panels(&workspace, vcx);
        vcx.dispatch_action(CutFiles);
        told(&workspace, vcx);
        std::fs::rename(&photos, photos.with_file_name("away")).unwrap();
        std::fs::create_dir(&photos).unwrap();
        workspace.update_in(vcx, |ws, window, cx| {
            ws.paste_files_from_clipboard(PanelSide::Right, window, cx);
        });
        let said = wait_for_a_notice(&workspace, vcx);
        let [said] = &said[..] else {
            panic!("{said:?}");
        };
        assert!(said.starts_with("The folder "), "{said}");
        assert!(said.contains("is not the one that was shown"), "{said}");
        assert!(said.ends_with("Nothing was moved."), "{said}");
        assert_eq!(std::fs::read_dir(&photos).unwrap().count(), 0);
        let from = photos.parent().unwrap().with_file_name("from");
        assert!(from.join("a").exists());
    });
}
