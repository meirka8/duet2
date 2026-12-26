// SPDX-License-Identifier: MIT
//! What a running job has not finished yet is in no list; what a dead one left
//! is.

use super::exactly_what_was_chosen::at;
use super::fast_keys::settle;
use super::*;

const LEFT: &str = ".duet-partial-1-2-3-old.bin";

fn names(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> Vec<String> {
    table.read_with(vcx, |t, cx| {
        let state = t.state().read(cx);
        let names = state.delegate().model().ordered_names();
        names.map(|(_, name)| name.to_string()).collect()
    })
}

/// A copy waits for an answer: the panel over its destination has the files
/// that were there, and the leftover of a job that is no more.
#[gpui::test]
fn the_panel_does_not_list_the_copy_that_waits_for_an_answer(cx: &mut TestAppContext) {
    let settings = "schema_version = 1\n[navigation]\nbranch_view_show_hidden = true\n";
    with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(from.path().join("a.bin"), "new").unwrap();
        for name in ["a.bin", "b.bin", LEFT] {
            std::fs::write(to.path().join(name), "old").unwrap();
        }
        let table = at(&workspace, vcx, to.path(), "a.bin");
        let (queue, state_dir, tokio, resolver) = workspace.read_with(vcx, |ws, _| {
            (
                ws.queue.clone(),
                ws.state_dir.clone().unwrap(),
                ws.tokio_handle.clone(),
                Arc::clone(&ws.conflict_resolver) as Arc<dyn ConflictResolver>,
            )
        });
        let vpath = |path: &Path| crate::file_table::local_vpath(path).unwrap();
        let job = enqueue_conflicting_copy(
            &tokio,
            queue.clone(),
            resolver,
            Arc::new(LocalFs),
            vpath(&from.path().join("a.bin")),
            vpath(to.path()),
            state_dir,
        );
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some())
        });
        let unfinished = || {
            let names = std::fs::read_dir(to.path()).unwrap();
            let names = names.map(|entry| entry.unwrap().file_name().into_string().unwrap());
            names
                .filter(|name| name.starts_with(".duet-partial-") && name != LEFT)
                .count()
        };
        assert_eq!(unfinished(), 1);
        let listed = [LEFT, "a.bin", "b.bin"];
        settle(vcx);
        assert_eq!(names(vcx, &table), listed);
        // Nor when the folder is read again.
        std::fs::write(to.path().join("c.bin"), "").unwrap();
        table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
        wait_until(vcx, |vcx| names(vcx, &table).contains(&"c.bin".to_string()));
        assert_eq!(names(vcx, &table), [LEFT, "a.bin", "b.bin", "c.bin"]);
        let footer = vcx.update(|_, cx| panel_footer_text(table.read(cx), cx).to_string());
        assert!(footer.starts_with("0 of 4 files"), "{footer}");

        // Nor in the branch view.
        table.update(vcx, |t, cx| t.toggle_branch_view(cx));
        wait_until(vcx, |vcx| names(vcx, &table).len() == 4);
        settle(vcx);
        assert_eq!(names(vcx, &table), [LEFT, "a.bin", "b.bin", "c.bin"]);
        table.update(vcx, |t, cx| t.toggle_branch_view(cx));
        settle(vcx);

        questions_take_keys(vcx);
        vcx.dispatch_action(ConflictOverwriteThis);
        wait_until(vcx, |_| {
            let state = queue.job(job).map(|job| job.state);
            matches!(state, Some(JobState::Terminal { .. }))
        });
        settle(vcx);
        assert_eq!(unfinished(), 0);
        assert_eq!(names(vcx, &table), [LEFT, "a.bin", "b.bin", "c.bin"]);
    });
}

/// A job ends and could not remove its file: from then on it is listed, though
/// nothing happens in the folder any more.
#[gpui::test]
fn what_a_job_left_is_listed_once_it_is_over(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.bin", ".duet-partial-9-1-ui-a.bin"] {
            std::fs::write(dir.path().join(name), "old").unwrap();
        }
        let in_use = duet_vfs::unfinished::in_use(".duet-partial-9-1-ui-a.bin");
        let table = at(&workspace, vcx, dir.path(), "a.bin");
        assert_eq!(names(vcx, &table), ["a.bin"]);
        drop(in_use);
        // As the end of every job does.
        workspace.update(vcx, |ws, cx| {
            ws.pending_panel_refresh = true;
            cx.notify();
        });
        wait_until(vcx, |vcx| names(vcx, &table).len() == 2);
    });
}

const BUSY: &str = ".duet-partial-9-1-ui-b.bin";

/// The footer as it is drawn in a window of this width.
fn footer_at(vcx: &mut VisualTestContext, table: &Entity<FileTable>, width: f32) -> String {
    vcx.simulate_resize(gpui::size(px(width), px(480.)));
    settle(vcx);
    let _ = vcx.update(|window, cx| window.draw(cx));
    DRAWN_FOOTER.with_borrow(|drawn| drawn[&table.entity_id()].to_string())
}

/// A folder that looks empty but is not: the footer says so where there is room,
/// and leaves nothing else out for it. To delete it is asked about as it is.
#[gpui::test]
fn a_folder_with_only_an_unfinished_file_does_not_pass_for_empty(cx: &mut TestAppContext) {
    let settings = delete_settings("permanent", "non_empty_dirs", true);
    with_configured_workspace(cx, Some(&settings), |workspace, vcx, _| {
        const NOT_SHOWN: &str = "1 unfinished file of a running job is not shown";
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("new");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join(BUSY), "half").unwrap();
        let in_use = duet_vfs::unfinished::in_use(BUSY);
        focus_left_panel_at(&workspace, vcx, &folder);
        let table = left_active_table(&workspace, vcx);
        settle(vcx);
        assert_eq!(names(vcx, &table), Vec::<String>::new());
        let wide = footer_at(vcx, &table, 2400.);
        assert!(wide.ends_with(NOT_SHOWN), "{wide}");
        let narrow = footer_at(vcx, &table, 1100.);
        assert!(!narrow.contains("unfinished"), "{narrow}");
        // The rest is what it says without that.
        assert!(wide.starts_with(&narrow), "{wide} / {narrow}");

        // It goes away in the same folder, though no listed file has changed.
        std::fs::remove_file(folder.join(BUSY)).unwrap();
        table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
        let then = footer_at(vcx, &table, 2400.);
        assert!(!then.contains("unfinished"), "{then}");

        std::fs::write(folder.join(BUSY), "half").unwrap();
        at(&workspace, vcx, dir.path(), "new");
        vcx.simulate_keystrokes("f8");
        settle(vcx);
        let warning = open_delete_dialog_state(&workspace, vcx)
            .read_with(vcx, |d, _| d.warning_text())
            .unwrap();
        assert!(warning.contains("not empty"), "{warning}");
        drop(in_use);
    });
}

/// A tab that was not shown when the job ended has what it left once it is.
#[gpui::test]
fn a_hidden_tab_lists_what_a_job_left_when_it_is_shown(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for name in ["a.bin", BUSY] {
            std::fs::write(dir.path().join(name), "old").unwrap();
        }
        let in_use = duet_vfs::unfinished::in_use(BUSY);
        let first = at(&workspace, vcx, dir.path(), "a.bin");
        assert_eq!(names(vcx, &first), ["a.bin"]);
        let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        panel.update_in(vcx, |panel, window, cx| panel.new_tab(window, cx));
        let second = left_active_table(&workspace, vcx);
        assert_ne!(first.entity_id(), second.entity_id());
        navigate_panel_to(vcx, &second, other.path().to_path_buf());
        settle(vcx);
        drop(in_use);
        workspace.update(vcx, |ws, cx| ws.request_panel_refresh(cx));
        settle(vcx);
        vcx.simulate_keystrokes("ctrl-tab");
        let shown = left_active_table(&workspace, vcx);
        assert_eq!(shown.entity_id(), first.entity_id());
        wait_until(vcx, |vcx| names(vcx, &first).len() == 2);

        // One that went away meanwhile is not counted any more, though all that
        // is listed is as it was.
        const NEXT: &str = ".duet-partial-9-2-ui-c.bin";
        let _in_use = duet_vfs::unfinished::in_use(NEXT);
        std::fs::write(dir.path().join(NEXT), "half").unwrap();
        first.update(vcx, |t, cx| t.reread_current_dir(true, cx));
        let is_counted = |vcx: &mut VisualTestContext| {
            first.read_with(vcx, |t, _| t.unfinished_text().is_some())
        };
        wait_until(vcx, is_counted);
        vcx.simulate_keystrokes("ctrl-tab");
        settle(vcx);
        std::fs::remove_file(dir.path().join(NEXT)).unwrap();
        settle(vcx);
        assert!(is_counted(vcx));
        vcx.simulate_keystrokes("ctrl-tab");
        wait_until(vcx, |vcx| !is_counted(vcx));
    });
}

/// The job is cancelled, or its destination is deleted, while the question is
/// open: it uses no name any more once it is over.
#[gpui::test]
fn no_name_stays_in_use_after_the_job(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        for deletes in [false, true] {
            let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let folder = to.path().join("d");
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(from.path().join("a.bin"), "new").unwrap();
            std::fs::write(folder.join("a.bin"), "old").unwrap();
            let (queue, state_dir, tokio, resolver) = workspace.read_with(vcx, |ws, _| {
                (
                    ws.queue.clone(),
                    ws.state_dir.clone().unwrap(),
                    ws.tokio_handle.clone(),
                    Arc::clone(&ws.conflict_resolver) as Arc<dyn ConflictResolver>,
                )
            });
            let vpath = |path: &Path| crate::file_table::local_vpath(path).unwrap();
            let job = enqueue_conflicting_copy(
                &tokio,
                queue.clone(),
                resolver,
                Arc::new(LocalFs),
                vpath(&from.path().join("a.bin")),
                vpath(&folder),
                state_dir,
            );
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some())
            });
            let used: Vec<String> = std::fs::read_dir(&folder)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|name| duet_vfs::unfinished::is_in_use(name))
                .collect();
            assert_eq!(used.len(), 1, "{deletes}");
            match deletes {
                true => std::fs::remove_dir_all(&folder).unwrap(),
                false => queue.cancel(job).unwrap(),
            }
            questions_take_keys(vcx);
            vcx.dispatch_action(ConflictOverwriteThis);
            wait_until(vcx, |_| {
                let state = queue.job(job).map(|job| job.state);
                matches!(state, Some(JobState::Terminal { .. }))
            });
            assert!(!duet_vfs::unfinished::is_in_use(&used[0]), "{deletes}");
            assert!(from.path().join("a.bin").exists());
        }
    });
}

/// Tab in the command line does not offer it.
#[gpui::test]
fn an_unfinished_file_is_not_completed(cx: &mut TestAppContext) {
    use duet_widgets::input::IndentInline;
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.bin", ".duet-other", BUSY] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let _in_use = duet_vfs::unfinished::in_use(BUSY);
        at(&workspace, vcx, dir.path(), "a.bin");
        type_into_command_line(&workspace, vcx, "cat .duet");
        vcx.dispatch_action(IndentInline);
        let line = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
        wait_until(vcx, |vcx| {
            line.read_with(vcx, |line, cx| line.value(cx) == "cat .duet-other ")
        });
    });
}
