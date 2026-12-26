// SPDX-License-Identifier: MIT
//! The hotlist and the palette open with their first row highlighted, which is
//! the one Enter is about.

use super::*;

fn with_two_entries(
    cx: &mut TestAppContext,
    f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext, &Path),
) {
    let target = tempfile::tempdir().unwrap();
    with_workspace(cx, |workspace, vcx| {
        focus_left_panel(&workspace, vcx);
        workspace.update(vcx, |ws, _| {
            for path in [target.path(), Path::new("/")] {
                ws.hotlist_entries.push(HotlistEntry {
                    path: path.to_string_lossy().into_owned(),
                    label: None,
                });
            }
        });
        vcx.simulate_keystrokes("ctrl-d");
        f(workspace, vcx, target.path());
    });
}

fn hold_enter(vcx: &mut VisualTestContext) {
    vcx.simulate_event(gpui::KeyDownEvent {
        keystroke: gpui::Keystroke::parse("enter").unwrap(),
        is_held: true,
    });
}

#[gpui::test]
fn enter_in_the_hotlist_opens_the_highlighted_first_entry(cx: &mut TestAppContext) {
    with_two_entries(cx, |workspace, vcx, target| {
        let state = workspace.read_with(vcx, |ws, _| ws.hotlist.clone().unwrap());
        let highlighted = state.read_with(vcx, |state, _| state.selected_index());
        assert_eq!(highlighted.map(|ix| ix.row), Some(0));
        // An Enter held down since before is not meant for it.
        hold_enter(vcx);
        assert!(workspace.read_with(vcx, |ws, _| ws.hotlist.is_some()));
        vcx.simulate_keystrokes("enter");
        assert!(workspace.read_with(vcx, |ws, _| ws.hotlist.is_none()));
        let table = left_active_table(&workspace, vcx);
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.current_dir() == target)
        });
    });
}

#[gpui::test]
fn one_arrow_goes_from_the_first_entry_to_the_second(cx: &mut TestAppContext) {
    with_two_entries(cx, |workspace, vcx, _| {
        vcx.simulate_keystrokes("down enter");
        let table = left_active_table(&workspace, vcx);
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.current_dir() == Path::new("/"))
        });
    });
}

#[gpui::test]
fn the_palette_opens_on_its_first_command(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        focus_left_panel(&workspace, vcx);
        vcx.simulate_keystrokes("ctrl-shift-p");
        let state = workspace.read_with(vcx, |ws, _| ws.command_palette.clone().unwrap());
        let highlighted = state.read_with(vcx, |state, _| state.selected_index());
        assert_eq!(highlighted.map(|ix| ix.row), Some(0));
        state.update_in(vcx, |state, window, cx| {
            state.delegate_mut().confirm(false, window, cx);
        });
        assert!(workspace.read_with(vcx, |ws, _| ws.command_palette.is_none()));
    });
}
