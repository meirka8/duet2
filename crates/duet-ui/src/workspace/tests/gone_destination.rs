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

/// Puts another folder in the place of `photos`.
fn replace(photos: &Path) {
    std::fs::rename(photos, photos.with_file_name("before")).unwrap();
    std::fs::create_dir(photos).unwrap();
    std::fs::remove_dir(photos.with_file_name("before")).unwrap();
}

/// The right panel's listing is of the folder that is there.
fn wait_for_the_panel(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, photos: &Path) {
    use std::os::unix::fs::MetadataExt as _;
    let ino = photos.metadata().unwrap().ino();
    wait_until(vcx, |vcx| {
        let shown =
            workspace.read_with(vcx, |ws, cx| ws.shown_folder(PanelSide::Right, photos, cx));
        shown.is_some_and(|shown| shown.ino == ino)
    });
}

/// Another folder at its path is another folder, as the empty one a drive was
/// mounted on. The panel, which hears of nothing, is read again, and the next
/// Enter is about what it shows then; not about one that came later still.
#[gpui::test]
fn the_dialog_tells_another_folder_at_the_same_path(cx: &mut TestAppContext) {
    let settings = "schema_version = 1\n\n[panels]\nauto_refresh = false\n";
    with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
        let (_dir, photos) = panels(&workspace, vcx);
        vcx.simulate_keystrokes("f6");
        let expected = format!(
            "The folder \u{201c}{}\u{201d} is not the one that was shown: it was replaced, or its \
             drive taken out or changed. Nothing was moved. Press Enter to move into the one the \
             panel shows now, Esc to cancel.",
            photos.display()
        );
        for _ in 0..2 {
            replace(&photos);
            assert_eq!(refused(&workspace, vcx), expected);
            nothing_happened(&photos, &["photos"]);
            assert_eq!(std::fs::read_dir(&photos).unwrap().count(), 0);
            wait_for_the_panel(&workspace, vcx, &photos);
            vcx.executor()
                .advance_clock(crate::delete_dialog::ENTER_HELD);
        }
        vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
        wait_until(vcx, |_| photos.join("a").exists());
    });
}

/// The panel reads the folder again by itself, and shows a third one by the time
/// of the Enter: nobody was told of that.
#[gpui::test]
fn enter_goes_only_into_the_folder_that_was_told_of(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for key in ["f5", "f6"] {
            let (_dir, photos) = panels(&workspace, vcx);
            vcx.simulate_keystrokes(key);
            // (The one before is told of, each time.)
            for _ in 0..3 {
                replace(&photos);
                workspace.update(vcx, |ws, cx| ws.request_panel_refresh(cx));
                wait_for_the_panel(&workspace, vcx, &photos);
                let said = refused(&workspace, vcx);
                assert!(said.contains("is not the one that was shown"), "{said}");
                nothing_happened(&photos, &["photos"]);
                assert_eq!(std::fs::read_dir(&photos).unwrap().count(), 0);
                wait_for_the_panel(&workspace, vcx, &photos);
                vcx.executor()
                    .advance_clock(crate::delete_dialog::ENTER_HELD);
            }
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            wait_until(vcx, |_| photos.join("a").exists());
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
            });
        }
    });
}

/// That the panel knows already is not enough: the user has to be told.
#[gpui::test]
fn the_dialog_tells_another_folder_the_panel_shows_already(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, photos) = panels(&workspace, vcx);
        vcx.simulate_keystrokes("f6");
        replace(&photos);
        workspace.update(vcx, |ws, cx| ws.request_panel_refresh(cx));
        wait_for_the_panel(&workspace, vcx, &photos);
        assert!(refused(&workspace, vcx).contains("is not the one that was shown"));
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

/// A folder on another device than the temporary files.
fn elsewhere(than: &Path) -> tempfile::TempDir {
    use std::os::unix::fs::MetadataExt as _;
    let mut made = tempfile::Builder::new();
    let made = made.prefix("duet-elsewhere-");
    let dev = |at: &Path| at.metadata().unwrap().dev();
    let places = ["/dev/shm", "/var/tmp", "/tmp"].map(Path::new);
    let other = places.into_iter().find(|at| dev(at) != dev(than));
    made.tempdir_in(other.expect("two filesystems")).unwrap()
}

fn press_enter_again(vcx: &mut VisualTestContext) {
    vcx.executor()
        .advance_clock(crate::delete_dialog::ENTER_HELD);
    vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
}

/// The drive was taken out, and what is at its path is on another one: Enter goes
/// nowhere however often it is pressed, also for a folder that was typed, until
/// the drive is back.
#[gpui::test]
fn enter_waits_for_the_drive_that_was_taken_out(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for (key, typed) in [("f5", false), ("f6", false), ("f5", true), ("f6", true)] {
            let (_dir, photos) = panels(&workspace, vcx);
            let other = elsewhere(&photos);
            let at = if typed {
                let at = photos.with_file_name("typed");
                std::fs::create_dir(&at).unwrap();
                at
            } else {
                photos
            };
            vcx.simulate_keystrokes(key);
            if typed {
                use std::os::unix::fs::MetadataExt as _;
                let dialog = workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.clone());
                let meta = at.metadata().unwrap();
                let was = ShownFolder {
                    dev: meta.dev(),
                    ino: meta.ino(),
                    created: meta.created().ok().map(Into::into),
                };
                let folder = crate::file_table::local_vpath(&at).unwrap();
                dialog.unwrap().update_in(vcx, |dialog, window, cx| {
                    use crate::dialog_job::{DestinationNow, Plans as _};
                    dialog.set_destination(at.to_str().unwrap(), window, cx);
                    // (What an Enter while it was taken out has left.)
                    let awaited = DestinationNow::Awaited(Box::new((folder, was)));
                    dialog.destination_was_replaced(awaited, cx);
                });
            }
            let away = at.with_file_name("away");
            std::fs::rename(&at, &away).unwrap();
            std::os::unix::fs::symlink(other.path(), &at).unwrap();
            for _ in 0..3 {
                let said = refused(&workspace, vcx);
                assert!(
                    said.contains("the drive that was there was removed"),
                    "{said}"
                );
                assert!(said.contains("Connect the drive again"), "{said}");
                assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);
                vcx.executor()
                    .advance_clock(crate::delete_dialog::ENTER_HELD);
            }
            std::fs::remove_file(&at).unwrap();
            std::fs::rename(&away, &at).unwrap();
            press_enter_again(vcx);
            wait_until(vcx, |_| at.join("a").exists());
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
            });
        }
    });
}

/// The user was told of the folder in its place, and then the first one is back:
/// that is the one the panel showed.
#[gpui::test]
fn the_folder_that_was_shown_can_come_back(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, photos) = panels(&workspace, vcx);
        vcx.simulate_keystrokes("f6");
        let away = photos.with_file_name("away");
        std::fs::rename(&photos, &away).unwrap();
        std::fs::create_dir(&photos).unwrap();
        assert!(refused(&workspace, vcx).contains("is not the one that was shown"));
        std::fs::remove_dir(&photos).unwrap();
        std::fs::rename(&away, &photos).unwrap();
        press_enter_again(vcx);
        wait_until(vcx, |_| photos.join("a").exists());
    });
}

/// Enter still held down after the refusal answers nothing, and a link put in the
/// folder's place is another folder too.
#[gpui::test]
fn a_held_enter_does_not_go_into_the_folder_it_was_refused_for(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, photos) = panels(&workspace, vcx);
        let linked = photos.with_file_name("linked");
        std::fs::create_dir(&linked).unwrap();
        vcx.simulate_keystrokes("f6");
        replace(&photos);
        assert!(refused(&workspace, vcx).contains("is not the one that was shown"));
        vcx.executor()
            .advance_clock(crate::delete_dialog::ENTER_HELD * 4);
        vcx.simulate_event(gpui::KeyDownEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
            is_held: true,
        });
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(200));
        vcx.run_until_parked();
        assert_eq!(std::fs::read_dir(&photos).unwrap().count(), 0);
        std::fs::remove_dir(&photos).unwrap();
        std::os::unix::fs::symlink(&linked, &photos).unwrap();
        assert!(refused(&workspace, vcx).contains("is not the one that was shown"));
        assert_eq!(std::fs::read_dir(&linked).unwrap().count(), 0);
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
    let settings = "schema_version = 1\n\n[panels]\nauto_refresh = false\n";
    with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
        let (_dir, photos) = panels(&workspace, vcx);
        vcx.dispatch_action(CutFiles);
        told(&workspace, vcx);
        replace(&photos);
        workspace.update_in(vcx, |ws, window, cx| {
            ws.paste_files_from_clipboard(PanelSide::Right, window, cx);
        });
        let said = wait_for_a_notice(&workspace, vcx);
        let [said] = &said[..] else {
            panic!("{said:?}");
        };
        assert!(said.starts_with("The folder "), "{said}");
        assert!(said.contains("is not the one that was shown"), "{said}");
        let end = "Nothing was moved. The panel is being read again: look at it, then paste again.";
        assert!(said.ends_with(end), "{said}");
        assert_eq!(std::fs::read_dir(&photos).unwrap().count(), 0);
        let from = photos.parent().unwrap().with_file_name("from");
        assert!(from.join("a").exists());
        wait_for_the_panel(&workspace, vcx, &photos);
        vcx.executor()
            .advance_clock(crate::delete_dialog::ENTER_HELD);
        workspace.update_in(vcx, |ws, window, cx| {
            ws.paste_files_from_clipboard(PanelSide::Right, window, cx);
        });
        wait_until(vcx, |_| photos.join("a").exists());
        wait_until(vcx, |_| !from.join("a").exists());
    });
}

/// Ctrl+V is still held down when the refusal comes and the panel shows the other
/// folder: nothing goes there until the key is pressed again.
#[gpui::test]
fn a_held_paste_does_not_go_into_the_folder_it_was_refused_for(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, photos) = panels(&workspace, vcx);
        vcx.dispatch_action(CopyFiles);
        told(&workspace, vcx);
        focus_right_panel(&workspace, vcx);
        let press = |vcx: &mut VisualTestContext, is_held| {
            vcx.simulate_event(gpui::KeyDownEvent {
                keystroke: gpui::Keystroke::parse("ctrl-v").unwrap(),
                is_held,
            });
            vcx.run_until_parked();
        };
        replace(&photos);
        press(vcx, false);
        let said = wait_for_a_notice(&workspace, vcx);
        assert!(
            said[0].contains("is not the one that was shown"),
            "{said:?}"
        );
        wait_for_the_panel(&workspace, vcx, &photos);
        let is_quiet = |vcx: &mut VisualTestContext| {
            assert!(workspace.read_with(vcx, |ws, _| ws.starting_pastes.is_empty()));
            assert_eq!(told(&workspace, vcx), Vec::<String>::new());
            assert_eq!(std::fs::read_dir(&photos).unwrap().count(), 0);
        };
        // (The other half of a double press.)
        press(vcx, false);
        is_quiet(vcx);
        vcx.executor()
            .advance_clock(crate::delete_dialog::ENTER_HELD);
        press(vcx, true);
        is_quiet(vcx);
        press(vcx, false);
        wait_until(vcx, |_| photos.join("a").exists());
    });
}

/// What was cut stays cut after such a refusal, and is still compared.
#[gpui::test]
fn a_second_paste_does_not_move_another_file(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, photos) = panels(&workspace, vcx);
        vcx.dispatch_action(CutFiles);
        told(&workspace, vcx);
        let away = photos.with_file_name("away");
        std::fs::rename(&photos, &away).unwrap();
        let paste = |vcx: &mut VisualTestContext| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.paste_files_from_clipboard(PanelSide::Right, window, cx);
            });
            wait_for_a_notice(&workspace, vcx)
        };
        assert!(paste(vcx)[0].contains("is no longer there"));
        std::fs::rename(&away, &photos).unwrap();
        let right =
            workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
        navigate_panel_to(vcx, &right, photos.clone());
        let a = photos.parent().unwrap().with_file_name("from").join("a");
        std::fs::write(a.with_file_name("new"), "another").unwrap();
        std::fs::rename(a.with_file_name("new"), &a).unwrap();
        let said = paste(vcx);
        assert!(
            said[0].contains("was replaced since it was cut"),
            "{said:?}"
        );
        assert_eq!(std::fs::read(&a).unwrap(), b"another");
        assert_eq!(std::fs::read_dir(&photos).unwrap().count(), 0);
    });
}
