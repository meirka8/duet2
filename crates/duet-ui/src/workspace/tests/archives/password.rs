// SPDX-License-Identifier: MIT
//! Encrypted archives (T-6.1.5): when their password is asked for, and where
//! it must never end up.

use std::sync::Mutex;

use duet_widgets::password::PasswordField;
use sevenz_rust2::encoder_options::{AesEncoderOptions, Lzma2Options};
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, Password, SourceReader};

use super::*;

mod keyboard;

use crate::archives::trying_gate;
use crate::file_table::listing_gate;

/// A 7z whose names are encrypted too.
fn sevenz(password: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut w = ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
    w.set_content_methods(vec![
        AesEncoderOptions::new(Password::new(password)).into(),
        Lzma2Options::from_level(1).into(),
    ]);
    w.set_encrypt_header(true);
    let entries = files.iter().map(|(n, _)| ArchiveEntry::new_file(n));
    let data = files
        .iter()
        .map(|(_, d)| SourceReader::new(std::io::Cursor::new(d.to_vec())));
    w.push_archive_entries(entries.collect(), data.collect())
        .unwrap();
    w.finish().unwrap().into_inner()
}

/// `empty.txt`, `mid.bin` and `small.txt`; "password" opens them.
fn aes_zip() -> Vec<u8> {
    let bytes = include_bytes!(
        "../../../../../duet-archive/tests/fixtures/zip/encrypted/7z_aes256_stored.zip"
    );
    bytes.to_vec()
}

/// An archive inside a packed one is read from a temporary copy.
fn use_cache(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> tempfile::TempDir {
    let cache = tempfile::tempdir().unwrap();
    workspace.update(vcx, |ws, cx| {
        let config = duet_vfs::MountTableConfig {
            spill_root: Some(cache.path().join("mounts")),
            ..duet_vfs::MountTableConfig::default()
        };
        let limits = duet_archive::ArchiveLimits::DEFAULT;
        cx.set_global(Archives::new(config, limits, ws.tokio_handle.clone()));
    });
    cache
}

fn is_asked(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
    workspace.read_with(vcx, |ws, _| ws.password_dialog.is_some())
}

/// The user does that after having seen what the last password opened: an Enter
/// right after the one for the password is not for the panel.
fn press_on(vcx: &mut VisualTestContext, table: &Entity<FileTable>, name: &str, key: &str) {
    questions_take_keys(vcx);
    super::press_on(vcx, table, name, key);
}

/// Waits for the question; what it is about.
#[track_caller]
fn wait_asked(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> String {
    wait_until(vcx, |vcx| is_asked(workspace, vcx));
    draw(vcx);
    workspace.read_with(vcx, |ws, cx| {
        ws.password_dialog.as_ref().unwrap().read(cx).about()
    })
}

fn field(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Entity<PasswordField> {
    workspace.read_with(vcx, |ws, cx| {
        let dialog = ws.password_dialog.as_ref().unwrap();
        dialog.read(cx).field().clone()
    })
}

fn is_trying(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
    workspace.read_with(vcx, |ws, cx| {
        let dialog = ws.password_dialog.as_ref();
        dialog.is_some_and(|dialog| dialog.read(cx).is_trying())
    })
}

/// Types `password`, Enter, and waits until it is refused; how.
#[track_caller]
fn refused(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    password: &str,
) -> &'static str {
    vcx.simulate_input(password);
    vcx.simulate_keystrokes("enter");
    wait_until(vcx, |vcx| !is_trying(workspace, vcx));
    assert!(is_asked(workspace, vcx), "{password} was taken");
    let refused = workspace.read_with(vcx, |ws, cx| {
        ws.password_dialog.as_ref().unwrap().read(cx).refused()
    });
    refused.expect("why it was refused")
}

fn give(vcx: &mut VisualTestContext, password: &str) {
    vcx.simulate_input(password);
    vcx.simulate_keystrokes("enter");
}

fn panel_has_the_keyboard(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
    workspace.update_in(vcx, |ws, window, cx| {
        ws.panel_side_with_focus(window, cx).is_some()
    })
}

/// Enter on an archive with encrypted names; wrong first, then right; and
/// never again, in no panel, even after it was closed.
#[gpui::test]
fn an_archive_is_asked_for_its_password_once(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.7z", sevenz("right", &[("n.txt", b"inside")]))]);
        let table = left_at(&workspace, vcx, &dir);
        let archive = dir.join("a.7z");
        press_on(vcx, &table, "a.7z", "enter");
        assert_eq!(wait_asked(&workspace, vcx), archive.to_string_lossy());
        // The Enter that brought it up, still held down.
        vcx.simulate_keystrokes("enter");
        assert!(!is_trying(&workspace, vcx));

        assert_eq!(refused(&workspace, vcx, "wrong"), "Wrong password.");
        let field_ = field(&workspace, vcx);
        assert_eq!(field_.read_with(vcx, |f, _| f.selected()), 0..5);
        // The same one is not tried again.
        vcx.simulate_keystrokes("enter");
        assert!(!is_trying(&workspace, vcx));
        assert_eq!(where_is(vcx, &table), dir.to_string_lossy());
        // What is typed goes over it.
        give(vcx, "right");
        wait_at(vcx, &table, &archive);
        assert_eq!(names(vcx, &table), ["n.txt"]);
        assert!(!is_asked(&workspace, vcx));
        assert!(panel_has_the_keyboard(&workspace, vcx));
        press_on(vcx, &table, "n.txt", "f3");
        wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["inside"]);
        vcx.simulate_keystrokes("escape");

        vcx.simulate_keystrokes("backspace");
        wait_at(vcx, &table, &dir);
        wait_all_closed(&workspace, vcx);
        press_on(vcx, &table, "a.7z", "enter");
        wait_at(vcx, &table, &archive);

        vcx.simulate_keystrokes("tab");
        let right = active_table_on(&workspace, vcx, PanelSide::Right);
        right.update_in(vcx, |t, window, cx| {
            t.navigate_to_path(dir.clone(), window, cx);
        });
        wait_at(vcx, &right, &dir);
        press_on(vcx, &right, "a.7z", "enter");
        wait_at(vcx, &right, &archive);
        assert!(!is_asked(&workspace, vcx));
    });
}

/// Esc while a password is tried: nothing opens, nothing is remembered, and
/// neither Enter nor typing did anything meanwhile.
#[gpui::test]
fn esc_gives_up_a_password_being_tried(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.7z", sevenz("right", &[("n.txt", b"inside")]))]);
        let table = left_at(&workspace, vcx, &dir);
        let archive = dir.join("a.7z");
        press_on(vcx, &table, "a.7z", "enter");
        wait_asked(&workspace, vcx);
        let held = listing_gate::hold(&trying_gate(&archive));
        give(vcx, "right");
        assert!(is_trying(&workspace, vcx));
        vcx.simulate_input("x");
        vcx.simulate_keystrokes("enter backspace");
        let kept = field(&workspace, vcx).read_with(vcx, |f, _| f.read(str::len));
        assert_eq!(kept, 5);
        vcx.simulate_keystrokes("escape");
        assert!(!is_asked(&workspace, vcx));
        assert!(panel_has_the_keyboard(&workspace, vcx));
        drop(held);
        wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
        assert_eq!(where_is(vcx, &table), dir.to_string_lossy());
        assert_eq!(cursor(vcx, &table).as_deref(), Some("a.7z"));
        wait_all_closed(&workspace, vcx);

        press_on(vcx, &table, "a.7z", "enter");
        wait_asked(&workspace, vcx);
        vcx.simulate_keystrokes("escape");
        wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
        assert_eq!(where_is(vcx, &table), dir.to_string_lossy());
    });
}

/// Zip: the names are readable, the contents are not. F3 asks over the
/// viewer; the quick view says so and shows the file once F3 was answered.
#[gpui::test]
fn f3_asks_for_the_password_of_a_file_in_a_zip(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", aes_zip())]);
        let table = left_at(&workspace, vcx, &dir);
        let archive = dir.join("a.zip");
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &archive);
        assert!(!is_asked(&workspace, vcx), "its names are not encrypted");
        let names = names(vcx, &table);
        // The first one is empty.
        let (first, second) = (names[1].clone(), names[2].clone());

        // Given up: back in the panel.
        press_on(vcx, &table, &first, "f3");
        let about = wait_asked(&workspace, vcx);
        assert_eq!(about, archive.join(&first).to_string_lossy());
        vcx.simulate_keystrokes("escape");
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.viewer.is_none())
        });
        assert!(panel_has_the_keyboard(&workspace, vcx));

        vcx.simulate_keystrokes("ctrl-q");
        let quick = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| {
                let viewer = ws.quick_view.as_ref().unwrap().viewer.read(cx);
                (viewer.is_locked(), !viewer.visible_rows().is_empty())
            })
        };
        wait_until_live(vcx, |vcx| {
            draw(vcx);
            quick(vcx) == (true, false)
        });
        assert!(!is_asked(&workspace, vcx), "the cursor only passes");
        // It says what to do, whole in the smallest window.
        vcx.simulate_resize(gpui::size(px(640.), px(480.)));
        draw(vcx);
        let (notice, _) = workspace.read_with(vcx, |ws, cx| {
            ws.quick_view
                .as_ref()
                .unwrap()
                .viewer
                .read(cx)
                .drawn_status()
        });
        assert_eq!(notice, "Password-protected. F3 asks for it.");
        // Nothing is known of it, and nothing is claimed.
        let (size, position) = workspace.read_with(vcx, |ws, cx| {
            let viewer = ws.quick_view.as_ref().unwrap().viewer.read(cx);
            (viewer.size_text(), viewer.position_text())
        });
        assert_eq!((size.as_str(), position.as_str()), ("", ""));

        press_on(vcx, &table, &first, "f3");
        wait_asked(&workspace, vcx);
        assert_eq!(refused(&workspace, vcx, "wrong"), "Wrong password.");
        give(vcx, "password");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        assert!(!is_asked(&workspace, vcx));
        vcx.simulate_keystrokes("escape");
        assert!(panel_has_the_keyboard(&workspace, vcx));
        wait_until_live(vcx, |vcx| {
            draw(vcx);
            quick(vcx) == (false, true)
        });
        press_on(vcx, &table, &second, "f3");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        assert!(!is_asked(&workspace, vcx));
    });
}

/// The viewer went on to an encrypted file: giving up its password leaves
/// the viewer open, and Enter asks again.
#[gpui::test]
fn the_viewer_stays_when_it_only_passed_an_encrypted_file(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", aes_zip())]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &dir.join("a.zip"));
        let names = names(vcx, &table);
        press_on(vcx, &table, &names[0], "f3");
        wait_asked(&workspace, vcx);
        let viewer = workspace.read_with(vcx, |ws, _| ws.viewer.clone().unwrap());
        // As if the first had been readable.
        viewer.update_in(vcx, |viewer, window, cx| {
            viewer.run_command("view.next_file", window, cx);
        });
        let second = dir.join("a.zip").join(&names[1]);
        wait_until(vcx, |vcx| {
            is_asked(&workspace, vcx) && wait_asked(&workspace, vcx) == second.to_string_lossy()
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(workspace.read_with(vcx, |ws, _| ws.viewer.is_some()));
        let status = view_status(&workspace, vcx).unwrap();
        assert!(status.contains("Enter asks for the password"), "{status}");
        vcx.simulate_keystrokes("enter");
        wait_asked(&workspace, vcx);
        give(vcx, "password");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
    });
}

/// One archive in another, each with its own password: one after the other,
/// in one go when the way leads through both.
#[gpui::test]
fn nested_archives_are_asked_for_one_after_the_other(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let _cache = use_cache(&workspace, vcx);
        let inner = sevenz("inner", &[("deep.txt", b"deep")]);
        let outer = sevenz("outer", &[("in.7z", &inner)]);
        let (_dir, dir) = folder(&[("out.7z", outer)]);
        left_at(&workspace, vcx, &dir);
        let (out, inside) = (dir.join("out.7z"), dir.join("out.7z/in.7z"));
        run_line(&workspace, vcx, &format!("cd {}", inside.display()));
        assert_eq!(wait_asked(&workspace, vcx), out.to_string_lossy());
        give(vcx, "outer");
        wait_until(vcx, |vcx| {
            wait_asked(&workspace, vcx) == inside.to_string_lossy()
        });
        assert!(field(&workspace, vcx).read_with(vcx, |f, _| f.is_empty()));
        // The outer one's is not the inner one's.
        assert_eq!(refused(&workspace, vcx, "outer"), "Wrong password.");
        give(vcx, "inner");
        let table = active_table_on(&workspace, vcx, PanelSide::Left);
        wait_at(vcx, &table, &inside);
        assert_eq!(names(vcx, &table), ["deep.txt"]);
        focus_left_panel(&workspace, vcx);
        vcx.simulate_keystrokes("backspace");
        wait_at(vcx, &table, &out);
        press_on(vcx, &table, "in.7z", "enter");
        wait_at(vcx, &table, &inside);
        assert!(!is_asked(&workspace, vcx));
    });
}

/// An archive that took long to open asks nothing in the middle of
/// something else: a notice says how to go on.
#[gpui::test]
fn nobody_is_asked_in_the_middle_of_something_else(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.7z", sevenz("right", &[("n.txt", b"inside")]))]);
        let table = left_at(&workspace, vcx, &dir);
        for elsewhere in ["tab", "f7", "ctrl-`", "ctrl-l"] {
            focus_left_panel(&workspace, vcx);
            let held = listing_gate::hold(&listing_gate::opening(&dir.join("a.7z")));
            press_on(vcx, &table, "a.7z", "enter");
            vcx.simulate_keystrokes(elsewhere);
            drop(held);
            wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
            assert!(!is_asked(&workspace, vcx), "{elsewhere}");
            let notice = last_notice(vcx, &table);
            assert!(
                notice.contains("password-protected. Press Enter"),
                "{notice}"
            );
            vcx.simulate_keystrokes("escape");
            focus_left_panel(&workspace, vcx);
        }
    });
}

/// Another archive in the place of the one whose password is known: tried
/// with that, and asked for when it does not fit. An archive elsewhere is
/// asked for at once.
#[gpui::test]
fn a_password_is_tried_for_the_same_path_only(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let of = |password: &str, name: &str| sevenz(password, &[(name, b"x")]);
        let (_dir, dir) = folder(&[("a.7z", of("one", "n1")), ("b.7z", of("one", "n2"))]);
        let table = left_at(&workspace, vcx, &dir);
        let archive = dir.join("a.7z");
        press_on(vcx, &table, "a.7z", "enter");
        wait_asked(&workspace, vcx);
        give(vcx, "one");
        wait_at(vcx, &table, &archive);
        let leave = |vcx: &mut VisualTestContext| {
            vcx.simulate_keystrokes("backspace");
            wait_at(vcx, &table, &dir);
            wait_all_closed(&workspace, vcx);
        };
        leave(vcx);
        std::fs::write(&archive, of("one", "again")).unwrap();
        press_on(vcx, &table, "a.7z", "enter");
        wait_at(vcx, &table, &archive);
        assert_eq!(names(vcx, &table), ["again"]);
        leave(vcx);
        std::fs::write(&archive, of("two", "other")).unwrap();
        press_on(vcx, &table, "a.7z", "enter");
        wait_asked(&workspace, vcx);
        let why = workspace.read_with(vcx, |ws, cx| {
            ws.password_dialog.as_ref().unwrap().read(cx).refused()
        });
        assert_eq!(
            why,
            Some("The password given before doesn\u{2019}t open it.")
        );
        give(vcx, "two");
        wait_at(vcx, &table, &archive);
        leave(vcx);
        press_on(vcx, &table, "b.7z", "enter");
        let about = wait_asked(&workspace, vcx);
        assert_eq!(about, dir.join("b.7z").to_string_lossy());
    });
}

/// The drive's archive is let go while its password is asked for.
#[gpui::test]
fn the_question_goes_with_what_it_is_for(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.7z", sevenz("right", &[("n.txt", b"inside")]))]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.7z", "enter");
        wait_asked(&workspace, vcx);
        vcx.simulate_input("abc");
        table.update(vcx, |t, cx| t.let_go_of(&[dir.join("a.7z")], cx));
        wait_until(vcx, |vcx| !is_asked(&workspace, vcx));
        assert!(panel_has_the_keyboard(&workspace, vcx));
        // The rest of the password goes nowhere, up to a pause.
        let line = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| ws.command_line.read(cx).value(cx))
        };
        let searched = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, cx| t.quick_search_indicator_text(cx))
        };
        for _ in 0..3 {
            vcx.simulate_input("Zq");
            vcx.executor().advance_clock(Duration::from_millis(500));
        }
        vcx.simulate_keystrokes("enter");
        assert_eq!((line(vcx), searched(vcx)), (String::new(), None));
        vcx.executor().advance_clock(Duration::from_millis(710));
        vcx.simulate_input("n");
        assert!(searched(vcx).is_some() || line(vcx) == "n");
    });
}

/// All that is logged, at every level.
struct Log;

static LOGGED: Mutex<String> = Mutex::new(String::new());

impl tracing::field::Visit for Log {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        LOGGED
            .lock()
            .unwrap()
            .push_str(&format!("{field}={value:?} "));
    }
}

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        span.record(&mut Log);
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        values.record(&mut Log);
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut Log);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Neither a wrong password nor a right one is in a file Duet writes, in a
/// log line, in a notice or in the clipboard.
#[gpui::test]
fn a_password_is_in_nothing_that_duet_writes(cx: &mut TestAppContext) {
    let _ = tracing::subscriber::set_global_default(Log);
    const WRONG: &str = "Wr0ng-Zebra-7731";
    const RIGHT: &str = "R1ght-Okapi-4482";
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[
            ("a.7z", sevenz(RIGHT, &[("n.txt", b"inside")])),
            ("b.txt", b"b".to_vec()),
        ]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.7z", "enter");
        wait_asked(&workspace, vcx);
        refused(&workspace, vcx, WRONG);
        vcx.simulate_input(RIGHT);
        vcx.simulate_keystrokes("alt-s ctrl-a ctrl-c ctrl-x end");
        draw(vcx);
        vcx.simulate_keystrokes("enter");
        wait_at(vcx, &table, &dir.join("a.7z"));
        press_on(vcx, &table, "n.txt", "f3");
        wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["inside"]);
        vcx.simulate_keystrokes("escape");
        run_line(&workspace, vcx, "cd ..");
        wait_at(vcx, &table, &dir);
        workspace.update(vcx, |ws, cx| ws.persist_session(cx));

        let places = ["XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME"];
        let written = || {
            let mut all = Vec::new();
            for place in places {
                let root = PathBuf::from(std::env::var_os(place).unwrap());
                for (path, (_, _, bytes)) in Decoy::read(&root) {
                    all.extend(path.to_string_lossy().bytes());
                    all.extend(bytes);
                }
            }
            all
        };
        let has = |text: &[u8], part: &str| text.windows(part.len()).any(|w| w == part.as_bytes());
        let here = dir.to_string_lossy().into_owned();
        wait_until_no_draw(vcx, |_| has(&written(), &here));
        let notices = workspace.read_with(vcx, |ws, _| ws.told.join("\n"));
        let clipboard = vcx.update(|_, cx| cx.read_from_clipboard()?.text());
        let logged = LOGGED.lock().unwrap().clone();
        assert!(!logged.is_empty());
        for (what, text) in [
            ("files", written()),
            ("log", logged.into_bytes()),
            ("notices", notices.into_bytes()),
            ("notice", last_notice(vcx, &table).into_bytes()),
            ("clipboard", clipboard.unwrap_or_default().into_bytes()),
        ] {
            assert!(!has(&text, WRONG) && !has(&text, RIGHT), "in the {what}");
        }
    });
}

/// No name out of an archive with encrypted names is in a log line: not of
/// what is left out of the listing, nor in an error or a notice.
#[gpui::test]
fn no_encrypted_name_is_logged(cx: &mut TestAppContext) {
    let _ = tracing::subscriber::set_global_default(Log);
    with_workspace(cx, |workspace, vcx| {
        let _cache = use_cache(&workspace, vcx);
        let bad = b"no archive at all".as_slice();
        let archive = |folder: &str| {
            sevenz(
                "right",
                &[
                    (folder, b"x"),
                    ("../HidOkapi-up.txt", b"x"),
                    ("HidOkapi-bad.zip", bad),
                    ("HidOkapi-bad.7z", b"7z\xbc\xaf\x27\x1c and then nothing"),
                ],
            )
        };
        let (_dir, dir) = folder(&[("out.7z", archive("HidOkapi-dir/f.txt"))]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "out.7z", "enter");
        wait_asked(&workspace, vcx);
        give(vcx, "right");
        wait_at(vcx, &table, &dir.join("out.7z"));
        for name in ["HidOkapi-bad.zip", "HidOkapi-bad.7z"] {
            press_on(vcx, &table, name, "enter");
            wait_until_no_draw(vcx, |vcx| last_notice(vcx, &table).contains(name));
        }
        press_on(vcx, &table, "HidOkapi-dir", "enter");
        wait_at(vcx, &table, &dir.join("out.7z/HidOkapi-dir"));
        std::fs::write(dir.join("out.7z"), archive("HidOkapi-new/f.txt")).unwrap();
        vcx.simulate_keystrokes("f2");
        wait_until_no_draw(vcx, |vcx| {
            last_notice(vcx, &table).contains("no longer in the archive")
        });
        let logged = LOGGED.lock().unwrap().clone();
        for said in ["(encrypted name)", "not an archive", "not opened"] {
            assert!(logged.contains(said), "{said}");
        }
        let at = logged.find("HidOkapi");
        let near = at.map(|at| logged[..at].chars().rev().take(200).collect::<String>());
        let near = near.map(|near| near.chars().rev().collect::<String>());
        assert_eq!(near, None);
    });
}
