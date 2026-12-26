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
    panels_in(&std::env::temp_dir(), workspace, vcx)
}

/// The same in a new folder in `place`.
fn panels_in(
    place: &Path,
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> (tempfile::TempDir, PathBuf) {
    let dir = temporary_in(place);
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

fn temporary_in(place: &Path) -> tempfile::TempDir {
    let mut made = tempfile::Builder::new();
    made.prefix("duet-gone-").tempdir_in(place).unwrap()
}

/// On the computer's own disk; and not on it, nor on any drive with the system.
const OWN: &str = "/var/tmp";
const OTHER: &str = "/dev/shm";

fn press_enter_again(vcx: &mut VisualTestContext) {
    vcx.executor()
        .advance_clock(crate::delete_dialog::ENTER_HELD);
    vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
}

fn refused_again(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> String {
    vcx.executor()
        .advance_clock(crate::delete_dialog::ENTER_HELD);
    refused(workspace, vcx)
}

fn which(at: &Path) -> ShownFolder {
    use std::os::unix::fs::MetadataExt as _;
    let meta = at.metadata().unwrap();
    ShownFolder {
        dev: meta.dev(),
        ino: meta.ino(),
        created: meta.created().ok().map(Into::into),
        mount: None,
    }
}

fn type_in(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, at: &Path) {
    let dialog = workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.clone());
    dialog.unwrap().update_in(vcx, |dialog, window, cx| {
        dialog.set_destination(at.to_str().unwrap(), window, cx);
    });
}

/// What a refusal while the job was planned leaves, of a folder that was typed.
fn tell(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    at: &Path,
    enter: crate::dialog_job::Enter,
) {
    use crate::dialog_job::{DestinationNow, Plans as _};
    let dialog = workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.clone());
    let now = DestinationNow {
        folder: crate::file_table::local_vpath(at).unwrap(),
        was: Some(which(at)),
        enter,
    };
    dialog.unwrap().update_in(vcx, |dialog, _, cx| {
        dialog.destination_was_replaced(now, cx);
    });
}

/// Opens the dialog with `key` for the folder the panel shows, or a `typed` one
/// that the user was told of before.
fn open_for(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    (key, typed): (&str, bool),
    photos: PathBuf,
) -> PathBuf {
    vcx.simulate_keystrokes(key);
    if !typed {
        return photos;
    }
    let at = photos.with_file_name("typed");
    std::fs::create_dir(&at).unwrap();
    type_in(workspace, vcx, &at);
    tell(workspace, vcx, &at, crate::dialog_job::Enter::TheOneBefore);
    at
}

/// Another drive's folder is at `at` from now on.
fn put_there(at: &Path, other: &Path) {
    let _ = std::fs::remove_file(at);
    std::os::unix::fs::symlink(other, at).unwrap();
}

const WAYS: [(&str, bool); 4] = [("f5", false), ("f6", false), ("f5", true), ("f6", true)];

fn is_empty(at: &Path) -> bool {
    std::fs::read_dir(at).unwrap().count() == 0
}

/// The drive was taken out, and what is at its path is on the computer's own disk:
/// Enter goes nowhere however often it is pressed, also for a folder that was
/// typed, until the drive is back.
#[gpui::test]
fn enter_waits_for_the_drive_that_was_taken_out(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for way in WAYS {
            let (_dir, photos) = panels_in(Path::new(OTHER), &workspace, vcx);
            let own = temporary_in(Path::new(OWN));
            let at = open_for(&workspace, vcx, way, photos);
            let away = at.with_file_name("away");
            std::fs::rename(&at, &away).unwrap();
            put_there(&at, own.path());
            for _ in 0..3 {
                let said = refused_again(&workspace, vcx);
                assert!(said.contains("own disk now: the drive that was"), "{said}");
                assert!(said.contains("Connect the drive again"), "{said}");
                assert!(is_empty(own.path()));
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

/// On any other drive it can be the same one, mounted again: the user is told, and
/// the next Enter goes into that folder; into no other one.
#[gpui::test]
fn enter_goes_to_another_drive_once_that_was_told(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for way in WAYS {
            let (_dir, photos) = panels_in(Path::new(OWN), &workspace, vcx);
            let others = [(); 2].map(|()| temporary_in(Path::new(OTHER)));
            let own = temporary_in(Path::new(OWN));
            let at = open_for(&workspace, vcx, way, photos);
            std::fs::rename(&at, at.with_file_name("away")).unwrap();
            put_there(&at, others[0].path());
            let said = refused_again(&workspace, vcx);
            assert!(said.contains("is on another drive now"), "{said}");
            assert!(said.contains("into the folder that is there now"), "{said}");
            // Taken out again, and that one is on the computer's own disk.
            put_there(&at, own.path());
            for _ in 0..2 {
                let said = refused_again(&workspace, vcx);
                assert!(said.contains("Connect the drive again"), "{said}");
            }
            put_there(&at, others[1].path());
            let said = refused_again(&workspace, vcx);
            assert!(said.contains("is not the one") || said.contains("was replaced"));
            assert!(is_empty(own.path()));
            assert!(others.iter().all(|other| is_empty(other.path())));
            press_enter_again(vcx);
            wait_until(vcx, |_| others[1].path().join("a").exists());
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
            });
            assert!(is_empty(others[0].path()) && is_empty(own.path()));
        }
    });
}

/// "Was replaced just now", and before the next Enter its drive is taken out.
#[gpui::test]
fn enter_after_a_typed_folder_was_replaced_is_about_that_one(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, photos) = panels_in(Path::new(OTHER), &workspace, vcx);
        let own = temporary_in(Path::new(OWN));
        let at = open_for(&workspace, vcx, ("f6", true), photos);
        replace(&at);
        let now = crate::dialog_job::Enter::Also(which(&at));
        tell(&workspace, vcx, &at, now);
        let away = at.with_file_name("away");
        std::fs::rename(&at, &away).unwrap();
        put_there(&at, own.path());
        let said = refused_again(&workspace, vcx);
        assert!(said.contains("Connect the drive again"), "{said}");
        assert!(is_empty(own.path()));
        std::fs::remove_file(&at).unwrap();
        std::fs::rename(&away, &at).unwrap();
        press_enter_again(vcx);
        wait_until(vcx, |_| at.join("a").exists());
    });
}

/// The user typed the folder above, was told that this one is gone, and went back
/// to the path of the panel: that one is still compared.
#[gpui::test]
fn a_folder_above_that_is_waited_for_does_not_stand_for_the_shown_one(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for new in ["", "new/"] {
            for is_gone in [false, true] {
                let (_dir, photos) = panels(&workspace, vcx);
                vcx.simulate_keystrokes("f6");
                let to = photos.parent().unwrap();
                type_in(&workspace, vcx, to);
                tell(&workspace, vcx, to, crate::dialog_job::Enter::TheOneBefore);
                type_in(&workspace, vcx, &photos.join(new));
                let says = if is_gone {
                    std::fs::remove_dir(&photos).unwrap();
                    "is no longer there"
                } else {
                    replace(&photos);
                    "is not the one that was shown"
                };
                let said = refused_again(&workspace, vcx);
                assert!(said.contains(says), "{said}");
                nothing_happened(&photos, if is_gone { &[] } else { &["photos"] });
                assert!(is_gone || is_empty(&photos));
                vcx.simulate_keystrokes("escape");
            }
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
