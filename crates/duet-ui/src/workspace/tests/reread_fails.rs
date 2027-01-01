// SPDX-License-Identifier: MIT
//! A folder the panel shows whose reading again fails with an I/O error
//! (`EIO` from a damaged FAT stick, a mount whose server stopped
//! answering): the rows stay, and the panel says they may be out of date.
//!
//! The failure is made by [`listing_gate::fail`], which has every listing
//! of the folder fail with the OS error given, as `read_dir` would.

use duet_types::errno::EIO;

use crate::file_table::{Notice, listing_gate};

use super::*;

const OUT_OF_DATE: &str = "Out of date (F2 retries)";

/// The footer of a stale folder says so first, in every form, so that a
/// narrow panel does not cut it off; the live-refresh markers stay last.
fn assert_out_of_date_first(vcx: &mut VisualTestContext, table: &Entity<FileTable>) {
    table.read_with(vcx, |t, cx| {
        let long = panel_footer_text_as(FooterForm::Long, t, cx).to_string();
        assert!(
            long.starts_with(&format!("{OUT_OF_DATE} \u{2014} ")),
            "{long}"
        );
        for form in [FooterForm::Short, FooterForm::Shortest] {
            let short = panel_footer_text_as(form, t, cx).to_string();
            assert!(
                short.starts_with(&format!("{OUT_OF_DATE} \u{b7} ")),
                "{short}"
            );
        }
        assert_eq!(long.matches(OUT_OF_DATE).count(), 1, "{long}");
    });
}

/// `root/dir/a.txt`, and `dir`.
fn folder_with_a_file() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("dir");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), b"a").unwrap();
    (root, dir)
}

fn footer(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> String {
    table.read_with(vcx, panel_footer_text).to_string()
}

/// F2 on a folder that can no longer be read: the rows it had stay, a
/// notice names the folder, and the footer says the rows are out of date
/// until F2 reads it again.
#[gpui::test]
fn an_f2_that_fails_with_eio_keeps_the_rows_and_says_they_are_out_of_date(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_root, dir) = folder_with_a_file();
        focus_left_panel_at(&workspace, vcx, &dir);
        let table = left_active_table(&workspace, vcx);
        wait_for_watch(vcx, &table, &dir);
        assert!(!footer(vcx, &table).contains(OUT_OF_DATE));

        let failing = listing_gate::fail(&dir, EIO);
        // What the panel cannot see while the folder fails.
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        table.update(vcx, |t, _| t.forget_live_notice());
        vcx.simulate_keystrokes("f2");
        wait_until_live(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.last_live_notice().is_some())
        });
        table.read_with(vcx, |t, _| {
            let notice = t.last_live_notice().unwrap_or_default();
            assert_eq!(
                notice,
                "\u{201c}dir\u{201d} can\u{2019}t be read now; the list may be out of date. \
                 F2 tries again."
            );
            assert_eq!(t.last_notice_kind_for_test(), Some(Notice::Warning));
            assert_eq!(t.current_dir(), dir.as_path());
        });
        assert_eq!(table_names(vcx, &table), ["a.txt"]);
        let said = footer(vcx, &table);
        assert!(!said.contains("cannot be read"), "{said}");
        assert_out_of_date_first(vcx, &table);

        // F2 again, still failing: asked for, so answered again. The first
        // F2 is done first, so that this notice cannot be its.
        wait_until_live(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.no_reread_in_flight())
        });
        table.update(vcx, |t, _| t.forget_live_notice());
        vcx.simulate_keystrokes("f2");
        wait_until_live(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.last_live_notice().is_some())
        });
        assert_eq!(table_names(vcx, &table), ["a.txt"]);

        drop(failing);
        vcx.simulate_keystrokes("f2");
        wait_until_live(vcx, |vcx| table_names(vcx, &table) == ["a.txt", "b.txt"]);
        let said = footer(vcx, &table);
        assert!(!said.contains(OUT_OF_DATE), "{said}");
        table.read_with(vcx, |t, _| {
            assert_eq!(t.watching().map(|(at, _)| at), Some(dir.as_path()));
        });
    });
}

/// A live refresh that fails: the rows stay, the notice comes once however
/// often the folder changes meanwhile, the panel goes on following it, and
/// once it can be read the rows catch up by themselves.
#[gpui::test]
fn a_live_refresh_that_fails_with_eio_marks_the_rows_out_of_date_once(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_root, dir) = folder_with_a_file();
        focus_left_panel_at(&workspace, vcx, &dir);
        let table = left_active_table(&workspace, vcx);
        wait_for_watch(vcx, &table, &dir);
        table.update(vcx, |t, _| t.forget_live_notice());

        let failing = listing_gate::fail(&dir, EIO);
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        wait_until_live(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.last_live_notice().is_some())
        });
        table.read_with(vcx, |t, _| {
            let notice = t.last_live_notice().unwrap_or_default();
            assert!(notice.contains("can\u{2019}t be read now"), "{notice}");
            assert!(notice.contains("the list may be out of date"), "{notice}");
        });
        assert_eq!(table_names(vcx, &table), ["a.txt"]);
        assert_out_of_date_first(vcx, &table);

        // Another change, another failed reread: nothing more is said.
        table.update(vcx, |t, _| t.forget_live_notice());
        let before = table.read_with(vcx, |t, _| t.live_rereads());
        std::fs::write(dir.join("c.txt"), b"c").unwrap();
        wait_until_live(vcx, |vcx| {
            table.read_with(vcx, |t, _| {
                t.live_rereads() > before && t.no_reread_in_flight()
            })
        });
        table.read_with(vcx, |t, _| {
            assert_eq!(t.last_live_notice(), None);
            assert_eq!(t.watching().map(|(at, _)| at), Some(dir.as_path()));
        });
        assert_eq!(table_names(vcx, &table), ["a.txt"]);
        assert!(footer(vcx, &table).contains(OUT_OF_DATE));

        drop(failing);
        std::fs::write(dir.join("d.txt"), b"d").unwrap();
        wait_until_live(vcx, |vcx| {
            table_names(vcx, &table) == ["a.txt", "b.txt", "c.txt", "d.txt"]
        });
        let said = footer(vcx, &table);
        assert!(!said.contains(OUT_OF_DATE), "{said}");
    });
}

/// Opening a folder that fails the same way has no rows to keep: it says
/// the folder cannot be read, as before, and nothing is out of date.
#[gpui::test]
fn opening_a_folder_that_fails_with_eio_shows_no_rows(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, dir) = folder_with_a_file();
        focus_left_panel_at(&workspace, vcx, root.path());
        let table = left_active_table(&workspace, vcx);
        let _failing = listing_gate::fail(&dir, EIO);
        table.update(vcx, |t, _| t.forget_live_notice());
        table.update_in(vcx, |t, window, cx| {
            t.navigate_to_path(dir.clone(), window, cx)
        });
        wait_until_live(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.last_live_notice().is_some())
        });
        table.read_with(vcx, |t, _| {
            let notice = t.last_live_notice().unwrap_or_default();
            assert_eq!(
                notice,
                "\u{201c}dir\u{201d} cannot be read: listing this folder failed."
            );
        });
        assert_eq!(table_names(vcx, &table), Vec::<String>::new());
        let said = footer(vcx, &table);
        assert!(said.contains("cannot be read"), "{said}");
        assert!(!said.contains(OUT_OF_DATE), "{said}");
    });
}

/// A folder whose permission was taken away keeps its rows, marked out of
/// date; F2, which the footer offers, answers every time it is pressed,
/// and once the folder can be read the panel follows it again.
#[gpui::test]
fn f2_on_a_folder_the_user_is_denied_says_so_again(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    with_workspace(cx, |workspace, vcx| {
        let (_root, dir) = folder_with_a_file();
        focus_left_panel_at(&workspace, vcx, &dir);
        let table = left_active_table(&workspace, vcx);
        wait_for_watch(vcx, &table, &dir);
        table.update(vcx, |t, _| t.forget_live_notice());

        let mode = |mode| {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o000);
        if std::fs::read_dir(&dir).is_ok() {
            mode(0o755);
            eprintln!("skipped: running with permission to read a mode-000 directory");
            return;
        }
        let denied = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, _| {
                t.last_live_notice()
                    .is_some_and(|n| n.contains("can no longer be read"))
            })
        };
        // The watch sees the mode change and rereads; F2 makes sure.
        vcx.simulate_keystrokes("f2");
        wait_until_live(vcx, denied);
        assert_eq!(table_names(vcx, &table), ["a.txt"]);
        assert_out_of_date_first(vcx, &table);

        for _ in 0..2 {
            // The F2 before is done, so that this notice cannot be its.
            wait_until_live(vcx, |vcx| {
                table.read_with(vcx, |t, _| t.no_reread_in_flight())
            });
            table.update(vcx, |t, _| t.forget_live_notice());
            vcx.simulate_keystrokes("f2");
            wait_until_live(vcx, denied);
            table.read_with(vcx, |t, _| {
                assert_eq!(t.last_notice_kind_for_test(), Some(Notice::Error));
                assert_eq!(t.current_dir(), dir.as_path());
            });
            assert_eq!(table_names(vcx, &table), ["a.txt"]);
            assert_out_of_date_first(vcx, &table);
        }

        mode(0o755);
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        vcx.simulate_keystrokes("f2");
        wait_until_live(vcx, |vcx| table_names(vcx, &table) == ["a.txt", "b.txt"]);
        let said = footer(vcx, &table);
        assert!(!said.contains(OUT_OF_DATE), "{said}");
        wait_for_watch(vcx, &table, &dir);
    });
}

/// A stale tab hidden and shown again. While the folder still fails, the
/// check made on showing it says nothing new and the footer still says
/// out of date. Once the folder reads, and holds what the tab shows, the
/// marker goes and the folder is watched again.
#[gpui::test]
fn a_stale_tab_shown_again_stays_out_of_date_until_the_folder_reads(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (root, dir) = folder_with_a_file();
        focus_left_panel_at(&workspace, vcx, &dir);
        let first = left_active_table(&workspace, vcx);
        let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        panel.update_in(vcx, |panel, window, cx| panel.new_tab(window, cx));
        let second = left_active_table(&workspace, vcx);
        navigate_panel_to(vcx, &second, root.path().to_path_buf());
        wait_for_watch(vcx, &second, root.path());
        let show = |vcx: &mut VisualTestContext, ix| {
            panel.update_in(vcx, |panel, window, cx| panel.switch_to(ix, window, cx));
        };
        show(vcx, 0);
        wait_for_watch(vcx, &first, &dir);

        let failing = listing_gate::fail(&dir, EIO);
        first.update(vcx, |t, cx| t.reread_current_dir(true, cx));
        wait_until_live(vcx, |vcx| {
            first.read_with(vcx, |t, _| t.last_live_notice().is_some())
        });
        wait_until_live(vcx, |vcx| {
            first.read_with(vcx, |t, _| t.no_reread_in_flight())
        });
        assert_out_of_date_first(vcx, &first);

        // Hidden and shown again, still failing: the check fails too.
        first.update(vcx, |t, _| t.forget_live_notice());
        let (handled, listed) = (
            first.read_with(vcx, |t, _| t.failures_handled()),
            failing.failed(),
        );
        show(vcx, 1);
        show(vcx, 0);
        wait_until_live(vcx, |vcx| {
            first.read_with(vcx, |t, _| t.failures_handled() > handled)
        });
        assert!(failing.failed() > listed);
        first.read_with(vcx, |t, _| assert_eq!(t.last_live_notice(), None));
        assert_eq!(table_names(vcx, &first), ["a.txt"]);
        assert_out_of_date_first(vcx, &first);

        // It reads again, as it was: shown again, the marker goes and the
        // folder is followed.
        drop(failing);
        show(vcx, 1);
        show(vcx, 0);
        wait_until_live(vcx, |vcx| !footer(vcx, &first).contains(OUT_OF_DATE));
        wait_for_watch(vcx, &first, &dir);
        assert_eq!(table_names(vcx, &first), ["a.txt"]);
        first.read_with(vcx, |t, _| assert_eq!(t.last_live_notice(), None));

        // And a change shows by itself.
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        wait_until_live(vcx, |vcx| table_names(vcx, &first) == ["a.txt", "b.txt"]);
    });
}
