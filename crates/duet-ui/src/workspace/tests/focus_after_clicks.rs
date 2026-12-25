// SPDX-License-Identifier: MIT
//! The keyboard works after a click anywhere: a click in a panel gives it
//! to that panel's files, one elsewhere leaves it where it was.

use super::*;

const NOWHERE: &str = "/no/such/folder";

/// Clicked in every panel. The first is where the click opens a field.
const PARTS: &[&str] = &[
    "beside the path",
    "a folder of the path",
    "the folder of the path",
    "the tab",
    "beside the tabs",
    "a column header",
    "a row",
    "below the rows",
    "the footer",
    "the border",
];

fn tag(side: PanelSide) -> &'static str {
    match side {
        PanelSide::Left => "left",
        PanelSide::Right => "right",
    }
}

fn draw(vcx: &mut VisualTestContext) {
    for _ in 0..2 {
        let _ = vcx.update(|window, cx| window.draw(cx));
        vcx.run_until_parked();
    }
}

fn table_on(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    side: PanelSide,
) -> Entity<FileTable> {
    workspace.read_with(vcx, |ws, cx| ws.table_on(side, cx))
}

fn bounds(vcx: &mut VisualTestContext, selector: String) -> gpui::Bounds<Pixels> {
    let selector: &'static str = Box::leak(selector.into_boxed_str());
    vcx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is not on the screen"))
}

/// Where to click for `part` of `side`'s panel.
fn point_in(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    side: PanelSide,
    part: &str,
) -> gpui::Point<Pixels> {
    let tag = tag(side);
    let panel = bounds(vcx, format!("workspace-{tag}-panel"));
    let footer = bounds(vcx, format!("panel-footer-{tag}"));
    let tab = {
        let id = workspace.read_with(vcx, |ws, _| {
            match side {
                PanelSide::Left => &ws.left_panel,
                PanelSide::Right => &ws.right_panel,
            }
            .entity_id()
        });
        bounds(vcx, format!("panel-tab-{id}-0"))
    };
    // One per folder, the root's first.
    let depth =
        table_on(workspace, vcx, side).read_with(vcx, |t, _| t.current_dir().components().count());
    let middle = panel.center().x;
    match part {
        "beside the path" => {
            let path = bounds(vcx, format!("path-bar-{tag}"));
            gpui::point(path.right() - px(40.), path.center().y)
        }
        "a folder of the path" => bounds(vcx, format!("crumb-{tag}-{}", depth - 2)).center(),
        "the folder of the path" => bounds(vcx, format!("crumb-{tag}-{}", depth - 1)).center(),
        "the tab" => tab.center(),
        "beside the tabs" => gpui::point(panel.right() - px(20.), tab.center().y),
        "a column header" => gpui::point(panel.left() + px(40.), tab.bottom() + px(12.)),
        "a row" => gpui::point(panel.left() + px(40.), tab.bottom() + px(70.)),
        "below the rows" => gpui::point(middle, footer.top() - px(60.)),
        "the footer" => footer.center(),
        "the border" => gpui::point(middle, panel.top() + px(0.5)),
        _ => unreachable!("{part}"),
    }
}

fn click(vcx: &mut VisualTestContext, at: gpui::Point<Pixels>) {
    vcx.simulate_click(at, gpui::Modifiers::default());
    draw(vcx);
}

fn focused_side(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Option<PanelSide> {
    workspace.update_in(vcx, |ws, window, cx| ws.panel_side_with_focus(window, cx))
}

fn wait_listed(vcx: &mut VisualTestContext, table: &Entity<FileTable>) {
    wait_until(vcx, |vcx| {
        table.read_with(vcx, |t, cx| {
            !t.is_opening() && !t.state().read(cx).delegate().loading(cx)
        })
    });
    draw(vcx);
}

fn cursor_row(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> Option<usize> {
    table.read_with(vcx, |t, cx| t.state().read(cx).delegate().display_row())
}

/// The keys work in `side`'s panel: Down moves its cursor, a letter
/// searches and Esc ends that, Tab goes to the other panel and back.
fn keys_work(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    side: PanelSide,
    what: &str,
) {
    assert_eq!(focused_side(workspace, vcx), Some(side), "{what}");
    let table = table_on(workspace, vcx, side);
    wait_listed(vcx, &table);
    let other = table_on(workspace, vcx, side.other());
    let others = cursor_row(vcx, &other);
    vcx.simulate_keystrokes("home");
    let first = cursor_row(vcx, &table);
    vcx.simulate_keystrokes("down");
    assert_ne!(cursor_row(vcx, &table), first, "Down, {what}");
    assert_eq!(cursor_row(vcx, &other), others, "Down, {what}");

    let searching = |vcx: &mut VisualTestContext| {
        table.read_with(vcx, |t, cx| t.quick_search_indicator_text(cx).is_some())
    };
    vcx.simulate_keystrokes("a");
    assert!(searching(vcx), "a letter, {what}");
    vcx.simulate_keystrokes("escape");
    assert!(!searching(vcx), "Esc, {what}");

    vcx.simulate_keystrokes("tab");
    draw(vcx);
    assert_eq!(focused_side(workspace, vcx), Some(side.other()), "{what}");
    vcx.simulate_keystrokes("tab");
    draw(vcx);
    assert_eq!(focused_side(workspace, vcx), Some(side), "{what}");
}

/// Both panels in the same small folder, two levels down in a folder of
/// their own, so that the path can be clicked.
fn both_at(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("up/here");
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["a1", "a2", "a3"] {
        std::fs::write(dir.join(name), "x").unwrap();
        std::fs::write(root.path().join("up").join(name), "x").unwrap();
    }
    for side in [PanelSide::Left, PanelSide::Right] {
        let table = table_on(workspace, vcx, side);
        navigate_panel_to(vcx, &table, dir.clone());
    }
    draw(vcx);
    (root, dir)
}

/// Puts the keyboard in `side`'s panel, at `dir`.
fn start_at(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    side: PanelSide,
    dir: &Path,
) {
    let table = table_on(workspace, vcx, side);
    if table.read_with(vcx, |t, _| t.current_dir() != dir) {
        navigate_panel_to(vcx, &table, dir.to_path_buf());
    }
    workspace.update_in(vcx, |ws, window, cx| ws.focus_side(side, window, cx));
    draw(vcx);
}

/// A click on any part of `side`'s panel, from the other one or from the
/// command line, leaves the keyboard with the files of the clicked panel.
fn click_every_part(cx: &mut TestAppContext, side: PanelSide) {
    with_workspace(cx, |workspace, vcx| {
        let (_root, dir) = both_at(&workspace, vcx);
        for (i, part) in PARTS.iter().enumerate() {
            let what = format!("{part} of the {} panel", tag(side));
            start_at(&workspace, vcx, side, &dir);
            start_at(&workspace, vcx, side.other(), &dir);
            if i % 2 == 1 {
                workspace.update_in(vcx, |ws, window, cx| {
                    ws.focus_command_line(false, window, cx);
                });
                draw(vcx);
            }
            let at = point_in(&workspace, vcx, side, part);
            click(vcx, at);
            if *part == "beside the path" {
                // The one that opens a field; Esc leaves it.
                let bar = workspace
                    .read_with(vcx, |ws, _| ws.path_bar.clone())
                    .unwrap();
                assert_eq!(bar.read_with(vcx, |bar, _| bar.side()), side, "{what}");
                assert!(vcx.update(|window, cx| bar.read(cx).is_focused(window, cx)));
                vcx.simulate_keystrokes("escape");
                draw(vcx);
            }
            assert!(
                workspace.read_with(vcx, |ws, _| ws.path_bar.is_none()),
                "{what}"
            );
            keys_work(&workspace, vcx, side, &what);
        }
    });
}

#[gpui::test]
fn after_a_click_anywhere_in_the_left_panel_its_keys_work(cx: &mut TestAppContext) {
    click_every_part(cx, PanelSide::Left);
}

#[gpui::test]
fn after_a_click_anywhere_in_the_right_panel_its_keys_work(cx: &mut TestAppContext) {
    click_every_part(cx, PanelSide::Right);
}

/// The path bar with a path that leads nowhere goes when any part of
/// either panel is clicked, and the clicked panel has the keyboard.
#[gpui::test]
fn a_click_in_either_panel_closes_a_path_bar_with_a_wrong_path(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_root, dir) = both_at(&workspace, vcx);
        for side in [PanelSide::Left, PanelSide::Right] {
            for part in PARTS {
                // The bar is in the left panel, in place of its path.
                if side == PanelSide::Left && part.contains("path") {
                    continue;
                }
                let what = format!("{part} of the {} panel", tag(side));
                start_at(&workspace, vcx, PanelSide::Right, &dir);
                start_at(&workspace, vcx, PanelSide::Left, &dir);
                let bar = open_path_bar_state(&workspace, vcx);
                bar.update_in(vcx, |bar, window, cx| {
                    bar.set_value_for_test(NOWHERE, window, cx);
                });
                vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
                wait_until(vcx, |vcx| {
                    bar.read_with(vcx, |bar, _| bar.error().is_some())
                });
                draw(vcx);

                // Beside the field: it is to be corrected there.
                let panel = bounds(vcx, "workspace-left-panel".into());
                click(vcx, panel.origin + gpui::point(px(40.), px(38.)));
                assert!(
                    vcx.update(|window, cx| bar.read(cx).is_focused(window, cx)),
                    "{what}"
                );

                let at = point_in(&workspace, vcx, side, part);
                click(vcx, at);
                let open = workspace.read_with(vcx, |ws, _| ws.path_bar.clone());
                if *part == "beside the path" {
                    assert_ne!(open.unwrap(), bar, "{what}: the right one's now");
                    vcx.simulate_keystrokes("escape");
                    draw(vcx);
                } else {
                    assert_eq!(open, None, "{what}");
                    assert_eq!(focused_side(&workspace, vcx), Some(side), "{what}");
                }
            }
        }
    });
}

/// Outside the panels, and on a scroll bar, a click takes the keyboard from
/// nobody.
#[gpui::test]
fn a_click_outside_the_panels_leaves_the_keyboard_where_it_was(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_root, dir) = both_at(&workspace, vcx);
        let left = bounds(vcx, "workspace-left-panel".into());
        let right = bounds(vcx, "workspace-right-panel".into());
        let window = vcx.update(|window, _| window.viewport_size());
        let places = [
            ("the splitter", gpui::point(left.right(), left.center().y)),
            // As on every desktop, scrolling is not going there.
            (
                "the left panel's scroll bar",
                gpui::point(left.right() - px(8.), left.center().y),
            ),
            ("the edge", gpui::point(px(3.), left.center().y)),
            ("the key bar", gpui::point(px(300.), window.height - px(8.))),
            (
                "the status line",
                gpui::point(px(60.), window.height - px(35.)),
            ),
            (
                "the command line's $",
                gpui::point(px(12.), right.bottom() + px(26.)),
            ),
        ];
        for side in [PanelSide::Left, PanelSide::Right] {
            for (place, at) in places {
                start_at(&workspace, vcx, side, &dir);
                click(vcx, at);
                keys_work(&workspace, vcx, side, place);
            }
        }
        // In a field too.
        workspace.update_in(vcx, |ws, window, cx| {
            ws.focus_command_line(false, window, cx)
        });
        draw(vcx);
        for (place, at) in places {
            click(vcx, at);
            workspace.update_in(vcx, |ws, window, cx| {
                assert!(ws.command_line.read(cx).has_focus(window, cx), "{place}");
            });
        }
    });
}

/// A click beside the drive menu closes it, and the clicked panel has the
/// keyboard; outside the panels, the one that had it.
#[gpui::test]
fn a_click_beside_the_drive_menu_leaves_the_keyboard_with_a_panel(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_root, dir) = both_at(&workspace, vcx);
        for part in ["a row", "below the rows", "the footer", "beside the tabs"] {
            start_at(&workspace, vcx, PanelSide::Left, &dir);
            workspace.update_in(vcx, |ws, window, cx| {
                ws.toggle_drive_menu(PanelSide::Left, window, cx);
            });
            draw(vcx);
            let at = point_in(&workspace, vcx, PanelSide::Right, part);
            click(vcx, at);
            assert!(workspace.read_with(vcx, |ws, _| ws.drive_menu.is_none()));
            keys_work(&workspace, vcx, PanelSide::Right, part);
        }
        start_at(&workspace, vcx, PanelSide::Left, &dir);
        workspace.update_in(vcx, |ws, window, cx| {
            ws.toggle_drive_menu(PanelSide::Left, window, cx);
        });
        draw(vcx);
        let bottom = vcx.update(|window, _| window.viewport_size().height);
        click(vcx, gpui::point(px(300.), bottom - px(8.)));
        keys_work(&workspace, vcx, PanelSide::Left, "the key bar");
    });
}

/// What had the keyboard leaves the screen without handing it on: the
/// active panel gets it.
#[gpui::test]
fn the_active_panel_gets_the_keyboard_nobody_has(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_root, dir) = both_at(&workspace, vcx);
        for side in [PanelSide::Right, PanelSide::Left] {
            start_at(&workspace, vcx, side, &dir);
            vcx.update(|window, cx| {
                let gone = cx.focus_handle();
                window.focus(&gone);
            });
            draw(vcx);
            keys_work(&workspace, vcx, side, "lost");
        }
    });
}

/// Down to the footer, a click on a row is that row's.
#[gpui::test]
fn a_click_just_above_the_footer_is_the_rows(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..100 {
            std::fs::write(dir.path().join(format!("f{i:02}")), "").unwrap();
        }
        focus_left_panel_at(&workspace, vcx, dir.path());
        let table = left_active_table(&workspace, vcx);
        wait_listed(vcx, &table);
        let panel = bounds(vcx, "workspace-left-panel".into());
        let footer = bounds(vcx, "panel-footer-left".into());
        let mut rows = Vec::new();
        for above in [40., 20., 14., 10., 6., 3.] {
            vcx.simulate_keystrokes("home");
            draw(vcx);
            click(
                vcx,
                gpui::point(panel.left() + px(40.), footer.top() - px(above)),
            );
            let row = cursor_row(vcx, &table).unwrap();
            assert!(row > 3, "{above} above the footer: row {row}");
            rows.push(row);
        }
        assert!(rows.is_sorted(), "{rows:?}");
    });
}
