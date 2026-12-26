// SPDX-License-Identifier: MIT
//! F5 out of archives (T-6.1.10): the dialog, what it has to say before the
//! job runs, and the drive a job keeps busy.

use super::password::{give, is_asked, refused, sevenz, use_cache, wait_asked, weak_zip};
use super::while_planning::{failure, jobs, let_go};
use super::*;
use crate::copy_out::{ARCHIVE_CHANGED, room};
use crate::dialog_job::planning_gate;

/// The left panel in the archive `file`, the right one at `into`.
#[track_caller]
fn in_archive(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    file: &Path,
    into: &Path,
) -> Entity<FileTable> {
    let right = active_table_on(workspace, vcx, PanelSide::Right);
    navigate_panel_to(vcx, &right, into.to_path_buf());
    let left = left_at(workspace, vcx, file.parent().unwrap());
    questions_take_keys(vcx);
    enter(vcx, &left, file);
    questions_take_keys(vcx);
    left
}

/// From the folder `file` is in.
#[track_caller]
fn enter(vcx: &mut VisualTestContext, table: &Entity<FileTable>, file: &Path) {
    press_on(
        vcx,
        table,
        file.file_name().unwrap().to_str().unwrap(),
        "enter",
    );
    wait_at(vcx, table, file);
}

fn choose_all(vcx: &mut VisualTestContext, table: &Entity<FileTable>) {
    table.update(vcx, |t, cx| {
        let state = t.state().clone();
        state.update(cx, |state, _| state.delegate_mut().select_all());
    });
}

fn is_open(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
    workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_some())
}

/// What the dialog says once it can't go on by itself.
#[track_caller]
fn wait_said(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> String {
    wait_until(vcx, |vcx| failure(workspace, vcx).is_some());
    failure(workspace, vcx).unwrap()
}

/// Enter alone, as nothing is to be said; until the jobs are over.
#[track_caller]
fn enter_copies(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    press_enter(vcx);
    wait_until(vcx, |vcx| !is_open(workspace, vcx));
    jobs_end(workspace, vcx);
}

#[track_caller]
fn jobs_end(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    let queue = workspace.read_with(vcx, |ws, _| ws.queue.clone());
    wait_until(vcx, |_| {
        let ended = |job: &duet_ops::Job| matches!(job.state, JobState::Terminal { .. });
        queue.snapshot().iter().all(ended)
    });
    for job in queue.snapshot() {
        let JobState::Terminal { report, .. } = &job.state else {
            unreachable!();
        };
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"))
}

fn is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().next().is_none()
}

/// A file and a folder, out of each kind of archive.
#[gpui::test]
fn f5_copies_a_file_and_a_folder(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let _cache = use_cache(&workspace, vcx);
        let files: &[(&str, &[u8])] = &[("a.txt", b"one"), ("docs/deep/b.txt", b"two")];
        let (_dir, dir) = folder(&[
            ("a.zip", zip(files)),
            ("a.tar.gz", tar_gz(files)),
            ("a.7z", sevenz("", files)),
            ("around.tar.gz", tar_gz(&[("in.zip", &zip(files))])),
        ]);
        for name in ["a.zip", "a.tar.gz", "a.7z", "around.tar.gz"] {
            let (_into, into) = folder(&[]);
            let table = in_archive(&workspace, vcx, &dir.join(name), &into);
            if name == "around.tar.gz" {
                enter(vcx, &table, &dir.join(name).join("in.zip"));
                questions_take_keys(vcx);
            }
            press_on(vcx, &table, "a.txt", "f5");
            let (title, to) = workspace.read_with(vcx, |ws, cx| {
                let dialog = ws.copy_move_dialog.as_ref().unwrap().read(cx);
                (dialog.headline(), dialog.destination_value(cx))
            });
            assert_eq!(title, "Copy \u{201c}a.txt\u{201d} to:");
            assert_eq!(Path::new(&to), into);
            enter_copies(&workspace, vcx);
            assert_eq!(read(into.join("a.txt")), "one", "{name}");
            questions_take_keys(vcx);
            press_on(vcx, &table, "docs", "f5");
            enter_copies(&workspace, vcx);
            assert_eq!(read(into.join("docs/deep/b.txt")), "two", "{name}");
            questions_take_keys(vcx);
        }
        // Nothing keeps an archive open but the panel that is in it.
        let right = active_table_on(&workspace, vcx, PanelSide::Right);
        navigate_panel_to(vcx, &right, dir.clone());
        left_at(&workspace, vcx, &dir);
        wait_all_closed(&workspace, vcx);
    });
}

/// The real folder that the archive's inner path spells is not touched, nor
/// read; and a branch view names its files by their way there.
#[gpui::test]
fn f5_never_takes_the_real_file_of_that_path(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let decoy = Decoy::new();
        let (_into, into) = folder(&[]);
        let right = active_table_on(&workspace, vcx, PanelSide::Right);
        navigate_panel_to(vcx, &right, into.clone());
        focus_left_panel(&workspace, vcx);
        decoy.enter(&workspace, vcx, PanelSide::Left);
        let table = active_table_on(&workspace, vcx, PanelSide::Left);
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("f5");
        enter_copies(&workspace, vcx);
        assert_eq!(read(into.join("a.txt")), "from the archive");

        questions_take_keys(vcx);
        vcx.simulate_keystrokes("ctrl-b");
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.is_branch_view() && t.branch_done())
        });
        press_on(vcx, &table, "sub/deep.txt", "f5");
        let title = workspace.read_with(vcx, |ws, cx| {
            let dialog = ws.copy_move_dialog.as_ref().unwrap().read(cx);
            assert!(!dialog.says_still_listing());
            dialog.headline()
        });
        assert_eq!(title, "Copy \u{201c}sub/deep.txt\u{201d} to:");
        enter_copies(&workspace, vcx);
        assert_eq!(read(into.join("deep.txt")), "from the archive too");
        decoy.assert_untouched("F5");

        // More files are on their way: the dialog says so.
        questions_take_keys(vcx);
        table.update(vcx, |t, cx| {
            t.feed_branch_entries_for_test(vec![], false, cx);
            assert!(t.is_branch_listing());
        });
        vcx.simulate_keystrokes("f5");
        workspace.read_with(vcx, |ws, cx| {
            assert!(
                ws.copy_move_dialog
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .says_still_listing()
            );
        });
    });
}

/// A folder typed that goes on in an archive is none that can be made, from the
/// disk or from an archive.
#[gpui::test]
fn a_destination_in_an_archive_is_said_to_be_one(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let bytes = zip(&[("a.txt", b"a")]);
        let (_dir, dir) = folder(&[("a.zip", bytes.clone()), ("local.txt", b"l".to_vec())]);
        let (_into, into) = folder(&[]);
        let table = in_archive(&workspace, vcx, &dir.join("a.zip"), &into);
        for (key, name, done) in [
            ("f5", "a.txt", "copied"),
            ("f5", "local.txt", "copied"),
            ("f6", "local.txt", "moved"),
        ] {
            if name == "local.txt" {
                navigate_panel_to(vcx, &table, dir.clone());
            }
            questions_take_keys(vcx);
            press_on(vcx, &table, name, key);
            let typed = dir.join("a.zip/docs/");
            workspace.update_in(vcx, |ws, window, cx| {
                let dialog = ws.copy_move_dialog.as_ref().unwrap();
                dialog.update(cx, |dialog, cx| {
                    dialog.set_destination(typed.to_str().unwrap(), window, cx);
                });
            });
            press_enter(vcx);
            let said = wait_said(&workspace, vcx);
            assert!(said.starts_with("That folder is in an archive."), "{said}");
            assert!(said.contains(&format!("Nothing was {done}.")), "{said}");
            press_escape(vcx);
            assert_eq!(jobs(&workspace, vcx), 0);
        }
        assert_eq!(std::fs::read(dir.join("a.zip")).unwrap(), bytes);
        assert!(is_empty(&into));
    });
}

/// An archive itself is a file like others: that is the reason then, and not that
/// the folder is in it.
#[gpui::test]
fn the_path_of_an_archive_is_not_a_place_in_it(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let bytes = zip(&[("a.txt", b"a")]);
        let (_dir, dir) = folder(&[("a.zip", bytes.clone()), ("gone.txt", b"g".to_vec())]);
        let (_into, into) = folder(&[]);
        let archive = dir.join("a.zip");
        let table = in_archive(&workspace, vcx, &archive, &into);
        for (name, why) in [
            ("a.txt", "is the archive that is copied from"),
            ("gone.txt", "is a file, not a folder"),
        ] {
            if name == "gone.txt" {
                navigate_panel_to(vcx, &table, dir.clone());
            }
            questions_take_keys(vcx);
            press_on(vcx, &table, name, "f5");
            if name == "gone.txt" {
                std::fs::remove_file(dir.join(name)).unwrap();
            }
            workspace.update_in(vcx, |ws, window, cx| {
                let dialog = ws.copy_move_dialog.as_ref().unwrap();
                dialog.update(cx, |dialog, cx| {
                    dialog.set_destination(archive.to_str().unwrap(), window, cx);
                });
            });
            press_enter(vcx);
            let said = wait_said(&workspace, vcx);
            assert!(!said.contains("in an archive"), "{said}");
            assert!(said.contains(why), "{said}");
            press_escape(vcx);
        }
        assert_eq!(std::fs::read(&archive).unwrap(), bytes);
        assert_eq!(jobs(&workspace, vcx), 0);
    });
}

/// The archive that took the place of the shown one is opened: that takes a while,
/// and Esc ends it.
#[gpui::test]
fn esc_while_the_archive_is_read_again(cx: &mut TestAppContext) {
    let settings = "schema_version = 1\n\n[panels]\nauto_refresh = false\n";
    with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("a.txt", b"old")]))]);
        let (_into, into) = folder(&[]);
        let archive = dir.join("a.zip");
        let table = in_archive(&workspace, vcx, &archive, &into);
        press_on(vcx, &table, "a.txt", "f5");
        std::fs::write(dir.join("new"), zip(&[("a.txt", b"newer")])).unwrap();
        std::fs::rename(dir.join("new"), &archive).unwrap();
        press_enter(vcx);
        assert_eq!(wait_said(&workspace, vcx), ARCHIVE_CHANGED);
        questions_take_keys(vcx);
        let held = hold_file(&crate::archives::job_gate(&archive));
        press_enter(vcx);
        vcx.executor().advance_clock(crate::dialog_job::SAID_AFTER);
        draw(vcx);
        let says = "Reading the archive\u{2026} (Esc cancels)";
        assert!(vcx.debug_bounds(says).is_some());
        press_escape(vcx);
        drop(held);
        assert!(!is_open(&workspace, vcx));
        navigate_panel_to(vcx, &table, dir.clone());
        wait_all_closed(&workspace, vcx);
        assert_eq!(jobs(&workspace, vcx), 0);
        assert!(is_empty(&into));
    });
}

/// An encrypted archive in an encrypted one: the panel asked for the password of the
/// outer one, and the dialog asks for that of the files in the inner one.
#[gpui::test]
fn alt_p_in_an_archive_within_an_encrypted_one(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let _cache = use_cache(&workspace, vcx);
        let inner = weak_zip(&[
            ("a.txt", b"one", "inner", None),
            ("b.txt", b"two", "", None),
        ]);
        let (_dir, dir) = folder(&[("a.zip", weak_zip(&[("in.zip", &inner, "outer", None)]))]);
        let (_into, into) = folder(&[]);
        let table = in_archive(&workspace, vcx, &dir.join("a.zip"), &into);
        press_on(vcx, &table, "in.zip", "enter");
        wait_asked(&workspace, vcx);
        give(vcx, "outer");
        wait_at(vcx, &table, &dir.join("a.zip/in.zip"));
        questions_take_keys(vcx);
        choose_all(vcx, &table);
        vcx.simulate_keystrokes("f5");
        press_enter(vcx);
        assert!(wait_said(&workspace, vcx).starts_with("1 file is"));
        vcx.simulate_keystrokes("alt-p");
        assert!(wait_asked(&workspace, vcx).ends_with("a.zip/in.zip/a.txt"));
        // That of the other archive is no help.
        assert_eq!(refused(&workspace, vcx, "outer"), "Wrong password.");
        give(vcx, "inner");
        wait_until(vcx, |vcx| !is_open(&workspace, vcx));
        jobs_end(&workspace, vcx);
        assert_eq!(read(into.join("a.txt")), "one");
        assert_eq!(read(into.join("b.txt")), "two");
    });
}

/// All files have the same password, which Enter asks for too: wrong first, given up, and then right,
/// after which the copy goes on by itself. It is in no file Duet keeps.
#[gpui::test]
fn enter_or_alt_p_gives_the_password(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let locked: &[(&str, &[u8], &str, Option<&str>)] = &[
            ("a.txt", b"one", "Quokka-5519", None),
            ("b.txt", b"two", "Quokka-5519", None),
        ];
        let (_dir, dir) = folder(&[("a.zip", weak_zip(locked))]);
        let (_into, into) = folder(&[]);
        let table = in_archive(&workspace, vcx, &dir.join("a.zip"), &into);
        choose_all(vcx, &table);
        vcx.simulate_keystrokes("f5");
        press_enter(vcx);
        let said = wait_said(&workspace, vcx);
        assert!(said.starts_with("All 2 files are"), "{said}");
        press_enter(vcx);
        run_until_idle(vcx);
        assert!(
            !is_asked(&workspace, vcx),
            "the other half of a double Enter"
        );
        // There is nothing it could go on with but the password.
        questions_take_keys(vcx);
        press_enter(vcx);
        assert!(wait_asked(&workspace, vcx).ends_with("a.zip/a.txt"));
        vcx.simulate_keystrokes("escape");
        wait_until(vcx, |vcx| !is_asked(&workspace, vcx));
        run_until_idle(vcx);
        assert_eq!(wait_said(&workspace, vcx), said);

        questions_take_keys(vcx);
        vcx.simulate_keystrokes("alt-p");
        wait_asked(&workspace, vcx);
        assert_eq!(refused(&workspace, vcx, "wrong"), "Wrong password.");
        give(vcx, "Quokka-5519");
        wait_until(vcx, |vcx| !is_open(&workspace, vcx));
        jobs_end(&workspace, vcx);
        assert_eq!(read(into.join("a.txt")), "one");
        assert_eq!(read(into.join("b.txt")), "two");
        for place in ["XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME"] {
            let root = PathBuf::from(std::env::var_os(place).unwrap());
            for (path, (_, _, bytes)) in Decoy::read(&root) {
                let has = bytes.windows(11).any(|part| part == b"Quokka-5519");
                assert!(!has, "{path:?}");
            }
        }
        let told = workspace.read_with(vcx, |ws, _| ws.told.join("\n"));
        assert!(!told.contains("Quokka"), "{told}");
    });
}

/// Some files stay locked: said once, and Enter copies the others. The other half
/// of a double Enter does not.
#[gpui::test]
fn enter_copies_the_files_that_need_no_password(cx: &mut TestAppContext) {
    count_no_draws();
    with_workspace(cx, |workspace, vcx| {
        let files: &[(&str, &[u8], &str, Option<&str>)] = &[
            ("a.txt", b"one", "", None),
            ("b.txt", b"two", "secret", None),
        ];
        let (_dir, dir) = folder(&[("a.zip", weak_zip(files))]);
        let (_into, into) = folder(&[]);
        let table = in_archive(&workspace, vcx, &dir.join("a.zip"), &into);
        choose_all(vcx, &table);
        vcx.simulate_keystrokes("f5");
        press_enter(vcx);
        let said = wait_said(&workspace, vcx);
        assert!(said.starts_with("1 file is password-protected"), "{said}");
        press_enter(vcx);
        run_until_idle(vcx);
        assert_eq!(jobs(&workspace, vcx), 0, "the other half of a double Enter");
        assert!(is_open(&workspace, vcx));
        questions_take_keys(vcx);
        // Another conflict choice makes it another job, which is planned anew.
        vcx.simulate_keystrokes("ctrl-2");
        assert_eq!(failure(&workspace, vcx), None);
        press_enter(vcx);
        assert!(wait_said(&workspace, vcx).starts_with("1 file is"));
        questions_take_keys(vcx);
        enter_copies(&workspace, vcx);
        assert_eq!(read(into.join("a.txt")), "one");
        assert!(!into.join("b.txt").exists());
        // The report names it where it is, not as a file on the disk.
        let lines = report(&workspace, vcx).read_with(vcx, |d, _| d.skip_lines());
        let locked = dir.join("a.zip/b.txt");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with(locked.to_str().unwrap()), "{lines:?}");
    });
}

/// Too little room is a warning; when nobody knows how much there is, nothing
/// is said.
#[gpui::test]
fn too_little_room_is_a_warning(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("a.txt", b"four")]))]);
        let (_into, into) = folder(&[]);
        let table = in_archive(&workspace, vcx, &dir.join("a.zip"), &into);
        room::set(Some(3));
        press_on(vcx, &table, "a.txt", "f5");
        press_enter(vcx);
        assert_eq!(
            wait_said(&workspace, vcx),
            "This needs 4 B, but only 3 B is free there.\nPress Enter to copy anyway, Esc to cancel."
        );
        assert!(is_empty(&into));
        questions_take_keys(vcx);
        enter_copies(&workspace, vcx);
        assert_eq!(read(into.join("a.txt")), "four");

        std::fs::remove_file(into.join("a.txt")).unwrap();
        room::set(Some(0));
        questions_take_keys(vcx);
        press_on(vcx, &table, "a.txt", "f5");
        enter_copies(&workspace, vcx);
        assert_eq!(read(into.join("a.txt")), "four");
    });
}

/// The archive becomes another one while the dialog is open, and again while
/// that has something to say.
#[gpui::test]
fn an_archive_that_was_replaced_is_told_of(cx: &mut TestAppContext) {
    let settings = "schema_version = 1\n\n[panels]\nauto_refresh = false\n";
    with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("a.txt", b"old")]))]);
        let (_into, into) = folder(&[]);
        let replace = |text: &[u8]| {
            std::fs::write(dir.join("new"), zip(&[("a.txt", text)])).unwrap();
            std::fs::rename(dir.join("new"), dir.join("a.zip")).unwrap();
        };
        let table = in_archive(&workspace, vcx, &dir.join("a.zip"), &into);
        press_on(vcx, &table, "a.txt", "f5");
        replace(b"newer");
        press_enter(vcx);
        assert_eq!(wait_said(&workspace, vcx), ARCHIVE_CHANGED);
        room::set(Some(1));
        questions_take_keys(vcx);
        press_enter(vcx);
        wait_until(vcx, |vcx| {
            failure(&workspace, vcx).is_some_and(|said| said.contains("needs 5 B"))
        });
        replace(b"the newest");
        questions_take_keys(vcx);
        press_enter(vcx);
        wait_until(vcx, |vcx| {
            failure(&workspace, vcx).as_deref() == Some(ARCHIVE_CHANGED)
        });
        assert_eq!(jobs(&workspace, vcx), 0);
        assert!(is_empty(&into));
        room::set(None);
        questions_take_keys(vcx);
        enter_copies(&workspace, vcx);
        assert_eq!(read(into.join("a.txt")), "the newest");
    });
}

/// It was deleted: there is nothing to copy, and that is said.
#[gpui::test]
fn an_archive_that_is_gone_is_told_of(cx: &mut TestAppContext) {
    let settings = "schema_version = 1\n\n[panels]\nauto_refresh = false\n";
    with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("a.txt", b"old")]))]);
        let (_into, into) = folder(&[]);
        let table = in_archive(&workspace, vcx, &dir.join("a.zip"), &into);
        press_on(vcx, &table, "a.txt", "f5");
        std::fs::remove_file(dir.join("a.zip")).unwrap();
        press_enter(vcx);
        assert_eq!(wait_said(&workspace, vcx), ARCHIVE_CHANGED);
        questions_take_keys(vcx);
        press_enter(vcx);
        wait_until(vcx, |vcx| {
            failure(&workspace, vcx).is_some_and(|said| said.contains("no longer exists"))
        });
        assert!(is_empty(&into));
    });
}

/// Esc while the job is prepared, and once the dialog has said something: no
/// job, and the archive is let go of.
#[gpui::test]
fn esc_leaves_no_job_and_no_open_archive(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("a.txt", b"four")]))]);
        let (_into, into) = folder(&[]);
        for at in ["planning", "a finding"] {
            let table = in_archive(&workspace, vcx, &dir.join("a.zip"), &into);
            room::set(Some(1));
            press_on(vcx, &table, "a.txt", "f5");
            if at == "planning" {
                let held = planning_gate::hold(planning_gate::Where::Waiting);
                press_enter(vcx);
                wait_until(vcx, |_| held.waiting() > 0);
                press_escape(vcx);
                let_go(vcx, held);
            } else {
                press_enter(vcx);
                wait_said(&workspace, vcx);
                press_escape(vcx);
            }
            assert!(!is_open(&workspace, vcx), "{at}");
            navigate_panel_to(vcx, &table, dir.clone());
            wait_all_closed(&workspace, vcx);
            assert_eq!(jobs(&workspace, vcx), 0, "{at}");
            assert!(is_empty(&into), "{at}");
        }
    });
}

/// A job that copies out of an archive on a drive keeps the drive, though the
/// panel has left and nothing it writes is there; also where the archive was
/// reached by a link. Once it is over, nothing holds the archive.
#[gpui::test]
fn a_drive_stays_while_a_job_reads_an_archive_on_it(cx: &mut TestAppContext) {
    // (A job that waits reports ten times a second, which is never over where a
    // frame takes longer than that.)
    count_no_draws();
    with_workspace(cx, |workspace, vcx| {
        let (_stick, stick) = folder(&[("a.zip", zip(&[("a.txt", b"new")]))]);
        let (_home, home) = folder(&[]);
        std::os::unix::fs::symlink(&stick, home.join("link")).unwrap();
        let volume = crate::drive_menu::fake::stick("sdb1", "STICK", stick.to_str());
        let fake = install_fake_drives(&workspace, vcx, vec![volume]);
        for from in [stick.clone(), home.join("link")] {
            // It waits for an answer.
            let (_into, into) = folder(&[("a.txt", b"old".to_vec())]);
            let table = in_archive(&workspace, vcx, &from.join("a.zip"), &into);
            press_on(vcx, &table, "a.txt", "f5");
            press_enter(vcx);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some())
            });
            // The checksum of a file that is in no folder on the disk.
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("alt-h");
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, cx| {
                    let question = ws.conflict_dialog.as_ref().unwrap().read(cx);
                    question.source_hash_digest() == Some(blake3::hash(b"new"))
                })
            });
            let before = drive_notices(&workspace, vcx).len();
            unmount(&workspace, vcx);
            wait_until(vcx, |vcx| drive_notices(&workspace, vcx).len() > before);
            let said = drive_notices(&workspace, vcx).pop().unwrap();
            assert!(
                said.contains("is not unmounted: Duet's Copy operation"),
                "{said}"
            );
            assert!(fake.calls().is_empty(), "{:?}", fake.calls());
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("alt-s");
            jobs_end(&workspace, vcx);
            assert_eq!(read(into.join("a.txt")), "old");
            navigate_panel_to(vcx, &table, home.clone());
            wait_all_closed(&workspace, vcx);
        }
        unmount(&workspace, vcx);
        wait_until(vcx, |_| !fake.calls().is_empty());
    });
}

/// Opens the report of the last job.
fn report(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
) -> Entity<JobReportDialogState> {
    questions_take_keys(vcx);
    workspace.update_in(vcx, |ws, window, cx| {
        let job = ws.queue.snapshot().pop().unwrap();
        ws.open_job_report_dialog(job, window, cx);
    });
    questions_take_keys(vcx);
    job_report_state(workspace, vcx)
}

/// What failed is copied once more, out of the archive it was copied from: not
/// out of another one in its place.
#[gpui::test]
fn a_re_run_reads_the_same_archive(cx: &mut TestAppContext) {
    let settings = "schema_version = 1\n\n[panels]\nauto_refresh = false\n";
    with_configured_workspace(cx, Some(settings), |workspace, vcx, _| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("a.txt", b"one")]))]);
        let (_into, into) = folder(&[]);
        let table = in_archive(&workspace, vcx, &dir.join("a.zip"), &into);
        press_on(vcx, &table, "a.txt", "f5");
        // Nothing is copied over a folder.
        std::fs::create_dir_all(into.join("a.txt/mine")).unwrap();
        vcx.simulate_keystrokes("ctrl-2");
        press_enter(vcx);
        wait_until(vcx, |vcx| !is_open(&workspace, vcx));
        let queue = workspace.read_with(vcx, |ws, _| ws.queue.clone());
        let ended = |job: &duet_ops::Job| matches!(job.state, JobState::Terminal { .. });
        wait_until(vcx, |_| queue.snapshot().iter().all(ended));
        std::fs::remove_dir_all(into.join("a.txt")).unwrap();

        std::fs::rename(dir.join("a.zip"), dir.join("away")).unwrap();
        std::fs::write(dir.join("a.zip"), zip(&[("a.txt", b"other")])).unwrap();
        let dialog = report(&workspace, vcx);
        assert_eq!(dialog.read_with(vcx, |d, _| d.error_lines().len()), 1);
        vcx.simulate_keystrokes("r");
        let said = wait_said(&workspace, vcx);
        let archive = dir.join("a.zip");
        assert_eq!(
            said,
            format!(
                "\u{201c}{}\u{201d} has changed since this job began, so its files could come \
                 from two different versions. Nothing was re-run. You can copy them again from \
                 the panel.",
                archive.display()
            )
        );
        assert_eq!(jobs(&workspace, vcx), 1);
        std::fs::rename(dir.join("away"), &archive).unwrap();
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("r");
        wait_until(vcx, |_| queue.snapshot().len() == 2);
        wait_until(vcx, |_| queue.snapshot().iter().all(ended));
        assert_eq!(read(into.join("a.txt")), "one");
    });
}

/// "Re-run" for a copy that a mistake in Duet stopped: the first job is gone on
/// with, out of its archive, and closed.
#[gpui::test]
fn a_re_run_goes_on_with_a_copy_that_was_left_open(cx: &mut TestAppContext) {
    use duet_ops::{Interrupted, Journal, JournalRecord, NotTaken};
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("a.txt", b"one")]))]);
        let (_into, into) = folder(&[]);
        let table = in_archive(&workspace, vcx, &dir.join("a.zip"), &into);
        press_on(vcx, &table, "a.txt", "f5");
        enter_copies(&workspace, vcx);
        std::fs::remove_file(into.join("a.txt")).unwrap();
        // As if it had stopped before its first step.
        let (queue, state_dir, _) = queue_state_dir_and_handle(&workspace, vcx);
        let mut job = queue.snapshot().pop().unwrap();
        let first = duet_ops::JobId(job.id.0 + 1_000);
        let mut journal = Journal::create(first, &state_dir).unwrap();
        let started = JournalRecord::JobStarted {
            job_id: first,
            started_at: duet_types::Timestamp::new(1, 0),
            plan: (*job.plan).clone(),
            kind: job.kind,
        };
        journal.append(&started).unwrap();
        drop(journal);
        let JobState::Terminal { report, .. } = &mut job.state else {
            unreachable!();
        };
        report.left_open = Some(first);
        report.errors.push(duet_ops::StepFailure {
            step_index: u32::MAX,
            path: None,
            kind: duet_types::ErrorKind::Fatal,
            message: "a mistake".into(),
        });
        questions_take_keys(vcx);
        workspace.update_in(vcx, |ws, window, cx| {
            ws.open_job_report_dialog(job, window, cx)
        });
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("r");
        wait_until(vcx, |_| queue.snapshot().len() == 2);
        jobs_end(&workspace, vcx);
        assert_eq!(read(into.join("a.txt")), "one");
        wait_until_no_draw(vcx, |_| {
            matches!(Interrupted::take(first, &state_dir), Err(NotTaken::Closed))
        });
    });
}

fn unmount(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    workspace.update_in(vcx, |ws, window, cx| {
        let id = duet_platform::mounts::VolumeId::new("sdb1");
        ws.start_drive_action(DriveAction::Unmount, id, "STICK".into(), None, window, cx);
    });
}

/// The dialog, which may hold a job that is ready, goes with its archive.
#[gpui::test]
fn a_dialog_does_not_keep_a_drive(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_stick, stick) = folder(&[("a.zip", zip(&[("a.txt", b"four")]))]);
        let (_into, into) = folder(&[]);
        let volume = crate::drive_menu::fake::stick("sdb1", "STICK", stick.to_str());
        let fake = install_fake_drives(&workspace, vcx, vec![volume]);
        let table = in_archive(&workspace, vcx, &stick.join("a.zip"), &into);
        room::set(Some(1));
        press_on(vcx, &table, "a.txt", "f5");
        press_enter(vcx);
        wait_said(&workspace, vcx);
        let archives = archives(&workspace, vcx);
        unmount(&workspace, vcx);
        wait_until(vcx, |_| !fake.calls().is_empty());
        assert!(archives.table().live().is_empty());
        assert!(!is_open(&workspace, vcx));
    });
}
