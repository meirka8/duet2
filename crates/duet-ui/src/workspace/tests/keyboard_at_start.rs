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
