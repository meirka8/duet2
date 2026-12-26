// SPDX-License-Identifier: MIT
//! `settings.toml` and `hotlist.toml` with a mistake in them: Duet says so,
//! goes on with what it has, and leaves the file to the user.

use super::fast_keys::told;
use super::*;

const WRONG: &str = "schema_version = 1\n# mine\n[panels]\nshow_hidden = 3\n";

fn settings_path(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> PathBuf {
    workspace.read_with(vcx, |ws, cx| {
        assert!(ws.settings_writer.is_some());
        cx.global::<Persistence>().settings_path.clone().unwrap()
    })
}

/// Reads and watches the file, as `run` does. The watch ends with what is
/// returned.
fn watch(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> Arc<std::sync::Mutex<Option<duet_config::ConfigWatcher>>> {
    let kept: Arc<std::sync::Mutex<Option<duet_config::ConfigWatcher>>> = Arc::default();
    let path = settings_path(workspace, vcx);
    let tokio = workspace.read_with(vcx, |ws, _| ws.tokio_handle.clone());
    let keep = kept.clone();
    vcx.update(|_, cx| {
        crate::file_table::SortPrefs::install_from(cx, &tokio, Some(path), move |watcher| {
            *keep.lock().unwrap() = Some(watcher);
        });
    });
    wait_until(vcx, |_| kept.lock().unwrap().is_some());
    kept
}

fn wait_to_be_told(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> String {
    let mut said = Vec::new();
    wait_until(vcx, |vcx| {
        said.extend(told(workspace, vcx));
        !said.is_empty()
    });
    said.pop().unwrap()
}

fn notices(vcx: &mut VisualTestContext) -> usize {
    vcx.update(|window, cx| window.notifications(cx).len())
}

#[gpui::test]
fn a_mistake_made_while_duet_runs_is_said_until_it_is_mended(cx: &mut TestAppContext) {
    let good = "schema_version = 1\n[panels]\nshow_hidden = true\n";
    with_configured_workspace(cx, Some(good), |workspace, vcx, _| {
        let path = settings_path(&workspace, vcx);
        let _watch = watch(&workspace, vcx);
        for (text, says) in [
            (
                WRONG,
                "line 4, column 15: true or false is expected here, not the number 3",
            ),
            ("schema_version = 1\n[panels\n", "line 2, column "),
        ] {
            std::fs::write(&path, text).unwrap();
            let said = wait_to_be_told(&workspace, vcx);
            assert!(
                said.starts_with(
                    "settings.toml can\u{2019}t be used, so the settings stay as they were: "
                ),
                "{said}"
            );
            assert!(said.contains(says), "{said}");
            assert_eq!(notices(vcx), 1, "one for the file");
        }
        std::fs::write(&path, good).unwrap();
        wait_until(vcx, |vcx| {
            workspace.update(vcx, |_, cx| cx.notify());
            notices(vcx) == 0
        });
    });
}

#[gpui::test]
fn a_mistake_that_was_there_at_the_start_is_said(cx: &mut TestAppContext) {
    with_configured_workspace(cx, Some(WRONG), |workspace, vcx, _| {
        let _watch = watch(&workspace, vcx);
        let said = wait_to_be_told(&workspace, vcx);
        assert!(
            said.contains("Duet uses its own settings until the file is mended"),
            "{said}"
        );
    });
}

/// What Duet would save is not written over the user's text, and the notice
/// says that it isn't.
#[gpui::test]
fn a_change_is_not_saved_over_a_mistake(cx: &mut TestAppContext) {
    with_configured_workspace(cx, Some(WRONG), |workspace, vcx, _| {
        let path = settings_path(&workspace, vcx);
        workspace.update(vcx, |ws, cx| ws.toggle_panel_orientation(cx));
        let said = wait_to_be_told(&workspace, vcx);
        assert!(
            said.contains("so the change isn\u{2019}t saved: line 4"),
            "{said}"
        );
        assert!(said.ends_with("Duet leaves the file as it is."), "{said}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WRONG);
    });
}

/// A width dragged in Duet does not take back one the user has typed into the
/// file since it was read, nor their comments.
#[gpui::test]
fn a_dragged_width_leaves_the_others_as_the_file_has_them(cx: &mut TestAppContext) {
    use crate::columns::ColumnKind;
    let text = |size: u32, more: &str| {
        format!(
            "schema_version = 1\n{more}[panels.layouts.full]\ncolumns = [\n  {{ key = \"name\" \
             }},\n  {{ key = \"size\", width = {size} }}, # wide\n  {{ key = \"modified\", width \
             = 150 }},\n]\n"
        )
    };
    with_configured_workspace(cx, Some(&text(100, "")), |workspace, vcx, _| {
        let path = settings_path(&workspace, vcx);
        std::fs::write(&path, text(222, "# my notes\n")).unwrap();
        let store =
            workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).layout_store_for_test());
        store.update(vcx, |store, cx| {
            let mut layout = store.full().clone();
            layout.set_width(ColumnKind::Modified, 199.0);
            assert!(store.set_full(layout, cx));
        });
        wait_until(vcx, |_| {
            std::fs::read_to_string(&path).unwrap().contains("199")
        });
        let now = std::fs::read_to_string(&path).unwrap();
        for kept in ["# my notes", "# wide", "222"] {
            assert!(now.contains(kept), "{now}");
        }
    });
}

/// The list Duet started without is not replaced by a new one, even once the
/// file is mended.
#[test]
fn a_hotlist_that_cannot_be_used_is_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hotlist.toml");
    let text = "schema_version = 1\n[[entries]]\npath = 3\n";
    std::fs::write(&path, text).unwrap();
    let (entries, notice) = load_hotlist_entries(&path);
    assert!(entries.is_empty());
    let notice = notice.unwrap();
    assert!(
        notice.starts_with("hotlist.toml can\u{2019}t be used"),
        "{notice}"
    );
    assert!(
        notice.contains("a text in quotes is expected here, not the number 3"),
        "{notice}"
    );
    assert!(save_hotlist_entries(&path, &entries).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

    let (_, none) = load_hotlist_entries(&dir.path().join("none.toml"));
    assert_eq!(none, None);
}
