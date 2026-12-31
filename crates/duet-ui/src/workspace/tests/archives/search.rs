// SPDX-License-Identifier: MIT
//! Find Files in archives (T-6.1.11): the switch, results in archives and
//! what acts on them, and the archives that were left out.

use super::super::fast_keys::give_it_time;
use super::*;
use crate::search_dialog::SearchFeedToPanel;
use duet_search::walk::HitLimits;

const AES: &[u8] = include_bytes!("../../../../../duet-archive/tests/fixtures/zip/aes.zip");

/// Opens the dialog over the left panel at `dir`.
fn dialog_at(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    dir: &Path,
) -> (Entity<FileTable>, Entity<SearchDialogState>) {
    let table = left_at(workspace, vcx, dir);
    (table, open_search_dialog_state(workspace, vcx))
}

/// Searches for `name` files with `content`, in archives too, and waits for
/// the end, whatever it finds.
#[track_caller]
fn search(
    vcx: &mut VisualTestContext,
    dialog: &Entity<SearchDialogState>,
    name: &str,
    content: &str,
) {
    dialog.update_in(vcx, |dialog, window, cx| {
        dialog.options_mut().in_archives = true;
        dialog.set_field(0, name, window, cx);
        dialog.set_field(2, content, window, cx);
        dialog.focus_name_field(window, cx);
    });
    press_enter(vcx);
    wait_until(vcx, |vcx| status(vcx, dialog).starts_with("Done"));
}

fn status(vcx: &mut VisualTestContext, dialog: &Entity<SearchDialogState>) -> String {
    dialog.read_with(vcx, |d, _| d.status_text())
}

fn said(vcx: &mut VisualTestContext, dialog: &Entity<SearchDialogState>) -> String {
    dialog.read_with(vcx, |d, _| d.form_error().unwrap_or_default().to_string())
}

/// The results as shown, sorted, below `dir`.
fn found(
    vcx: &mut VisualTestContext,
    dialog: &Entity<SearchDialogState>,
    dir: &Path,
) -> Vec<String> {
    let mut found: Vec<String> = dialog.read_with(vcx, |d, _| {
        let hits = d.results().iter();
        hits.map(|hit| duet_search::relative_name(dir, &hit.shown()))
            .collect()
    });
    found.sort();
    found
}

/// Whether the list of results has the keyboard.
fn list_has_focus(vcx: &mut VisualTestContext, dialog: &Entity<SearchDialogState>) -> bool {
    let list = dialog.read_with(vcx, |d, cx| d.focus_handle(cx));
    vcx.update(|window, _| list.is_focused(window))
}

/// Presses `key` on the result shown as `name`.
#[track_caller]
fn press_on_result(
    vcx: &mut VisualTestContext,
    dialog: &Entity<SearchDialogState>,
    name: &str,
    key: &str,
) {
    wait_until(vcx, |vcx| list_has_focus(vcx, dialog));
    let row = dialog.read_with(vcx, |d, _| {
        d.results()
            .iter()
            .position(|hit| hit.shown().ends_with(name))
    });
    vcx.simulate_keystrokes("home");
    for _ in 0..row.expect("a result of that name") {
        vcx.simulate_keystrokes("down");
    }
    vcx.simulate_keystrokes(key);
}

fn dialog_is_open(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
    workspace.read_with(vcx, |ws, _| ws.search_dialog.is_some())
}

/// `disk.txt`, and `a.zip` with `docs/one.txt` and an archive in it.
fn tree_with_archives() -> (tempfile::TempDir, PathBuf) {
    let inner = zip(&[("deep/two.txt", b"needle two"), ("deep/x", b"x")]);
    folder(&[
        (
            "a.zip",
            zip(&[
                ("docs/a-first.md", b"-"),
                ("docs/one.txt", b"needle one"),
                ("docs/inner.zip", &inner),
            ]),
        ),
        ("disk.txt", b"needle".to_vec()),
    ])
}

#[gpui::test]
fn alt_a_searches_archives_too_and_says_what_that_costs(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        // Off unless asked for.
        run_search(vcx, &dialog, "*.txt", "");
        assert_eq!(found(vcx, &dialog, &dir), ["disk.txt"]);
        assert!(!status(vcx, &dialog).contains("archive"));
        assert!(vcx.debug_bounds("search-archive-cost").is_none());

        vcx.simulate_keystrokes("alt-a");
        let _ = vcx.update(|window, cx| window.draw(cx));
        assert!(vcx.debug_bounds("search-archive-cost").is_some());
        search(vcx, &dialog, "*.txt", "needle");
        let all = ["a.zip/docs/inner.zip/deep/two.txt", "a.zip/docs/one.txt"];
        assert_eq!(found(vcx, &dialog, &dir), [all[0], all[1], "disk.txt"]);
        let status = status(vcx, &dialog);
        assert!(status.contains("3 found (2 in archives)"), "{status}");
        assert!(status.contains(", 2 archives"), "{status}");
        // Told apart in words.
        let _ = vcx.update(|window, cx| window.draw(cx));
        assert!(vcx.debug_bounds("search-in-archive").is_some());

        // Remembered like the other switches, and off again with its key.
        press_escape(vcx);
        wait_until(vcx, |vcx| !dialog_is_open(&workspace, vcx));
        let dialog = open_search_dialog_state(&workspace, vcx);
        let on = |vcx: &mut VisualTestContext, dialog: &Entity<SearchDialogState>| {
            dialog.read_with(vcx, |d, cx| d.memory(cx).options.in_archives)
        };
        assert!(on(vcx, &dialog));
        vcx.simulate_keystrokes("alt-a");
        assert!(!on(vcx, &dialog));
    });
}

/// What the settings allow a panel holds for a search.
#[gpui::test]
fn a_search_keeps_to_the_nesting_the_settings_allow(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let runtime = workspace.read_with(vcx, |ws, _| ws.tokio_handle.clone());
        vcx.update(|_, cx| {
            let config = duet_vfs::MountTableConfig {
                max_nesting: 1,
                spill_root: None,
                ..duet_vfs::MountTableConfig::default()
            };
            let limits = duet_archive::ArchiveLimits::DEFAULT;
            cx.set_global(Archives::new(config, limits, runtime));
        });
        let (_dir, dir) = tree_with_archives();
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "*.txt", "");
        assert_eq!(
            found(vcx, &dialog, &dir),
            ["a.zip/docs/one.txt", "disk.txt"]
        );
        let line = dialog.read_with(vcx, |d, _| d.skipped_line());
        assert!(line.is_some_and(|line| line.starts_with("1 archive ")));
    });
}

#[gpui::test]
fn enter_on_a_result_in_an_archive_goes_to_it(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        for (name, folder) in [
            ("one.txt", "a.zip/docs"),
            ("two.txt", "a.zip/docs/inner.zip/deep"),
            // Held by now, and a folder on disk.
            ("inner.zip", "a.zip/docs"),
            ("disk.txt", ""),
        ] {
            let (table, dialog) = dialog_at(&workspace, vcx, &dir);
            search(vcx, &dialog, &format!("{name};nothing"), "");
            press_on_result(vcx, &dialog, name, "enter");
            assert!(!dialog_is_open(&workspace, vcx));
            wait_at(
                vcx,
                &table,
                &dir.join(folder).components().collect::<PathBuf>(),
            );
            assert_eq!(cursor(vcx, &table).as_deref(), Some(name));
            assert_eq!(last_notice(vcx, &table), "");
            let focus = table.read_with(vcx, |t, cx| t.focus_handle(cx));
            vcx.update(|window, _| assert!(focus.is_focused(window)));
        }
    });
}

/// The panel already shows the archive: its other folder is listed through
/// what is open.
#[gpui::test]
fn enter_on_a_result_in_the_archive_the_panel_was_left_in(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("d/f", b"f"), ("e/g", b"g")]))]);
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "g", "");
        // Under the dialog, the panel goes into the archive.
        table.update_in(vcx, |t, window, cx| {
            t.go_to_typed_path(dir.join("a.zip/d"), Box::new(|_, _, _| {}), window, cx);
        });
        wait_at(vcx, &table, &dir.join("a.zip/d"));
        press_on_result(vcx, &dialog, "g", "enter");
        wait_at(vcx, &table, &dir.join("a.zip/e"));
        assert_eq!(cursor(vcx, &table).as_deref(), Some("g"));
    });
}

/// Until the archive is open the panel shows the rows of the old folder: no
/// key is meant for them. Esc gives the opening up once the footer names it.
#[gpui::test]
fn going_to_a_result_waits_for_the_archive_and_esc_gives_up(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "one.txt", "");
        let held =
            file_table::listing_gate::hold(&file_table::listing_gate::opening(&dir.join("a.zip")));
        press_on_result(vcx, &dialog, "one.txt", "enter");
        assert!(!dialog_is_open(&workspace, vcx));
        assert!(table.read_with(vcx, |t, _| t.is_opening()));
        assert_eq!(what_file_keys_do(&workspace, vcx), Vec::<String>::new());
        // The keys were told why; the opening says nothing.
        let told = last_notice(vcx, &table);
        assert!(told.starts_with("Still going to the folder"), "{told}");
        assert!(dir.join("disk.txt").exists() && dir.join("a.zip").exists());

        vcx.executor().advance_clock(Duration::from_millis(400));
        vcx.run_until_parked();
        let footer = table.read_with(vcx, |t, _| t.archive_status_text());
        assert!(footer.is_some_and(|text| text.contains("a.zip") && text.contains("Esc")));
        focus_left_panel(&workspace, vcx);
        vcx.simulate_keystrokes("escape");
        assert!(!table.read_with(vcx, |t, _| t.is_opening()));
        drop(held);
        give_it_time(vcx, Duration::from_millis(100));
        assert_eq!(where_is(vcx, &table), dir.to_string_lossy());
        assert_eq!(last_notice(vcx, &table), told);
        wait_all_closed(&workspace, vcx);
    });
}

/// The archive changed since the search: the panel goes as far as there is
/// a way, the cursor is on nothing the user did not look for, and it is said.
#[gpui::test]
fn what_is_gone_since_the_search_is_said(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let other_inner = zip(&[("two.txt", b"another file of that name")]);
        let cases: [(&str, Option<Vec<u8>>, &str, &str); 6] = [
            // The file.
            (
                "one.txt",
                Some(zip(&[("docs/a-first.md", b"-")])),
                "a.zip/docs",
                "\u{201c}one.txt\u{201d} is no longer in \u{201c}docs\u{201d}.",
            ),
            // Its folder; a file of its name is elsewhere.
            (
                "one.txt",
                Some(zip(&[("one.txt", b"another")])),
                "a.zip",
                "Folder \u{201c}docs\u{201d} is no longer in the archive; showing \
                 \u{201c}a.zip\u{201d}.",
            ),
            // The folder in the inner archive.
            (
                "two.txt",
                Some(zip(&[("docs/inner.zip", &other_inner)])),
                "a.zip/docs/inner.zip",
                "Folder \u{201c}deep\u{201d} is no longer in the archive; showing \
                 \u{201c}inner.zip\u{201d}.",
            ),
            // The inner archive.
            (
                "two.txt",
                Some(zip(&[("docs/one.txt", b"-")])),
                "a.zip/docs",
                "\u{201c}inner.zip\u{201d} no longer exists.",
            ),
            // The archive.
            (
                "one.txt",
                None,
                "",
                "\u{201c}a.zip\u{201d} no longer exists.",
            ),
            (
                "two.txt",
                None,
                "",
                "\u{201c}a.zip\u{201d} no longer exists.",
            ),
        ];
        // From a locked tab, a new one goes there.
        for ((name, changed, to, notice), locked) in cases
            .into_iter()
            .flat_map(|c| [(c.clone(), false), (c, true)])
        {
            let (_dir, dir) = tree_with_archives();
            let (first, dialog) = dialog_at(&workspace, vcx, &dir);
            if locked {
                let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
                panel.update(vcx, |panel, cx| panel.toggle_lock(cx));
            }
            search(vcx, &dialog, name, "");
            match &changed {
                Some(bytes) => std::fs::write(dir.join("a.zip"), bytes).unwrap(),
                None => std::fs::remove_file(dir.join("a.zip")).unwrap(),
            }
            press_on_result(vcx, &dialog, name, "enter");
            let table = active_table_on(&workspace, vcx, PanelSide::Left);
            assert_eq!(table != first, locked);
            wait_until_no_draw(vcx, |vcx| !last_notice(vcx, &table).is_empty());
            let to: PathBuf = dir.join(to).components().collect();
            wait_at(vcx, &table, &to);
            assert_eq!(last_notice(vcx, &table), notice, "locked: {locked}");
            assert_eq!(cursor(vcx, &table), None, "{notice}");
        }
    });
}

/// Back to a folder that is gone from an archive that still opens: said, and
/// the cursor is not on what has the name of the entry it was on there.
#[gpui::test]
fn alt_left_to_a_folder_gone_from_an_archive_is_said(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("d/x", b"x"), ("top", b"t")]))]);
        std::fs::create_dir(dir.join("other")).unwrap();
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &dir.join("a.zip"));
        press_on(vcx, &table, "d", "enter");
        wait_at(vcx, &table, &dir.join("a.zip/d"));
        table.update(vcx, |t, cx| t.select_file_by_name("x", cx));
        navigate_panel_to(vcx, &table, dir.join("other"));
        wait_at(vcx, &table, &dir.join("other"));
        wait_all_closed(&workspace, vcx);

        std::fs::write(dir.join("a.zip"), zip(&[("x", b"another"), ("top", b"t")])).unwrap();
        focus_left_panel(&workspace, vcx);
        vcx.simulate_keystrokes("alt-left");
        wait_at(vcx, &table, &dir.join("a.zip"));
        let notice = "Folder \u{201c}d\u{201d} is no longer in the archive; showing \
                      \u{201c}a.zip\u{201d}.";
        assert_eq!(last_notice(vcx, &table), notice);
        assert_eq!(cursor(vcx, &table), None);
    });
}

/// An archive that is there but can't be opened any more: the cursor is on
/// it, on disk or in the archive around it, also in the new tab that a
/// locked one opens.
#[gpui::test]
fn the_cursor_goes_to_the_archive_that_cannot_be_opened(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let mut damaged = zip(&[("deep/two.txt", b"-")]);
        damaged.truncate(20);
        let around = zip(&[("docs/a-first.md", b"-"), ("docs/inner.zip", &damaged)]);
        for (name, changed, to, on) in [
            ("one.txt", &damaged, "", "a.zip"),
            ("two.txt", &damaged, "", "a.zip"),
            ("two.txt", &around, "a.zip/docs", "inner.zip"),
        ] {
            for locked in [false, true] {
                let (_dir, dir) = tree_with_archives();
                let (first, dialog) = dialog_at(&workspace, vcx, &dir);
                let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
                if locked {
                    panel.update(vcx, |panel, cx| panel.toggle_lock(cx));
                }
                search(vcx, &dialog, name, "");
                std::fs::write(dir.join("a.zip"), changed).unwrap();
                press_on_result(vcx, &dialog, name, "enter");
                let table = active_table_on(&workspace, vcx, PanelSide::Left);
                assert_eq!(table != first, locked);
                let to: PathBuf = dir.join(to).components().collect();
                wait_at(vcx, &table, &to);
                assert_eq!(cursor(vcx, &table).as_deref(), Some(on), "{name} {locked}");
                assert_eq!(
                    table.read_with(vcx, |t, cx| t.file_targets(cx).why()),
                    [format!(
                        "The cursor was on an item inside \u{201c}{on}\u{201d}; this is the whole \
                         file."
                    )]
                );
                let notice = last_notice(vcx, &table);
                assert!(notice.contains("can\u{2019}t be opened"), "{notice}");
            }
        }
    });
}

/// The same for a file on disk.
#[gpui::test]
fn a_result_on_disk_that_is_gone_is_said(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "disk.txt", "");
        std::fs::remove_file(dir.join("disk.txt")).unwrap();
        press_on_result(vcx, &dialog, "disk.txt", "enter");
        wait_until_no_draw(vcx, |vcx| !last_notice(vcx, &table).is_empty());
        assert!(last_notice(vcx, &table).starts_with("\u{201c}disk.txt\u{201d} is no longer in"));
        assert_eq!(cursor(vcx, &table), None);
    });
}

/// A locked tab stays; a new one goes to the result.
#[gpui::test]
fn enter_on_a_result_from_a_locked_tab_opens_a_new_one(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let locked = left_at(&workspace, vcx, &dir);
        let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        panel.update(vcx, |panel, cx| panel.toggle_lock(cx));
        let dialog = open_search_dialog_state(&workspace, vcx);
        search(vcx, &dialog, "one.txt", "");
        press_on_result(vcx, &dialog, "one.txt", "enter");
        let table = active_table_on(&workspace, vcx, PanelSide::Left);
        assert!(table != locked);
        wait_at(vcx, &table, &dir.join("a.zip/docs"));
        assert_eq!(cursor(vcx, &table).as_deref(), Some("one.txt"));
        assert_eq!(where_is(vcx, &locked), dir.to_string_lossy());
        let focus = table.read_with(vcx, |t, cx| t.focus_handle(cx));
        vcx.update(|window, _| assert!(focus.is_focused(window)));
    });
}

/// F3 shows a result over the dialog, which is as it was afterwards.
#[gpui::test]
fn f3_views_a_result_and_comes_back_to_the_list(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "*", "");
        for (name, text) in [
            ("one.txt", "needle one"),
            ("two.txt", "needle two"),
            ("disk.txt", "needle"),
        ] {
            press_on_result(vcx, &dialog, name, "f3");
            wait_until(vcx, |vcx| viewed(&workspace, vcx) == [text]);
            assert!(dialog_is_open(&workspace, vcx));
            // A click in the viewer is not one outside the dialog.
            vcx.simulate_click(gpui::point(px(5.), px(300.)), gpui::Modifiers::default());
            assert!(dialog_is_open(&workspace, vcx));
            vcx.dispatch_action(crate::viewer::ViewerClose);
            assert!(workspace.read_with(vcx, |ws, _| ws.viewer.is_none()));
            assert!(list_has_focus(vcx, &dialog));
        }
        assert_eq!(where_is(vcx, &table), dir.to_string_lossy());
        // Nothing keeps the archives open.
        wait_all_closed(&workspace, vcx);

        // A folder in the archive is not viewed.
        press_on_result(vcx, &dialog, "docs", "f3");
        assert!(said(vcx, &dialog).contains("is a folder"));
        // Nor is what is gone.
        std::fs::write(dir.join("a.zip"), zip(&[("docs/new", b"-")])).unwrap();
        press_on_result(vcx, &dialog, "one.txt", "f3");
        wait_until(vcx, |vcx| !said(vcx, &dialog).is_empty());
        let gone = "\u{201c}one.txt\u{201d} is no longer in \u{201c}a.zip\u{201d}.";
        assert_eq!(said(vcx, &dialog), gone);
        std::fs::remove_file(dir.join("a.zip")).unwrap();
        press_on_result(vcx, &dialog, "one.txt", "f3");
        wait_until(vcx, |vcx| !said(vcx, &dialog).is_empty());
        assert_eq!(
            said(vcx, &dialog),
            "\u{201c}a.zip\u{201d} no longer exists."
        );
        assert!(workspace.read_with(vcx, |ws, _| ws.viewer.is_none()));
    });
}

/// Esc gives up what F3 is opening, and nothing else.
#[gpui::test]
fn esc_gives_up_opening_an_archive_for_the_viewer(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "one.txt", "");
        let held =
            file_table::listing_gate::hold(&file_table::listing_gate::opening(&dir.join("a.zip")));
        press_on_result(vcx, &dialog, "one.txt", "f3");
        let opening = "Opening \u{201c}a.zip\u{201d}\u{2026} (Esc cancels)";
        assert_eq!(status(vcx, &dialog), opening);
        vcx.simulate_keystrokes("escape");
        assert!(status(vcx, &dialog).starts_with("Done"));
        assert!(dialog_is_open(&workspace, vcx));
        drop(held);
        give_it_time(vcx, Duration::from_millis(100));
        assert!(workspace.read_with(vcx, |ws, _| ws.viewer.is_none()));
        wait_all_closed(&workspace, vcx);
        vcx.simulate_keystrokes("escape");
        assert!(!dialog_is_open(&workspace, vcx));
    });
}

/// A copy's question comes up while F3 opens an archive, or Alt+L makes a
/// long list: it keeps the keyboard, and the dialog says what did not happen.
#[gpui::test]
fn a_question_that_comes_up_meanwhile_keeps_the_keyboard(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "one.txt", "");
        let question = |vcx: &mut VisualTestContext| {
            let at = |name| crate::file_table::local_vpath(&dir.join(name)).unwrap();
            let prompt = sample_conflict_prompt(at("disk.txt"), at("other"), 1, 2);
            let (question, answer) = open_conflict_dialog_directly(&workspace, vcx, prompt);
            let focus = question.read_with(vcx, |q, cx| q.focus_handle(cx));
            (focus, answer)
        };
        let opening = file_table::listing_gate::opening(&dir.join("a.zip"));
        let held = file_table::listing_gate::hold(&opening);
        press_on_result(vcx, &dialog, "one.txt", "f3");
        let (focus, _answer) = question(vcx);
        drop(held);
        wait_until(vcx, |vcx| !said(vcx, &dialog).is_empty());
        assert!(said(vcx, &dialog).contains("was not shown, because another dialog"));
        assert!(workspace.read_with(vcx, |ws, _| ws.viewer.is_none()));
        vcx.update(|window, _| assert!(focus.is_focused(window)));
        wait_all_closed(&workspace, vcx);

        // Once it is answered, F3 does it.
        workspace.update_in(vcx, |ws, window, cx| ws.close_conflict_dialog(window, cx));
        dialog.update_in(vcx, |d, window, cx| window.focus(&d.focus_handle(cx)));
        // (Not what is typed on right after it.)
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("f3");
        wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["needle one"]);
        vcx.dispatch_action(crate::viewer::ViewerClose);

        dialog.update(vcx, |d, _| d.set_results(&dir, many_results(&dir, 3_000)));
        let held = file_table::listing_gate::hold(&dir);
        vcx.dispatch_action(SearchFeedToPanel);
        let (focus, _answer) = question(vcx);
        drop(held);
        wait_until(vcx, |vcx| said(vcx, &dialog).contains("Alt+L tries again"));
        assert!(table.read_with(vcx, |t, _| t.fed_listing().is_none()));
        vcx.update(|window, _| assert!(focus.is_focused(window)));
    });
}

/// `count` files below `root` that are not there.
fn many_results(root: &Path, count: usize) -> Vec<duet_search::SearchHit> {
    let hit = |n: usize| duet_search::SearchHit {
        place: duet_search::walk::Place::Disk(root.join(format!("folder {}/file {n}.txt", n % 97))),
        metadata: duet_types::Metadata::minimal(EntryKind::File),
    };
    (0..count).map(hit).collect()
}

/// A long list for a panel is made off the UI thread: the dialog says so,
/// Esc gives it up and keeps the results, and it arrives sorted.
#[gpui::test]
fn a_long_list_is_made_off_the_ui_thread(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        dialog.update_in(vcx, |d, window, cx| {
            d.set_results(&dir, many_results(&dir, 3_000));
            window.focus(&d.focus_handle(cx));
        });
        let held = file_table::listing_gate::hold(&dir);
        vcx.simulate_keystrokes("alt-l");
        assert!(status(vcx, &dialog).starts_with("Making the list"));
        vcx.simulate_keystrokes("escape");
        drop(held);
        give_it_time(vcx, Duration::from_millis(200));
        assert!(dialog_is_open(&workspace, vcx));
        assert_eq!(dialog.read_with(vcx, |d, _| d.results().len()), 3_000);
        assert!(table.read_with(vcx, |t, _| t.fed_listing().is_none()));

        vcx.simulate_keystrokes("alt-l");
        wait_until(vcx, |vcx| !dialog_is_open(&workspace, vcx));
        let listed = names(vcx, &table);
        assert_eq!(listed.len(), 3_000);
        assert_eq!(listed[0], "folder 0/file 0.txt");
        assert_eq!(listed[1], "folder 0/file 97.txt");
    });
}

/// F3 while a long list is being made gives the list up, as Enter does, and
/// the viewer is no "other dialog" to it.
#[gpui::test]
fn f3_gives_up_a_list_being_made(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        let mut results = many_results(&dir, 3_000);
        results[0].place = duet_search::walk::Place::Disk(dir.join("disk.txt"));
        dialog.update_in(vcx, |d, window, cx| {
            d.set_results(&dir, results);
            window.focus(&d.focus_handle(cx));
        });
        let held = file_table::listing_gate::hold(&dir);
        vcx.simulate_keystrokes("alt-l");
        assert!(status(vcx, &dialog).starts_with("Making the list"));
        vcx.simulate_keystrokes("f3");
        assert!(workspace.read_with(vcx, |ws, _| ws.viewer.is_some()));
        assert!(!status(vcx, &dialog).starts_with("Making the list"));
        drop(held);
        give_it_time(vcx, Duration::from_millis(200));
        assert_eq!(said(vcx, &dialog), "");
        assert!(workspace.read_with(vcx, |ws, _| ws.viewer.is_some()));
        assert!(table.read_with(vcx, |t, _| t.fed_listing().is_none()));
        vcx.dispatch_action(crate::viewer::ViewerClose);
        assert!(dialog_is_open(&workspace, vcx));
        assert_eq!(dialog.read_with(vcx, |d, _| d.results().len()), 3_000);
    });
}

/// How long the UI thread is held with a million results. By hand, in
/// release: `cargo test --release -p duet-ui --lib million_results -- --ignored --nocapture`.
#[gpui::test]
#[ignore = "a measurement"]
fn the_ui_thread_with_a_million_results(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        let million = || many_results(&dir, 1_000_000);
        let timed = |what: &str, f: &mut dyn FnMut()| {
            let started = std::time::Instant::now();
            f();
            println!("{what}: {:?}", started.elapsed());
        };
        let mut results = Some(million());
        timed("to free the results where they are", &mut || {
            drop(results.take())
        });

        dialog.update(vcx, |d, _| d.set_results(&dir, million()));
        dialog.update_in(vcx, |d, window, cx| {
            timed("to start another search", &mut || d.start(window, cx));
        });
        wait_until(vcx, |vcx| status(vcx, &dialog).starts_with("Done"));

        dialog.update(vcx, |d, _| d.set_results(&dir, million()));
        dialog.update_in(vcx, |d, window, cx| {
            timed("Alt+L", &mut || d.feed_to_panel(window, cx));
        });
        // The longest turn of the UI thread until the panel has the list.
        let mut longest = Duration::ZERO;
        while dialog_is_open(&workspace, vcx) {
            std::thread::sleep(Duration::from_millis(1));
            let started = std::time::Instant::now();
            vcx.run_until_parked();
            longest = longest.max(started.elapsed());
        }
        println!("the panel takes the list over in {longest:?}");
        assert_eq!(names(vcx, &table).len(), 1_000_000);

        let results = million();
        let entries = results.iter().map(|hit| {
            let name = duet_search::relative_name(&dir, hit.on_disk().unwrap());
            (name, &hit.metadata)
        });
        let mut entries = Some(entries);
        let mut model = None;
        timed("to make the list", &mut || {
            model = Some(file_table::fed_model(
                entries.take().unwrap(),
                Default::default(),
            ));
        });

        let dialog = open_search_dialog_state(&workspace, vcx);
        dialog.update(vcx, |d, _| d.set_results(&dir, million()));
        drop(dialog);
        timed("to close the dialog", &mut || {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.close_search_dialog(Default::default(), window, cx)
            });
        });
        assert!(!dialog_is_open(&workspace, vcx));
    });
}

/// Archives that were not searched are counted, and listed with the reason.
#[gpui::test]
fn alt_s_lists_the_archives_that_were_left_out(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let mut damaged = zip(&[("x.txt", b"needle")]);
        damaged.truncate(20);
        let (_dir, dir) = folder(&[
            ("bad.zip", damaged),
            ("disk.txt", b"needle".to_vec()),
            ("locked.zip", AES.to_vec()),
        ]);
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        vcx.simulate_keystrokes("alt-s");
        let turn_on =
            "Archives were not searched. Turn on Search archives (Alt+A) and search again.";
        assert_eq!(said(vcx, &dialog), turn_on);
        run_search(vcx, &dialog, "*", "");
        vcx.simulate_keystrokes("alt-s");
        assert_eq!(said(vcx, &dialog), turn_on);
        vcx.simulate_keystrokes("alt-a alt-s");
        assert!(said(vcx, &dialog).starts_with("Archives were not searched yet."));
        search(vcx, &dialog, "*;| *.zip", "");
        vcx.simulate_keystrokes("alt-s");
        let none = "No archive was skipped or searched only in part.";
        assert_eq!(said(vcx, &dialog), none);

        search(vcx, &dialog, "*;| locked.zip", "needle");
        let line = |vcx: &mut VisualTestContext| {
            dialog.read_with(vcx, |d, _| d.skipped_line().unwrap_or_default())
        };
        assert_eq!(line(vcx), "1 archive not searched (Alt+S shows it)");
        // Of the locked one the names were searched.
        search(vcx, &dialog, "*", "needle");
        assert_eq!(found(vcx, &dialog, &dir), ["disk.txt"]);
        assert_eq!(said(vcx, &dialog), "");
        let counted = "2 archives not fully searched (Alt+S lists them)";
        assert_eq!(line(vcx), counted);
        // One line for all of them, and no notice.
        assert!(workspace.read_with(vcx, |ws, _| ws.told.is_empty()));

        vcx.simulate_keystrokes("alt-s");
        assert!(list_has_focus(vcx, &dialog));
        assert!(line(vcx).contains("Alt+S: results"));
        let mut reasons = Vec::new();
        for _ in 0..2 {
            reasons.push(dialog.read_with(vcx, |d, _| d.cursor_reason().unwrap()));
            vcx.simulate_keystrokes("down");
        }
        reasons.sort();
        assert!(reasons[0].starts_with("Not searched: "), "{reasons:?}");
        assert!(reasons[1].contains("password-protected"), "{reasons:?}");
        // Esc goes back to the results, not away.
        vcx.simulate_keystrokes("escape");
        assert_eq!(line(vcx), counted);
        assert!(dialog_is_open(&workspace, vcx));

        // Enter goes to the archive.
        vcx.simulate_keystrokes("alt-s end enter");
        assert!(!dialog_is_open(&workspace, vcx));
        wait_at(vcx, &table, &dir);
        assert!(cursor(vcx, &table).is_some_and(|name| name.ends_with(".zip")));
    });
}

/// Feeding a panel leaves out what is in archives, and says so.
#[gpui::test]
fn feeding_a_panel_says_what_it_leaves_out(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "one.txt;two.txt", "");
        vcx.dispatch_action(SearchFeedToPanel);
        assert!(dialog_is_open(&workspace, vcx));
        assert!(said(vcx, &dialog).starts_with("All the results are in archives"));

        search(vcx, &dialog, "*.txt", "");
        vcx.dispatch_action(SearchFeedToPanel);
        wait_until(vcx, |vcx| !dialog_is_open(&workspace, vcx));
        assert_eq!(table_names(vcx, &table), ["disk.txt"]);
        let label = table.read_with(vcx, |t, _| t.fed_listing().map(|f| f.label.clone()));
        assert_eq!(label.as_deref(), Some("without 2 in archives: *.txt"));
        let told = workspace.read_with(vcx, |ws, _| ws.told.clone());
        assert_eq!(told.len(), 1);
        assert!(told[0].starts_with("2 results are in archives and were left out"));
    });
}

/// A search that ended because it found too much says so.
#[gpui::test]
fn a_cut_list_says_that_there_may_be_more(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        dialog.update(vcx, |d, _| {
            d.limits = Some(HitLimits {
                count: 2,
                ..HitLimits::DEFAULT
            })
        });
        search(vcx, &dialog, "*", "");
        let status = status(vcx, &dialog);
        assert!(status.starts_with("Done: the first 2 found"), "{status}");
    });
}

/// Another search, or closing the dialog, does not wait for the one that
/// runs, and nothing of that one comes into the next one's list.
#[gpui::test]
fn a_new_search_replaces_the_one_that_runs(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        for name in ["*", "*", "one.txt"] {
            dialog.update_in(vcx, |d, window, cx| {
                d.options_mut().in_archives = true;
                d.set_field(0, name, window, cx);
                d.focus_name_field(window, cx);
                d.start(window, cx);
                assert!(d.is_running());
            });
        }
        wait_until(vcx, |vcx| status(vcx, &dialog).starts_with("Done"));
        assert_eq!(found(vcx, &dialog, &dir), ["a.zip/docs/one.txt"]);

        dialog.update_in(vcx, |d, window, cx| {
            d.set_field(0, "*", window, cx);
            d.start(window, cx);
        });
        // The first Esc stops the search, the second closes.
        press_escape(vcx);
        assert!(dialog_is_open(&workspace, vcx));
        press_escape(vcx);
        assert!(!dialog_is_open(&workspace, vcx));
        give_it_time(vcx, Duration::from_millis(100));
        assert_eq!(where_is(vcx, &table), dir.to_string_lossy());
    });
}

/// A search whose thread hangs, on a drive that does not answer, holds up
/// neither the next one nor closing the dialog, and what it finds once the
/// drive is back comes into no list.
#[gpui::test]
fn a_search_that_hangs_holds_nothing_up(cx: &mut TestAppContext) {
    use crate::archives::search_gate;
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        // A name no other test has: they may share the process.
        std::fs::copy(dir.join("a.zip"), dir.join("hangs.zip")).unwrap();
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        let start = |vcx: &mut VisualTestContext, dialog: &Entity<SearchDialogState>, name| {
            dialog.update_in(vcx, |d, window, cx| {
                d.options_mut().in_archives = true;
                d.set_field(0, name, window, cx);
                d.focus_name_field(window, cx);
            });
            press_enter(vcx);
        };
        let held = search_gate::hold("hangs.zip");
        start(vcx, &dialog, "*");
        wait_until(vcx, |_| search_gate::waiting() == 1);
        // Without archives the next one passes the place it hangs at.
        dialog.update(vcx, |d, _| d.options_mut().in_archives = false);
        run_search(vcx, &dialog, "disk.txt", "");
        assert_eq!(search_gate::waiting(), 1, "the first hangs still");
        assert_eq!(found(vcx, &dialog, &dir), ["disk.txt"]);
        let done = status(vcx, &dialog);
        // The drive is back while the dialog is open.
        drop(held);
        wait_until(vcx, |_| search_gate::waiting() == 0);
        give_it_time(vcx, Duration::from_millis(100));
        assert_eq!(found(vcx, &dialog, &dir), ["disk.txt"]);
        assert_eq!(status(vcx, &dialog), done);

        let held = search_gate::hold("hangs.zip");
        start(vcx, &dialog, "*");
        wait_until(vcx, |_| search_gate::waiting() == 1);
        dialog.update_in(vcx, |d, window, cx| d.focus_name_field(window, cx));
        press_escape(vcx);
        press_escape(vcx);
        assert!(!dialog_is_open(&workspace, vcx));
        assert_eq!(search_gate::waiting(), 1, "closed while it hangs");

        let dialog = open_search_dialog_state(&workspace, vcx);
        dialog.update(vcx, |d, _| d.options_mut().in_archives = false);
        run_search(vcx, &dialog, "disk.txt", "");
        drop(held);
        wait_until(vcx, |_| search_gate::waiting() == 0);
        give_it_time(vcx, Duration::from_millis(100));
        assert_eq!(found(vcx, &dialog, &dir), ["disk.txt"]);
    });
}

/// Results whose shown paths spell real files: no key does anything to
/// those, neither in the dialog nor after Enter.
#[gpui::test]
fn no_key_on_a_result_in_an_archive_reaches_a_real_file(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let decoy = Decoy::new();
        let (table, dialog) = dialog_at(&workspace, vcx, &decoy.root);
        search(vcx, &dialog, "a.txt", "from the archive");
        assert_eq!(dialog.read_with(vcx, |d, _| d.results().len()), 1);
        press_on_result(vcx, &dialog, "a.txt", "f3");
        wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["from the archive"]);
        vcx.dispatch_action(crate::viewer::ViewerClose);
        for key in [
            "f8",
            "shift-f8",
            "delete",
            "f5",
            "f6",
            "shift-f6",
            "ctrl-x",
            "ctrl-c",
            "f4",
            "ctrl-a",
            "ctrl-enter",
            "f3",
        ] {
            assert!(list_has_focus(vcx, &dialog), "before {key}");
            vcx.simulate_keystrokes(key);
            vcx.run_until_parked();
            if key == "f3" {
                wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["from the archive"]);
                vcx.dispatch_action(crate::viewer::ViewerClose);
            }
            assert_eq!(decoy.damage(), None, "after {key}");
            assert!(dialog_is_open(&workspace, vcx), "after {key}");
        }
        assert!(
            vcx.update(|_, cx| crate::clipboard::read_files(cx))
                .is_none()
        );
        vcx.simulate_keystrokes("enter");
        let inside = decoy.location();
        wait_until_no_draw(vcx, |vcx| {
            settled(vcx, &table) && table.read_with(vcx, |t, _| *t.location() == inside)
        });
        assert_eq!(cursor(vcx, &table).as_deref(), Some("a.txt"));
        vcx.simulate_keystrokes("f8");
        give_it_time(vcx, Duration::from_millis(100));
        assert_eq!(decoy.damage(), None);
        assert!(crate::launcher::fake::started().is_empty());
    });
}

/// With every line there is, nothing is drawn outside the dialog in a small
/// window, and three results stay in sight.
#[gpui::test]
fn the_dialog_with_all_its_lines_fits_a_small_window(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        std::fs::write(dir.join("bad.zip"), b"PK\x03\x04").unwrap();
        let locked = dir.join("noaccess");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "*", "needle");
        for (width, height) in [(1000., 560.), (640., 560.), (480., 480.)] {
            vcx.simulate_resize(gpui::size(px(width), px(height)));
            for lists_skipped in [false, true] {
                if lists_skipped {
                    vcx.simulate_keystrokes("alt-s");
                }
                vcx.run_until_parked();
                let _ = vcx.update(|window, cx| window.draw(cx));
                let card = vcx.debug_bounds("search-dialog-card").expect("drawn");
                assert!(card.bottom() <= px(height), "{card:?}");
                let list = vcx.debug_bounds("search-results").expect("drawn");
                let hints = vcx.debug_bounds("search-dialog-hints").expect("drawn");
                let line = vcx.debug_bounds("search-skipped-line").expect("drawn");
                let at = format!("{width}x{height} {lists_skipped}");
                assert!(list.size.height >= px(60.), "{at}: {list:?}");
                let rows = (list.size.height - px(2.)) / px(20.);
                assert!((rows - rows.round()).abs() < 0.01, "{at}: whole rows");
                assert!(line.bottom() <= list.top(), "{at}: {line:?} {list:?}");
                assert!(list.bottom() <= hints.top(), "{at}: {list:?} {hints:?}");
                assert!(hints.bottom() <= card.bottom(), "{at}: {hints:?} {card:?}");
                assert!(hints.right() <= card.right(), "{at}: {hints:?} {card:?}");
            }
            vcx.simulate_keystrokes("alt-s");
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    });
}

/// In a window too low for the form, Tab brings each field into sight.
#[gpui::test]
fn tab_brings_every_field_into_sight(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        std::fs::write(dir.join("bad.zip"), b"PK\x03\x04").unwrap();
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "*", "needle");
        vcx.simulate_resize(gpui::size(px(480.), px(480.)));
        dialog.update_in(vcx, |d, window, cx| d.focus_name_field(window, cx));
        let fields = [
            "Search for:",
            "Search in:",
            "Containing:",
            "Size from",
            "to",
            "Modified after",
            "before",
            "Subfolder levels",
        ];
        let in_sight = |vcx: &mut VisualTestContext, field: &'static str| {
            vcx.run_until_parked();
            let _ = vcx.update(|window, cx| window.draw(cx));
            let form = vcx.debug_bounds("search-form").expect("drawn");
            let at = vcx.debug_bounds(field).expect("drawn");
            let whole = at.top() >= form.top() - px(1.) && at.bottom() <= form.bottom() + px(1.);
            (whole, at, form)
        };
        assert!(!in_sight(vcx, fields[7]).0, "the form has to scroll");
        for keys in ["tab", "shift-tab"] {
            let mut order = fields.to_vec();
            if keys == "shift-tab" {
                // On from the result list.
                order.reverse();
            } else {
                order.remove(0);
            }
            for field in order {
                vcx.simulate_keystrokes(keys);
                let (whole, at, form) = in_sight(vcx, field);
                assert!(whole, "{keys} to {field}: {at:?} in {form:?}");
            }
            if keys == "tab" {
                vcx.simulate_keystrokes("tab");
            }
        }
    });
}

/// In the smallest window the form makes room for what was found, and is
/// there again for the next search.
#[gpui::test]
fn the_form_folds_where_there_is_no_room_for_it(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        for ix in 0..30 {
            std::fs::write(dir.path().join(format!("f{ix:02}.txt")), "needle").unwrap();
        }
        let dir = dir.path().canonicalize().unwrap();
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        let draw = |vcx: &mut VisualTestContext| {
            for _ in 0..2 {
                vcx.run_until_parked();
                let _ = vcx.update(|window, cx| window.draw(cx));
            }
            dialog.read_with(vcx, |d, _| d.is_folded())
        };
        let at = |vcx: &mut VisualTestContext, what| vcx.debug_bounds(what).expect("drawn");
        assert!(!draw(vcx));
        let before = at(vcx, "search-results").size.height;
        search(vcx, &dialog, "*.txt", "needle");
        assert!(draw(vcx), "folds as the search ends");
        let list = at(vcx, "search-results");
        assert!(list.size.height >= before + px(100.), "{before:?} {list:?}");
        let (line, card) = (at(vcx, "search-folded"), at(vcx, "search-dialog-card"));
        assert!(line.size.height <= px(24.), "one line: {line:?}");
        assert!(line.top() >= card.top() && line.right() <= card.right());
        assert!(line.bottom() <= list.top(), "{line:?} {list:?}");
        assert!(at(vcx, "search-dialog-hints").bottom() <= card.bottom());

        let field = |vcx: &mut VisualTestContext, field: &'static str| {
            assert!(!draw(vcx), "{field}");
            assert!(!list_has_focus(vcx, &dialog), "{field}");
            let (form, at) = (at(vcx, "search-form"), at(vcx, field));
            assert!(at.top() >= form.top() - px(1.), "{field}: {at:?} {form:?}");
            assert!(at.bottom() <= form.bottom() + px(1.), "{at:?} {form:?}");
        };
        // Moving in the list leaves it folded; Tab and Shift+Tab don't.
        vcx.simulate_keystrokes("down pagedown");
        assert!(draw(vcx));
        for (there, name, back) in [
            ("shift-tab", "Subfolder levels", "tab"),
            ("tab", "Search for:", "shift-tab"),
        ] {
            vcx.simulate_keystrokes(there);
            field(vcx, name);
            vcx.simulate_keystrokes(back);
            assert!(draw(vcx), "{back}");
        }
        // A switch is turned, and the field it is about has the focus: what
        // is typed right after it goes there.
        for (key, ix, name) in [("alt-v", 0, "Search for:"), ("alt-w", 2, "Containing:")] {
            let was = dialog.read_with(vcx, |d, cx| d.memory(cx));
            vcx.simulate_keystrokes(key);
            vcx.simulate_input("x");
            field(vcx, name);
            let now = dialog.read_with(vcx, |d, cx| d.memory(cx));
            let turned = |m: &SearchMemory| (m.options.case_sensitive, m.options.whole_words);
            assert_ne!(turned(&was), turned(&now), "{key}");
            let text = |m: &SearchMemory| match ix {
                0 => m.fields.name.clone(),
                _ => m.fields.content.clone(),
            };
            assert_eq!(text(&now), format!("{}x", text(&was)), "{key}");
            // Another search folds it again.
            vcx.simulate_keystrokes("backspace");
            press_enter(vcx);
            wait_until(vcx, |vcx| status(vcx, &dialog).starts_with("Done"));
            wait_until(vcx, |vcx| list_has_focus(vcx, &dialog));
            assert!(draw(vcx), "{key}");
        }
        // So does a click on the line unfold it, and one on a row leaves the
        // form as it is.
        let line = at(vcx, "search-folded").center();
        vcx.simulate_click(line, gpui::Modifiers::none());
        field(vcx, "Search for:");
        let row = at(vcx, "search-results").origin + gpui::point(px(40.), px(12.));
        vcx.simulate_click(row, gpui::Modifiers::none());
        assert!(!draw(vcx));
        assert!(list_has_focus(vcx, &dialog));
        // Where there is room for all of it, it never folds.
        vcx.simulate_keystrokes("tab shift-tab");
        assert!(draw(vcx));
        vcx.simulate_resize(gpui::size(px(1000.), px(900.)));
        assert!(!draw(vcx));
        vcx.simulate_keystrokes("tab shift-tab");
        assert!(!draw(vcx));
        // Esc closes the dialog from the folded form too.
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        assert!(draw(vcx));
        vcx.simulate_keystrokes("escape");
        wait_until(vcx, |vcx| !dialog_is_open(&workspace, vcx));
    });
}

/// A window made lower folds the form at once: a click after that, with
/// nothing in between, is on the row it looks to be on, and so is the second
/// of a double click.
#[gpui::test]
fn a_lower_window_folds_the_form_before_a_double_click(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        for ix in 0..30 {
            std::fs::write(dir.path().join(format!("f{ix:02}.txt")), "needle").unwrap();
        }
        let dir = dir.path().canonicalize().unwrap();
        vcx.simulate_resize(gpui::size(px(640.), px(900.)));
        let (table, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "*.txt", "");
        wait_until(vcx, |vcx| list_has_focus(vcx, &dialog));
        let folded = |vcx: &mut VisualTestContext| dialog.read_with(vcx, |d, _| d.is_folded());
        assert!(!folded(vcx));
        vcx.simulate_resize(gpui::size(px(640.), px(500.)));
        assert!(folded(vcx));

        let nth = 5;
        let name = dialog.read_with(vcx, |d, _| d.results()[nth].shown().into_owned());
        let name = name.file_name().unwrap().to_str().unwrap().to_string();
        let row = format!("search-path-{name}").leak();
        let at = vcx.debug_bounds(row).expect("drawn").center();
        for click_count in [1, 2] {
            vcx.simulate_event(gpui::MouseDownEvent {
                position: at,
                button: gpui::MouseButton::Left,
                click_count,
                ..Default::default()
            });
            vcx.simulate_event(gpui::MouseUpEvent {
                position: at,
                button: gpui::MouseButton::Left,
                click_count,
                ..Default::default()
            });
        }
        wait_until(vcx, |vcx| !dialog_is_open(&workspace, vcx));
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, cx| t.cursor_entry_name(cx)) == Some(name.clone())
        });
    });
}

/// A window made higher shows the form again. The list goes to the row of the
/// cursor then if that was in sight, and else stays where the user scrolled it.
#[gpui::test]
fn a_higher_window_leaves_a_scrolled_list_alone(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        for ix in 0..60 {
            std::fs::write(dir.path().join(format!("f{ix:02}.txt")), "").unwrap();
        }
        let dir = dir.path().canonicalize().unwrap();
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "*.txt", "");
        wait_until(vcx, |vcx| list_has_focus(vcx, &dialog));
        let resized = |vcx: &mut VisualTestContext, height: f32| {
            vcx.simulate_resize(gpui::size(px(640.), px(height)));
            run_until_idle(vcx);
            let _ = vcx.update(|window, cx| window.draw(cx));
            dialog.read_with(vcx, |d, _| (d.is_folded(), d.cursor_in_sight().0))
        };
        vcx.simulate_keystrokes("end");
        assert_eq!(resized(vcx, 420.), (true, true));
        assert_eq!(resized(vcx, 900.), (false, true));
        assert_eq!(resized(vcx, 420.), (true, true));
        dialog.read_with(vcx, |d, _| d.scroll_to_top());
        assert_eq!(resized(vcx, 421.), (true, false));
        assert_eq!(resized(vcx, 900.), (false, false));
    });
}

/// A window made lower leaves the field with the focus in sight, at once:
/// what is typed next is seen.
#[gpui::test]
fn a_lower_window_keeps_the_focused_field_in_sight(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        vcx.simulate_resize(gpui::size(px(1000.), px(900.)));
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        dialog.update_in(vcx, |d, window, cx| d.focus_name_field(window, cx));
        for _ in 0..7 {
            vcx.simulate_keystrokes("tab");
        }
        for (width, height) in [(640., 420.), (480., 480.), (1000., 900.), (480., 420.)] {
            vcx.simulate_resize(gpui::size(px(width), px(height)));
            vcx.run_until_parked();
            let form = vcx.debug_bounds("search-form").expect("drawn");
            let at = vcx.debug_bounds("Subfolder levels").expect("drawn");
            let is_whole = at.top() >= form.top() - px(1.) && at.bottom() <= form.bottom() + px(1.);
            assert!(is_whole, "{width}x{height}: {at:?} in {form:?}");
        }
        vcx.simulate_input("3");
        let levels = dialog.read_with(vcx, |d, cx| d.memory(cx).fields.depth);
        assert_eq!(levels, "3");
    });
}

/// A click on a row leaves the form as it is, for a double click; the next
/// key that moves the cursor folds it.
#[gpui::test]
fn a_key_after_a_click_on_a_row_folds_the_form(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        for ix in 0..30 {
            std::fs::write(dir.path().join(format!("f{ix:02}.txt")), "needle").unwrap();
        }
        let dir = dir.path().canonicalize().unwrap();
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "*.txt", "");
        wait_until(vcx, |vcx| list_has_focus(vcx, &dialog));
        let folded = |vcx: &mut VisualTestContext| {
            vcx.run_until_parked();
            dialog.read_with(vcx, |d, _| d.is_folded())
        };
        for key in ["down", "up", "pagedown", "pageup", "home", "end"] {
            assert!(folded(vcx), "{key}");
            let line = vcx.debug_bounds("search-folded").expect("drawn").center();
            vcx.simulate_click(line, gpui::Modifiers::none());
            assert!(!folded(vcx), "{key}");
            let list = vcx.debug_bounds("search-results").expect("drawn");
            let row = list.origin + gpui::point(px(40.), px(12.));
            vcx.simulate_click(row, gpui::Modifiers::none());
            assert!(!folded(vcx), "{key}: a click");
            assert!(list_has_focus(vcx, &dialog), "{key}");
            vcx.simulate_keystrokes(key);
            assert!(folded(vcx), "{key}");
        }
        // The row the cursor went to is in sight in the higher list, and still
        // when the form takes room from the list again.
        // (Not by the bounds of the row: those of one that is no longer drawn
        // stay.)
        let last = |vcx: &mut VisualTestContext| dialog.read_with(vcx, |d, _| d.cursor_in_sight());
        assert_eq!(last(vcx), (true, 29));
        for tab in [false, true] {
            if tab {
                vcx.simulate_keystrokes("tab");
            } else {
                let line = vcx.debug_bounds("search-folded").expect("drawn").center();
                vcx.simulate_click(line, gpui::Modifiers::none());
            }
            assert!(!folded(vcx));
            assert_eq!(last(vcx), (true, 29), "Tab: {tab}");
            vcx.simulate_keystrokes("shift-tab end");
            assert!(folded(vcx));
        }
    });
}

/// A search that ends while the next one is being typed leaves the keyboard
/// in the field, also to an input method that is composing.
#[gpui::test]
fn a_search_that_ends_leaves_the_focus_where_one_types(cx: &mut TestAppContext) {
    use crate::archives::search_gate;
    use gpui::EntityInputHandler as _;
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        std::fs::copy(dir.join("a.zip"), dir.join("typing.zip")).unwrap();
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        let content = |vcx: &mut VisualTestContext| {
            dialog.read_with(vcx, |d, cx| d.memory(cx).fields.content)
        };
        for case in ["typed", "deleted", "composed", "nothing"] {
            dialog.update_in(vcx, |d, window, cx| {
                d.options_mut().in_archives = true;
                d.set_field(0, "*", window, cx);
                d.set_field(2, "", window, cx);
                d.focus_name_field(window, cx);
            });
            let held = search_gate::hold("typing.zip");
            press_enter(vcx);
            wait_until(vcx, |_| search_gate::waiting() == 1);
            vcx.simulate_keystrokes("tab tab");
            let left = match case {
                "typed" => {
                    vcx.simulate_input("x");
                    "x"
                }
                "deleted" => {
                    vcx.simulate_input("x");
                    vcx.simulate_keystrokes("backspace");
                    ""
                }
                "composed" => {
                    dialog.update_in(vcx, |d, window, cx| {
                        d.field(2).state().clone().update(cx, |state, cx| {
                            state.replace_and_mark_text_in_range(None, "x", None, window, cx);
                        });
                    });
                    "x"
                }
                _ => "",
            };
            drop(held);
            wait_until(vcx, |vcx| status(vcx, &dialog).starts_with("Done"));
            vcx.run_until_parked();
            assert!(!dialog.read_with(vcx, |d, _| d.results().is_empty()));
            assert_eq!(content(vcx), left, "{case}");
            if case == "nothing" {
                assert!(list_has_focus(vcx, &dialog));
                continue;
            }
            assert!(!list_has_focus(vcx, &dialog), "{case}");
            if case != "composed" {
                vcx.simulate_input("y");
                assert_eq!(content(vcx), format!("{left}y"), "{case}");
            }
        }
    });
}

/// In a window made wide enough for all of it, the form is there again.
#[gpui::test]
fn a_wider_window_unfolds_the_form(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle").unwrap();
        let dir = dir.path().canonicalize().unwrap();
        vcx.simulate_resize(gpui::size(px(1000.), px(900.)));
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "*.txt", "");
        wait_until(vcx, |vcx| list_has_focus(vcx, &dialog));
        let folded = |vcx: &mut VisualTestContext, width: f32, height: f32| {
            vcx.simulate_resize(gpui::size(px(width), px(height)));
            vcx.executor().advance_clock(Duration::from_millis(160));
            vcx.run_until_parked();
            dialog.read_with(vcx, |d, _| d.is_folded())
        };
        // The lowest one with room for it, at the greater width.
        let height = (420..900)
            .step_by(20)
            .find(|&height| !folded(vcx, 1000., height as f32))
            .unwrap() as f32;
        assert!(folded(vcx, 640., height), "more lines at {height}");
        assert!(!folded(vcx, 1000., height));
        assert!(folded(vcx, 640., height));
        // Not wide enough: still, or again, folded.
        assert!(folded(vcx, 660., height));
        // While the edge is dragged the form does not come and go; it is drawn
        // once when the window stands still.
        let frames = |vcx: &mut VisualTestContext| dialog.read_with(vcx, |d, _| d.unfolded_frames);
        let before = frames(vcx);
        for width in 661..760 {
            vcx.simulate_resize(gpui::size(px(width as f32), px(height)));
            vcx.executor().advance_clock(Duration::from_millis(16));
            vcx.run_until_parked();
        }
        assert_eq!(frames(vcx), before);
        vcx.executor().advance_clock(Duration::from_millis(160));
        vcx.run_until_parked();
        assert!(frames(vcx) <= before + 2, "{} {before}", frames(vcx));
        assert!(!folded(vcx, 1000., height));
    });
}

/// The line about the search is drawn whole beside the one on the archives.
#[gpui::test]
fn a_shorter_summary_stands_where_there_is_no_room(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[
            ("a.zip", zip(&[("needle.txt", b"x")])),
            ("bad.zip", b"PK\x03\x04".to_vec()),
        ]);
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "needle*", "");
        let status = status(vcx, &dialog);
        let time = status.split(" \u{b7} ").next().unwrap().to_string();
        assert!(
            time.starts_with("Done: 1 found (1 in archives) in "),
            "{time}"
        );
        assert!(dialog.read_with(vcx, |d, _| d.skipped_line().is_some()));
        for (width, shown) in [(1100., &status), (640., &time)] {
            vcx.simulate_resize(gpui::size(px(width), px(700.)));
            let selector: &'static str = format!("search-status-{shown}").leak();
            let line = vcx.debug_bounds(selector).expect(selector);
            let other = vcx.debug_bounds("search-skipped-line").unwrap();
            assert!(line.right() <= other.left(), "{line:?} {other:?}");
        }
    });
}

/// Why a field didn't take a text is said in a line of its own below the
/// fields, and the field stays in sight.
#[gpui::test]
fn a_refused_text_is_told_below_the_form(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = tree_with_archives();
        std::fs::write(dir.join("bad.zip"), b"PK\x03\x04").unwrap();
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "*", "needle");
        vcx.write_to_clipboard(gpui::ClipboardItem::new_string("1\u{fdd0}".into()));
        let refused = |vcx: &mut VisualTestContext| {
            vcx.run_until_parked();
            dialog.read_with(vcx, |d, _| d.refusal().is_some())
        };
        for (width, height) in [(1000., 560.), (480., 480.)] {
            vcx.simulate_resize(gpui::size(px(width), px(height)));
            dialog.update_in(vcx, |d, window, cx| d.focus_name_field(window, cx));
            for field in ["Search for:", "Search in:", "Containing:", "Size from"] {
                vcx.run_until_parked();
                let _ = vcx.update(|window, cx| window.draw(cx));
                let before = vcx.debug_bounds(field).expect("drawn").size;
                vcx.simulate_keystrokes("ctrl-v");
                for _ in 0..2 {
                    vcx.run_until_parked();
                    let _ = vcx.update(|window, cx| window.draw(cx));
                }
                let bounds = |vcx: &mut VisualTestContext, what| {
                    // (Those of a line that is gone stay.)
                    let bounds = vcx.debug_bounds(what);
                    bounds.unwrap_or_else(|| panic!("{what} at {width}, {field}"))
                };
                assert!(refused(vcx), "{field}");
                let at = bounds(vcx, field);
                let form = bounds(vcx, "search-form");
                let line = bounds(vcx, "search-refusal");
                let list = bounds(vcx, "search-results");
                let hints = bounds(vcx, "search-dialog-hints");
                let card = bounds(vcx, "search-dialog-card");
                assert_eq!(at.size, before, "{field} at {width}");
                assert!(at.top() >= form.top() - px(1.), "{field}: {at:?} {form:?}");
                assert!(
                    at.bottom() <= form.bottom() + px(1.),
                    "{field}: {at:?} {form:?}"
                );
                assert!(line.top() >= form.bottom(), "{line:?} {form:?}");
                assert!(line.size.height <= px(24.), "one line: {line:?}");
                assert!(line.right() <= card.right() && line.bottom() <= list.top());
                assert!(list.size.height >= px(60.), "{list:?}");
                assert!(hints.bottom() <= card.bottom(), "{hints:?} {card:?}");
                // An edit takes the line away.
                vcx.simulate_input("1");
                vcx.simulate_keystrokes("backspace");
                assert!(!refused(vcx), "{field}");
                vcx.simulate_keystrokes("tab");
            }
        }
    });
}

/// However long the names, the columns are in one line and in the list.
#[gpui::test]
fn the_columns_of_the_results_line_up(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let long = format!("{}.txt", "a long name ".repeat(20));
        let (_dir, dir) = folder(&[
            ("a.zip", zip(&[(long.as_str(), b"x"), ("b.txt", b"x")])),
            ("c.txt", b"x".to_vec()),
        ]);
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "*.txt", "");
        assert_eq!(dialog.read_with(vcx, |d, _| d.results().len()), 3);
        for width in [1000., 640.] {
            vcx.simulate_resize(gpui::size(px(width), px(700.)));
            vcx.run_until_parked();
            let _ = vcx.update(|window, cx| window.draw(cx));
            let list = vcx.debug_bounds("search-results").expect("drawn");
            let dates = ["search-date-0", "search-date-1", "search-date-2"]
                .map(|date| vcx.debug_bounds(date).expect("drawn"));
            for date in dates {
                assert_eq!(date.left(), dates[0].left(), "{dates:?}");
                assert!(date.right() <= list.right() && date.right() > list.right() - px(20.));
            }
        }
    });
}

/// Of a result deep in folders the name is in sight, not only their
/// beginning.
#[gpui::test]
fn the_name_of_a_result_deep_in_folders_stays_in_sight(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let deep = format!("{}needle.txt", "deep/".repeat(30));
        let (_dir, dir) = folder(&[("a.zip", zip(&[(deep.as_str(), b"x")]))]);
        let (_, dialog) = dialog_at(&workspace, vcx, &dir);
        search(vcx, &dialog, "needle*", "");
        assert_eq!(dialog.read_with(vcx, |d, _| d.results().len()), 1);
        vcx.simulate_resize(gpui::size(px(640.), px(700.)));
        vcx.run_until_parked();
        let _ = vcx.update(|window, cx| window.draw(cx));
        // However many characters of the folders there is room for.
        let whole = format!("a.zip/{deep}");
        let folders = whole.strip_suffix("needle.txt").unwrap();
        let drawn = (1..folders.len()).find_map(|head| {
            (1..folders.len()).find_map(|tail| {
                let tail = &folders[folders.len() - tail..];
                let shown = format!("{}\u{2026}{tail}needle.txt", &folders[..head]);
                let selector: &'static str = format!("search-path-{shown}").leak();
                vcx.debug_bounds(selector)
            })
        });
        let drawn = drawn.expect("cut among the folders");
        let date = vcx.debug_bounds("search-date-0").expect("drawn");
        assert!(drawn.right() < date.left(), "{drawn:?} {date:?}");
        assert!(drawn.size.width > px(200.), "{drawn:?}");
    });
}

/// Enter on a result whose name is not valid UTF-8, beside the file that is
/// really called what it is listed as: the cursor is on the one that was
/// found, and F8 reaches no other. When several are listed alike, on none.
#[gpui::test]
fn enter_on_a_name_that_is_not_utf8_reaches_no_look_alike(cx: &mut TestAppContext) {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    let (broken, real) = (OsStr::from_bytes(b"a\xffb"), OsStr::new("a\u{FFFD}b"));
    let twin = OsStr::from_bytes(b"a\xfeb");
    with_workspace(cx, |workspace, vcx| {
        for names in [
            vec![broken, real],
            vec![real, broken],
            vec![real, broken, twin],
        ] {
            for wanted in [broken, real] {
                let dir = tempfile::tempdir().unwrap();
                for name in &names {
                    std::fs::write(dir.path().join(name), name.as_bytes()).unwrap();
                }
                let (table, dialog) = dialog_at(&workspace, vcx, dir.path());
                search(vcx, &dialog, "a*", "");
                wait_until(vcx, |vcx| list_has_focus(vcx, &dialog));
                let row = dialog.read_with(vcx, |d, _| {
                    let path = dir.path().join(wanted);
                    d.results().iter().position(|hit| hit.shown() == path)
                });
                vcx.simulate_keystrokes("home");
                for _ in 0..row.unwrap() {
                    vcx.simulate_keystrokes("down");
                }
                vcx.simulate_keystrokes("enter");
                wait_until(vcx, |vcx| !dialog_is_open(&workspace, vcx));
                wait_until(vcx, |vcx| table_names(vcx, &table).len() == names.len());
                vcx.run_until_parked();
                let at = table.read_with(vcx, |t, cx| t.cursor_key(cx));
                if wanted == broken && names.len() == 3 {
                    assert_eq!(at, None);
                    let said = last_notice(vcx, &table);
                    assert!(said.contains("tell which one was found"), "{said}");
                } else {
                    assert_eq!(at, Some(crate::entry_key::os_key(wanted)));
                }
                vcx.dispatch_action(DeletePermanentDialog);
                if wanted == real {
                    let _ = open_delete_dialog_state(&workspace, vcx);
                    vcx.simulate_keystrokes("escape");
                } else {
                    run_until_idle(vcx);
                    std::thread::sleep(Duration::from_millis(50));
                    run_until_idle(vcx);
                    assert!(workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none()));
                }
            }
        }
    });
}
