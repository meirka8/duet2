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

/// What is on the screen, without anything else that draws the window.
#[gpui::test]
fn the_hotlist_shows_what_delete_and_reorder_did(cx: &mut TestAppContext) {
    with_two_entries(cx, |_, vcx, target| {
        let first_path: &'static str = format!("hotlist-{}", target.display()).leak();
        let on_screen = |vcx: &mut VisualTestContext| {
            let rows = [first_path, "hotlist-/"].map(|row| vcx.debug_bounds(row));
            (rows, vcx.debug_bounds("hotlist-cursor"))
        };
        let ([first, second], cursor) = on_screen(vcx);
        assert!(first.is_some() && first == cursor, "{first:?} {cursor:?}");
        assert!(second.unwrap().top() > first.unwrap().top());

        vcx.simulate_keystrokes("ctrl-down");
        assert_eq!(on_screen(vcx), ([second, first], second));

        // (The bounds of a row that is gone stay known: the card gets lower.)
        let height = |vcx: &mut VisualTestContext| {
            let card = vcx.debug_bounds("hotlist-card").unwrap();
            card.size.height
        };
        let of_two = height(vcx);
        vcx.simulate_keystrokes("delete");
        assert_eq!(of_two - height(vcx), first.unwrap().size.height);
        let ([_, other], cursor) = on_screen(vcx);
        assert_eq!((other, cursor), (first, first));
    });
}
