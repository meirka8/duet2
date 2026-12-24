// SPDX-License-Identifier: MIT
//! The cursor on a file it only slid to, because the one it was on is gone
//! (FR-SEL-04): F8 asks there, whatever `confirm_delete` says -- unless
//! the user's own job took the file away.

use super::fast_keys::{asked_about, branch_view_at, dialogs, settle, walked};
use super::stale_rows::with_no_confirmation;
use super::*;

/// A folder with the files `a` to `h`, each holding its own name.
fn folder() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fill(dir.path());
    dir
}

fn fill(dir: &Path) {
    for name in ["a", "b", "c", "d", "e", "f", "g", "h"] {
        std::fs::write(dir.join(name), name).unwrap();
    }
}

/// `dir` shown on the left and watched, the cursor on `name`.
fn at(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    dir: &Path,
    name: &str,
) -> Entity<FileTable> {
    focus_left_panel_at(workspace, vcx, dir);
    let table = left_active_table(workspace, vcx);
    wait_for_watch(vcx, &table, dir);
    table.update(vcx, |t, cx| t.select_file_by_name(name, cx));
    table
}

fn wait_for_cursor(vcx: &mut VisualTestContext, table: &Entity<FileTable>, name: &str) {
    wait_until_live(vcx, |vcx| cursor_of(vcx, table).as_deref() == Some(name));
}

/// Another program deletes `name`, and the panel shows it.
fn deleted_elsewhere(
    vcx: &mut VisualTestContext,
    table: &Entity<FileTable>,
    dir: &Path,
    name: &str,
) {
    std::fs::remove_file(dir.join(name)).unwrap();
    wait_until_live(vcx, |vcx| {
        table.read_with(vcx, |t, cx| {
            t.state().read(cx).delegate().display_row_of(name).is_none()
        })
    });
}

pub(super) fn question(name: &str) -> String {
    format!("Delete \u{201c}{name}\u{201d} permanently?")
}

/// F8 deletes `name`, under the cursor, without a word.
fn f8_deletes(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    table: &Entity<FileTable>,
    dir: &Path,
    name: &str,
) {
    assert_eq!(cursor_of(vcx, table).as_deref(), Some(name));
    vcx.simulate_keystrokes("f8");
    assert!(dialogs(workspace, vcx).is_empty(), "asked about {name}");
    wait_until_live(vcx, |_| !dir.join(name).exists());
    assert!(dialogs(workspace, vcx).is_empty(), "asked about {name}");
}

/// F8 asks about `name`, and Esc leaves it.
fn f8_asks(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    table: &Entity<FileTable>,
    dir: &Path,
    name: &str,
) {
    assert_eq!(cursor_of(vcx, table).as_deref(), Some(name));
    for key in ["f8", "shift-f8"] {
        vcx.simulate_keystrokes(key);
        assert_eq!(asked_about(workspace, vcx), question(name));
        vcx.simulate_keystrokes("escape");
        assert!(dialogs(workspace, vcx).is_empty());
    }
    assert!(dir.join(name).exists());
}

fn jobs_over(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, count: usize) {
    wait_until_live(vcx, |vcx| {
        workspace.read_with(vcx, |ws, _| {
            let jobs = ws.queue.snapshot();
            jobs.len() == count
                && jobs
                    .iter()
                    .all(|j| matches!(j.state, duet_ops::JobState::Terminal { .. }))
        })
    });
}

#[gpui::test]
fn f8_three_times_deletes_three_files_without_a_question(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        for (key, name, next) in [
            ("f8", "b", "c"),
            ("f8", "c", "d"),
            ("f8", "d", "e"),
            ("shift-f8", "e", "f"),
            ("shift-f8", "f", "g"),
        ] {
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some(name));
            vcx.simulate_keystrokes(key);
            wait_for_cursor(vcx, &table, next);
            assert!(dialogs(&workspace, vcx).is_empty(), "asked about {name}");
            assert!(!dir.path().join(name).exists());
        }
        // Every reread there may still be changes nothing about it.
        settle(vcx);
        f8_deletes(&workspace, vcx, &table, dir.path(), "g");
    });
}

#[gpui::test]
fn f8_asks_on_a_file_the_cursor_slid_to(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        // Asking and being told no changes nothing: twice.
        f8_asks(&workspace, vcx, &table, dir.path(), "c");
        // F2 lists the folder again, and the file it slid to goes as well.
        vcx.simulate_keystrokes("f2");
        settle(vcx);
        f8_asks(&workspace, vcx, &table, dir.path(), "c");
        deleted_elsewhere(vcx, &table, dir.path(), "c");
        f8_asks(&workspace, vcx, &table, dir.path(), "d");

        // Confirmed, it was the user who chose: on it goes without asking.
        vcx.simulate_keystrokes("f8");
        assert_eq!(asked_about(&workspace, vcx), question("d"));
        vcx.dispatch_action(ConfirmDelete);
        wait_for_cursor(vcx, &table, "e");
        f8_deletes(&workspace, vcx, &table, dir.path(), "e");
    });
}

#[gpui::test]
fn the_question_says_why_it_is_asked(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        vcx.simulate_keystrokes("f8");
        let lines =
            open_delete_dialog_state(&workspace, vcx).read_with(vcx, |d, _| d.scope_lines());
        assert_eq!(
            lines,
            ["The cursor was on \u{201c}b\u{201d}, which is no longer there."]
        );
    });
}

/// Once the user has said yes to the file, the lost one coming back while
/// the job is on its way does not take the cursor away.
#[gpui::test]
fn a_confirmed_file_keeps_the_cursor(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        let slid = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, cx| {
                let slid = t.state().read(cx).delegate().slid_from();
                slid.map(str::to_string)
            })
        };
        vcx.simulate_keystrokes("f8");
        assert_eq!(slid(vcx).as_deref(), Some("b"));
        let dialog = open_delete_dialog_state(&workspace, vcx);
        dialog.update_in(vcx, |dialog, window, cx| {
            dialog.confirm_for_test(window, cx);
        });
        assert_eq!(slid(vcx), None);
    });
}

/// The file comes back, as when a program saves by deleting and writing
/// anew: the cursor goes back to it, though others went in the meantime.
#[gpui::test]
fn the_cursor_returns_to_a_file_that_comes_back(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "c");
        deleted_elsewhere(vcx, &table, dir.path(), "c");
        deleted_elsewhere(vcx, &table, dir.path(), "d");
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("e"));
        std::fs::write(dir.path().join("d"), "d").unwrap();
        settle(vcx);
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("e"));
        std::fs::write(dir.path().join("c"), "c").unwrap();
        wait_for_cursor(vcx, &table, "c");
        f8_deletes(&workspace, vcx, &table, dir.path(), "c");
    });
}

#[gpui::test]
fn the_last_file_of_a_folder_comes_back(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("only"), "x").unwrap();
        let table = at(&workspace, vcx, dir.path(), "only");
        deleted_elsewhere(vcx, &table, dir.path(), "only");
        assert_eq!(cursor_of(vcx, &table), None);
        std::fs::write(dir.path().join("another"), "x").unwrap();
        settle(vcx);
        assert_eq!(cursor_of(vcx, &table), None);
        std::fs::write(dir.path().join("only"), "x").unwrap();
        wait_for_cursor(vcx, &table, "only");
    });
}

/// Whatever the user does to the cursor or to the marks makes the file
/// under it theirs: no question, and no way back.
#[gpui::test]
fn what_the_user_does_ends_it(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        type Act = fn(&mut VisualTestContext, &Entity<FileTable>);
        let acts: [(&str, Act); 7] = [
            ("arrows", |vcx, _| vcx.simulate_keystrokes("down up")),
            ("click", |vcx, table| {
                table.update(vcx, |t, cx| {
                    let row = t.state().read(cx).delegate().display_row().unwrap();
                    t.move_cursor_to(row, cx);
                });
            }),
            ("quick search", |vcx, _| {
                vcx.simulate_keystrokes("c escape");
            }),
            ("Insert", |vcx, _| {
                vcx.simulate_keystrokes("insert up insert up");
            }),
            ("Space", |vcx, _| vcx.simulate_keystrokes("space space")),
            ("select all", |vcx, table| {
                table.update(vcx, |t, cx| {
                    t.state().update(cx, |state, _| {
                        state.delegate_mut().select_all();
                        state.delegate_mut().deselect_all();
                    });
                });
            }),
            ("Shift+arrows", |vcx, _| {
                vcx.simulate_keystrokes("shift-down shift-up space");
            }),
        ];
        for (what, act) in acts {
            let dir = folder();
            let table = at(&workspace, vcx, dir.path(), "b");
            deleted_elsewhere(vcx, &table, dir.path(), "b");
            f8_asks(&workspace, vcx, &table, dir.path(), "c");
            act(vcx, &table);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("c"), "{what}");
            table.read_with(vcx, |t, cx| {
                let marked = t.state().read(cx).delegate().selected_names();
                assert!(marked.is_empty(), "{what}: {marked:?}");
            });
            std::fs::write(dir.path().join("b"), "b").unwrap();
            settle(vcx);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("c"), "{what}");
            f8_deletes(&workspace, vcx, &table, dir.path(), "c");
            settle(vcx);
        }
    });
}

/// Sorting is not pointing at a file.
#[gpui::test]
fn sorting_does_not_end_it(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        vcx.simulate_keystrokes("ctrl-f6");
        f8_asks(&workspace, vcx, &table, dir.path(), "c");
    });
}

/// Another folder's cursor has nothing to do with it.
#[gpui::test]
fn leaving_the_folder_ends_it(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (dir, other) = (folder(), folder());
        let table = at(&workspace, vcx, dir.path(), "b");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        focus_left_panel_at(&workspace, vcx, other.path());
        settle(vcx);
        f8_deletes(&workspace, vcx, &table, other.path(), "a");
    });
}

/// The user's F8 takes `b` while another program takes `c`, the file they
/// expect next: the panel learns of both at once, and the cursor is on `d`.
#[gpui::test]
fn a_file_deleted_elsewhere_during_a_job_is_not_the_jobs(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        std::fs::remove_file(dir.path().join("c")).unwrap();
        vcx.simulate_keystrokes("f8");
        wait_for_cursor(vcx, &table, "d");
        settle(vcx);
        f8_asks(&workspace, vcx, &table, dir.path(), "d");
    });
}

/// The job is on other files than the one under the cursor.
#[gpui::test]
fn a_job_on_other_files_explains_nothing(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "g");
        vcx.simulate_keystrokes("insert");
        table.update(vcx, |t, cx| t.select_file_by_name("b", cx));
        std::fs::remove_file(dir.path().join("b")).unwrap();
        vcx.simulate_keystrokes("f8");
        wait_until_live(vcx, |_| !dir.path().join("g").exists());
        wait_for_cursor(vcx, &table, "c");
        settle(vcx);
        f8_asks(&workspace, vcx, &table, dir.path(), "c");
    });
}

/// A delete that fails leaves nothing behind: when the file goes later, it
/// was not Duet's doing. Nor was it when Duet deleted a file of that name
/// before this one was made.
#[gpui::test]
fn names_of_an_earlier_job_do_not_linger(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let mode = |mode| {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let table = at(&workspace, vcx, dir.path(), "b");
        mode(0o555);
        vcx.simulate_keystrokes("f8");
        jobs_over(&workspace, vcx, 1);
        mode(0o755);
        settle(vcx);
        assert!(dir.path().join("b").exists(), "the delete must have failed");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        f8_asks(&workspace, vcx, &table, dir.path(), "c");

        vcx.simulate_keystrokes("down up");
        f8_deletes(&workspace, vcx, &table, dir.path(), "c");
        wait_for_cursor(vcx, &table, "d");
        settle(vcx);
        std::fs::write(dir.path().join("c"), "c").unwrap();
        settle(vcx);
        table.update(vcx, |t, cx| t.select_file_by_name("c", cx));
        deleted_elsewhere(vcx, &table, dir.path(), "c");
        f8_asks(&workspace, vcx, &table, dir.path(), "d");
    });
}

/// F6 is the user's own as well.
#[gpui::test]
fn no_question_after_a_move(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (dir, other) = (folder(), tempfile::tempdir().unwrap());
        let right =
            workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
        navigate_panel_to(vcx, &right, other.path().to_path_buf());
        let table = at(&workspace, vcx, dir.path(), "b");
        vcx.simulate_keystrokes("f6");
        assert_eq!(dialogs(&workspace, vcx), ["copy/move"]);
        vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
        wait_for_cursor(vcx, &table, "c");
        assert!(other.path().join("b").exists());
        settle(vcx);
        f8_deletes(&workspace, vcx, &table, dir.path(), "c");
    });
}

/// F5 and F6 on such a file name it in their dialog.
#[gpui::test]
fn the_copy_and_move_dialogs_name_the_file(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (dir, other) = (folder(), tempfile::tempdir().unwrap());
        let right =
            workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
        navigate_panel_to(vcx, &right, other.path().to_path_buf());
        let table = at(&workspace, vcx, dir.path(), "b");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        let title = |vcx: &mut VisualTestContext, key: &str| {
            vcx.simulate_keystrokes(key);
            let title = workspace.read_with(vcx, |ws, cx| {
                ws.copy_move_dialog.as_ref().unwrap().read(cx).headline()
            });
            vcx.simulate_keystrokes("escape");
            title
        };
        assert_eq!(title(vcx, "f5"), "Copy \u{201c}c\u{201d} to:");
        assert_eq!(title(vcx, "f6"), "Move \u{201c}c\u{201d} to:");
        vcx.simulate_keystrokes("insert insert");
        assert_eq!(title(vcx, "f6"), "Move 2 items to:");
    });
}

/// A branch view and search results are read again the same way.
#[gpui::test]
fn a_flat_listing_asks_as_well(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        fill(&sub);
        let table = branch_view_at(&workspace, vcx, dir.path());
        table.update(vcx, |t, cx| t.select_file_by_name("sub/b", cx));
        // The user's own first.
        for (name, next) in [("sub/b", "sub/c"), ("sub/c", "sub/d")] {
            f8_deletes(&workspace, vcx, &table, dir.path(), name);
            wait_for_cursor(vcx, &table, next);
            settle(vcx);
            walked(vcx, &table);
        }
        std::fs::remove_file(sub.join("d")).unwrap();
        vcx.simulate_keystrokes("f2");
        walked(vcx, &table);
        f8_asks(&workspace, vcx, &table, dir.path(), "sub/e");
        std::fs::write(sub.join("d"), "d").unwrap();
        vcx.simulate_keystrokes("f2");
        walked(vcx, &table);
        f8_deletes(&workspace, vcx, &table, dir.path(), "sub/d");
        settle(vcx);

        let found = ["sub/e", "sub/f", "sub/g", "sub/h"].map(|name| {
            let meta = std::fs::symlink_metadata(dir.path().join(name)).unwrap();
            (name.to_string(), duet_search::metadata_from_std(&meta))
        });
        let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        panel.update_in(vcx, |panel, window, cx| {
            panel.feed_listing(
                dir.path().to_path_buf(),
                "found".into(),
                found.to_vec(),
                window,
                cx,
            );
        });
        let table = left_active_table(&workspace, vcx);
        table.update(vcx, |t, cx| t.select_file_by_name("sub/e", cx));
        f8_deletes(&workspace, vcx, &table, dir.path(), "sub/e");
        wait_for_cursor(vcx, &table, "sub/f");
        settle(vcx);
        std::fs::remove_file(sub.join("f")).unwrap();
        vcx.simulate_keystrokes("f2");
        wait_for_cursor(vcx, &table, "sub/g");
        f8_asks(&workspace, vcx, &table, dir.path(), "sub/g");
    });
}

/// Esc stops a branch view's reread before it found the cursor's file.
#[gpui::test]
fn a_stopped_reread_asks_as_well(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = branch_view_at(&workspace, vcx, dir.path());
        table.update(vcx, |t, cx| t.select_file_by_name("e", cx));
        table.update(vcx, |t, cx| {
            t.reread_current_dir(true, cx);
            let meta = duet_types::Metadata::minimal(duet_types::EntryKind::File);
            t.feed_branch_entries_for_test(vec![("a".into(), meta)], false, cx);
            assert!(t.stop_branch_walk(cx));
        });
        f8_asks(&workspace, vcx, &table, dir.path(), "a");
    });
}
