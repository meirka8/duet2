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
            assert!(said.contains(". The settings stay as they were."), "{said}");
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
            said.contains("Duet is using its default settings"),
            "{said}"
        );
        // Fixed, it is still not in use.
        std::fs::write(settings_path(&workspace, vcx), "schema_version = 1\n").unwrap();
        let said = wait_to_be_told(&workspace, vcx);
        assert_eq!(said, "settings.toml is fine now. Restart Duet to use it.");
        assert_eq!(notices(vcx), 1);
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
            said.starts_with("Change not saved: settings.toml, line 4"),
            "{said}"
        );
        assert!(said.contains("make the change again."), "{said}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WRONG);
    });
}

/// Each change that is dropped says so: with the notice that is there, or with
/// a new one if that was dismissed.
fn dropped_changes(settings: &str, begins: &str, cx: &mut TestAppContext) {
    with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
        let change = |vcx: &mut VisualTestContext| {
            workspace.update(vcx, |ws, cx| {
                ws.toggle_panel_orientation(cx);
                ws.settings_writer.as_ref().unwrap().flush();
            });
        };
        let shown = |vcx: &mut VisualTestContext| {
            let ids = |note: &Entity<_>| note.entity_id();
            vcx.update(|window, cx| window.notifications(cx).iter().map(ids).collect::<Vec<_>>())
        };
        change(vcx);
        let said = wait_to_be_told(&workspace, vcx);
        assert!(said.starts_with(begins), "{said}");
        let first = shown(vcx);
        assert_eq!(first.len(), 1);
        // It is still there.
        change(vcx);
        for _ in 0..10 {
            vcx.run_until_parked();
            draw(vcx);
        }
        assert_eq!(shown(vcx), first);
        vcx.update(|window, cx| window.clear_drawn_notifications(cx));
        vcx.run_until_parked();
        draw(vcx);
        assert_eq!(notices(vcx), 0);
        told(&workspace, vcx);
        change(vcx);
        assert_eq!(wait_to_be_told(&workspace, vcx), said);
        assert_eq!(notices(vcx), 1);
    });
}

#[gpui::test]
fn a_change_after_the_notice_was_dismissed_is_not_dropped_silently(cx: &mut TestAppContext) {
    dropped_changes(WRONG, "Change not saved: settings.toml, line 4", cx);
}

/// Nothing is to be mended there.
#[gpui::test]
fn a_change_is_not_dropped_silently_for_a_newer_duet(cx: &mut TestAppContext) {
    let begins = "Change not saved, so it lasts only until Duet is closed: settings.toml was \
        written by a newer Duet, and this one leaves the file as it is. It is in ";
    dropped_changes("schema_version = 99\n", begins, cx);
}

/// What keeps the file from being written is said until it is dismissed.
#[gpui::test]
fn a_change_that_cannot_be_written_is_said_for_good(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let settings = "schema_version = 1\n";
    with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
        let path = settings_path(&workspace, vcx);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        workspace.update(vcx, |ws, cx| ws.toggle_panel_orientation(cx));
        let said = wait_to_be_told(&workspace, vcx);
        assert!(said.ends_with("the file is read-only"), "{said}");
        draw(vcx);
        assert_eq!(notices(vcx), 1);
        vcx.executor().advance_clock(toast::LASTS * 2);
        for _ in 0..20 {
            vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(notices(vcx), 1);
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
    let LoadedHotlist {
        entries,
        file,
        is_newer,
        notice,
    } = load_hotlist(&path);
    assert!(entries.is_empty() && file.is_none() && !is_newer);
    let notice = notice.unwrap();
    assert!(
        notice.starts_with("hotlist.toml, line 3, column "),
        "{notice}"
    );
    assert!(
        notice.contains("a text in quotes is expected here, not the number 3"),
        "{notice}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

    let none = load_hotlist(&dir.path().join("none.toml"));
    assert!(none.notice.is_none() && none.file.is_some());
    // Whatever else keeps it from being read: here that it is a folder.
    let odd = load_hotlist(dir.path());
    assert!(odd.notice.is_some() && odd.file.is_none());
    // One of a newer Duet is shown.
    std::fs::write(&path, "schema_version = 2\nentries = [{path = \"/a\"}]\n").unwrap();
    let newer = load_hotlist(&path);
    assert!(newer.is_newer);
    assert_eq!(newer.entries.len(), 1);
    assert!(newer.notice.unwrap().contains("a newer Duet") && newer.file.is_none());
}

/// An old hotlist, in a folder where no backup can be made: its entries are
/// there, and nothing is lost when one is added later.
#[test]
fn an_old_hotlist_is_read_where_nothing_can_be_written() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hotlist.toml");
    let text = "# mine\nentries = [{path = \"/a\"}]\n";
    std::fs::write(&path, text).unwrap();
    let mode = |mode| std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(dir.path(), mode(0o500)).unwrap();
    let mut read = load_hotlist(&path);
    assert_eq!((read.entries.len(), read.notice), (1, None));
    let file = read.file.as_mut().unwrap();
    read.entries.push(HotlistEntry {
        path: "/b".into(),
        label: None,
    });
    let refused = duet_config::hotlist::save(file, &read.entries);
    std::fs::set_permissions(dir.path(), mode(0o700)).unwrap();
    if refused.is_ok() {
        return; // root
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    duet_config::hotlist::save(file, &read.entries).unwrap();
    assert_eq!(load_hotlist(&path).entries, read.entries);
    assert!(std::fs::read_to_string(&path).unwrap().contains("# mine"));
}

/// "Bookmarked" is said of what was saved, and only of that.
#[gpui::test]
fn a_bookmark_that_is_not_saved_is_not_called_one(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let path = duet_config::paths::hotlist_path().unwrap();
        let add = |vcx: &mut VisualTestContext| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.hotlist_entries.clear();
                ws.add_current_dir_to_hotlist(window, cx);
            });
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| !ws.told.is_empty())
            });
            workspace.update(vcx, |ws, _| ws.told.drain(..).collect::<Vec<_>>().concat())
        };
        workspace.update(vcx, |ws, _| ws.told.clear());
        let said = add(vcx);
        assert!(said.starts_with("Bookmarked /"), "{said}");
        // Edited while Duet runs.
        let theirs = "schema_version = 1\nentries = [{path = \"/theirs\"}]\n";
        std::fs::write(&path, theirs).unwrap();
        let said = add(vcx);
        assert!(said.contains("was changed outside this Duet"), "{said}");
        assert!(!said.contains("Bookmarked"), "{said}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
        // Not usable since the start.
        workspace.update(vcx, |ws, _| ws.hotlist_file = None);
        let said = add(vcx);
        assert!(said.contains("only until Duet is closed"), "{said}");
        assert!(
            said.contains("couldn\u{2019}t be used when Duet started"),
            "{said}"
        );
        workspace.update(vcx, |ws, _| ws.hotlist_is_newer = true);
        let said = add(vcx);
        assert!(said.contains("was written by a newer Duet"), "{said}");
        assert!(!said.contains("Fix"), "{said}");
        workspace.update(vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
        // (And the one that says "Bookmarked", if it is still there.)
        assert!(notices(vcx) <= 2, "one for the file");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
    });
}

/// The notice goes with the next save too, if nobody saw the file mended.
#[gpui::test]
fn a_saved_change_takes_the_notice_away(cx: &mut TestAppContext) {
    with_configured_workspace(cx, Some("schema_version = 1\n"), |workspace, vcx, _| {
        let path = settings_path(&workspace, vcx);
        std::fs::write(&path, WRONG).unwrap();
        workspace.update(vcx, |ws, cx| ws.toggle_panel_orientation(cx));
        wait_to_be_told(&workspace, vcx);
        std::fs::write(&path, "schema_version = 1\n").unwrap();
        workspace.update(vcx, |ws, cx| ws.toggle_panel_orientation(cx));
        wait_until(vcx, |vcx| {
            workspace.update(vcx, |_, cx| cx.notify());
            notices(vcx) == 0
        });
    });
}

/// A file that is not to be written is said to be so.
#[gpui::test]
fn a_read_only_file_is_said_to_be_one(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let good = "schema_version = 1\n";
    with_configured_workspace(cx, Some(good), |workspace, vcx, _| {
        let path = settings_path(&workspace, vcx);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        workspace.update(vcx, |ws, cx| ws.toggle_panel_orientation(cx));
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| !ws.told.is_empty())
        });
        let said = workspace.read_with(vcx, |ws, _| ws.told.concat());
        let expected = "saved in settings.toml: the file is read-only";
        assert!(said.ends_with(expected), "{said}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), good);
    });
}

/// A session that can't be used is kept beside the new one.
#[test]
fn an_unusable_session_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.json");
    for text in [&b"{\"schema_version\": 9"[..], b"\xff\xfe", b""] {
        std::fs::write(&path, text).unwrap();
        let (session, notice) = load_session_with_notice(&path);
        assert!(session.is_none());
        let kept = dir.path().join("session.json.kept");
        let notice = notice.unwrap();
        assert!(notice.contains("A copy is kept as session.json.kept in "));
        assert_eq!(std::fs::read(&kept).unwrap(), text);
    }
    let newer = "{\"schema_version\": 9, \"windows\": []}";
    std::fs::write(&path, newer).unwrap();
    let notice = load_session_with_notice(&path).1.unwrap();
    assert!(notice.contains("(a newer Duet wrote the file)"), "{notice}");
    // Where no copy can be made that is said.
    std::fs::remove_file(dir.path().join("session.json.kept")).unwrap();
    std::fs::create_dir(dir.path().join("session.json.kept")).unwrap();
    std::fs::write(&path, "{ nonsense").unwrap();
    let notice = load_session_with_notice(&path).1.unwrap();
    assert!(
        notice.contains("(there is a mistake in line 1, column 3). No copy could be made"),
        "{notice}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ nonsense");
}

/// A session that can't be saved is said to be so, once.
#[gpui::test]
fn a_session_that_cannot_be_saved_is_said_once(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let path = workspace.read_with(vcx, |ws, _| ws.session_path.clone().unwrap());
        let writer = workspace.read_with(vcx, |ws, _| ws.state_writer.clone().unwrap());
        assert!(writer.flush_timeout(Duration::from_secs(10)));
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir_all(&path).unwrap();
        workspace.update(vcx, |ws, _| ws.told.clear());
        for _ in 0..3 {
            workspace.update(vcx, |ws, cx| ws.persist_session(cx));
            assert!(writer.flush_timeout(Duration::from_secs(10)));
        }
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| !ws.told.is_empty())
        });
        vcx.run_until_parked();
        let told = workspace.read_with(vcx, |ws, _| ws.told.clone());
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(
            told[0].starts_with("Your tabs and folders can\u{2019}t be saved for the next start"),
            "{told:?}"
        );
        workspace.update(vcx, |_, cx| cx.notify());
        assert_eq!(notices(vcx), 1);
        // It goes once the file can be written.
        std::fs::remove_dir(&path).unwrap();
        workspace.update(vcx, |ws, cx| ws.persist_session(cx));
        wait_until(vcx, |vcx| {
            workspace.update(vcx, |_, cx| cx.notify());
            notices(vcx) == 0
        });
    });
}

/// A save that was interrupted left a file: the next start names it.
#[gpui::test]
fn a_file_left_by_a_save_is_named_at_the_start(cx: &mut TestAppContext) {
    with_configured_workspace(cx, Some("schema_version = 1\n"), |workspace, vcx, _| {
        let path = settings_path(&workspace, vcx);
        assert_eq!(told(&workspace, vcx), Vec::<String>::new());
        std::fs::write(path.with_file_name("settings.toml.kept-7"), "x").unwrap();
        // As the next start does.
        vcx.update(|_, cx| cx.global::<Persistence>().look_for_kept_files());
        let said = wait_to_be_told(&workspace, vcx);
        assert!(
            said.starts_with("Duet left another version of settings.toml"),
            "{said}"
        );
        assert!(said.ends_with("/settings.toml.kept-7."), "{said}");
        workspace.update(vcx, |_, cx| cx.notify());
        assert_eq!(notices(vcx), 1);
    });
}
