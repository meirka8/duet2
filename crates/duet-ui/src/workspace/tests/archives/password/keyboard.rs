// SPDX-License-Identifier: MIT
//! What is typed as a password goes into its field and nowhere else, and the
//! keyboard goes back to where it was.

use super::*;
use crate::viewer::worker::{Unproven, check_gate, checking_gate};

fn line(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> (String, usize) {
    workspace.read_with(vcx, |ws, cx| {
        let line = ws.command_line.read(cx);
        (line.value(cx), line.history_len())
    })
}

fn typed(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> String {
    field(workspace, vcx).read_with(vcx, |field, _| field.read(str::to_string))
}

fn field_has_the_keyboard(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
    draw(vcx);
    let field = field(workspace, vcx);
    vcx.update(|window, cx| field.focus_handle(cx).is_focused(window))
}

/// Whether `what` is in a file Duet wrote.
fn is_written(what: &str) -> bool {
    ["XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME"]
        .iter()
        .flat_map(|place| Decoy::read(&PathBuf::from(std::env::var_os(place).unwrap())))
        .any(|(path, (_, _, bytes))| {
            path.to_string_lossy().contains(what)
                || bytes.windows(what.len()).any(|w| w == what.as_bytes())
        })
}

/// The keys that move the focus, then the password and Enter: it is typed
/// into the field, and is in no command line and no history.
#[gpui::test]
fn no_key_takes_a_password_out_of_its_field(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[
            ("a.7z", sevenz("Zq7x", &[("n.txt", b"inside")])),
            ("b.txt", b"b".to_vec()),
        ]);
        let table = left_at(&workspace, vcx, &dir);
        for key in [
            "tab",
            "shift-tab",
            "ctrl-`",
            "alt-f8",
            "alt-down",
            "ctrl-o",
            "ctrl-l",
            "ctrl-shift-p",
            "alt-f1",
        ] {
            press_on(vcx, &table, "a.7z", "enter");
            wait_asked(&workspace, vcx);
            vcx.simulate_keystrokes(key);
            assert!(field_has_the_keyboard(&workspace, vcx), "{key}");
            vcx.simulate_input("Zq7");
            assert_eq!(typed(&workspace, vcx), "Zq7", "{key}");
            assert_eq!(line(&workspace, vcx), (String::new(), 0), "{key}");
            vcx.simulate_keystrokes("escape");
            wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
            assert!(panel_has_the_keyboard(&workspace, vcx), "{key}");
        }
        press_on(vcx, &table, "a.7z", "enter");
        wait_asked(&workspace, vcx);
        vcx.simulate_keystrokes("tab");
        give(vcx, "Zq7x");
        wait_at(vcx, &table, &dir.join("a.7z"));
        assert_eq!(line(&workspace, vcx), (String::new(), 0));
        assert!(!is_written("Zq7x"));
    });
}

/// `cd` and the path bar are asked where they were typed; not once something
/// else was typed there since.
fn typed_path(key: &str, path: &str, typed_on: bool, cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.7z", sevenz("right", &[("n.txt", b"inside")]))]);
        let table = left_at(&workspace, vcx, &dir);
        focus_left_panel(&workspace, vcx);
        let held = listing_gate::hold(&listing_gate::opening(&dir.join("a.7z")));
        vcx.simulate_keystrokes(key);
        draw(vcx);
        vcx.simulate_keystrokes("end");
        vcx.simulate_input(path);
        press_enter(vcx);
        wait_until_no_draw(vcx, |vcx| table.read_with(vcx, |t, _| t.is_opening()));
        if typed_on {
            vcx.simulate_input("rm");
            drop(held);
            wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
            assert!(!is_asked(&workspace, vcx));
            let notice = last_notice(vcx, &table);
            let told = workspace.read_with(vcx, |ws, _| ws.told.join("\n"));
            let bar = workspace.read_with(vcx, |ws, cx| {
                let bar = ws.path_bar.as_ref()?.read(cx);
                bar.error().map(str::to_string)
            });
            let said = [notice, told, bar.unwrap_or_default()].join("\n");
            // The archive is not in the panel to press Enter on.
            let how = "password-protected. Enter its path again";
            assert!(said.contains(how), "{said}");
            return;
        }
        drop(held);
        wait_asked(&workspace, vcx);
        assert!(field_has_the_keyboard(&workspace, vcx));
        vcx.simulate_keystrokes("escape");
        run_until_idle(vcx);
        assert!(!is_asked(&workspace, vcx));
        assert!(
            !panel_has_the_keyboard(&workspace, vcx),
            "back where it was"
        );
    });
}

#[gpui::test]
fn a_cd_is_asked_about_in_the_command_line(cx: &mut TestAppContext) {
    typed_path("ctrl-`", "cd a.7z", false, cx);
}

#[gpui::test]
fn a_cd_is_not_asked_about_in_the_next_line(cx: &mut TestAppContext) {
    typed_path("ctrl-`", "cd a.7z", true, cx);
}

#[gpui::test]
fn a_path_is_asked_about_in_the_path_bar(cx: &mut TestAppContext) {
    typed_path("ctrl-l", "/a.7z", false, cx);
}

#[gpui::test]
fn a_path_typed_on_is_not_asked_about(cx: &mut TestAppContext) {
    typed_path("ctrl-l", "/a.7z", true, cx);
}

/// While the password is checked, a job's question comes up over the dialog,
/// or the list of jobs: it keeps the keyboard when the dialog closes, and
/// gives it to the panel.
#[gpui::test]
fn what_lies_over_the_dialog_keeps_the_keyboard(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let archive = || sevenz("right", &[("n.txt", b"inside")]);
        let (_dir, dir) = folder(&[("a.7z", archive()), ("b.7z", archive())]);
        for (over, name) in [(Layer::Conflict, "a.7z"), (Layer::OperationManager, "b.7z")] {
            let archive = dir.join(name);
            let table = left_at(&workspace, vcx, &dir);
            press_on(vcx, &table, name, "enter");
            wait_asked(&workspace, vcx);
            let held = listing_gate::hold(&trying_gate(&archive));
            give(vcx, "right");
            wait_until(vcx, |vcx| is_trying(&workspace, vcx));
            workspace.update_in(vcx, |ws, window, cx| match over {
                Layer::Conflict => {
                    let at = |p| crate::file_table::local_vpath(Path::new(p)).unwrap();
                    let (response_tx, answer) = std::sync::mpsc::channel();
                    std::mem::forget(answer);
                    let request = ConflictRequest {
                        prompt: sample_conflict_prompt(at("/one"), at("/two"), 1, 2),
                        response_tx,
                    };
                    ws.open_conflict_dialog_deferred(request, cx);
                }
                _ => ws.open_operation_manager(window, cx),
            });
            draw(vcx);
            let has_it = |vcx: &mut VisualTestContext| {
                draw(vcx);
                vcx.update(|window, _| over.has_the_keyboard(window))
            };
            assert!(has_it(vcx), "{over:?}");
            // A click into it does not reach the dialog under it.
            let corner = gpui::point(px(5.), px(5.));
            if over == Layer::Conflict {
                vcx.simulate_click(corner, gpui::Modifiers::none());
                assert!(is_asked(&workspace, vcx), "{over:?}");
            }
            drop(held);
            wait_at(vcx, &table, &archive);
            assert!(!is_asked(&workspace, vcx), "{over:?}");
            assert!(has_it(vcx), "{over:?} lost it");
            vcx.executor().advance_clock(Duration::from_millis(310));
            vcx.simulate_keystrokes("escape");
            draw(vcx);
            assert!(!workspace.read_with(vcx, |ws, _| ws.is_covered()));
            assert!(panel_has_the_keyboard(&workspace, vcx), "{over:?}");
        }
    });
}

/// What the dialog says: that the outer password was right, what Enter does,
/// and that a paste was not taken.
#[gpui::test]
fn the_dialog_says_what_is_going_on(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let _cache = use_cache(&workspace, vcx);
        let inner = sevenz("two", &[("deep.txt", b"deep")]);
        let (_dir, dir) = folder(&[
            ("out.7z", sevenz("one", &[("in.7z", &inner)])),
            ("z.zip", aes_zip()),
        ]);
        let table = left_at(&workspace, vcx, &dir);
        let said = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| {
                let dialog = ws.password_dialog.as_ref().unwrap().read(cx);
                (dialog.told(), dialog.refused(), dialog.hint_for_test())
            })
        };
        let paste = |vcx: &mut VisualTestContext, len: usize| {
            let text = gpui::ClipboardItem::new_string("w".repeat(len));
            vcx.update(|_, cx| cx.write_to_clipboard(text));
            vcx.simulate_keystrokes("ctrl-v");
        };
        workspace.update_in(vcx, |ws, window, cx| {
            let to = dir.join("out.7z/in.7z");
            ws.go_to_typed_path(PanelSide::Left, to, |_, _, _| {}, window, cx);
        });
        wait_asked(&workspace, vcx);
        assert_eq!(said(vcx).0, None);
        assert!(said(vcx).2.starts_with("Enter to open"));
        paste(vcx, 513);
        assert_eq!(said(vcx).1, Some("Too long for a password."));
        assert_eq!(typed(&workspace, vcx), "");
        give(vcx, "one");
        wait_until(vcx, |vcx| said(vcx).0.is_some());
        let told = "That password was right. \u{201c}in.7z\u{201d} has one of its own.";
        assert_eq!(said(vcx).0.as_deref(), Some(told));
        assert_eq!(said(vcx).1, None);

        assert!(vcx.debug_bounds("caps-lock-on").is_none());
        vcx.simulate_capslock_change(true);
        draw(vcx);
        assert!(vcx.debug_bounds("caps-lock-on").is_some());
        vcx.simulate_keystrokes("escape");
        wait_until_no_draw(vcx, |vcx| settled(vcx, &table));

        press_on(vcx, &table, "z.zip", "enter");
        wait_at(vcx, &table, &dir.join("z.zip"));
        press_on(vcx, &table, "small.txt", "f3");
        wait_asked(&workspace, vcx);
        assert!(said(vcx).2.starts_with("Enter to view"));
    });
}

/// ZipCrypto, which checks a password by one byte: `also` passes that check
/// of a file that `password` opens.
struct Cipher([u32; 3]);

impl Cipher {
    fn new(password: &str) -> Cipher {
        let mut cipher = Cipher([0x1234_5678, 0x2345_6789, 0x3456_7890]);
        password.bytes().for_each(|b| cipher.update(b));
        cipher
    }

    fn crc(crc: u32, byte: u8) -> u32 {
        (0..8).fold(crc ^ u32::from(byte), |c, _| match c & 1 {
            1 => (c >> 1) ^ 0xedb8_8320,
            _ => c >> 1,
        })
    }

    fn update(&mut self, plain: u8) {
        let k = &mut self.0;
        k[0] = Self::crc(k[0], plain);
        k[1] = k[1]
            .wrapping_add(k[0] & 0xff)
            .wrapping_mul(134_775_813)
            .wrapping_add(1);
        k[2] = Self::crc(k[2], (k[1] >> 24) as u8);
    }

    fn stream(&self) -> u8 {
        let t = (self.0[2] | 2) & 0xffff;
        ((t * (t ^ 1)) >> 8) as u8
    }

    fn encrypt(&mut self, plain: u8) -> u8 {
        let byte = plain ^ self.stream();
        self.update(plain);
        byte
    }

    fn decrypt(&mut self, byte: u8) -> u8 {
        let plain = byte ^ self.stream();
        self.update(plain);
        plain
    }
}

fn weak_zip(files: &[(&str, &[u8], &str, Option<&str>)]) -> Vec<u8> {
    let (mut out, mut directory) = (Vec::new(), Vec::new());
    for (name, data, password, also) in files {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let crc = crc.sum();
        let check = (crc >> 24) as u8;
        let body = (0u32..)
            .find_map(|n| {
                let mut head = [7u8; 12];
                head[..4].copy_from_slice(&n.to_le_bytes());
                head[11] = check;
                let mut cipher = Cipher::new(password);
                let mut body: Vec<u8> = head.iter().map(|b| cipher.encrypt(*b)).collect();
                if let Some(also) = also {
                    let mut other = Cipher::new(also);
                    let last = body.iter().map(|b| other.decrypt(*b)).last();
                    last.filter(|last| *last == check)?;
                }
                body.extend(data.iter().map(|b| cipher.encrypt(*b)));
                Some(body)
            })
            .unwrap();
        let at = out.len() as u32;
        let mut common = Vec::new();
        for x in [20u16, 1 | 1 << 11, 0, 0x1883, 0x5022] {
            common.extend(x.to_le_bytes());
        }
        for x in [crc, body.len() as u32, data.len() as u32] {
            common.extend(x.to_le_bytes());
        }
        for x in [name.len() as u16, 0] {
            common.extend(x.to_le_bytes());
        }
        out.extend(b"PK\x03\x04");
        out.extend(&common);
        out.extend(name.as_bytes());
        out.extend(&body);
        directory.extend(b"PK\x01\x02");
        directory.extend((3u16 << 8 | 20).to_le_bytes());
        directory.extend(&common);
        directory.extend([0u8; 6]);
        directory.extend((0o100_644_u32 << 16).to_le_bytes());
        directory.extend(at.to_le_bytes());
        directory.extend(name.as_bytes());
    }
    let (at, len) = (out.len() as u32, directory.len() as u32);
    let count = (files.len() as u16).to_le_bytes();
    out.extend(directory);
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend(count);
    out.extend(count);
    out.extend(len.to_le_bytes());
    out.extend(at.to_le_bytes());
    out.extend([0, 0]);
    out
}

/// A password that is remembered passes the quick check of a file with
/// another one: nothing of the noise is shown, the right one is asked for.
#[gpui::test]
fn a_remembered_password_shows_no_noise(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        const TEXT: &[u8] = b"The quick brown fox says 12345.\n";
        let big = TEXT.repeat((3 << 20) / TEXT.len());
        let archive = weak_zip(&[
            ("a.txt", b"first file\n", "one", None),
            ("b.txt", &big, "two", Some("one")),
        ]);
        let (_dir, dir) = folder(&[("m.zip", archive)]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "m.zip", "enter");
        wait_at(vcx, &table, &dir.join("m.zip"));
        press_on(vcx, &table, "a.txt", "f3");
        wait_asked(&workspace, vcx);
        give(vcx, "one");
        wait_until(vcx, |vcx| {
            viewed(&workspace, vcx)
                .first()
                .is_some_and(|l| l == "first file")
        });
        vcx.simulate_keystrokes("escape");

        press_on(vcx, &table, "b.txt", "f3");
        wait_until(vcx, |vcx| {
            assert!(viewed(&workspace, vcx).is_empty(), "noise");
            is_asked(&workspace, vcx)
        });
        draw(vcx);
        assert!(viewed(&workspace, vcx).is_empty());
        give(vcx, "two");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        assert!(viewed(&workspace, vcx)[0].starts_with("The quick brown fox"));
    });
}

/// Too large to be read through beforehand: once its end is looked at and
/// says that the password was wrong, the noise goes and the right one is asked
/// for.
#[gpui::test]
fn noise_found_out_late_goes_and_the_password_is_asked_for(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        const LINE: &[u8] = b"The quick brown fox says 12345.\n";
        // (More than a chunk over what is read before anything is shown.)
        let big = LINE.repeat((20 << 20) / LINE.len());
        let archive = weak_zip(&[
            ("a.txt", b"first file\n", "one", None),
            ("late.txt", &big, "two", Some("one")),
        ]);
        let (_dir, dir) = folder(&[("m.zip", archive)]);
        let _unchecked = listing_gate::hold(&check_gate("late.txt"));
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "m.zip", "enter");
        wait_at(vcx, &table, &dir.join("m.zip"));
        press_on(vcx, &table, "late.txt", "f3");
        wait_asked(&workspace, vcx);
        give(vcx, "one");
        let viewer = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, _| ws.viewer.clone().unwrap())
        };
        wait_until(vcx, |vcx| {
            !is_asked(&workspace, vcx) && !viewer(vcx).read_with(vcx, |v, _| v.is_locked())
        });
        // Its beginning is there without the end being looked at.
        wait_until(vcx, |vcx| {
            assert!(!is_asked(&workspace, vcx));
            !viewed(&workspace, vcx).is_empty()
        });
        vcx.simulate_keystrokes("ctrl-end");
        wait_asked(&workspace, vcx);
        draw(vcx);
        assert!(viewed(&workspace, vcx).is_empty());
        // The file was on screen: giving the password up leaves the viewer.
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(!is_asked(&workspace, vcx));
        let status = view_status(&workspace, vcx).expect("the viewer is open");
        assert!(status.contains("Enter asks for the password"), "{status}");
        vcx.simulate_keystrokes("enter");
        wait_asked(&workspace, vcx);
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(view_status(&workspace, vcx).is_some());
        // The next one is for the viewer.
        vcx.simulate_keystrokes("escape");
        assert!(workspace.read_with(vcx, |ws, _| ws.viewer.is_none()));
        press_on(vcx, &table, "late.txt", "f3");
        wait_asked(&workspace, vcx);
        give(vcx, "two");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        assert!(viewed(&workspace, vcx)[0].starts_with("The quick brown fox"));
    });
}

/// Ctrl+End right after the password: while that is tried, and before the file
/// is open. It is shown at its end then.
#[gpui::test]
fn a_jump_right_after_the_password_is_made(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let text: String = (0..1_500_000).map(|n| format!("line {n}\n")).collect();
        let archive = weak_zip(&[("a.txt", text.as_bytes(), "one", None)]);
        let (_dir, dir) = folder(&[("m.zip", archive.clone()), ("n.zip", archive)]);
        let table = left_at(&workspace, vcx, &dir);
        for (name, is_tried) in [("m.zip", true), ("n.zip", false)] {
            press_on(vcx, &table, name, "enter");
            wait_at(vcx, &table, &dir.join(name));
            press_on(vcx, &table, "a.txt", "f3");
            wait_asked(&workspace, vcx);
            give(vcx, "one");
            if is_tried {
                assert!(is_trying(&workspace, vcx), "too fast for this test");
            } else {
                wait_until(vcx, |vcx| !is_asked(&workspace, vcx));
                assert!(viewed(&workspace, vcx).is_empty());
            }
            vcx.simulate_keystrokes("ctrl-end");
            wait_until(vcx, |vcx| {
                viewed(&workspace, vcx).last().map(String::as_str) == Some("line 1499999")
            });
            vcx.simulate_keystrokes("escape");
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("backspace");
            wait_at(vcx, &table, &dir);
        }
    });
}

/// Ctrl+End finds out that the password was wrong: with the right one the file
/// is shown at its end.
#[gpui::test]
fn a_jump_that_shows_the_password_was_wrong_is_made_with_the_right_one(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let text: String = (0..1_800_000).map(|n| format!("line {n}\n")).collect();
        assert!(text.len() > 20 << 20);
        let archive = weak_zip(&[
            ("a.txt", b"first file\n", "one", None),
            ("jump-late.txt", text.as_bytes(), "two", Some("one")),
        ]);
        let (_dir, dir) = folder(&[("m.zip", archive)]);
        let _unchecked = listing_gate::hold(&check_gate("jump-late.txt"));
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "m.zip", "enter");
        wait_at(vcx, &table, &dir.join("m.zip"));
        press_on(vcx, &table, "jump-late.txt", "f3");
        wait_asked(&workspace, vcx);
        give(vcx, "one");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        assert_ne!(viewed(&workspace, vcx)[0], "line 0", "noise");
        vcx.simulate_keystrokes("ctrl-end");
        wait_asked(&workspace, vcx);
        assert!(viewed(&workspace, vcx).is_empty());
        questions_take_keys(vcx);
        give(vcx, "two");
        wait_until(vcx, |vcx| {
            viewed(&workspace, vcx).last().map(String::as_str) == Some("line 1799999")
        });
    });
}

/// Until the end of a large file was read, the viewer says that its password
/// isn't confirmed. It reads on by itself: a wrong one is found out with no
/// key pressed, and with the right one the line goes. The quick view, which
/// reads no more than it needs, leaves the line there.
#[gpui::test]
fn a_password_not_confirmed_yet_is_said_and_checked(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        // Bytes, which nothing else reads to the end; more than a chunk over
        // what is read before anything is shown.
        let big = [0u8, 0, 0, 1, 0xff, 0xff, 0x80].repeat((24 << 20) / 7);
        let archive = weak_zip(&[
            ("a.txt", b"first file\n", "one", None),
            ("big.bin", &big, "two", Some("one")),
        ]);
        let (_dir, dir) = folder(&[("m.zip", archive)]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "m.zip", "enter");
        wait_at(vcx, &table, &dir.join("m.zip"));
        press_on(vcx, &table, "a.txt", "f3");
        wait_asked(&workspace, vcx);
        give(vcx, "one");
        wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["first file"]);
        let unproven = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| ws.viewer.as_ref()?.read(cx).unproven())
        };
        assert_eq!(unproven(vcx), None, "all of it was read");
        vcx.simulate_keystrokes("escape");

        let held = listing_gate::hold(&check_gate("big.bin"));
        press_on(vcx, &table, "big.bin", "f3");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        assert_eq!(unproven(vcx), Some(Unproven::Checking));
        assert!(!is_asked(&workspace, vcx));
        drop(held);
        wait_asked(&workspace, vcx);
        assert!(viewed(&workspace, vcx).is_empty(), "noise");
        assert_eq!(unproven(vcx), None);

        let held = listing_gate::hold(&check_gate("big.bin"));
        give(vcx, "two");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        let row = viewed(&workspace, vcx).swap_remove(0);
        assert!(row.contains("00 00 00 01 FF FF 80"), "{row}");
        assert_eq!(unproven(vcx), Some(Unproven::Checking));
        // The line is there beside the keys.
        draw(vcx);
        let status = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| {
                ws.viewer.as_ref().unwrap().read(cx).drawn_status()
            })
        };
        let (notice, keys) = status(vcx);
        assert_eq!(notice, Unproven::Checking.message());
        assert!(keys.starts_with("Esc close \u{b7} Ctrl+F find"), "{keys}");
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        draw(vcx);
        let (notice, fewer) = status(vcx);
        assert_eq!(notice, Unproven::Checking.message());
        assert!(fewer.len() < keys.len() && keys.starts_with(&fewer));

        // In the quick view, which reads no more, it stays; and is whole.
        vcx.simulate_keystrokes("escape");
        press_on(vcx, &table, "big.bin", "ctrl-q");
        let quick = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| {
                let viewer = ws.quick_view.as_ref()?.viewer.read(cx);
                let is_shown = !viewer.visible_rows().is_empty();
                is_shown.then(|| (viewer.unproven(), viewer.drawn_status().0))
            })
        };
        let left = Some(Unproven::QuickView);
        wait_until_live(vcx, |vcx| quick(vcx).is_some_and(|(why, _)| why == left));
        draw(vcx);
        assert_eq!(quick(vcx).unwrap().1, Unproven::QuickView.message());
        vcx.simulate_keystrokes("ctrl-q");

        press_on(vcx, &table, "big.bin", "f3");
        wait_until(vcx, |vcx| unproven(vcx) == Some(Unproven::Checking));
        drop(held);
        wait_until(vcx, |vcx| unproven(vcx).is_none());
        assert!(!viewed(&workspace, vcx).is_empty());
        vcx.simulate_keystrokes("escape");

        // It is not checked again as long as the archive is open.
        let _held = listing_gate::hold(&check_gate("big.bin"));
        press_on(vcx, &table, "big.bin", "f3");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        assert_eq!(unproven(vcx), None);
        vcx.simulate_keystrokes("escape");
        press_on(vcx, &table, "big.bin", "ctrl-q");
        wait_until_live(vcx, |vcx| quick(vcx).is_some());
        draw(vcx);
        assert_eq!(quick(vcx).unwrap(), (None, String::new()));
        vcx.simulate_keystrokes("ctrl-q");

        // Opened again it is another archive.
        vcx.simulate_keystrokes("backspace");
        wait_at(vcx, &table, &dir);
        wait_all_closed(&workspace, vcx);
        press_on(vcx, &table, "m.zip", "enter");
        wait_at(vcx, &table, &dir.join("m.zip"));
        press_on(vcx, &table, "big.bin", "f3");
        wait_until(vcx, |vcx| unproven(vcx) == Some(Unproven::Checking));
    });
}

/// Packed with so large a dictionary that there is memory for one decoder at a
/// time: the check goes on with the view's, gives way when the view needs one,
/// and is made in the end.
#[gpui::test]
fn a_password_is_checked_where_memory_is_short(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        // The check stops after half of it, which is further than what is
        // read before anything is shown. (Over 64 MiB in all, the archive
        // would be taken for a decompression bomb.)
        let big = [0u8, 0, 0, 1, 0xff, 0xff, 0x80].repeat((40 << 20) / 7);
        let (_dir, dir) = folder(&[(
            "m.7z",
            sevenz("two", &[("a.bin", &big[..20 << 20]), ("big.bin", &big)]),
        )]);
        let table = left_at(&workspace, vcx, &dir);
        let format = duet_archive::sevenz::SevenZFormat {
            decoder_memory: 1,
            ..Default::default()
        };
        let limits = duet_archive::ArchiveLimits::DEFAULT;
        let provider = duet_archive::ArchiveProvider::new(format, limits);
        archives(&workspace, vcx)
            .table()
            .register_provider(Arc::new(provider))
            .unwrap();
        press_on(vcx, &table, "m.7z", "enter");
        wait_asked(&workspace, vcx);
        give(vcx, "two");
        wait_at(vcx, &table, &dir.join("m.7z"));
        let unproven = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| ws.viewer.as_ref()?.read(cx).unproven())
        };

        // Only opened: the view keeps no memory from the check.
        press_on(vcx, &table, "a.bin", "f3");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        wait_until(vcx, |vcx| unproven(vcx) != Some(Unproven::Checking));
        assert_eq!(unproven(vcx), None);
        vcx.simulate_keystrokes("escape");

        let held = listing_gate::hold(&checking_gate("big.bin"));
        press_on(vcx, &table, "big.bin", "f3");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        assert_eq!(unproven(vcx), Some(Unproven::Checking));
        let start = viewed(&workspace, vcx);
        std::thread::sleep(Duration::from_millis(500));
        vcx.simulate_keystrokes("ctrl-end");
        wait_until(vcx, |vcx| viewed(&workspace, vcx) != start);
        let status = workspace.read_with(vcx, |ws, cx| {
            let viewer = ws.viewer.as_ref().unwrap().read(cx);
            viewer.status().map(str::to_string)
        });
        assert_eq!((unproven(vcx), status), (Some(Unproven::Checking), None));
        drop(held);
        wait_until(vcx, |vcx| unproven(vcx) != Some(Unproven::Checking));
        assert_eq!(unproven(vcx), None);
        assert!(!viewed(&workspace, vcx).is_empty());
    });
}

/// With all it can say and a long path, the dialog is whole in the smallest
/// window; the path gives way, and scrolls.
#[gpui::test]
fn the_dialog_is_whole_in_the_smallest_window(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let _cache = use_cache(&workspace, vcx);
        let long = |letter: &str, end: &str| format!("{}{end}", format!("{letter} ").repeat(100));
        let inner = sevenz("two", &[("deep.txt", b"deep")]);
        let name = long("i", "n.7z");
        let outer = long("o", "t.7z");
        let (_dir, top) = folder(&[]);
        let dir = top.join(long("d", "r")).join(long("e", "r"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(&outer), sevenz("one", &[(&name, &inner)])).unwrap();
        left_at(&workspace, vcx, &dir);
        workspace.update_in(vcx, |ws, window, cx| {
            let to = dir.join(&outer).join(&name);
            ws.go_to_typed_path(PanelSide::Left, to, |_, _, _| {}, window, cx);
        });
        wait_asked(&workspace, vcx);
        let whole = |vcx: &mut VisualTestContext, what: &str| {
            draw(vcx);
            let at = |vcx: &mut VisualTestContext, what| vcx.debug_bounds(what).expect("drawn");
            let card = at(vcx, "password-dialog-card");
            let hint = at(vcx, "password-hint");
            let path = at(vcx, "password-path");
            assert!(card.bottom() <= px(420.), "{what}: {card:?}");
            assert!(hint.bottom() < card.bottom(), "{what}: {hint:?} {card:?}");
            assert!(path.size.height >= px(18.), "{what}: {path:?}");
            let cancel = at(vcx, "cancel-password");
            assert!(cancel.top() > path.bottom() && cancel.bottom() <= hint.top());
        };
        vcx.simulate_resize(gpui::size(px(640.), px(420.)));
        whole(vcx, "asked");
        give(vcx, "one");
        let told = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| {
                let dialog = ws.password_dialog.as_ref().unwrap().read(cx);
                (dialog.told().is_some(), dialog.refused().is_some())
            })
        };
        wait_until(vcx, |vcx| told(vcx) == (true, false));
        vcx.simulate_capslock_change(true);
        give(vcx, "no");
        wait_until(vcx, |vcx| told(vcx) == (true, true));
        whole(vcx, "refused");
        assert!(vcx.debug_bounds("caps-lock-on").is_some());
    });
}

/// No name out of an archive with encrypted names is in `session.json`, nor
/// one out of an archive in it.
#[gpui::test]
fn encrypted_names_are_not_in_the_session(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let _cache = use_cache(&workspace, vcx);
        let inner = zip(&[("Secret-Zq8.txt", b"x")]);
        let (_dir, dir) = folder(&[("out.7z", sevenz("right", &[("In-Zq5.zip", &inner)]))]);
        let table = left_at(&workspace, vcx, &dir);
        let saved = |vcx: &mut VisualTestContext| {
            workspace.update(vcx, |ws, cx| ws.persist_session(cx));
            let left = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
            let tab = left.read_with(vcx, |panel, cx| panel.snapshot(cx).tabs.remove(0));
            assert_eq!(tab.cursor_name.as_deref(), Some("out.7z"));
            // F8 still asks about the whole archive.
            assert_eq!(tab.cursor_moved_from.as_deref(), Some("out.7z/\u{2026}"));
        };
        press_on(vcx, &table, "out.7z", "enter");
        wait_asked(&workspace, vcx);
        give(vcx, "right");
        wait_at(vcx, &table, &dir.join("out.7z"));
        questions_take_keys(vcx);
        table.update(vcx, |t, cx| t.select_file_by_name("In-Zq5.zip", cx));
        saved(vcx);
        wait_until_no_draw(vcx, |_| is_written("out.7z/\u{2026}"));
        press_on(vcx, &table, "In-Zq5.zip", "enter");
        wait_at(vcx, &table, &dir.join("out.7z/In-Zq5.zip"));
        table.update(vcx, |t, cx| t.select_file_by_name("Secret-Zq8.txt", cx));
        saved(vcx);
        // Up and out of all of it at once, with the cursor on a file in it.
        vcx.simulate_keystrokes("ctrl-b");
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.fed_listing().is_some())
        });
        table.update(vcx, |t, cx| t.select_file_by_name("Secret-Zq8.txt", cx));
        workspace.update_in(vcx, |ws, window, cx| {
            ws.navigate_panel_to_path(PanelSide::Left, dir.clone(), window, cx);
        });
        wait_at(vcx, &table, &dir);
        let why = table.read_with(vcx, |t, cx| t.cursor_why(cx)).join(" ");
        assert!(why.contains("inside \u{201c}out.7z\u{201d}"), "{why}");
        saved(vcx);
        let here = dir.join("other");
        std::fs::create_dir(&here).unwrap();
        // The writer has come past it once this is there.
        workspace.update_in(vcx, |ws, window, cx| {
            ws.navigate_panel_to_path(PanelSide::Right, here.clone(), window, cx);
        });
        let here = here.to_string_lossy().into_owned();
        wait_until_no_draw(vcx, |vcx| {
            workspace.update(vcx, |ws, cx| ws.persist_session(cx));
            is_written(&here)
        });
        assert!(!is_written("Zq5") && !is_written("Zq8"));
    });
}

/// The longest password against a high work factor: Esc gives the panel
/// back at once.
#[gpui::test]
fn esc_does_not_wait_for_a_dear_key(cx: &mut TestAppContext) {
    let mut w = ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
    let mut aes = AesEncoderOptions::new(Password::new("right"));
    aes.num_cycles_power = 22;
    w.set_content_methods(vec![aes.into()]);
    w.set_encrypt_header(true);
    let data = SourceReader::new(std::io::Cursor::new(b"x".to_vec()));
    w.push_archive_entries(vec![ArchiveEntry::new_file("n")], vec![data])
        .unwrap();
    let archive = w.finish().unwrap().into_inner();
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("dear.7z", archive)]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "dear.7z", "enter");
        wait_asked(&workspace, vcx);
        let text = gpui::ClipboardItem::new_string("w".repeat(512));
        vcx.update(|_, cx| cx.write_to_clipboard(text));
        vcx.simulate_keystrokes("ctrl-v enter");
        std::thread::sleep(Duration::from_millis(200));
        vcx.run_until_parked();
        assert!(is_trying(&workspace, vcx));
        let start = Instant::now();
        vcx.simulate_keystrokes("escape");
        assert!(!is_asked(&workspace, vcx));
        assert!(panel_has_the_keyboard(&workspace, vcx));
        wait_all_closed(&workspace, vcx);
        assert!(
            start.elapsed() < Duration::from_millis(1500),
            "{:?}",
            start.elapsed()
        );
    });
}

/// Nor is one there from a folder a tab is locked at, once the tab shows
/// another folder or archive and has that one open no more.
#[gpui::test]
fn a_locked_tab_keeps_encrypted_names_to_itself(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[
            ("out.7z", sevenz("right", &[("Zq5-dir/Zq5.txt", b"x")])),
            ("plain.zip", zip(&[("p.txt", b"x")])),
        ]);
        std::fs::create_dir(dir.join("elsewhere")).unwrap();
        let table = left_at(&workspace, vcx, &dir);
        let left = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        let saved = |vcx: &mut VisualTestContext, at: &str| {
            let tab = left.read_with(vcx, |panel, cx| panel.snapshot(cx).tabs.remove(0));
            assert_eq!((&tab.dir, tab.lock_dir_change), (&dir, true), "{at}");
            assert_eq!(tab.cursor_name.as_deref(), Some("out.7z"), "{at}");
            let from = tab.cursor_moved_from.as_deref();
            assert_eq!(from, Some("out.7z/\u{2026}"), "{at}");
        };
        press_on(vcx, &table, "out.7z", "enter");
        wait_asked(&workspace, vcx);
        give(vcx, "right");
        wait_at(vcx, &table, &dir.join("out.7z"));
        questions_take_keys(vcx);
        press_on(vcx, &table, "Zq5-dir", "enter");
        wait_at(vcx, &table, &dir.join("out.7z/Zq5-dir"));
        left.update(vcx, |panel, cx| panel.toggle_lock_dir_change(cx));
        saved(vcx, "there");
        for (at, archive) in [("elsewhere", false), ("plain.zip", true)] {
            if archive {
                workspace.update_in(vcx, |ws, window, cx| {
                    ws.navigate_panel_to_path(PanelSide::Left, dir.clone(), window, cx);
                });
                wait_at(vcx, &table, &dir);
                press_on(vcx, &table, at, "enter");
            } else {
                workspace.update_in(vcx, |ws, window, cx| {
                    ws.navigate_panel_to_path(PanelSide::Left, dir.join(at), window, cx);
                });
            }
            wait_at(vcx, &table, &dir.join(at));
            saved(vcx, at);
        }
    });
}

/// The question goes by itself, and the rest of the password does not get
/// into the line or bar where the path was typed: not after a pause, and not
/// through an input method, whose text goes to the field with the focus.
fn question_goes(key: &str, path: &str, cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.7z", sevenz("right", &[("n.txt", b"inside")]))]);
        let table = left_at(&workspace, vcx, &dir);
        focus_left_panel(&workspace, vcx);
        vcx.simulate_keystrokes(key);
        draw(vcx);
        vcx.simulate_keystrokes("end");
        vcx.simulate_input(path);
        press_enter(vcx);
        wait_asked(&workspace, vcx);
        let history = line(&workspace, vcx).1;
        vcx.simulate_input("abc");
        table.update(vcx, |t, cx| t.let_go_of(&[dir.join("a.7z")], cx));
        wait_until_no_draw(vcx, |vcx| !is_asked(&workspace, vcx));
        assert!(panel_has_the_keyboard(&workspace, vcx));
        draw(vcx);
        assert!(panel_has_the_keyboard(&workspace, vcx), "drawn");
        let fields = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| {
                let bar = ws.path_bar.as_ref().map(|bar| bar.read(cx).value(cx));
                ws.command_line.read(cx).value(cx) + &bar.unwrap_or_default()
            })
        };
        vcx.simulate_input("Zq7x");
        vcx.executor().advance_clock(Duration::from_millis(710));
        vcx.simulate_input("Zq7x");
        assert!(!fields(vcx).contains("Zq"), "{}", fields(vcx));
        vcx.simulate_keystrokes("enter");
        draw(vcx);
        assert!(!fields(vcx).contains("Zq"), "{}", fields(vcx));
        assert_eq!(line(&workspace, vcx).1, history);
        assert!(!is_written("Zq7x"));
    });
}

#[gpui::test]
fn a_question_that_goes_does_not_give_the_command_line_the_keyboard(cx: &mut TestAppContext) {
    question_goes("ctrl-`", "cd a.7z", cx);
}

#[gpui::test]
fn a_question_that_goes_does_not_give_the_path_bar_the_keyboard(cx: &mut TestAppContext) {
    question_goes("ctrl-l", "/a.7z", cx);
}

/// The question goes while the keyboard is in what lies over it: what is
/// typed there is no password.
#[gpui::test]
fn a_question_that_goes_takes_no_keys_from_another(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.7z", sevenz("right", &[("n.txt", b"inside")]))]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.7z", "enter");
        wait_asked(&workspace, vcx);
        workspace.update_in(vcx, |ws, window, cx| ws.open_operation_manager(window, cx));
        draw(vcx);
        table.update(vcx, |t, cx| t.let_go_of(&[dir.join("a.7z")], cx));
        wait_until_no_draw(vcx, |vcx| !is_asked(&workspace, vcx));
        vcx.simulate_keystrokes("escape");
        draw(vcx);
        assert!(!workspace.read_with(vcx, |ws, _| ws.is_covered()));
        assert!(panel_has_the_keyboard(&workspace, vcx));
    });
}

/// Once the password turned out wrong nothing brings the noise back.
#[gpui::test]
fn a_locked_file_shows_nothing_whatever_is_pressed(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        const LINE: &[u8] = b"The quick brown fox says 12345.\n";
        let big = LINE.repeat((32 << 20) / LINE.len());
        let archive = weak_zip(&[
            ("a.txt", b"first file\n", "one", None),
            ("locked.txt", &big, "two", Some("one")),
        ]);
        let (_dir, dir) = folder(&[("m.zip", archive)]);
        let _unchecked = listing_gate::hold(&check_gate("locked.txt"));
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "m.zip", "enter");
        wait_at(vcx, &table, &dir.join("m.zip"));
        press_on(vcx, &table, "a.txt", "f3");
        wait_asked(&workspace, vcx);
        give(vcx, "one");
        wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["first file"]);
        let viewer = workspace.read_with(vcx, |ws, _| ws.viewer.clone().unwrap());
        // Stepped to, so that Esc leaves the viewer open.
        viewer.update_in(vcx, |v, window, cx| {
            v.run_command("view.next_file", window, cx);
        });
        wait_until(vcx, |vcx| {
            let rows = viewed(&workspace, vcx);
            rows.first().is_some_and(|row| row != "first file")
        });
        // Found out at the end, by a search. The view is still at the top,
        // where a page could be read.
        viewer.update_in(vcx, |v, window, cx| {
            v.run_command("view.search", window, cx);
        });
        draw(vcx);
        vcx.simulate_input("not in there");
        vcx.simulate_keystrokes("enter");
        wait_until(vcx, |vcx| is_asked(&workspace, vcx));
        let stays_empty = |vcx: &mut VisualTestContext, what: &str| {
            for _ in 0..10 {
                draw(vcx);
                vcx.run_until_parked();
                let rows = viewed(&workspace, vcx).len();
                assert_eq!(rows, 0, "{what}");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(viewer.read_with(vcx, |v, _| v.is_locked()), "{what}");
        };
        stays_empty(vcx, "asked");
        vcx.simulate_resize(gpui::size(px(1500.), px(1100.)));
        stays_empty(vcx, "resized");
        vcx.simulate_keystrokes("escape");
        assert!(!is_asked(&workspace, vcx));
        // Back in the search field, where Enter asks as well.
        vcx.simulate_keystrokes("enter");
        wait_asked(&workspace, vcx);
        // The question, then the field.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        draw(vcx);
        vcx.simulate_keystrokes("escape");
        for key in ["pagedown", "3", "1"] {
            vcx.simulate_keystrokes(key);
            stays_empty(vcx, key);
        }
        vcx.simulate_resize(gpui::size(px(1000.), px(700.)));
        stays_empty(vcx, "resized again");
        // Asked again, and answered.
        vcx.simulate_keystrokes("enter");
        wait_asked(&workspace, vcx);
        give(vcx, "two");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        assert!(viewed(&workspace, vcx)[0].starts_with("The quick brown fox"));
    });
}

/// A click beside the dialog leaves it open, with the keyboard in its field:
/// what is typed next is still the password. One on "Cancel" closes it.
#[gpui::test]
fn a_click_beside_the_dialog_does_nothing(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.7z", sevenz("right", &[("n.txt", b"inside")]))]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.7z", "enter");
        wait_asked(&workspace, vcx);
        vcx.simulate_input("ri");
        let size = vcx.update(|window, _| window.viewport_size());
        for at in [
            gpui::point(px(5.), px(5.)),
            gpui::point(size.width / 2., px(60.)),
            gpui::point(px(100.), size.height / 2.),
            gpui::point(size.width / 2., size.height - px(10.)),
        ] {
            vcx.simulate_click(at, gpui::Modifiers::none());
            assert!(is_asked(&workspace, vcx), "{at:?}");
            assert!(field_has_the_keyboard(&workspace, vcx), "{at:?}");
        }
        vcx.simulate_input("x");
        assert_eq!(typed(&workspace, vcx), "rix");
        draw(vcx);
        let cancel = vcx.debug_bounds("cancel-password").unwrap().center();
        vcx.simulate_click(cancel, gpui::Modifiers::none());
        run_until_idle(vcx);
        assert!(!is_asked(&workspace, vcx));
        assert!(panel_has_the_keyboard(&workspace, vcx));
    });
}
