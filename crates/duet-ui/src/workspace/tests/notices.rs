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
        // (Where it ends up: it slides in, and the test draws one frame.)
        let at = vcx.debug_bounds("notice").expect("drawn").center();
        vcx.simulate_click(at, gpui::Modifiers::default());
        assert!(workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_some()));
        assert_eq!(vcx.update(|window, cx| window.focused(cx)), focused);
        vcx.simulate_click(gpui::point(px(5.), px(300.)), gpui::Modifiers::default());
        assert!(workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_none()));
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
        // The panel's Esc: first what it otherwise does, here nothing.
        vcx.simulate_keystrokes("escape");
        assert!(vcx.update(|window, cx| window.notifications(cx).is_empty()));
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
        let at = vcx.debug_bounds("notice-commands").unwrap().center();
        vcx.simulate_click(at, gpui::Modifiers::default());
        let copied = vcx.update(|_, cx| cx.read_from_clipboard()).unwrap();
        assert_eq!(copied.text().unwrap(), commands.join("\n"));
        assert_eq!(vcx.update(|window, cx| window.notifications(cx).len()), 1);
    });
}
