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
    with_workspace(cx, |workspace, vcx| {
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
