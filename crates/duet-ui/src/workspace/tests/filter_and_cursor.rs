// SPDX-License-Identifier: MIT
//! Where the cursor goes without the user moving it: with the quick filter,
//! when the other panel's job takes its file, and out of a branch view. F8
//! deletes nothing there that nobody chose.

use super::exactly_what_was_chosen::{at, with_policy};
use super::fast_keys::{asked_about, dialogs, give_it_time, settle};
use super::*;

/// Folders `docs`, with something in it, and `empty`; three files.
fn folder() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for name in ["docs", "empty"] {
        std::fs::create_dir(dir.path().join(name)).unwrap();
    }
    for name in ["docs/precious", "mine.txt", "other.txt", "report.txt"] {
        std::fs::write(dir.path().join(name), name).unwrap();
    }
    dir
}

fn footer(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> Option<String> {
    table.read_with(vcx, |t, cx| t.quick_search_indicator_text(cx))
}

/// Never the first folder; back to the file with Esc, unless the user moved.
#[gpui::test]
fn the_filter_puts_the_cursor_on_a_match_or_on_nothing(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        for (keys, cursor, matches) in [
            ("ctrl-p z z", None, Some(0)),
            ("ctrl-p z z escape", Some("mine.txt"), None),
            ("ctrl-p r e p", Some("report.txt"), Some(1)),
            ("ctrl-p r e p escape", Some("mine.txt"), None),
            // Letter by letter back to where it was.
            ("ctrl-p r backspace", Some("mine.txt"), None),
            ("ctrl-p m x backspace", Some("mine.txt"), Some(2)),
            // A folder that matched first, and then did not.
            ("ctrl-p o c", Some("docs"), Some(1)),
            ("ctrl-p o t", Some("other.txt"), Some(1)),
            ("ctrl-p t x t down down escape", Some("report.txt"), None),
            ("ctrl-p z z down down escape", Some("empty"), None),
            // The filter becomes a search.
            ("ctrl-p z z ctrl-p escape", Some("mine.txt"), None),
        ] {
            let dir = folder();
            let table = at(&workspace, vcx, dir.path(), "mine.txt");
            vcx.simulate_keystrokes(keys);
            if keys.contains("z z down down") {
                assert_ne!(cursor_of(vcx, &table).as_deref(), Some("mine.txt"));
            } else {
                assert_eq!(cursor_of(vcx, &table).as_deref(), cursor, "{keys}");
            }
            let said = matches.map(|n| match n {
                1 => "(1 match)".to_string(),
                n => format!("({n} matches)"),
            });
            let footer = footer(vcx, &table);
            assert_eq!(footer.is_some(), said.is_some(), "{keys}");
            if let Some((footer, said)) = footer.zip(said) {
                assert!(footer.contains(&said), "{keys}: {footer}");
            }
            assert_eq!(
                table.read_with(vcx, |t, cx| {
                    t.state().read(cx).delegate().model().filter().is_some()
                }),
                matches.is_some(),
                "{keys}"
            );
            vcx.simulate_keystrokes("escape");
            settle(vcx);
        }
    });
}

#[gpui::test]
fn f8_in_a_filter_without_matches_deletes_nothing(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "mine.txt");
        vcx.simulate_keystrokes("ctrl-p z z f8");
        give_it_time(vcx, Duration::from_millis(300));
        assert!(dialogs(&workspace, vcx).is_empty());
        for name in ["docs/precious", "empty", "mine.txt"] {
            assert!(dir.path().join(name).exists(), "{name}");
        }
        // And what was typed for goes unasked.
        vcx.simulate_keystrokes("escape ctrl-p r e p f8");
        wait_until(vcx, |_| !dir.path().join("report.txt").exists());
        assert!(dir.path().join("docs/precious").exists());
        settle(vcx);
    });
}

/// A click in the filtered list is on the row that was clicked, which is
/// another one once the filter ends.
#[gpui::test]
fn a_click_in_a_filtered_list(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "mine.txt");
        vcx.simulate_keystrokes("ctrl-p r e p");
        // "..", the two folders, and the match.
        table.update(vcx, |t, cx| {
            t.click_row_for_test(3, cx);
        });
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("report.txt"));
        assert_eq!(footer(vcx, &table), None);
    });
}

/// Both panels on one folder: the left one's F8, F6 or Ctrl+X takes the file under
/// the right one's cursor. The left one's own is not asked about.
#[gpui::test]
fn the_other_panels_job_takes_the_file(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        let ways = [
            ("f8", true),
            ("f8", false),
            ("f6", true),
            ("ctrl-x", true),
            ("ctrl-x", false),
        ];
        for (key, asks) in ways {
            let dir = folder();
            let elsewhere = tempfile::tempdir().unwrap();
            let right = workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx));
            navigate_panel_to(vcx, &right, dir.path().to_path_buf());
            right.update(vcx, |t, cx| t.select_file_by_name("mine.txt", cx));
            let left = at(&workspace, vcx, dir.path(), "mine.txt");
            if key == "f6" {
                vcx.dispatch_action(MoveDialog);
                vcx.simulate_keystrokes("ctrl-a");
                vcx.simulate_input(elsewhere.path().to_str().unwrap());
                press_enter(vcx);
            } else if key == "ctrl-x" {
                vcx.simulate_keystrokes("ctrl-x ctrl-t");
                focus_left_panel_at(&workspace, vcx, elsewhere.path());
                vcx.simulate_keystrokes("ctrl-v");
            } else {
                vcx.simulate_keystrokes("f8");
            }
            wait_until(vcx, |_| !dir.path().join("mine.txt").exists());
            settle(vcx);
            if key == "ctrl-x" {
                vcx.simulate_keystrokes("ctrl-w");
                settle(vcx);
            }
            for table in [&left, &right] {
                assert_eq!(cursor_of(vcx, table).as_deref(), Some("other.txt"));
            }
            if asks {
                vcx.simulate_keystrokes("tab");
            }
            vcx.simulate_keystrokes("f8");
            if asks {
                wait_until(vcx, |vcx| !dialogs(&workspace, vcx).is_empty());
                assert!(asked_about(&workspace, vcx).contains("other.txt"));
                assert!(dir.path().join("other.txt").exists());
                vcx.simulate_keystrokes("escape");
            } else {
                wait_until(vcx, |_| !dir.path().join("other.txt").exists());
                assert!(dialogs(&workspace, vcx).is_empty());
            }
            settle(vcx);
        }
    });
}

/// The same with Shift+F6. The cursor of either goes with the file, but its
/// mark ends: a surprise in the panel that did not rename it.
#[gpui::test]
fn the_other_panels_rename_ends_the_mark(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        for asks in [true, false] {
            let dir = folder();
            let right = workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx));
            navigate_panel_to(vcx, &right, dir.path().to_path_buf());
            let left = at(&workspace, vcx, dir.path(), "mine.txt");
            for table in [&right, &left] {
                vcx.simulate_keystrokes("tab");
                table.update(vcx, |t, cx| t.select_file_by_name("mine.txt", cx));
                vcx.simulate_keystrokes("insert");
                table.update(vcx, |t, cx| t.select_file_by_name("mine.txt", cx));
            }
            vcx.simulate_keystrokes("shift-f6");
            let dialog = open_rename_dialog_state(&workspace, vcx);
            dialog.update_in(vcx, |dialog, window, cx| {
                dialog.set_name_value("yours.txt", window, cx);
            });
            press_enter(vcx);
            let yours = dir.path().join("yours.txt");
            wait_until(vcx, |_| yours.exists());
            settle(vcx);
            for table in [&left, &right] {
                assert_eq!(cursor_of(vcx, table).as_deref(), Some("yours.txt"));
                let marked = table.read_with(vcx, |t, cx| {
                    let state = t.state().read(cx);
                    state.delegate().model().selection_stats().count
                });
                assert_eq!(marked, 0);
            }
            if asks {
                vcx.simulate_keystrokes("tab");
            }
            vcx.simulate_keystrokes("f8");
            if asks {
                wait_until(vcx, |vcx| !dialogs(&workspace, vcx).is_empty());
                assert!(yours.exists());
                vcx.simulate_keystrokes("escape");
            } else {
                wait_until(vcx, |_| !yours.exists());
                assert!(dialogs(&workspace, vcx).is_empty());
            }
            settle(vcx);
        }
    });
}

/// The same when the left one's job, which failed, is run again from its
/// report.
#[gpui::test]
fn the_other_panels_job_takes_the_file_when_it_is_run_again(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        for asks in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let (dir, files) = locked_dir_with_files(root.path(), 3);
            let right = workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx));
            navigate_panel_to(vcx, &right, dir.clone());
            right.update(vcx, |t, cx| t.select_file_by_name("doomed0.txt", cx));
            let left = at(&workspace, vcx, &dir, "doomed0.txt");
            let queue = workspace.read_with(vcx, |ws, _| ws.queue.clone());
            let before = queue.snapshot();
            vcx.simulate_keystrokes("f8");
            let new = |job: &duet_ops::Job| before.iter().all(|old| old.id != job.id);
            wait_until(vcx, |_| queue.snapshot().iter().any(new));
            let job = queue.snapshot().into_iter().find(new).unwrap().id;
            assert_eq!(wait_for_terminal(vcx, &queue, job), JobOutcome::Failed);
            settle(vcx);
            unlock_dir(&dir);
            workspace.update_in(vcx, |ws, window, cx| {
                ws.open_job_report_dialog(queue.job(job).unwrap(), window, cx);
            });
            settle(vcx);
            vcx.simulate_keystrokes("r");
            wait_until(vcx, |_| !files[0].exists());
            settle(vcx);
            for table in [&left, &right] {
                assert_eq!(cursor_of(vcx, table).as_deref(), Some("doomed1.txt"));
            }
            if asks {
                vcx.simulate_keystrokes("tab");
            }
            vcx.simulate_keystrokes("f8");
            if asks {
                wait_until(vcx, |vcx| !dialogs(&workspace, vcx).is_empty());
                assert!(asked_about(&workspace, vcx).contains("doomed1.txt"));
                assert!(files[1].exists());
                vcx.simulate_keystrokes("escape");
            } else {
                wait_until(vcx, |_| !files[1].exists());
                assert!(dialogs(&workspace, vcx).is_empty());
            }
            settle(vcx);
        }
    });
}

/// Out of a branch view by every way that leads to a folder around it: what
/// the cursor is on then has far more in it than the file it was on.
#[gpui::test]
fn out_of_a_branch_view_to_what_is_around_it(cx: &mut TestAppContext) {
    with_policy(cx, "never", |workspace, vcx| {
        for way in ["alt-left", "up", "ctrl-b", "cd", "two up", "without"] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            std::fs::create_dir_all(home.join("sub")).unwrap();
            std::fs::write(home.join("sub/deep.txt"), "").unwrap();
            let table = at(&workspace, vcx, dir.path(), "home");
            vcx.simulate_keystrokes("enter");
            settle(vcx);
            if way != "without" {
                vcx.simulate_keystrokes("ctrl-b");
                settle(vcx);
                table.update(vcx, |t, cx| t.select_file_by_name("sub/deep.txt", cx));
                assert_eq!(cursor_of(vcx, &table).as_deref(), Some("sub/deep.txt"));
            }
            let mut on = "home";
            match way {
                "alt-left" | "without" => vcx.simulate_keystrokes("alt-left"),
                "ctrl-b" => {
                    on = "sub";
                    vcx.simulate_keystrokes("ctrl-b");
                }
                "two up" => {
                    on = &dir
                        .path()
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_string()
                        .leak()[..];
                    let up = dir.path().parent().unwrap().to_path_buf();
                    navigate_panel_to(vcx, &table, up);
                }
                _ => navigate_panel_to(vcx, &table, dir.path().to_path_buf()),
            }
            settle(vcx);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some(on), "{way}");
            let why = table.read_with(vcx, |t, cx| t.file_targets(cx).why());
            if way == "without" {
                // Up from a folder is for the whole of it.
                assert_eq!(why, Vec::<String>::new());
                continue;
            }
            assert_eq!(
                why,
                [format!(
                    "The cursor was on an item inside \u{201c}{on}\u{201d}; this is the whole \
                     folder."
                )],
                "{way}"
            );
            if way != "two up" {
                vcx.simulate_keystrokes("f8");
                wait_until(vcx, |vcx| !dialogs(&workspace, vcx).is_empty());
                assert!(home.join("sub/deep.txt").exists());
                vcx.simulate_keystrokes("escape");
            }
            settle(vcx);
        }
    });
}
