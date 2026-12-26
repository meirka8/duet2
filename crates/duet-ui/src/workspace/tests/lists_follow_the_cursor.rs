// SPDX-License-Identifier: MIT
//! The lists of the operation manager, the trash and the unfinished jobs show
//! the row the keys act on, and end within the window.

use duet_ops::{JobId, Plan, PlanOptions, Step};

use super::*;

const ROWS: usize = 20;

fn draw(vcx: &mut VisualTestContext) {
    for _ in 0..3 {
        vcx.run_until_parked();
        let _ = vcx.update(|window, cx| window.draw(cx));
    }
}

/// Down to the last row and up again, in a high window and a low one.
fn walk(vcx: &mut VisualTestContext, card: &'static str, list: &'static str, row: &'static str) {
    let in_sight = |vcx: &mut VisualTestContext, at: &str| {
        draw(vcx);
        let bounds = |vcx: &mut VisualTestContext, what| vcx.debug_bounds(what).expect("drawn");
        let (list, row) = (bounds(vcx, list), bounds(vcx, row));
        let whole = row.top() >= list.top() - px(1.) && row.bottom() <= list.bottom() + px(1.);
        assert!(whole, "{at}: {row:?} in {list:?}");
        assert!(row.size.height >= px(20.), "{at}: {row:?}");
        let card = bounds(vcx, card);
        let window = vcx.update(|window, _| window.viewport_size());
        assert!(card.bottom() <= window.height, "{at}: {card:?}");
        assert!(list.bottom() < card.bottom(), "{at}: {list:?} {card:?}");
    };
    for height in [900., 420.] {
        vcx.simulate_resize(gpui::size(px(800.), px(height)));
        in_sight(vcx, "first");
        for ix in 1..ROWS {
            vcx.simulate_keystrokes("down");
            in_sight(vcx, &format!("{height}, down {ix}"));
        }
        // A window made lower, and higher, with the cursor on the last row.
        for height in [640., 420., 900., height] {
            vcx.simulate_resize(gpui::size(px(800.), px(height)));
            in_sight(vcx, &format!("made {height} high"));
        }
        for ix in 1..ROWS {
            vcx.simulate_keystrokes("up");
            in_sight(vcx, &format!("{height}, up {ix}"));
        }
    }
}

#[gpui::test]
fn the_operation_manager(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        let (queue, state_dir, tokio) = queue_state_dir_and_handle(&workspace, vcx);
        let delete_one = |vcx: &mut VisualTestContext, ix: usize| {
            let file = dir.path().join(format!("f{ix}"));
            std::fs::write(&file, "").unwrap();
            let file = crate::file_table::local_vpath(&file).unwrap();
            let job =
                enqueue_permanent_delete(&tokio, queue.clone(), vec![file], state_dir.clone());
            wait_for_terminal(vcx, &queue, job);
        };
        for ix in 0..ROWS {
            delete_one(vcx, ix);
        }
        focus_left_panel(&workspace, vcx);
        vcx.dispatch_action(OpenOperationManager);
        walk(
            vcx,
            "operation-manager-card",
            "operation-manager-list",
            "operation-manager-cursor",
        );
        // Left behind by the wheel, the cursor stays so when a job comes and
        // ends, until it is moved.
        let list = vcx.debug_bounds("operation-manager-list").unwrap();
        let first = |vcx: &mut VisualTestContext| {
            draw(vcx);
            vcx.debug_bounds("operation-manager-cursor").unwrap().top()
        };
        let at_first = first(vcx);
        assert!(at_first >= list.top() - px(1.), "{at_first:?} {list:?}");
        vcx.simulate_event(gpui::ScrollWheelEvent {
            position: list.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-400.))),
            ..Default::default()
        });
        assert!(first(vcx) < list.top() - px(100.));
        delete_one(vcx, ROWS);
        workspace.update(vcx, |ws, cx| {
            ws.operation_manager
                .as_ref()
                .unwrap()
                .update(cx, |_, cx| cx.notify());
        });
        assert!(first(vcx) < list.top() - px(100.), "scrolled back");
        vcx.simulate_keystrokes("down");
        assert!(first(vcx) >= list.top() - px(1.));
    });
}

#[gpui::test]
fn the_trash(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let state = workspace.update_in(vcx, |ws, window, cx| ws.show_trash_dialog(window, cx));
        let entry = |ix: usize| {
            let path = |what: &str| PathBuf::from(format!("/nowhere/{what}/f{ix}"));
            duet_platform::trash::TrashEntry {
                content_path: path("files"),
                info_path: path("info"),
                original_path: path("home"),
                deleted_at: std::time::UNIX_EPOCH,
            }
        };
        // Each a line that takes room from the list.
        let unreadable = (0..4).map(|ix| format!("Couldn\u{2019}t read the trash on drive {ix}."));
        let unreadable = unreadable.collect();
        state.update(vcx, |state, cx| {
            state.finish_loading((0..ROWS).map(entry).collect(), unreadable, cx);
        });
        walk(
            vcx,
            "trash-dialog-card",
            "trash-dialog-list",
            "trash-dialog-cursor",
        );
    });
}

#[gpui::test]
fn the_unfinished_jobs(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let report = |ix: usize| {
            let step = Step::CreateDir {
                dest: crate::file_table::local_vpath(Path::new("/nowhere/new")).unwrap(),
                mode: None,
            };
            duet_ops::RecoveryReport {
                job_id: JobId(ix as u64 + 1),
                kind: JobKind::Copy,
                plan: Plan::new(vec![step; 60], PlanOptions::default()),
                incomplete_steps: (0..60).collect(),
                orphaned_partials: Vec::new(),
                withdrawn: Vec::new(),
                unsuccessful_steps: Vec::new(),
                not_started_steps: Vec::new(),
                last_outcome: None,
            }
        };
        workspace.update_in(vcx, |ws, window, cx| {
            let this = cx.entity().downgrade();
            let (tokio, queue) = (ws.tokio_handle.clone(), ws.queue.clone());
            let resolver = ws.conflict_resolver.clone();
            let reports = (0..ROWS).map(report).collect();
            let state_dir = PathBuf::from("/nowhere");
            ws.recovery_dialog = Some(cx.new(|cx| {
                RecoveryDialogState::new(
                    reports, this, tokio, queue, state_dir, resolver, window, cx,
                )
            }));
            cx.notify();
        });
        questions_take_keys(vcx);
        walk(
            vcx,
            "recovery-dialog-card",
            "recovery-dialog-list",
            "recovery-dialog-cursor",
        );
        // Looked into, a job of many steps is higher than the list: what it
        // is stands at its beginning.
        vcx.simulate_resize(gpui::size(px(800.), px(420.)));
        vcx.simulate_keystrokes("space");
        for ix in 0..5 {
            draw(vcx);
            let list = vcx.debug_bounds("recovery-dialog-list").unwrap();
            let row = vcx.debug_bounds("recovery-dialog-cursor").unwrap();
            assert!(row.size.height > list.size.height, "{row:?} {list:?}");
            assert!(
                (row.top() - list.top()).abs() <= px(1.),
                "{ix}: {row:?} {list:?}"
            );
            vcx.simulate_keystrokes("down");
        }
    });
}
