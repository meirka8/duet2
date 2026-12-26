// SPDX-License-Identifier: MIT
//! The palette's commands on files and folders do what their keys do.

use super::exactly_what_was_chosen::at;
use super::fast_keys::{asked_about, dialogs, settle, told};
use super::*;

#[gpui::test]
fn the_file_commands_open_their_dialogs(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        at(&workspace, vcx, dir.path(), "a.txt");
        for (id, dialog) in [
            ("ops.copy", "copy/move"),
            ("ops.move_or_rename", "copy/move"),
            ("ops.delete", "delete"),
            ("ops.delete_permanent", "delete"),
            ("ops.mkdir", "mkdir"),
            ("ops.rename_in_place", "rename"),
            ("ops.create_symlink", "link"),
            ("ops.create_hardlink", "link"),
        ] {
            run_palette_entry(&workspace, vcx, id);
            wait_until(vcx, |vcx| !dialogs(&workspace, vcx).is_empty());
            assert_eq!(dialogs(&workspace, vcx), [dialog], "{id}");
            if dialog == "delete" {
                assert!(asked_about(&workspace, vcx).contains("a.txt"));
            }
            // It has the keyboard.
            vcx.simulate_keystrokes("escape");
            settle(vcx);
            assert!(dialogs(&workspace, vcx).is_empty(), "{id}");
        }
        assert!(dir.path().join("a.txt").exists());
    });
}

#[gpui::test]
fn the_folder_commands_go_there(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        let inner = dir.path().join("inner");
        std::fs::create_dir(&inner).unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        focus_left_panel_at(&workspace, vcx, &inner);
        for (id, there) in [
            ("nav.parent", dir.path()),
            ("nav.back", inner.as_path()),
            ("nav.forward", dir.path()),
            ("nav.root", Path::new("/")),
        ] {
            run_palette_entry(&workspace, vcx, id);
            wait_until(vcx, |vcx| {
                let table = left_active_table(&workspace, vcx);
                table.read_with(vcx, |t, _| t.local_dir() == Some(there))
            });
        }
    });
}

/// Nobody sees the command line behind the viewer: no command runs what is in
/// it, or changes it.
#[gpui::test]
fn the_command_line_behind_the_viewer_is_left_alone(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        at(&workspace, vcx, dir.path(), "a.txt");
        let line = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
        let typed = "touch proof";
        line.update_in(vcx, |l, window, cx| {
            l.replace_text(typed.into(), window, cx)
        });
        vcx.dispatch_action(ViewFile);
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.viewer.is_some())
        });
        let ids: Vec<String> = workspace.read_with(vcx, |ws, _| {
            let ids = ws.palette_index.iter().map(|e| e.id.as_str().to_string());
            ids.filter(|id| id.starts_with("cmdline.") && id != "cmdline.interrupt")
                .collect()
        });
        assert!(ids.iter().any(|id| id == "cmdline.execute"), "{ids:?}");
        for id in ids {
            told(&workspace, vcx);
            run_palette_entry(&workspace, vcx, &id);
            settle(vcx);
            assert_eq!(
                told(&workspace, vcx),
                [layers::COMMAND_LINE_IS_COVERED],
                "{id}"
            );
            assert_eq!(line.read_with(vcx, |l, cx| l.value(cx)), typed, "{id}");
        }
        assert!(!dir.path().join("proof").exists());

        vcx.simulate_keystrokes("escape");
        settle(vcx);
        run_palette_entry(&workspace, vcx, "cmdline.execute");
        wait_until(vcx, |_| dir.path().join("proof").exists());
    });
}
