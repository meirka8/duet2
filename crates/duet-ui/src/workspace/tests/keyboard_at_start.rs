// SPDX-License-Identifier: MIT
//! Who has the keyboard when the window opens: the dialog about what the last
//! run left unfinished, if there is one, and the left panel after it.

use super::*;

fn with_an_unfinished_job(
    cx: &mut TestAppContext,
    f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext),
) {
    let dir = tempfile::tempdir().unwrap();
    let dest = crate::file_table::local_vpath(&dir.path().join("made")).unwrap();
    with_configured_workspace_and_recovery_seed(
        cx,
        move |state_dir| {
            let step = duet_ops::Step::CreateDir { dest, mode: None };
            let plan = duet_ops::Plan::new(vec![step], duet_ops::PlanOptions::default());
            write_dangling_journal(state_dir, JobId(7), JobKind::CreateDir, &plan, 0, None);
        },
        |workspace, vcx, _| {
            recovery_dialog_state(&workspace, vcx);
            workspace.update_in(vcx, |ws, window, cx| ws.focus_at_start(window, cx));
            vcx.run_until_parked();
            f(workspace, vcx);
        },
    );
}

/// Permanent deletes that the last run left, of `files`, one job each.
fn with_unfinished_deletes(
    cx: &mut TestAppContext,
    f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext, &[PathBuf]),
) {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<PathBuf> = (0..3).map(|i| dir.path().join(format!("f{i}"))).collect();
    for file in &files {
        std::fs::write(file, "of the interrupted delete").unwrap();
    }
    let paths = files.clone();
    with_configured_workspace_and_recovery_seed(
        cx,
        move |state_dir| {
            for (i, file) in paths.iter().enumerate() {
                let step = duet_ops::Step::Remove {
                    target: crate::file_table::local_vpath(file).unwrap(),
                    mode: duet_ops::RemoveMode::File,
                    depends_on: None,
                };
                let plan = duet_ops::Plan::new(vec![step], duet_ops::PlanOptions::default());
                let kind = JobKind::Delete { permanent: true };
                write_dangling_journal(state_dir, JobId(7 + i as u64), kind, &plan, 0, None);
            }
        },
        |workspace, vcx, _| {
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_some())
            });
            workspace.update_in(vcx, |ws, window, cx| ws.focus_at_start(window, cx));
            vcx.run_until_parked();
            f(workspace, vcx, &files);
        },
    );
}

fn hold_down(vcx: &mut VisualTestContext, key: &str) {
    vcx.simulate_event(gpui::KeyDownEvent {
        keystroke: gpui::Keystroke::parse(key).unwrap(),
        is_held: true,
    });
}

fn there(files: &[PathBuf]) -> usize {
    files.iter().filter(|file| file.exists()).count()
}

fn listed(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> usize {
    workspace.read_with(vcx, |ws, cx| {
        let list = ws.recovery_dialog.as_ref();
        list.map_or(0, |list| list.read(cx).reports().len())
    })
}

/// The list comes up by itself, with deletes in it: no key that was on its way
/// goes on with one or discards it, nor one held down, however long.
#[gpui::test]
fn no_early_or_held_key_is_an_answer_to_the_recovery_dialog(cx: &mut TestAppContext) {
    with_unfinished_deletes(cx, |workspace, vcx, files| {
        for key in ["enter", "d", "escape"] {
            vcx.simulate_keystrokes(key);
            fast_keys::give_it_time(vcx, Duration::from_millis(50));
            assert_eq!((there(files), listed(&workspace, vcx)), (3, 3), "{key}");
        }
        vcx.simulate_click(gpui::point(px(5.), px(400.)), gpui::Modifiers::default());
        assert_eq!(listed(&workspace, vcx), 3, "a click beside it");
        questions_take_keys(vcx);
        for key in ["enter", "d"] {
            hold_down(vcx, key);
            fast_keys::give_it_time(vcx, Duration::from_millis(400));
            assert_eq!((there(files), listed(&workspace, vcx)), (3, 3), "{key}");
        }
        hold_down(vcx, "down");
        let state = workspace.read_with(vcx, |ws, _| ws.recovery_dialog.clone().unwrap());
        assert_eq!(state.read_with(vcx, |state, _| state.cursor()), 1);
    });
}

/// Nor is the next Enter for the job that comes under the cursor then.
#[gpui::test]
fn after_each_job_the_recovery_dialog_waits_again(cx: &mut TestAppContext) {
    for key in ["enter", "d"] {
        with_unfinished_deletes(cx, |workspace, vcx, files| {
            for left in [2, 1] {
                questions_take_keys(vcx);
                vcx.simulate_keystrokes(key);
                wait_until(vcx, |vcx| listed(&workspace, vcx) == left);
                vcx.simulate_keystrokes(key);
                fast_keys::give_it_time(vcx, Duration::from_millis(50));
                assert_eq!(listed(&workspace, vcx), left, "{key}");
                if key == "enter" {
                    wait_until(vcx, |_| there(files) == left);
                }
            }
            questions_take_keys(vcx);
            vcx.simulate_keystrokes(key);
            wait_until(vcx, |vcx| listed(&workspace, vcx) == 0);
            assert!(left_panel_has_the_focus(&workspace, vcx));
        });
    }
}

fn left_panel_has_the_focus(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
    workspace.update_in(vcx, |ws, window, cx| {
        let handle = ws.left_panel.read(cx).active_focus_handle(cx);
        handle.is_focused(window)
    })
}

#[gpui::test]
fn esc_closes_the_recovery_dialog_without_a_click(cx: &mut TestAppContext) {
    with_an_unfinished_job(cx, |workspace, vcx| {
        assert!(!left_panel_has_the_focus(&workspace, vcx));
        vcx.simulate_keystrokes("escape");
        workspace.read_with(vcx, |ws, _| assert!(ws.recovery_dialog.is_none()));
        assert!(left_panel_has_the_focus(&workspace, vcx));
    });
}

#[gpui::test]
fn d_discards_in_the_recovery_dialog_without_a_click(cx: &mut TestAppContext) {
    with_an_unfinished_job(cx, |workspace, vcx| {
        vcx.simulate_keystrokes("d");
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_none())
        });
        assert!(left_panel_has_the_focus(&workspace, vcx));
    });
}

#[gpui::test]
fn without_a_dialog_the_left_panel_has_it(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        workspace.update_in(vcx, |ws, window, cx| ws.focus_at_start(window, cx));
        assert!(left_panel_has_the_focus(&workspace, vcx));
    });
}
