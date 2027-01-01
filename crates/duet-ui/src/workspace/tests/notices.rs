// SPDX-License-Identifier: MIT
//! The notices (toasts) as drawn: where they are, and what a click or a
//! key on them does.

use super::*;

/// A notice whose text can be found on screen as `the-notice`.
fn push_notice(vcx: &mut VisualTestContext) {
    vcx.update(|window, cx| {
        let text = || {
            let text = gpui::div().debug_selector(|| "the-notice".to_string());
            text.child("Notice").into_any_element()
        };
        let notice = toast::info("").content(move |_, _, _| text());
        window.push_notification(notice, cx);
    });
    draw(vcx);
}

/// Pushed is not shown: `Root` keeps the notifications and leaves the
/// drawing to the workspace.
#[gpui::test]
fn a_notification_is_drawn(cx: &mut TestAppContext) {
    with_workspace(cx, |_, vcx| {
        draw(vcx);
        assert!(vcx.debug_bounds("the-notice").is_none());
        push_notice(vcx);
        let bounds = vcx.debug_bounds("the-notice").expect("drawn");
        assert!(bounds.size.width > px(0.) && bounds.size.height > px(0.));
    });
}

/// A click on a notice over a dialog is about the notice: the dialog stays
/// open and keeps the keyboard. A click beside both closes the dialog.
#[gpui::test]
fn a_click_on_a_notice_leaves_the_dialog_under_it_open(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        vcx.simulate_keystrokes("f7");
        assert!(workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_some()));
        push_notice(vcx);
        let focused = vcx.update(|window, cx| window.focused(cx));
        assert!(focused.is_some());
        let at = vcx.debug_bounds("notice").expect("drawn").center();
        vcx.simulate_click(at, gpui::Modifiers::default());
        assert!(workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_some()));
        assert_eq!(vcx.update(|window, cx| window.focused(cx)), focused);
        vcx.simulate_click(gpui::point(px(5.), px(300.)), gpui::Modifiers::default());
        assert!(workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_none()));
    });
}

/// Nor does a click on the line that there are more.
#[gpui::test]
fn a_click_on_the_more_notices_line_leaves_the_dialog_open(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        vcx.simulate_keystrokes("f7");
        for _ in 0..4 {
            push_notice(vcx);
        }
        let at = vcx.debug_bounds("more-notices").expect("drawn").center();
        vcx.simulate_click(at, gpui::Modifiers::default());
        assert!(workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_some()));
    });
}

const LONG: &str = "settings.toml, line 3, column 16: invalid boolean, expected `true`. \
    Duet is using its default settings and leaves the file as it is. Fix it, then restart \
    Duet. The file is in /home/somebody/with/a/long/name/config/duet.";

/// `note` with all of [`LONG`] as its content, as high as that needs: a content of
/// its own does not scroll, so that it takes the room a text would before it is
/// given less. (A text alone shares the room with the others and scrolls; then
/// two of them fit into the smallest window, and none waits.)
fn tall(note: toast::Notification) -> toast::Notification {
    note.content(|_, _, _| gpui::div().text_sm().child(LONG).into_any_element())
}

/// One that waits for room keeps its five seconds, also if it was drawn before
/// for a part of them.
#[gpui::test]
fn a_notice_goes_only_after_it_was_drawn_for_its_time(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        vcx.simulate_resize(gpui::size(px(640.), px(300.)));
        let push = |vcx: &mut VisualTestContext, notes: Vec<toast::Notification>| {
            vcx.update(|window, cx| {
                for note in notes {
                    window.push_notification(note, cx);
                }
            });
            draw(vcx);
        };
        // (Taking one down takes 0.15 s of the real clock.)
        let after = |vcx: &mut VisualTestContext, seconds: f32| {
            vcx.executor()
                .advance_clock(Duration::from_secs_f32(seconds));
            for _ in 0..20 {
                vcx.run_until_parked();
                std::thread::sleep(Duration::from_millis(20));
            }
            draw(vcx);
            vcx.update(|window, cx| window.notifications(cx).len())
        };
        push(vcx, vec![tall(toast::warning("")), tall(toast::error(""))]);
        assert_eq!(after(vcx, 10.), 2);
        vcx.simulate_keystrokes("escape");
        draw(vcx);
        assert_eq!(after(vcx, 3.), 1);
        // Another takes its place.
        push(vcx, vec![tall(toast::error(""))]);
        assert_eq!(after(vcx, 10.), 2);
        vcx.simulate_keystrokes("escape");
        draw(vcx);
        assert_eq!(after(vcx, 4.9), 1);
        assert_eq!(after(vcx, 0.2), 0);
    });
}

/// The line that there are more covers none of the only notice there is room for.
#[gpui::test]
fn a_notice_as_high_as_the_window_is_not_covered(cx: &mut TestAppContext) {
    with_workspace(cx, |_, vcx| {
        vcx.simulate_resize(gpui::size(px(640.), px(300.)));
        vcx.update(|window, cx| {
            for _ in 0..2 {
                window.push_notification(tall(toast::error("")), cx);
            }
        });
        draw(vcx);
        assert!(vcx.debug_bounds("more-notices").is_none());
        vcx.simulate_resize(gpui::size(px(640.), px(480.)));
        draw(vcx);
        assert!(vcx.debug_bounds("more-notices").is_some());
    });
}

/// At most three are drawn, the newest; an error stays after the others
/// are gone, until it is clicked or Esc takes down those that are drawn: the
/// waiting one comes next.
#[gpui::test]
fn few_notices_at_once_and_errors_until_dismissed(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        let all = ["one", "two", "three", "four"];
        // Together: what one frame drew stays in `debug_bounds`.
        vcx.update(|window, cx| {
            for name in all {
                let note = toast::error("").content(move |_, _, _| {
                    let text = gpui::div().debug_selector(move || name.to_string());
                    text.child(name).into_any_element()
                });
                window.push_notification(note, cx);
            }
        });
        draw(vcx);
        let drawn: Vec<_> = all
            .into_iter()
            .filter(|name| vcx.debug_bounds(name).is_some())
            .collect();
        assert_eq!(drawn, ["two", "three", "four"]);
        let area = vcx.update(|window, _| window.viewport_size());
        let last = vcx.debug_bounds("four").unwrap();
        assert!(last.origin.x > area.width / 2., "{last:?}");
        assert!(last.origin.y > area.height / 2., "{last:?}");
        assert!(vcx.debug_bounds("more-notices").is_some());
        // The panel's Esc: first what it otherwise does, here nothing. The
        // oldest was not seen yet.
        let left =
            |vcx: &mut VisualTestContext| vcx.update(|window, cx| window.notifications(cx).len());
        vcx.simulate_keystrokes("escape");
        assert_eq!(left(vcx), 1);
        draw(vcx);
        assert!(vcx.debug_bounds("one").is_some());
        vcx.simulate_keystrokes("escape");
        assert_eq!(left(vcx), 0);
    });
}

/// Long notices in a small window: each is drawn whole or not at all, and Esc
/// takes down no other than the ones that are.
#[gpui::test]
fn notices_without_room_wait_for_it(cx: &mut TestAppContext) {
    type Place = (usize, gpui::Bounds<Pixels>);
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        for (width, height) in [(640., 480.), (640., 300.), (300., 480.), (1600., 1200.)] {
            vcx.simulate_resize(gpui::size(px(width), px(height)));
            draw(vcx);
            let places: std::rc::Rc<std::cell::RefCell<Vec<Place>>> = std::rc::Rc::default();
            vcx.update(|window, cx| {
                for ix in 0..3 {
                    let places = places.clone();
                    let note = toast::warning_that_stays("").content(move |_, _, _| {
                        let places = places.clone();
                        let text = gpui::div().child(LONG);
                        let place = gpui::canvas(
                            move |bounds, _, _| places.borrow_mut().push((ix, bounds)),
                            |_, _, _, _| {},
                        );
                        let text = text.relative().child(place.absolute().inset_0());
                        text.into_any_element()
                    });
                    window.push_notification(note, cx);
                }
            });
            let mut left = 3;
            while left > 0 {
                draw_until_settled(vcx);
                places.borrow_mut().clear();
                draw(vcx);
                let now = places.borrow().clone();
                assert!(!now.is_empty(), "{width}x{height}");
                for (nth, (ix, bounds)) in now.iter().enumerate() {
                    assert_eq!(*ix, left - 1 - nth, "{width}x{height}");
                    assert!(bounds.top() >= px(0.), "{width}x{height}: {bounds:?}");
                    // (One alone is higher than the lowest window.)
                    let low = bounds.bottom() <= px(height) || height < 400.;
                    assert!(low, "{width}x{height}: {bounds:?}");
                }
                for two in now.windows(2) {
                    let (below, above) = (two[0].1, two[1].1);
                    assert!(above.bottom() < below.top(), "{width}x{height}: {two:?}");
                }
                assert!(now.len() == 3 || width < 1600., "{now:?}");
                vcx.simulate_keystrokes("escape");
                left -= now.len();
                let count = vcx.update(|window, cx| window.notifications(cx).len());
                assert_eq!(count, left, "{width}x{height}");
            }
        }
    });
}

/// Three errors in the smallest window leave the whole of an open dialog in
/// sight: they fold into a line beside it, and come back when it closes.
#[gpui::test]
fn no_notice_is_over_a_dialog(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "").unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        vcx.simulate_keystrokes("down");
        let small = gpui::size(px(640.), px(420.));
        vcx.simulate_resize(small);
        vcx.update(|window, cx| {
            for name in ["one", "two", "three"] {
                window.push_notification(toast::error(name), cx);
            }
            window.push_notification(toast::warning("goes by itself"), cx);
        });
        let shown = |vcx: &mut VisualTestContext| {
            draw(vcx);
            vcx.update(|window, cx| duet_widgets::toast::areas(window, cx))
        };
        for open in ["f5", "f7", "conflict"] {
            // Before: as many as there is room for.
            let (notes, _) = shown(vcx);
            assert!(!notes.is_empty(), "{open}");
            let all = vcx.update(|window, cx| window.notifications(cx).len());
            match open {
                "conflict" => super::keyboard_stays::ask_about_a_conflict(&workspace, vcx),
                key => vcx.simulate_keystrokes(key),
            }
            wait_until(vcx, |vcx| {
                draw(vcx);
                vcx.update(|window, cx| !duet_widgets::toast::dialogs(window, cx).is_empty())
            });
            let (notes, line) = shown(vcx);
            assert_eq!(notes, [], "{open}");
            let line = line.expect("there is room for a line");
            let cards = vcx.update(|window, cx| duet_widgets::toast::dialogs(window, cx));
            assert_eq!(cards.len(), 1, "{open}");
            assert!(!cards[0].intersects(&line), "{open}: {cards:?} {line:?}");
            let window = gpui::Bounds::new(gpui::Point::default(), small);
            assert_eq!(window.intersect(&line), line, "{open}");
            assert_eq!(window.intersect(&cards[0]), cards[0], "{open}: whole");
            // Nor does one go meanwhile, and a click on the line is for nothing else.
            vcx.executor().advance_clock(toast::LASTS * 2);
            vcx.simulate_click(line.center(), gpui::Modifiers::default());
            draw(vcx);
            let there = vcx.update(|window, cx| window.notifications(cx).len());
            assert_eq!(there, all, "{open}");
            assert_eq!(shown(vcx), (Vec::new(), Some(line)), "{open}");
            // Beside a dialog there is room in a large window.
            vcx.simulate_resize(gpui::size(px(1600.), px(1200.)));
            assert!(!shown(vcx).0.is_empty(), "{open}");
            vcx.simulate_resize(small);
            draw(vcx);
            if open == "conflict" {
                // The field for a new name is in sight as well.
                vcx.simulate_keystrokes("alt-r");
                draw(vcx);
                draw(vcx);
                let field = vcx.debug_bounds("conflict-new-name").expect("drawn");
                let cards = vcx.update(|window, cx| duet_widgets::toast::dialogs(window, cx));
                assert_eq!(cards[0].intersect(&field), field, "{cards:?}");
                continue;
            }
            vcx.simulate_keystrokes("escape");
            draw(vcx);
            assert!(!shown(vcx).0.is_empty(), "{open}: they are back");
        }
    });
}

/// What worked shows in the panel; a notice would only say so again.
#[gpui::test]
fn an_operation_that_worked_shows_no_notice(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        vcx.simulate_keystrokes("f7");
        vcx.simulate_input("made");
        press_enter(vcx);
        let queue = workspace.read_with(vcx, |ws, _| ws.queue.clone());
        let running = |state: &JobState| !matches!(state, JobState::Terminal { .. });
        wait_until(vcx, |_| {
            let jobs = queue.snapshot();
            !jobs.is_empty() && !jobs.iter().any(|job| running(&job.state))
        });
        assert!(dir.path().join("made").is_dir());
        for _ in 0..10 {
            vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        draw(vcx);
        assert_eq!(vcx.update(|window, cx| window.notifications(cx).len()), 0);
    });
}

/// Long ones too: their first line is inside the smallest window, and one that
/// has commands stays when it is clicked, but gives them to the clipboard.
#[gpui::test]
fn a_long_notice_stays_inside_a_small_window(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let size = gpui::size(px(640.), px(420.));
        vcx.simulate_resize(size);
        let commands = vec!["lsblk -f".to_string(), "sudo check /dev/…".to_string()];
        for count in 1..=4 {
            workspace.update(vcx, |ws, cx| {
                let text = format!("{count}. {}", "Check the drive first. ".repeat(60));
                ws.push_notice_with_commands(NoticeLevel::Error, text, commands.clone(), cx);
            });
            draw(vcx);
            draw(vcx);
            let drawn = vcx.debug_bounds("notice").unwrap();
            assert!(drawn.size.height > px(60.), "{count}: {drawn:?}");
            assert!(drawn.bottom() <= size.height, "{count}: {drawn:?}");
            let tops = drawn.size.height * (count.min(3) as f32);
            assert!(tops < size.height, "{count}: {drawn:?}");
            assert!(drawn.top() >= px(0.), "{count}: {drawn:?}");
        }
        let last = vcx.debug_bounds("notice").unwrap();
        vcx.simulate_click(last.center(), gpui::Modifiers::default());
        assert_eq!(vcx.update(|window, cx| window.notifications(cx).len()), 4);
        vcx.update(|window, cx| window.clear_notifications(cx));
        let short = "Check the drive.".to_string();
        workspace.update(vcx, |ws, cx| {
            ws.push_notice_with_commands(NoticeLevel::Error, short, commands.clone(), cx);
        });
        draw(vcx);
        draw(vcx);
        assert!(vcx.debug_bounds("notice-copied").is_none());
        let at = vcx.debug_bounds("notice-commands").unwrap().center();
        vcx.simulate_click(at, gpui::Modifiers::default());
        let copied = vcx.update(|_, cx| cx.read_from_clipboard()).unwrap();
        assert_eq!(copied.text().unwrap(), commands.join("\n"));
        draw(vcx);
        assert!(vcx.debug_bounds("notice-copied").is_some());
        assert_eq!(vcx.update(|window, cx| window.notifications(cx).len()), 1);
    });
}

fn push_check(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, text: String) {
    let commands = vec!["check /dev/a".to_string(), "check /dev/b".to_string()];
    workspace.update(vcx, |ws, cx| {
        ws.push_notice_with_commands(NoticeLevel::Error, text, commands, cx);
    });
}

fn draw_until_settled(vcx: &mut VisualTestContext) {
    for _ in 0..4 {
        draw(vcx);
    }
}

/// Its commands are needed somewhere else first: Esc, for whatever else it is
/// pressed, leaves it. Its x takes it down, which is there without the mouse.
#[gpui::test]
fn esc_leaves_a_notice_with_commands(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        push_check(&workspace, vcx, "Check the drive.".to_string());
        workspace.update(vcx, |ws, cx| {
            ws.push_pending_notice(NoticeLevel::Error, "Another.", cx);
        });
        draw_until_settled(vcx);
        let count =
            |vcx: &mut VisualTestContext| vcx.update(|window, cx| window.notifications(cx).len());
        assert_eq!(count(vcx), 2);
        vcx.simulate_keystrokes("escape");
        assert_eq!(count(vcx), 1);
        vcx.simulate_keystrokes("escape");
        assert_eq!(count(vcx), 1);
        draw_until_settled(vcx);
        assert!(vcx.debug_bounds("notice-commands").is_some());
        let close = vcx.debug_bounds("notice-close").unwrap().center();
        vcx.simulate_click(close, gpui::Modifiers::default());
        // (It is taken down 0.15 s later.)
        wait_until(vcx, |vcx| count(vcx) == 0);
    });
}

/// Shift+Esc takes down all, and so does the command. With a dialog open only its
/// own keys act: the notices stay, and so does the dialog.
#[gpui::test]
fn shift_esc_closes_every_notice(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        let count =
            |vcx: &mut VisualTestContext| vcx.update(|window, cx| window.notifications(cx).len());
        push_check(&workspace, vcx, "Check the drive.".to_string());
        push_notice(vcx);
        draw_until_settled(vcx);
        assert_eq!(count(vcx), 2);
        vcx.simulate_keystrokes("shift-escape");
        assert_eq!(count(vcx), 0);

        push_check(&workspace, vcx, "Check the drive.".to_string());
        vcx.simulate_keystrokes("f7");
        draw_until_settled(vcx);
        vcx.simulate_keystrokes("shift-escape");
        assert!(workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_some()));
        assert_eq!(count(vcx), 1);
        vcx.simulate_keystrokes("escape");
        draw(vcx);
        vcx.simulate_keystrokes("shift-escape");
        assert_eq!(count(vcx), 0);

        push_check(&workspace, vcx, "Check the drive.".to_string());
        run_palette_entry(&workspace, vcx, "app.close_notices");
        assert_eq!(count(vcx), 0);
    });
}

/// The line that says there is more is not there for its own sake: after a smaller
/// window it goes where it would not be without one.
#[gpui::test]
fn the_line_about_scrolling_is_only_there_with_more_to_see(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let resize = |vcx: &mut VisualTestContext, height: f32| {
            vcx.simulate_resize(gpui::size(px(640.), px(height)));
            draw_until_settled(vcx);
        };
        // The height of a text, and whether the line is below it. (`debug_bounds`
        // keeps what an earlier frame drew, so the place says that.)
        let seen = |vcx: &mut VisualTestContext| {
            let text = vcx.debug_bounds("notice-text").unwrap();
            let commands = vcx.debug_bounds("notice-commands").unwrap();
            let has_line = commands.top() > text.bottom() + px(1.);
            (text.size.height, has_line)
        };
        let mut lines = [0, 0];
        for height in (340..440).step_by(6).map(|height| height as f32) {
            vcx.update(|window, cx| window.clear_notifications(cx));
            resize(vcx, height);
            push_check(&workspace, vcx, "Check it. ".repeat(17));
            draw_until_settled(vcx);
            let at_first = seen(vcx);
            resize(vcx, 200.);
            resize(vcx, height);
            let after = seen(vcx);
            let is_same = after.1 == at_first.1 && (after.0 - at_first.0).abs() < px(2.);
            assert!(is_same, "{height}: {after:?}, at first {at_first:?}");
            lines[usize::from(at_first.1)] += 1;
        }
        assert!(lines[0] > 2 && lines[1] > 2, "{lines:?}");
    });
}

/// The commands are in sight whatever the length of the text, and a line says
/// that there is more of that.
#[gpui::test]
fn the_commands_of_a_long_notice_stay_in_sight(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        push_check(&workspace, vcx, "Check it.".to_string());
        draw_until_settled(vcx);
        assert!(vcx.debug_bounds("notice-scrolls").is_none());
        vcx.update(|window, cx| window.clear_notifications(cx));
        draw(vcx);
        push_check(&workspace, vcx, "Check the drive first. ".repeat(60));
        draw_until_settled(vcx);
        let bounds = |vcx: &mut VisualTestContext, name| vcx.debug_bounds(name).unwrap();
        let notice = bounds(vcx, "notice");
        let text = bounds(vcx, "notice-text");
        let commands = bounds(vcx, "notice-commands");
        let cue = bounds(vcx, "notice-scrolls");
        assert!(notice.top() >= px(0.), "{notice:?}");
        assert!(
            commands.bottom() <= notice.bottom(),
            "{commands:?} {notice:?}"
        );
        assert!(text.size.height >= px(40.), "{text:?}");
        assert!(text.bottom() <= cue.top(), "{text:?} {cue:?}");
        assert!(cue.bottom() <= commands.top(), "{cue:?} {commands:?}");
    });
}

/// One taken down with its x or a click is no longer drawn from the next frame on,
/// though upstream removes it only 0.15 s later: a click where it was is for what
/// is under it, here the right panel.
#[gpui::test]
fn a_closed_notice_takes_no_more_clicks(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        let count =
            |vcx: &mut VisualTestContext| vcx.update(|window, cx| window.notifications(cx).len());
        for by in ["its x", "a click on it"] {
            focus_left_panel_at(&workspace, vcx, dir.path());
            match by {
                "its x" => push_check(&workspace, vcx, "Check the drive.".to_string()),
                _ => push_notice(vcx),
            }
            draw_until_shown(vcx);
            draw_until_settled(vcx);
            let notice = vcx.debug_bounds("notice").unwrap();
            let at = match by {
                "its x" => vcx.debug_bounds("notice-close").unwrap().center(),
                _ => notice.center(),
            };
            vcx.simulate_click(at, gpui::Modifiers::default());
            draw(vcx);
            let (notes, line) = vcx.update(|window, cx| duet_widgets::toast::areas(window, cx));
            assert_eq!((notes, line), (Vec::new(), None), "{by}");
            // Still there, not yet removed.
            assert_eq!(count(vcx), 1, "{by}");
            let side = |vcx: &mut VisualTestContext| {
                workspace.update_in(vcx, |ws, window, cx| ws.panel_side_with_focus(window, cx))
            };
            assert_eq!(side(vcx), Some(PanelSide::Left), "{by}");
            vcx.simulate_click(notice.center(), gpui::Modifiers::default());
            assert_eq!(side(vcx), Some(PanelSide::Right), "{by}");
            wait_until(vcx, |vcx| count(vcx) == 0);
        }
    });
}

/// Draws until a notice is drawn, at most a few frames: that one is the first it
/// is drawn in.
fn draw_until_shown(vcx: &mut VisualTestContext) {
    for _ in 0..4 {
        draw(vcx);
        let (notes, _) = vcx.update(|window, cx| duet_widgets::toast::areas(window, cx));
        if !notes.is_empty() {
            return;
        }
    }
    panic!("no notice was drawn");
}

/// A long one, pinned to the top of a small window, has its first line and its x
/// in sight on the first frame it is drawn in, and nothing of it moves later: it
/// does not slide down from above the window, nor again when it comes back after
/// a dialog.
#[gpui::test]
fn a_notice_is_in_its_place_on_its_first_frame(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        draw(vcx);
        // `notice` is where the list puts it and never moves; what is drawn in it
        // would, while sliding in.
        let inside = |vcx: &mut VisualTestContext, when: &str| {
            let bounds = |vcx: &mut VisualTestContext, name| vcx.debug_bounds(name).unwrap();
            let notice = bounds(vcx, "notice");
            let close = bounds(vcx, "notice-close");
            let text = bounds(vcx, "notice-text");
            assert!(close.top() >= notice.top(), "{when}: {close:?} {notice:?}");
            assert!(text.top() >= notice.top(), "{when}: {text:?} {notice:?}");
            (close, text)
        };
        push_check(&workspace, vcx, "Check the drive first. ".repeat(60));
        draw_until_shown(vcx);
        inside(vcx, "first frame");
        draw_until_settled(vcx);
        let settled = inside(vcx, "settled");
        // Longer than upstream's slide, by the clock it runs on.
        std::thread::sleep(Duration::from_millis(300));
        draw(vcx);
        assert_eq!(inside(vcx, "later"), settled);
        // Folded into a line while a dialog is open, then back.
        vcx.simulate_keystrokes("f7");
        wait_until(vcx, |vcx| {
            draw(vcx);
            let (notes, _) = vcx.update(|window, cx| duet_widgets::toast::areas(window, cx));
            notes.is_empty()
        });
        vcx.simulate_keystrokes("escape");
        assert!(workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_none()));
        draw_until_shown(vcx);
        inside(vcx, "back");
    });
}

/// Below a title bar of Duet's own a long one begins under it, and still ends above
/// the command line, with its commands in sight: what it is given does not grow
/// from one frame to the next.
#[gpui::test]
fn a_long_notice_stays_above_the_command_line_under_a_title_bar(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        workspace.update(vcx, |ws, cx| {
            ws.force_client_decorations = Some(true);
            cx.notify();
        });
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        push_check(&workspace, vcx, "Check the drive first. ".repeat(60));
        // (Long enough for each frame to give it more, as it did.)
        for _ in 0..12 {
            draw(vcx);
        }
        let title = vcx
            .debug_bounds("own-title")
            .expect("a title bar of its own");
        let height = vcx.update(|window, _| window.viewport_size().height);
        let notice = vcx.debug_bounds("notice").unwrap();
        let commands = vcx.debug_bounds("notice-commands").unwrap();
        assert!(notice.top() >= title.bottom(), "{notice:?} {title:?}");
        assert!(
            commands.bottom() <= notice.bottom(),
            "{commands:?} {notice:?}"
        );
        assert!(notice.bottom() <= height, "{notice:?} in {height:?}");
        // It ends well above the bottom of the window.
        assert!(
            notice.bottom() <= height - px(40.),
            "{notice:?} in {height:?}"
        );
    });
}

/// A long one beside two short ones gets the room those do not need.
#[gpui::test]
fn short_notices_leave_their_room_to_a_long_one(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        push_check(&workspace, vcx, "Check the drive first. ".repeat(60));
        draw_until_settled(vcx);
        let alone = vcx.debug_bounds("notice").unwrap().size.height;
        for _ in 0..2 {
            workspace.update(vcx, |ws, cx| {
                ws.push_pending_notice(NoticeLevel::Error, "Short.", cx);
            });
        }
        draw_until_settled(vcx);
        // (The last one drawn, a short one.)
        let short = vcx.debug_bounds("notice").unwrap();
        // The only one with commands.
        let commands = vcx.debug_bounds("notice-commands").unwrap();
        let long = alone - (short.size.height + px(8.)) * 2.;
        assert!(long > alone / 3., "{long:?} of {alone:?}");
        // Right above the short ones: the long one ends there, and has begun
        // inside the window with all the height that was left.
        let cue = vcx.debug_bounds("notice-scrolls").unwrap();
        assert!(
            commands.bottom() < short.top() - short.size.height,
            "{commands:?}"
        );
        // (The hint under the commands takes two lines here.)
        assert!(cue.top() > px(40.), "{cue:?}");
    });
}

/// The commands in the reasons of a job's report are copied with C, each once, and
/// the dialog stays; without any C does nothing.
#[gpui::test]
fn c_copies_the_commands_of_a_job_report(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let check = duet_ops::DriveCheck::UNKNOWN;
        let asks = format!("check it for errors: {}.{}", check.how(), check.below());
        for (reason, copied) in [
            (asks, check.commands().join("\n")),
            ("already there".to_string(), "before".to_string()),
        ] {
            let error = |at: &str| duet_ops::StepFailure {
                step_index: 0,
                path: Some(crate::file_table::local_vpath(Path::new(at)).unwrap()),
                kind: duet_types::ErrorKind::Fatal,
                message: reason.clone(),
            };
            let report = duet_ops::JobReport {
                errors: vec![error("/nowhere/a"), error("/nowhere/b")],
                ..duet_ops::JobReport::default()
            };
            let plan = duet_ops::Plan::new(vec![], duet_ops::PlanOptions::default());
            let job = duet_ops::Job {
                id: JobId(1),
                kind: JobKind::Copy,
                plan: Arc::new(plan),
                state: JobState::Terminal {
                    outcome: JobOutcome::CompletedWithSkips,
                    report,
                },
                priority: 0,
            };
            vcx.update(|_, cx| crate::clipboard::write_text(cx, "before".to_string()));
            workspace.update_in(vcx, |ws, window, cx| {
                ws.open_job_report_dialog(job, window, cx)
            });
            vcx.simulate_resize(gpui::size(px(640.), px(480.)));
            draw(vcx);
            // All of a long reason can be read with the keyboard.
            let scrolled = |vcx: &mut VisualTestContext| {
                draw(vcx);
                let state = workspace.read_with(vcx, |ws, _| ws.job_report_dialog.clone());
                state.unwrap().read_with(vcx, |state, _| state.scrolled())
            };
            let [_, most] = scrolled(vcx);
            assert_eq!(most > px(0.), reason != "already there", "{most:?}");
            vcx.simulate_keystrokes("pagedown");
            assert_eq!(scrolled(vcx)[0] > px(0.), most > px(0.));
            for (key, at) in [("pagedown", most), ("pageup", px(0.))] {
                for _ in 0..20 {
                    vcx.simulate_keystrokes(key);
                }
                assert_eq!(scrolled(vcx)[0], at, "{key}");
            }
            let hint = vcx.debug_bounds("job-report-hint").unwrap();
            assert!(hint.bottom() <= px(480.), "{hint:?}");
            let in_clipboard = |vcx: &mut VisualTestContext| {
                vcx.update(|_, cx| cx.read_from_clipboard().unwrap().text())
            };
            // Too early, and held down.
            vcx.simulate_keystrokes("c");
            questions_take_keys(vcx);
            vcx.simulate_event(gpui::KeyDownEvent {
                keystroke: gpui::Keystroke::parse("c").unwrap(),
                is_held: true,
            });
            assert_eq!(in_clipboard(vcx).as_deref(), Some("before"));
            vcx.simulate_keystrokes("c");
            let text = in_clipboard(vcx);
            assert_eq!(text.as_deref(), Some(&*copied));
            assert!(workspace.read_with(vcx, |ws, _| ws.job_report_dialog.is_some()));
            vcx.simulate_keystrokes("escape");
            draw(vcx);
        }
    });
}
