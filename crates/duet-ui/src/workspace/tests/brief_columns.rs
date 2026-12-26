// SPDX-License-Identifier: MIT
//! The columns of the Brief view as its window changes size.

use super::*;

/// In a window made larger the columns move back into the room there is: the
/// first one is there, and takes a click, with no key pressed before.
#[gpui::test]
fn a_larger_window_shows_the_first_column_of_brief(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        for ix in 0..50 {
            std::fs::write(dir.path().join(format!("f{ix:02}.txt")), "").unwrap();
        }
        let dir = dir.path().canonicalize().unwrap();
        focus_left_panel_at(&workspace, vcx, &dir);
        let table = left_active_table(&workspace, vcx);
        table.update(vcx, |t, cx| {
            t.set_view_mode(crate::view_mode::ViewMode::Brief, cx)
        });
        let cursor =
            |vcx: &mut VisualTestContext| table.read_with(vcx, |t, cx| t.cursor_entry_name(cx));
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        vcx.simulate_keystrokes("end");
        vcx.run_until_parked();
        assert_eq!(cursor(vcx).as_deref(), Some("f49.txt"));

        vcx.simulate_resize(gpui::size(px(1800.), px(900.)));
        vcx.run_until_parked();
        // The third row, below ".." and the first file.
        let top = table.read_with(vcx, |t, _| t.viewport_origin_y());
        let at = gpui::point(px(60.), px(top + 2.5 * crate::view_mode::BRIEF_ROW_HEIGHT));
        vcx.simulate_click(at, gpui::Modifiers::none());
        assert_eq!(cursor(vcx).as_deref(), Some("f01.txt"));
    });
}
