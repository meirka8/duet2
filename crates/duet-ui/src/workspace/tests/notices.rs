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
        let at = vcx.debug_bounds("the-notice").expect("drawn").center();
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
        push(vcx, vec![toast::warning(LONG), toast::error(LONG)]);
        assert_eq!(after(vcx, 10.), 2);
        vcx.simulate_keystrokes("escape");
        draw(vcx);
        assert_eq!(after(vcx, 3.), 1);
        // Another takes its place.
        push(vcx, vec![toast::error(LONG)]);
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
                window.push_notification(toast::error(LONG), cx);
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
/// are gone, until it is clicked or Esc takes all down.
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
                // (Each comes from above.)
                draw(vcx);
                std::thread::sleep(Duration::from_millis(300));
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
