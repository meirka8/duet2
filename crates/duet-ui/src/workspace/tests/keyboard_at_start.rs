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

/// Jobs that the last run left, which make one of the folders each.
fn with_unfinished_jobs(
    cx: &mut TestAppContext,
    f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext, &[PathBuf]),
) {
    let dir = tempfile::tempdir().unwrap();
    let folders: Vec<PathBuf> = (0..3).map(|i| dir.path().join(format!("f{i}"))).collect();
    let paths = folders.clone();
    with_configured_workspace_and_recovery_seed(
        cx,
        move |state_dir| {
            for (i, folder) in paths.iter().enumerate() {
                let dest = crate::file_table::local_vpath(folder).unwrap();
                let step = duet_ops::Step::CreateDir { dest, mode: None };
                let plan = duet_ops::Plan::new(vec![step], duet_ops::PlanOptions::default());
                let kind = JobKind::CreateDir;
                write_dangling_journal(state_dir, JobId(7 + i as u64), kind, &plan, 0, None);
            }
        },
        |workspace, vcx, _| {
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_some())
            });
            workspace.update_in(vcx, |ws, window, cx| ws.focus_at_start(window, cx));
            vcx.run_until_parked();
            f(workspace, vcx, &folders);
        },
    );
}

pub(super) fn hold_down(vcx: &mut VisualTestContext, key: &str) {
    vcx.simulate_event(gpui::KeyDownEvent {
        keystroke: gpui::Keystroke::parse(key).unwrap(),
        is_held: true,
    });
}

fn not_made(folders: &[PathBuf]) -> usize {
    folders.iter().filter(|folder| !folder.exists()).count()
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
    with_unfinished_jobs(cx, |workspace, vcx, folders| {
        for key in ["enter", "d", "escape"] {
            vcx.simulate_keystrokes(key);
            fast_keys::give_it_time(vcx, Duration::from_millis(50));
            assert_eq!(
                (not_made(folders), listed(&workspace, vcx)),
                (3, 3),
                "{key}"
            );
        }
        vcx.simulate_click(gpui::point(px(5.), px(400.)), gpui::Modifiers::default());
        assert_eq!(listed(&workspace, vcx), 3, "a click beside it");
        questions_take_keys(vcx);
        for key in ["enter", "d"] {
            hold_down(vcx, key);
            fast_keys::give_it_time(vcx, Duration::from_millis(400));
            assert_eq!(
                (not_made(folders), listed(&workspace, vcx)),
                (3, 3),
                "{key}"
            );
        }
        hold_down(vcx, "down");
        let state = workspace.read_with(vcx, |ws, _| ws.recovery_dialog.clone().unwrap());
        assert_eq!(state.read_with(vcx, |state, _| state.cursor()), 1);
    });
}

/// Nor is the next Enter for the job that comes under the cursor then.
#[gpui::test]
fn after_each_job_the_recovery_dialog_waits_again(cx: &mut TestAppContext) {
    count_no_draws();
    for key in ["enter", "d"] {
        with_unfinished_jobs(cx, |workspace, vcx, folders| {
            for left in [2, 1] {
                questions_take_keys(vcx);
                vcx.simulate_keystrokes(key);
                wait_until(vcx, |vcx| listed(&workspace, vcx) == left);
                vcx.simulate_keystrokes(key);
                fast_keys::give_it_time(vcx, Duration::from_millis(50));
                assert_eq!(listed(&workspace, vcx), left, "{key}");
                if key == "enter" {
                    wait_until(vcx, |_| not_made(folders) == left);
                }
            }
            questions_take_keys(vcx);
            vcx.simulate_keystrokes(key);
            wait_until(vcx, |vcx| listed(&workspace, vcx) == 0);
            assert!(left_panel_has_the_focus(&workspace, vcx));
        });
    }
}

/// The user has gone on to another job while one was taken: that one stays
/// under the cursor.
#[gpui::test]
fn the_cursor_stays_on_its_job_when_another_leaves(cx: &mut TestAppContext) {
    with_unfinished_jobs(cx, |workspace, vcx, _| {
        let state = recovery_dialog_state(&workspace, vcx);
        let at = |vcx: &mut VisualTestContext| {
            state.read_with(vcx, |state, _| state.reports()[state.cursor()].job_id)
        };
        questions_take_keys(vcx);
        // Both before the first is answered.
        vcx.update(|window, cx| {
            window.dispatch_action(Box::new(crate::recovery_dialog::RecoveryDialogResume), cx);
            window.dispatch_action(
                Box::new(crate::recovery_dialog::RecoveryDialogCursorDown),
                cx,
            );
        });
        let chosen = at(vcx);
        wait_until(vcx, |vcx| listed(&workspace, vcx) == 2);
        assert_eq!(at(vcx), chosen);
    });
}

/// A job's question, over whatever is open.
pub(super) fn ask_over_it(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> std::sync::mpsc::Receiver<ConflictResolution> {
    let path = |name: &str| crate::file_table::local_vpath(Path::new(name)).unwrap();
    let (response_tx, answer) = std::sync::mpsc::channel();
    let prompt = sample_conflict_prompt(path("/one"), path("/two"), 1, 2);
    let request = ConflictRequest {
        prompt,
        response_tx,
    };
    workspace.update(vcx, |ws, cx| ws.open_conflict_dialog_deferred(request, cx));
    questions_take_keys(vcx);
    // It has been there for long.
    vcx.executor().advance_clock(Duration::from_secs(3));
    answer
}

/// The second Enter of a double one, or a key too many, answers the question
/// that lay over the list, not the job in it.
#[gpui::test]
fn after_a_question_over_it_the_recovery_dialog_waits_again(cx: &mut TestAppContext) {
    for (answer, next) in [
        ("escape", "enter"),
        ("alt-n", "d"),
        ("alt-r q enter", "enter"),
    ] {
        with_unfinished_jobs(cx, |workspace, vcx, folders| {
            questions_take_keys(vcx);
            let answered = ask_over_it(&workspace, vcx);
            vcx.simulate_keystrokes(answer);
            assert!(answered.try_recv().is_ok(), "{answer}");
            for _ in 0..2 {
                vcx.simulate_keystrokes(next);
                hold_down(vcx, next);
                fast_keys::give_it_time(vcx, Duration::from_millis(50));
                assert_eq!(
                    (not_made(folders), listed(&workspace, vcx)),
                    (3, 3),
                    "{answer}"
                );
            }
            questions_take_keys(vcx);
            hold_down(vcx, next);
            fast_keys::give_it_time(vcx, Duration::from_millis(50));
            assert_eq!(
                (not_made(folders), listed(&workspace, vcx)),
                (3, 3),
                "{answer}"
            );
            vcx.simulate_keystrokes(next);
            wait_until(vcx, |vcx| listed(&workspace, vcx) == 2);
        });
    }
}

/// The same over the question before a delete, and over the one about
/// write-protected files; and over a dialog without a pause of its own.
#[gpui::test]
fn after_a_question_over_it_no_dialog_takes_the_next_key(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    exactly_what_was_chosen::with_policy(cx, "always", |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        std::fs::write(&file, "").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        exactly_what_was_chosen::at(&workspace, vcx, dir.path(), "a");
        vcx.dispatch_action(DeletePermanentDialog);
        let delete = open_delete_dialog_state(&workspace, vcx);
        fast_keys::settle(vcx);
        let asks = |vcx: &mut VisualTestContext| {
            delete.read_with(vcx, |d, _| d.write_protected_paths().is_some())
        };
        let answered = ask_over_it(&workspace, vcx);
        vcx.simulate_keystrokes("alt-r q enter enter");
        assert!(answered.try_recv().is_ok());
        fast_keys::settle(vcx);
        assert!(file.exists() && !asks(vcx));
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| asks(vcx));
        questions_take_keys(vcx);
        for keys in ["alt-r q enter enter", "alt-r q enter alt-d"] {
            let answered = ask_over_it(&workspace, vcx);
            vcx.simulate_keystrokes(keys);
            assert!(answered.try_recv().is_ok());
            fast_keys::settle(vcx);
            assert!(file.exists() && asks(vcx), "{keys}");
        }
        vcx.simulate_keystrokes("escape");
        fast_keys::settle(vcx);

        vcx.simulate_keystrokes("f7");
        let state = open_mkdir_dialog_state(&workspace, vcx);
        vcx.simulate_keystrokes("n e w");
        fast_keys::settle(vcx);
        let path = dir.path().join("new").to_string_lossy().into_owned();
        let typed = |vcx: &mut VisualTestContext| {
            state.read_with(vcx, |state, cx| state.destination_value(cx).to_string())
        };
        assert_eq!(typed(vcx), path);
        let answered = ask_over_it(&workspace, vcx);
        vcx.simulate_keystrokes("alt-r q enter enter e r enter");
        assert!(answered.try_recv().is_ok());
        fast_keys::settle(vcx);
        // Typed on, but not confirmed.
        assert_eq!(typed(vcx), format!("{path}er"));
        assert!(!dir.path().join("new").exists() && !dir.path().join("newer").exists());
    });
}

/// Alt+D pressed twice, or held down: the question that comes back with
/// another file in it has not been read.
#[gpui::test]
fn delete_too_is_no_answer_to_the_next_question(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    exactly_what_was_chosen::with_policy(cx, "always", |workspace, vcx| {
        for held in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (free, guarded) =
                select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());
            vcx.dispatch_action(DeletePermanentDialog);
            let delete = open_delete_dialog_state(&workspace, vcx);
            fast_keys::settle(vcx);
            let asks_about = |vcx: &mut VisualTestContext| {
                delete.read_with(vcx, |d, _| d.write_protected_paths().map_or(0, |p| p.len()))
            };
            vcx.simulate_keystrokes("enter");
            wait_until(vcx, |vcx| asks_about(vcx) == 1);
            vcx.simulate_keystrokes("alt-d");
            fast_keys::settle(vcx);
            assert!(free.exists() && guarded.exists(), "too early");
            questions_take_keys(vcx);
            let read_only = std::fs::Permissions::from_mode(0o444);
            std::fs::set_permissions(&free, read_only).unwrap();
            vcx.simulate_keystrokes("alt-d");
            wait_until(vcx, |vcx| asks_about(vcx) == 2);
            if held {
                questions_take_keys(vcx);
                hold_down(vcx, "alt-d");
            } else {
                vcx.simulate_keystrokes("alt-d");
            }
            fast_keys::settle(vcx);
            assert!(free.exists() && guarded.exists(), "held: {held}");
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("alt-d");
            wait_until(vcx, |_| !free.exists() && !guarded.exists());
            wait_until(vcx, |vcx| fast_keys::dialogs(&workspace, vcx).is_empty());
        }
    });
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

/// Jobs whose folder is away, looked at in the smallest window: why one was refused
/// is there with its commands, and the row at the cursor too. No key of the one that
/// was refused, held down or pressed twice, is one for what has come then.
#[gpui::test]
fn a_refusal_fits_and_takes_no_key_at_first(cx: &mut TestAppContext) {
    const JOBS: u64 = 12;
    let dir = tempfile::tempdir().unwrap();
    let away = dir.path().join("away");
    let (new, folder) = (away.join("new"), away.clone());
    with_configured_workspace_and_recovery_seed(
        cx,
        move |state_dir| {
            for id in 1..=JOBS {
                let path = |p: &Path| crate::file_table::local_vpath(p).unwrap();
                let step = duet_ops::Step::CreateDir {
                    dest: path(&new),
                    mode: None,
                };
                let mut plan = duet_ops::Plan::new(vec![step], duet_ops::PlanOptions::default());
                plan.roots = vec![duet_ops::JobRoot {
                    path: path(&folder),
                    identity: None,
                    born: None,
                    mount: None,
                    role: duet_ops::AnchorRole::Destination,
                }];
                write_dangling_journal(state_dir, JobId(id), JobKind::CreateDir, &plan, 0, None);
            }
        },
        |workspace, vcx, _| {
            let state = recovery_dialog_state(&workspace, vcx);
            workspace.update_in(vcx, |ws, window, cx| ws.focus_at_start(window, cx));
            let size = gpui::size(px(640.), px(480.));
            vcx.simulate_resize(size);
            questions_take_keys(vcx);
            let is_refused = |vcx: &mut VisualTestContext| {
                state.read_with(vcx, |state, _| state.refusal().is_some())
            };
            let bounds = |vcx: &mut VisualTestContext, what: &'static str| {
                vcx.debug_bounds(what)
                    .unwrap_or_else(|| panic!("{what} is not drawn"))
            };
            let all_fits = |vcx: &mut VisualTestContext, refused: bool, at: &str| {
                draw(vcx);
                draw(vcx);
                let list = bounds(vcx, "recovery-dialog-list");
                let row = bounds(vcx, "recovery-dialog-cursor");
                let hint = bounds(vcx, "recovery-hint");
                let card = bounds(vcx, "recovery-dialog-card");
                let whole =
                    row.top() >= list.top() - px(1.) && row.bottom() <= list.bottom() + px(1.);
                assert!(whole, "{at}: {row:?} in {list:?}");
                assert!(list.bottom() <= hint.top(), "{at}: {list:?} {hint:?}");
                assert!(hint.bottom() <= card.bottom(), "{at}: {hint:?} {card:?}");
                assert!(card.bottom() <= size.height, "{at}: {card:?}");
                assert_eq!(is_refused(vcx), refused, "{at}");
                if refused {
                    let shown = bounds(vcx, "recovery-refusal");
                    assert!(shown.size.height >= px(100.), "{at}: {shown:?}");
                    assert!(shown.bottom() <= list.top(), "{at}: {shown:?} {list:?}");
                }
            };
            for at in [0, 6, JOBS as usize - 1] {
                while state.read_with(vcx, |state, _| state.cursor()) < at {
                    vcx.simulate_keystrokes("down");
                    all_fits(vcx, false, &format!("on the way to {at}"));
                }
                vcx.simulate_keystrokes("enter");
                wait_until(vcx, |vcx| state.read_with(vcx, |state, _| !state.busy()));
                all_fits(vcx, true, &format!("{at}"));
                vcx.update(|_, cx| crate::clipboard::write_text(cx, "before".to_string()));
                // (Enter last: what it starts takes the pause away.)
                let nothing_began = |vcx: &mut VisualTestContext, key: &str| {
                    let busy = state.read_with(vcx, |state, _| state.busy());
                    assert!(!busy && is_refused(vcx), "{at}: {key}");
                };
                for key in ["c", "d", "enter"] {
                    vcx.simulate_keystrokes(key);
                    nothing_began(vcx, key);
                }
                questions_take_keys(vcx);
                for key in ["c", "d", "enter"] {
                    hold_down(vcx, key);
                    nothing_began(vcx, key);
                }
                let copied = |vcx: &mut VisualTestContext| {
                    vcx.update(|_, cx| cx.read_from_clipboard().unwrap().text().unwrap())
                };
                assert_eq!(copied(vcx), "before");
                vcx.simulate_keystrokes("c");
                assert!(copied(vcx).starts_with("sudo sh"), "{}", copied(vcx));
                all_fits(vcx, true, "copied");
            }
            assert_eq!(listed(&workspace, vcx), JOBS as usize);
        },
    );
}

/// Permanent deletes that the last run left, of one file each.
fn with_unfinished_deletes(
    cx: &mut TestAppContext,
    f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext, &[PathBuf]),
) {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<PathBuf> = (0..2).map(|i| dir.path().join(format!("f{i}"))).collect();
    files.iter().for_each(|at| std::fs::write(at, "").unwrap());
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
            recovery_dialog_state(&workspace, vcx);
            workspace.update_in(vcx, |ws, window, cx| ws.focus_at_start(window, cx));
            f(workspace, vcx, &files);
        },
    );
}

/// Enter on an interrupted delete deletes nothing: it opens the list of what is left,
/// over the other jobs, and no notice says that something was finished.
#[gpui::test]
fn enter_on_an_interrupted_delete_shows_what_is_left(cx: &mut TestAppContext) {
    with_unfinished_deletes(cx, |workspace, vcx, files| {
        for (nth, others) in [1, 0].into_iter().enumerate() {
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("enter");
            let report = job_report_state(&workspace, vcx);
            let is_open = workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_some());
            assert_eq!(is_open, others > 0);
            let lines = report.read_with(vcx, |report, _| report.skip_lines());
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].contains(" Still there. "), "{lines:?}");
            let title = report.read_with(vcx, |report, _| report.title_text());
            assert_eq!(title, "Permanent delete stopped: 1 item left");
            // The second Enter of a double one is for nothing below it.
            vcx.simulate_keystrokes("enter");
            run_until_idle(vcx);
            assert!(workspace.read_with(vcx, |ws, _| ws.job_report_dialog.is_some()));
            let jobs = workspace.read_with(vcx, |ws, _| ws.queue.snapshot().len());
            assert_eq!(jobs, nth + 1);
            assert_eq!(fast_keys::told(&workspace, vcx), Vec::<String>::new());
            // There is nothing to run again, and nothing is said of it.
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("r");
            run_until_idle(vcx);
            report.read_with(vcx, |report, _| assert_eq!(report.failure(), None));
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("escape");
            assert!(workspace.read_with(vcx, |ws, _| ws.job_report_dialog.is_none()));
        }
        assert!(left_panel_has_the_focus(&workspace, vcx));
        assert!(files.iter().all(|file| file.exists()));
    });
}

/// Why an interrupted delete stays is said in the dialog, and Enter shows the list of it
/// once it can.
#[gpui::test]
fn a_delete_that_is_refused_shows_its_list_later(cx: &mut TestAppContext) {
    with_unfinished_deletes(cx, |workspace, vcx, files| {
        let state = recovery_dialog_state(&workspace, vcx);
        let (_, state_dir, _) = queue_state_dir_and_handle(&workspace, vcx);
        let first = state.read_with(vcx, |state, _| state.reports()[state.cursor()].job_id);
        let elsewhere = duet_ops::Interrupted::take(first, &state_dir).unwrap();
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| state.read_with(vcx, |state, _| !state.busy()));
        assert!(state.read_with(vcx, |state, _| state.refusal().is_some()));
        assert_eq!(listed(&workspace, vcx), files.len());
        assert!(workspace.read_with(vcx, |ws, _| ws.job_report_dialog.is_none()));
        assert_eq!(fast_keys::told(&workspace, vcx), Vec::<String>::new());
        drop(elsewhere);
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("enter");
        let report = job_report_state(&workspace, vcx);
        let lines = report.read_with(vcx, |report, _| report.skip_lines());
        assert!(lines[0].contains("Still there"), "{lines:?}");
        assert!(state.read_with(vcx, |state, _| state.refusal().is_none()));
        assert_eq!(listed(&workspace, vcx), files.len() - 1);
        assert!(files.iter().all(|file| file.exists()));
    });
}

/// Nobody waits for the list: a notice says where it is.
#[gpui::test]
fn what_a_delete_left_is_told_where_no_dialog_waits_for_it(cx: &mut TestAppContext) {
    with_unfinished_deletes(cx, |workspace, vcx, files| {
        vcx.simulate_keystrokes("escape");
        assert!(workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_none()));
        let (queue, state_dir, tokio) = queue_state_dir_and_handle(&workspace, vcx);
        tokio.block_on(async {
            let first = duet_ops::Interrupted::take(JobId(7), &state_dir).unwrap();
            let plan = first.prepare_resume(&LocalFs).await.unwrap().plan;
            let _ = queue.enqueue_resumed(first, plan, 0, Arc::new(LocalFs), state_dir, 1, None);
        });
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| !ws.told.is_empty())
        });
        assert_eq!(
            fast_keys::told(&workspace, vcx),
            ["Nothing more was deleted. 1 item is left: press Ctrl+O, then Enter, to see it."]
        );
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("ctrl-o");
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("enter");
        job_report_state(&workspace, vcx);
        assert!(files.iter().all(|file| file.exists()));
    });
}

/// Enter on the first of two interrupted deletes: its report lies over the list.
fn with_a_report_over_the_list(
    cx: &mut TestAppContext,
    f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext),
) {
    with_unfinished_deletes(cx, |workspace, vcx, _| {
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("enter");
        job_report_state(&workspace, vcx);
        questions_take_keys(vcx);
        run_until_idle(vcx);
        f(workspace, vcx);
    });
}

/// A click beside the report closes that alone: the other jobs still want an answer.
#[gpui::test]
fn a_click_beside_the_report_leaves_the_list_open(cx: &mut TestAppContext) {
    with_a_report_over_the_list(cx, |workspace, vcx| {
        vcx.simulate_click(gpui::point(px(5.), px(400.)), gpui::Modifiers::default());
        run_until_idle(vcx);
        let open = |ws: &Workspace| (ws.job_report_dialog.is_some(), ws.recovery_dialog.is_some());
        assert_eq!(workspace.read_with(vcx, |ws, _| open(ws)), (false, true));
        // The list has the keyboard again.
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("escape");
        assert_eq!(workspace.read_with(vcx, |ws, _| open(ws)), (false, false));
    });
}

/// Nor does one inside the report, where that is higher than the list below it.
#[gpui::test]
fn a_click_on_what_lies_over_the_list_leaves_it_open(cx: &mut TestAppContext) {
    with_a_report_over_the_list(cx, |workspace, vcx| {
        let list = vcx.debug_bounds("recovery-dialog-card").expect("drawn");
        // As far as the list goes, any press outside its card is the same.
        let below = gpui::point(list.center().x, list.bottom() + px(8.));
        vcx.simulate_mouse_down(below, gpui::MouseButton::Left, gpui::Modifiers::default());
        run_until_idle(vcx);
        assert!(workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_some()));
    });
}

#[test]
fn what_is_left_says_how_to_get_to_the_list() {
    assert_eq!(
        crate::workspace::what_is_left(2, true),
        "Nothing more was deleted. 2 items are left: close this list, then press Ctrl+O and \
         Enter, to see them."
    );
}
