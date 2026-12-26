// SPDX-License-Identifier: MIT
//! A paste between Ctrl+V and its job being in the queue, which takes a while
//! on a slow drive.

use super::fast_keys::{dialogs, told};
use super::while_planning::{jobs, let_go, on_disk, two_folders};
use super::*;
use crate::dialog_job::planning_gate::{Where, hold};

const COPY: &str = "Preparing the copy\u{2026} (Esc cancels)";
const MOVE: &str = "Preparing the move\u{2026} (Esc cancels)";

fn focus(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, side: PanelSide) {
    workspace.update_in(vcx, |ws, window, cx| {
        let handle = ws.table_on(side, cx).read(cx).focus_handle(cx);
        window.focus(&handle);
    });
    let _ = vcx.update(|window, cx| window.draw(cx));
}

/// Copies or cuts `a.txt` in the left panel, and goes to the right one.
fn take(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, cut: bool) {
    vcx.update(|window, _| window.activate_window());
    vcx.run_until_parked();
    focus(workspace, vcx, PanelSide::Left);
    vcx.simulate_keystrokes(if cut { "ctrl-x" } else { "ctrl-c" });
    focus(workspace, vcx, PanelSide::Right);
    told(workspace, vcx);
    vcx.update(|window, cx| window.clear_notifications(cx));
}

fn notice(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Option<String> {
    vcx.run_until_parked();
    workspace.read_with(vcx, |ws, _| ws.paste_notice.clone())
}

fn wait_for_the_notice(vcx: &mut VisualTestContext) {
    vcx.run_until_parked();
    vcx.executor().advance_clock(Duration::from_millis(150));
    vcx.run_until_parked();
}

fn on_the_clipboard(
    vcx: &mut VisualTestContext,
) -> Option<duet_platform::clipboard::FileClipboard> {
    vcx.update(|_, cx| clipboard::read_files(cx))
}

fn is_marked_cut(vcx: &mut VisualTestContext, dir: &Path) -> bool {
    vcx.update(|_, cx| CutMarks::names_for(cx, dir).is_some_and(|names| names.contains("a.txt")))
}

/// Esc before the job is in the queue: nothing is done, and what was cut is
/// still cut, on the clipboard too. Pasted again, it goes.
#[gpui::test]
fn esc_stops_a_paste(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for at in [Where::Waiting, Where::InASystemCall] {
            for cut in [false, true] {
                let (left, right) = two_folders(&workspace, vcx);
                let before = (on_disk(left.path()), on_disk(right.path()));
                let had = jobs(&workspace, vcx);
                take(&workspace, vcx, cut);
                let taken = on_the_clipboard(vcx);
                assert!(taken.is_some());

                let held = hold(at);
                vcx.simulate_keystrokes("ctrl-v");
                assert_eq!(notice(&workspace, vcx), None, "not at once");
                wait_for_the_notice(vcx);
                let text = if cut { MOVE } else { COPY };
                assert_eq!(notice(&workspace, vcx).as_deref(), Some(text));
                assert_eq!(vcx.update(|w, cx| w.notifications(cx).len()), 1);
                assert_eq!(on_the_clipboard(vcx), taken);
                assert_eq!(is_marked_cut(vcx, left.path()), cut);

                vcx.simulate_keystrokes("escape");
                let said = if cut {
                    "Move cancelled; nothing was moved."
                } else {
                    "Copy cancelled; nothing was copied."
                };
                assert_eq!(told(&workspace, vcx), [said], "at once");
                assert_eq!(notice(&workspace, vcx), None);
                let_go(vcx, held);
                assert_eq!(told(&workspace, vcx), Vec::<String>::new(), "only once");
                assert_eq!(jobs(&workspace, vcx), had);
                let after = (on_disk(left.path()), on_disk(right.path()));
                assert_eq!(after, before);
                assert_eq!(on_the_clipboard(vcx), taken);
                assert_eq!(is_marked_cut(vcx, left.path()), cut);

                // The notice goes when the job starts, too.
                vcx.update(|window, cx| window.clear_notifications(cx));
                let held = hold(at);
                vcx.simulate_keystrokes("ctrl-v");
                wait_for_the_notice(vcx);
                assert_eq!(notice(&workspace, vcx).as_deref(), Some(text));
                drop(held);
                wait_until(vcx, |vcx| {
                    notice(&workspace, vcx).is_none() && right.path().join("a.txt").exists()
                });
                wait_until(vcx, |_| left.path().join("a.txt").exists() != cut);
                assert_eq!(on_the_clipboard(vcx).is_none(), cut);
                assert!(!is_marked_cut(vcx, left.path()));
                wait_until(vcx, |vcx| {
                    vcx.update(|w, cx| w.notifications(cx).is_empty())
                });
            }
        }
    });
}

/// Esc still does what else it is for, first: one press ends one thing.
#[gpui::test]
fn esc_stops_a_paste_last(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_left, right) = two_folders(&workspace, vcx);
        take(&workspace, vcx, false);
        let held = hold(Where::Waiting);
        vcx.simulate_keystrokes("ctrl-v");
        wait_for_the_notice(vcx);
        let goes_on = |vcx: &mut VisualTestContext| {
            assert_eq!(notice(&workspace, vcx).as_deref(), Some(COPY));
        };

        let table = workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx));
        let searches = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, cx| t.quick_search_indicator_text(cx).is_some())
        };
        vcx.simulate_keystrokes("ctrl-p");
        assert!(searches(vcx));
        vcx.simulate_keystrokes("escape");
        assert!(!searches(vcx));
        goes_on(vcx);

        vcx.simulate_keystrokes("f7");
        assert_eq!(dialogs(&workspace, vcx), ["mkdir"]);
        vcx.simulate_keystrokes("escape");
        assert_eq!(dialogs(&workspace, vcx), Vec::<&str>::new());
        goes_on(vcx);

        workspace.update_in(vcx, |ws, window, cx| {
            ws.focus_command_line(false, window, cx);
        });
        let _ = vcx.update(|window, cx| window.draw(cx));
        vcx.simulate_input("ls");
        let typed = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| ws.command_line.read(cx).value(cx))
        };
        assert_eq!(typed(vcx), "ls");
        vcx.simulate_keystrokes("escape");
        assert_eq!(typed(vcx), "");
        goes_on(vcx);

        // Then it leads back to the panel, as ever.
        let in_the_panel = |vcx: &mut VisualTestContext| {
            vcx.update(|window, cx| table.read(cx).focus_handle(cx).is_focused(window))
        };
        told(&workspace, vcx);
        assert!(!in_the_panel(vcx));
        vcx.simulate_keystrokes("escape");
        assert!(in_the_panel(vcx));
        goes_on(vcx);
        assert_eq!(told(&workspace, vcx), Vec::<String>::new());

        vcx.simulate_keystrokes("escape");
        assert_eq!(notice(&workspace, vcx), None);
        let said = told(&workspace, vcx);
        assert_eq!(said, ["Copy cancelled; nothing was copied."]);
        let_go(vcx, held);
        assert_eq!(jobs(&workspace, vcx), 0);
        assert!(!right.path().join("a.txt").exists());
    });
}

/// Pastes while one is being prepared: the same copy again is that one, and
/// one to somewhere else goes on beside it. Esc ends both.
#[gpui::test]
fn two_copies_at_once(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for esc in [true, false] {
            let (_left, right) = two_folders(&workspace, vcx);
            let other = tempfile::tempdir().unwrap();
            let had = jobs(&workspace, vcx);
            take(&workspace, vcx, false);
            let held = hold(Where::Waiting);
            vcx.simulate_keystrokes("ctrl-v ctrl-v ctrl-v");
            assert_eq!(held.waiting(), 1);
            assert_eq!(
                told(&workspace, vcx),
                ["This copy is still being prepared; nothing more was done. Esc cancels it."]
            );
            let table = workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx));
            navigate_panel_to(vcx, &table, other.path().to_path_buf());
            vcx.simulate_keystrokes("ctrl-v");
            assert_eq!(held.waiting(), 2);
            wait_for_the_notice(vcx);
            assert_eq!(
                notice(&workspace, vcx).as_deref(),
                Some("Preparing 2 pastes\u{2026} (Esc cancels them all)")
            );
            let there = || [&right, &other].map(|dir| dir.path().join("a.txt").exists());
            if esc {
                vcx.simulate_keystrokes("escape");
                assert_eq!(
                    told(&workspace, vcx),
                    ["2 pastes cancelled; nothing was copied or moved."]
                );
                let_go(vcx, held);
                assert_eq!(jobs(&workspace, vcx), had);
                assert_eq!(there(), [false, false]);
            } else {
                drop(held);
                wait_until(vcx, |_| there() == [true, true]);
                wait_until(vcx, |vcx| notice(&workspace, vcx).is_none());
                assert_eq!(jobs(&workspace, vcx), had + 2);
            }
        }
    });
}

/// Files that are cut go to one place.
#[gpui::test]
fn cut_files_are_not_pasted_twice(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (left, right) = two_folders(&workspace, vcx);
        let other = tempfile::tempdir().unwrap();
        take(&workspace, vcx, true);
        let held = hold(Where::Waiting);
        vcx.simulate_keystrokes("ctrl-v");
        let table = workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx));
        navigate_panel_to(vcx, &table, other.path().to_path_buf());
        vcx.simulate_keystrokes("ctrl-v");
        assert_eq!(held.waiting(), 1);
        assert_eq!(
            told(&workspace, vcx),
            [
                "The move of these files is still being prepared; nothing more was done. Esc \
              cancels it."
            ]
        );
        drop(held);
        wait_until(vcx, |_| !left.path().join("a.txt").exists());
        assert!(right.path().join("a.txt").exists());
        assert!(!other.path().join("a.txt").exists());
        assert_eq!(jobs(&workspace, vcx), 1);
    });
}

/// What the user copies while a cut is being pasted stays on the clipboard.
#[gpui::test]
fn a_paste_does_not_empty_a_newer_clipboard(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (left, _right) = two_folders(&workspace, vcx);
        take(&workspace, vcx, true);
        let held = hold(Where::Waiting);
        vcx.simulate_keystrokes("ctrl-v");
        vcx.update(|_, cx| clipboard::write_text(cx, "newer".into()));
        drop(held);
        wait_until(vcx, |_| !left.path().join("a.txt").exists());
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.starting_pastes.is_empty())
        });
        let text = vcx.update(|_, cx| cx.read_from_clipboard()?.text());
        assert_eq!(text.as_deref(), Some("newer"));
    });
}

/// Esc a moment after the job was handed over: it had begun, or was done.
#[gpui::test]
fn esc_too_late_for_a_paste(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for cut in [false, true] {
            let (_left, _right) = two_folders(&workspace, vcx);
            take(&workspace, vcx, cut);
            let held = hold(Where::HandedOver);
            vcx.simulate_keystrokes("ctrl-v");
            wait_until(vcx, |_| held.reached());
            vcx.simulate_keystrokes("escape");
            assert_eq!(told(&workspace, vcx), Vec::<String>::new());
            let_go(vcx, held);
            let mut said = Vec::new();
            wait_until(vcx, |vcx| {
                said.extend(told(&workspace, vcx));
                !said.is_empty()
            });
            assert_eq!(said.len(), 1, "{said:?}");
            // Without a start it is the usual message, and the cut stays.
            let late = said[0].starts_with("Too late to cancel: ");
            assert!(late || said[0].contains(" cancelled; nothing was "));
            assert_eq!(on_the_clipboard(vcx).is_none(), cut && late);
        }
    });
}

/// The file is gone by the time the move is prepared: it stays cut.
#[gpui::test]
fn a_paste_that_cannot_be_prepared(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (left, _right) = two_folders(&workspace, vcx);
        take(&workspace, vcx, true);
        let held = hold(Where::Waiting);
        vcx.simulate_keystrokes("ctrl-v");
        wait_for_the_notice(vcx);
        std::fs::remove_file(left.path().join("a.txt")).unwrap();
        drop(held);
        wait_until(vcx, |vcx| notice(&workspace, vcx).is_none());
        let said = told(&workspace, vcx);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with("Couldn't paste: "), "{said:?}");
        assert!(on_the_clipboard(vcx).is_some());
        assert_eq!(jobs(&workspace, vcx), 0);
    });
}

#[gpui::test]
fn closing_the_window_gives_a_paste_up(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (left, right) = two_folders(&workspace, vcx);
        let (queue, _, _) = queue_state_dir_and_handle(&workspace, vcx);
        take(&workspace, vcx, true);
        let held = hold(Where::InASystemCall);
        vcx.simulate_keystrokes("ctrl-v");
        wait_until(vcx, |_| held.reached());
        vcx.update(|window, _| window.remove_window());
        vcx.cx.update(|cx| cx.shutdown());
        held.open();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(queue.snapshot().len(), 0);
        assert!(left.path().join("a.txt").exists());
        assert!(!right.path().join("a.txt").exists());
    });
}

fn is_over(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
    vcx.run_until_parked();
    workspace.read_with(vcx, |ws, _| ws.starting_pastes.is_empty())
}

/// Another program has the focus when the move gets into the queue: the
/// clipboard can't be emptied then, and the cut is still not pasted again.
#[gpui::test]
fn a_cut_pasted_while_another_program_has_the_focus(cx: &mut TestAppContext) {
    #[derive(Clone, Copy, PartialEq)]
    enum Then {
        Nothing,
        /// The other program puts something on the clipboard.
        Newer,
        /// The same file is back, and cut in Duet.
        CutAgain,
    }
    with_workspace(cx, |workspace, vcx| {
        for then in [Then::Nothing, Then::Newer, Then::CutAgain] {
            let (left, right) = two_folders(&workspace, vcx);
            let source = left.path().join("a.txt");
            take(&workspace, vcx, true);
            let taken = on_the_clipboard(vcx);
            let held = hold(Where::Waiting);
            vcx.simulate_keystrokes("ctrl-v");
            vcx.deactivate_window();
            drop(held);
            wait_until(vcx, |vcx| is_over(&workspace, vcx) && !source.exists());
            assert!(right.path().join("a.txt").exists());
            assert!(!is_marked_cut(vcx, left.path()), "at once");
            assert_eq!(on_the_clipboard(vcx), taken, "not ours to change");

            // A new file has the old name. It was not cut.
            let had = jobs(&workspace, vcx);
            std::fs::write(&source, b"new").unwrap();
            told(&workspace, vcx);
            vcx.simulate_keystrokes("ctrl-v");
            assert!(is_over(&workspace, vcx));
            assert_eq!(
                told(&workspace, vcx),
                ["These files were cut and pasted already; nothing more was done."]
            );
            assert_eq!(jobs(&workspace, vcx), had);

            let newer = "newer".to_string();
            match then {
                Then::Nothing => {}
                Then::Newer => vcx.update(|_, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(newer.clone()));
                }),
                Then::CutAgain => {
                    let table = left_active_table(&workspace, vcx);
                    navigate_panel_to(vcx, &table, left.path().to_path_buf());
                    table.update(vcx, |t, cx| t.select_file_by_name("a.txt", cx));
                    focus(&workspace, vcx, PanelSide::Left);
                    vcx.simulate_keystrokes("ctrl-x");
                }
            }
            vcx.update(|window, _| window.activate_window());
            vcx.run_until_parked();
            let files = on_the_clipboard(vcx);
            let text = vcx.update(|_, cx| cx.read_from_clipboard()?.text());
            match then {
                Then::Nothing => assert_eq!(files, None),
                Then::Newer => assert_eq!(text, Some(newer)),
                Then::CutAgain => {
                    assert_eq!(files, taken);
                    assert!(is_marked_cut(vcx, left.path()));
                }
            }
            assert!(source.exists());
        }
    });
}

/// Esc came too late for a move: until it is known what became of it, the
/// same files are not moved elsewhere, and there is nothing more to give up.
#[gpui::test]
fn a_move_given_up_too_late_is_not_pasted_again(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_left, _right) = two_folders(&workspace, vcx);
        let other = tempfile::tempdir().unwrap();
        take(&workspace, vcx, true);
        // Now: no folder is read while the job is held.
        let table = left_active_table(&workspace, vcx);
        navigate_panel_to(vcx, &table, other.path().to_path_buf());
        let held = hold(Where::HandedOver);
        vcx.simulate_keystrokes("ctrl-v");
        wait_until(vcx, |_| held.reached());
        wait_for_the_notice(vcx);
        assert_eq!(notice(&workspace, vcx).as_deref(), Some(MOVE));
        vcx.simulate_keystrokes("escape");
        assert_eq!(notice(&workspace, vcx), None);

        focus(&workspace, vcx, PanelSide::Left);
        told(&workspace, vcx);
        vcx.simulate_keystrokes("ctrl-v ctrl-v");
        assert_eq!(
            told(&workspace, vcx),
            ["Duet may be moving these files already; nothing more was done."]
        );
        assert_eq!(notice(&workspace, vcx), None);
        let again = workspace.update_in(vcx, |ws, window, cx| ws.give_up_pastes(window, cx));
        assert!(!again);
        let_go(vcx, held);
        wait_until(vcx, |vcx| is_over(&workspace, vcx));
        assert_eq!(told(&workspace, vcx).len(), 1);
        assert!(jobs(&workspace, vcx) <= 1);
        assert!(!other.path().join("a.txt").exists());
    });
}

/// Esc in time for one paste and too late for another: what it says of the
/// first is not that nothing was copied.
#[gpui::test]
fn esc_too_late_for_one_of_two_pastes(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_left, _right) = two_folders(&workspace, vcx);
        let other = tempfile::tempdir().unwrap();
        take(&workspace, vcx, false);
        // Now: no folder is read while the job is held.
        let table = left_active_table(&workspace, vcx);
        navigate_panel_to(vcx, &table, other.path().to_path_buf());
        let late = hold(Where::HandedOver);
        vcx.simulate_keystrokes("ctrl-v");
        wait_until(vcx, |_| late.reached());
        focus(&workspace, vcx, PanelSide::Left);
        let in_time = hold(Where::Waiting);
        vcx.simulate_keystrokes("ctrl-v");
        assert_eq!(in_time.waiting(), 1);
        told(&workspace, vcx);
        vcx.simulate_keystrokes("escape");
        assert_eq!(told(&workspace, vcx), ["Copy cancelled."]);
        let_go(vcx, late);
        let_go(vcx, in_time);
        wait_until(vcx, |vcx| is_over(&workspace, vcx));
        let said = told(&workspace, vcx);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(!said[0].contains("nothing"), "{said:?}");
        assert!(!other.path().join("a.txt").exists());
    });
}

/// The same copy again once the first is in the queue is a job of its own,
/// which asks about the file that is there now.
#[gpui::test]
fn the_same_copy_twice_in_a_row(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_left, right) = two_folders(&workspace, vcx);
        take(&workspace, vcx, false);
        vcx.simulate_keystrokes("ctrl-v");
        wait_until(vcx, |vcx| {
            is_over(&workspace, vcx) && right.path().join("a.txt").exists()
        });
        vcx.simulate_keystrokes("ctrl-v");
        wait_until(vcx, |vcx| {
            is_over(&workspace, vcx)
                && workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some())
        });
        assert_eq!(jobs(&workspace, vcx), 2);
        assert_eq!(told(&workspace, vcx), Vec::<String>::new());
    });
}

/// The tab a paste was started in is closed while it is prepared: it goes on,
/// to the folder it was for, and Esc still stops it.
#[gpui::test]
fn the_tab_is_closed_while_a_paste_is_prepared(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for esc in [true, false] {
            let (_left, right) = two_folders(&workspace, vcx);
            let had = jobs(&workspace, vcx);
            take(&workspace, vcx, false);
            let table = |vcx: &mut VisualTestContext| {
                workspace.read_with(vcx, |ws, cx| ws.table_on(PanelSide::Right, cx))
            };
            let first = table(vcx);
            vcx.simulate_keystrokes("ctrl-t");
            let tab = table(vcx);
            assert_ne!(tab, first);
            focus(&workspace, vcx, PanelSide::Right);
            let held = hold(Where::Waiting);
            vcx.simulate_keystrokes("ctrl-v");
            assert_eq!(held.waiting(), 1);
            vcx.simulate_keystrokes("ctrl-w");
            assert_eq!(table(vcx), first);
            let elsewhere = tempfile::tempdir().unwrap();
            navigate_panel_to(vcx, &first, elsewhere.path().to_path_buf());
            wait_for_the_notice(vcx);
            assert_eq!(notice(&workspace, vcx).as_deref(), Some(COPY));
            if esc {
                vcx.simulate_keystrokes("escape");
                let said = told(&workspace, vcx);
                assert_eq!(said, ["Copy cancelled; nothing was copied."]);
                let_go(vcx, held);
                assert_eq!(jobs(&workspace, vcx), had);
                assert!(!right.path().join("a.txt").exists());
            } else {
                drop(held);
                wait_until(vcx, |_| right.path().join("a.txt").exists());
                wait_until(vcx, |vcx| notice(&workspace, vcx).is_none());
                assert_eq!(jobs(&workspace, vcx), had + 1);
                assert!(!elsewhere.path().join("a.txt").exists());
            }
        }
    });
}
