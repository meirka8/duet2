// SPDX-License-Identifier: MIT
//! The cursor on a file it only slid to, because the one it was on is gone
//! (FR-SEL-04): F8 asks there, whatever `confirm_delete` says -- unless
//! the user's own job took the file away.

use super::fast_keys::{asked_about, branch_view_at, dialogs, settle, told, walked};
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

const B_IS_GONE: &str = "\u{201c}b\u{201d} is gone, so the cursor moved to this file.";

/// Why the delete dialog asks about a file the user did not choose.
fn why(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Vec<String> {
    open_delete_dialog_state(workspace, vcx).read_with(vcx, |d, _| d.why().to_vec())
}

/// Whether a file key is about a file the user did not choose.
fn by_itself(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> bool {
    table.read_with(vcx, |t, cx| {
        matches!(
            t.file_targets(cx).chosen,
            crate::file_table::Chosen::ByItself { .. }
        )
    })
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

/// `found` as a list to feed to a panel.
fn unsorted(found: &[(String, Metadata)]) -> duet_index::DirectoryModel {
    let found = found.iter().map(|(name, meta)| (name.clone(), meta));
    file_table::fed_model(found, Default::default())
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
        assert_eq!(why(&workspace, vcx), [B_IS_GONE]);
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
        vcx.simulate_keystrokes("f8");
        assert!(by_itself(vcx, &table));
        vcx.dispatch_action(ConfirmDelete);
        // The dialog closes once the job is in the queue.
        wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());
        assert!(!by_itself(vcx, &table));
    });
}

/// The file comes back, as when a program saves by deleting and writing
/// anew: the cursor goes back to it, though others went in the meantime. It
/// is another file all the same; one that was only away is not.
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
        f8_asks(&workspace, vcx, &table, dir.path(), "c");
        vcx.simulate_keystrokes("f8");
        assert_eq!(
            why(&workspace, vcx),
            ["\u{201c}c\u{201d} was replaced since the cursor was put on it."]
        );
        vcx.simulate_keystrokes("escape");

        table.update(vcx, |t, cx| t.select_file_by_name("e", cx));
        let elsewhere = tempfile::tempdir_in(dir.path().parent().unwrap()).unwrap();
        std::fs::rename(dir.path().join("e"), elsewhere.path().join("e")).unwrap();
        wait_for_cursor(vcx, &table, "f");
        std::fs::rename(elsewhere.path().join("e"), dir.path().join("e")).unwrap();
        wait_for_cursor(vcx, &table, "e");
        f8_deletes(&workspace, vcx, &table, dir.path(), "e");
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
        assert!(dir.path().join("b").exists(), "the delete must have failed");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        f8_asks(&workspace, vcx, &table, dir.path(), "c");

        vcx.simulate_keystrokes("down up");
        f8_deletes(&workspace, vcx, &table, dir.path(), "c");
        wait_for_cursor(vcx, &table, "d");
        settle(vcx);
        std::fs::write(dir.path().join("c"), "c").unwrap();
        wait_until_live(vcx, |vcx| {
            table_names(vcx, &table).contains(&"c".to_string())
        });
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
            let said = workspace.read_with(vcx, |ws, cx| {
                let dialog = ws.copy_move_dialog.as_ref().unwrap().read(cx);
                (dialog.headline(), dialog.why().to_vec())
            });
            vcx.simulate_keystrokes("escape");
            said
        };
        let gone = vec![B_IS_GONE.to_string()];
        assert_eq!(
            title(vcx, "f5"),
            ("Copy \u{201c}c\u{201d} to:".into(), gone.clone())
        );
        assert_eq!(
            title(vcx, "f6"),
            ("Move \u{201c}c\u{201d} to:".into(), gone)
        );
        vcx.simulate_keystrokes("insert insert");
        assert_eq!(title(vcx, "f6"), ("Move 2 items to:".into(), vec![]));
    });
}

/// What the line under the field promises: a file or a link gets the name that is
/// typed, a folder and several items go into a folder.
#[gpui::test]
fn the_copy_dialog_says_what_a_new_path_is(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::os::unix::fs::symlink("sub", dir.path().join("to-sub")).unwrap();
        let table = at(&workspace, vcx, dir.path(), "a");
        let said = |vcx: &mut VisualTestContext, key: &str| {
            vcx.simulate_keystrokes(key);
            let said = workspace.read_with(vcx, |ws, cx| {
                let dialog = ws.copy_move_dialog.as_ref().unwrap().read(cx);
                dialog.what_is_made()
            });
            vcx.simulate_keystrokes("escape");
            said
        };
        let name = "A new path is a file\u{2019}s new name. End it with / to make a folder.";
        let folder = "A missing folder will be created.";
        for (on, says) in [("a", name), ("to-sub", name), ("sub", folder)] {
            table.update(vcx, |t, cx| t.select_file_by_name(on, cx));
            assert_eq!([said(vcx, "f5"), said(vcx, "f6")], [says; 2], "{on}");
        }
        table.update(vcx, |t, cx| t.select_file_by_name("a", cx));
        vcx.simulate_keystrokes("insert insert");
        assert_eq!(said(vcx, "f5"), folder);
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
        f8_asks(&workspace, vcx, &table, dir.path(), "sub/d");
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
                unsorted(&found),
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

/// The cursor is on one of the marked files that F8 deletes: it goes to the
/// next file, not down by as many rows, and the next F8 deletes that one.
#[gpui::test]
fn the_cursor_stays_beside_the_marked_files_it_was_on(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "a");
        vcx.simulate_keystrokes("insert insert insert");
        table.update(vcx, |t, cx| t.select_file_by_name("c", cx));
        vcx.simulate_keystrokes("f8");
        wait_until_live(vcx, |vcx| {
            !table_names(vcx, &table).contains(&"c".to_string())
        });
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("d"));
        f8_deletes(&workspace, vcx, &table, dir.path(), "d");
        wait_for_cursor(vcx, &table, "e");

        // The same while another program makes a file further up.
        std::fs::write(dir.path().join("aa"), "").unwrap();
        vcx.simulate_keystrokes("f8");
        wait_until_live(vcx, |vcx| {
            let names = table_names(vcx, &table);
            names.contains(&"aa".to_string()) && !names.contains(&"e".to_string())
        });
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("f"));
        assert_eq!(table_names(vcx, &table), ["aa", "f", "g", "h"]);
    });
}

/// The marked files are gone before F8: it asks about the one under the
/// cursor, and says why.
#[gpui::test]
fn f8_asks_when_the_marked_files_are_gone(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "a");
        vcx.simulate_keystrokes("insert insert");
        deleted_elsewhere(vcx, &table, dir.path(), "a");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        f8_asks(&workspace, vcx, &table, dir.path(), "c");
        vcx.simulate_keystrokes("f8");
        assert_eq!(
            why(&workspace, vcx),
            [
                "\u{201c}b\u{201d} was marked but is gone, so this is about the item under \
                 the cursor."
            ]
        );
        vcx.simulate_keystrokes("escape down up");
        f8_deletes(&workspace, vcx, &table, dir.path(), "c");
    });
}

/// A mark that the quick filter hides, when a reread under it takes the
/// cursor's file away: F8 is about neither.
#[gpui::test]
fn a_reread_under_a_filter_that_hides_the_marks(cx: &mut TestAppContext) {
    use crate::file_table::listing_gate;
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        for name in ["x1", "x2"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let table = at(&workspace, vcx, dir.path(), "a");
        vcx.simulate_keystrokes("insert");
        table.update(vcx, |t, cx| t.select_file_by_name("x1", cx));
        // A filter holds live refreshes back, but not a reread under way.
        let held = listing_gate::hold(dir.path());
        vcx.simulate_keystrokes("f2 ctrl-p x");
        assert_eq!(table_names(vcx, &table), ["x1", "x2"]);
        std::fs::remove_file(dir.path().join("x1")).unwrap();
        drop(held);
        wait_until(vcx, |vcx| table_names(vcx, &table) == ["x2"]);
        assert_eq!(selected_names_of(vcx, &table), ["a"]);
        // Not about the file that the cursor moved to, but about "a".
        vcx.simulate_keystrokes("f8");
        settle(vcx);
        assert!(dialogs(&workspace, vcx).is_empty());
        table.read_with(vcx, |t, _| {
            let said = t.last_live_notice().unwrap();
            assert!(said.contains("hidden by the filter"), "{said}");
        });
        for name in ["a", "x2"] {
            assert!(dir.path().join(name).exists(), "{name}");
        }
    });
}

/// Shift+F6: the cursor stays on the file under its new name, and F8 is
/// about that one.
#[gpui::test]
fn the_cursor_follows_a_renamed_file(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        vcx.simulate_keystrokes("shift-f6");
        let dialog = workspace.read_with(vcx, |ws, _| ws.rename_dialog.clone().unwrap());
        dialog.update_in(vcx, |dialog, window, cx| {
            dialog.set_name_value("gg", window, cx);
        });
        vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
        wait_for_cursor(vcx, &table, "gg");
        settle(vcx);
        f8_deletes(&workspace, vcx, &table, dir.path(), "gg");
        assert!(dir.path().join("c").exists());
    });
}

/// F3 on a file the cursor moved to by itself: the user has seen it.
#[gpui::test]
fn viewing_a_file_is_choosing_it(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        assert!(by_itself(vcx, &table));
        vcx.simulate_keystrokes("f3");
        assert_eq!(dialogs(&workspace, vcx), ["viewer"]);
        vcx.simulate_keystrokes("escape");
        assert!(!by_itself(vcx, &table));
        f8_deletes(&workspace, vcx, &table, dir.path(), "c");
    });
}

/// F8 again before the panel shows what the first one did: the same file is
/// not deleted a second time, nor asked about.
#[gpui::test]
fn a_file_on_its_way_out_is_not_deleted_again(cx: &mut TestAppContext) {
    let already = |name: &str| {
        format!("\u{201c}{name}\u{201d} is already being deleted or moved; nothing was done.")
    };
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        told(&workspace, vcx);
        // One turn: the first is still being planned.
        workspace.update_in(vcx, |ws, window, cx| {
            ws.open_delete_dialog(false, window, cx);
            ws.open_delete_dialog(false, window, cx);
        });
        assert_eq!(told(&workspace, vcx), [already("b")]);
        wait_for_cursor(vcx, &table, "c");
        jobs_over(&workspace, vcx, 1);

        // With a question, and the panel slow to follow.
        workspace.update(vcx, |ws, _| ws.confirm_delete = "always".into());
        let held = crate::file_table::listing_gate::hold(dir.path());
        vcx.simulate_keystrokes("f8");
        assert_eq!(asked_about(&workspace, vcx), question("c"));
        vcx.dispatch_action(ConfirmDelete);
        wait_until(vcx, |vcx| dialogs(&workspace, vcx).is_empty());
        jobs_over(&workspace, vcx, 2);
        assert_eq!(cursor_of(vcx, &table).as_deref(), Some("c"), "still shown");
        vcx.simulate_keystrokes("f8");
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        assert_eq!(told(&workspace, vcx), [already("c")]);
        drop(held);
        wait_for_cursor(vcx, &table, "d");
        vcx.simulate_keystrokes("f8");
        assert_eq!(asked_about(&workspace, vcx), question("d"));
    });
}

/// Marks that go in a branch view and in search results, and a branch view
/// whose reread is stopped before they came back.
#[gpui::test]
fn lost_marks_in_a_flat_listing_ask_as_well(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        fill(&sub);
        let table = branch_view_at(&workspace, vcx, dir.path());
        let mark = |vcx: &mut VisualTestContext, table: &Entity<FileTable>, name: &str| {
            table.update(vcx, |t, cx| t.select_file_by_name(name, cx));
            vcx.simulate_keystrokes("insert");
        };
        mark(vcx, &table, "sub/a");
        std::fs::remove_file(sub.join("a")).unwrap();
        vcx.simulate_keystrokes("f2");
        walked(vcx, &table);
        f8_asks(&workspace, vcx, &table, dir.path(), "sub/b");

        // Its own marks deleted, the cursor among them: no question.
        mark(vcx, &table, "sub/b");
        mark(vcx, &table, "sub/c");
        table.update(vcx, |t, cx| t.select_file_by_name("sub/c", cx));
        vcx.simulate_keystrokes("f8");
        wait_for_cursor(vcx, &table, "sub/d");
        walked(vcx, &table);
        assert!(!by_itself(vcx, &table));

        mark(vcx, &table, "sub/h");
        table.update(vcx, |t, cx| t.select_file_by_name("sub/d", cx));
        table.update(vcx, |t, cx| {
            t.reread_current_dir(true, cx);
            assert!(t.stop_branch_walk(cx));
        });
        let why = table.read_with(vcx, |t, cx| t.file_targets(cx).why());
        assert_eq!(why.len(), 2, "the cursor and the mark: {why:?}");

        let found = ["sub/e", "sub/f"].map(|name| {
            let meta = std::fs::symlink_metadata(dir.path().join(name)).unwrap();
            (name.to_string(), duet_search::metadata_from_std(&meta))
        });
        let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        panel.update_in(vcx, |panel, window, cx| {
            let root = dir.path().to_path_buf();
            panel.feed_listing(root, "found".into(), unsorted(&found), window, cx);
        });
        let table = left_active_table(&workspace, vcx);
        mark(vcx, &table, "sub/e");
        std::fs::remove_file(sub.join("e")).unwrap();
        vcx.simulate_keystrokes("f2");
        wait_until(vcx, |vcx| table_names(vcx, &table) == ["sub/f"]);
        f8_asks(&workspace, vcx, &table, dir.path(), "sub/f");
    });
}

/// F8, Enter, F8, Enter before the panel has followed: the second Enter was
/// meant for a dialog that does not open, not for the folder.
#[gpui::test]
fn enter_after_a_refused_f8_opens_nothing(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let table = at(&workspace, vcx, dir.path(), "sub");
        workspace.update_in(vcx, |ws, window, cx| {
            assert!(!ws.enter_is_early(window, cx));
            // As if a delete of it were being planned.
            let shown = ShownThen::of(ws, &table, window, cx);
            let handover = crate::dialog_job::Handover::new();
            ws.starting_deletes.push(StartingDelete {
                seq: u64::MAX,
                targets: vec![crate::file_table::local_vpath(&sub).unwrap()],
                shown,
                _quit: handover.given_up_at_quit(cx),
                handover,
            });
        });
        let here = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, _| *t.location() == dir.path().to_path_buf())
        };
        told(&workspace, vcx);
        vcx.simulate_keystrokes("f8 enter");
        assert_eq!(
            told(&workspace, vcx),
            ["\u{201c}sub\u{201d} is already being deleted or moved; nothing was done."]
        );
        assert!(here(vcx), "opened");
        vcx.executor().advance_clock(Duration::from_millis(310));
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| !here(vcx));
    });
}

/// Some of the marked files are on their way out: said, and the others go.
#[gpui::test]
fn f8_says_that_some_marked_files_are_on_their_way_out(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "a");
        told(&workspace, vcx);
        vcx.simulate_keystrokes("insert insert");
        // One turn: the first is still being planned.
        workspace.update_in(vcx, |ws, window, cx| {
            ws.open_delete_dialog(false, window, cx);
            table.update(cx, |t, cx| {
                t.state()
                    .update(cx, |state, _| state.delegate_mut().select_all());
            });
            ws.open_delete_dialog(false, window, cx);
        });
        assert_eq!(
            told(&workspace, vcx),
            ["2 of 8 marked items are already being deleted or moved."]
        );
        wait_until_live(vcx, |vcx| table_names(vcx, &table).is_empty());
    });
}

/// The active tab of the left panel after `change`, listed, with the
/// keyboard.
pub(super) fn after_tab_change(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    change: impl FnOnce(&mut Panel, &mut Window, &mut Context<Panel>),
) -> Entity<FileTable> {
    let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
    panel.update_in(vcx, change);
    let table = left_active_table(workspace, vcx);
    wait_until(vcx, |vcx| {
        table.read_with(vcx, |t, cx| {
            !t.state().read(cx).delegate().awaiting_listing()
        })
    });
    vcx.update(|window, cx| {
        let focus = panel.read(cx).active_focus_handle(cx);
        window.focus(&focus);
    });
    table
}

/// A tab closed on a file that is gone when it is opened again starts on
/// the first file: nobody chose that one.
#[gpui::test]
fn a_reopened_tab_asks_when_its_file_is_gone(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "d");
        let copy = after_tab_change(&workspace, vcx, |p, window, cx| {
            p.duplicate_active(window, cx);
        });
        assert!(!by_itself(vcx, &copy), "the file it was on is there");
        after_tab_change(&workspace, vcx, |p, window, cx| p.close_active(window, cx));
        std::fs::remove_file(dir.path().join("d")).unwrap();
        let again = after_tab_change(&workspace, vcx, |p, window, cx| {
            p.reopen_closed(window, cx);
        });
        f8_asks(&workspace, vcx, &again, dir.path(), "a");
        vcx.simulate_keystrokes("down up");
        f8_deletes(&workspace, vcx, &again, dir.path(), "a");
    });
}

/// What the user did not choose in a tab they did not choose in its copy,
/// nor after a restart.
#[gpui::test]
fn a_copy_of_a_tab_asks_as_the_tab_does(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        let saved = workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).snapshot(cx));
        assert_eq!(saved.tabs[0].cursor_name.as_deref(), Some("c"));
        assert_eq!(saved.tabs[0].cursor_moved_from.as_deref(), Some("b"));
        let copy = after_tab_change(&workspace, vcx, |p, window, cx| {
            p.duplicate_active(window, cx);
        });
        assert!(copy != table);
        f8_asks(&workspace, vcx, &copy, dir.path(), "c");
    });
}

/// Num + with a mask that nothing matches chooses nothing.
#[gpui::test]
fn a_mask_that_matches_nothing_chooses_nothing(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let dir = folder();
        let table = at(&workspace, vcx, dir.path(), "b");
        deleted_elsewhere(vcx, &table, dir.path(), "b");
        let apply = |vcx: &mut VisualTestContext, mask: &str| {
            let mask = duet_search::NameMask::parse(mask, false).unwrap();
            let mut result = table.update(vcx, |t, cx| t.apply_mask(mask, false, true, cx));
            let mut changed = None;
            wait_until(vcx, |_| {
                changed = result.try_recv().ok().flatten();
                changed.is_some()
            });
            changed
        };
        assert_eq!(apply(vcx, "*.tmp"), Some(0));
        f8_asks(&workspace, vcx, &table, dir.path(), "c");
        assert_eq!(apply(vcx, "g*"), Some(1));
        assert!(!by_itself(vcx, &table));
    });
}
