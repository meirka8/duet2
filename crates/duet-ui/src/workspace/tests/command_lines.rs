// SPDX-License-Identifier: MIT
//! Lines entered one after the other, faster than the panel or a command
//! follows: each runs exactly as typed, in the folder the ones before it led
//! to, or not at all. Everything here is typed with keys: what matters is
//! which field a key ends up in.

use crate::file_table::listing_gate::{self, Held};

use super::archives::{wait_at, where_is};
use super::*;

/// Appends its first argument to `log` in the root folder, with the name of
/// the folder it runs in: `./say A` in `sub` adds `A@sub`.
const SAY: &str = "#!/bin/sh\nprintf '%s@%s\\n' \"$*\" \"$(basename \"$PWD\")\" >> \"$SAY_LOG\"\n";

struct Lines<'a, 'v> {
    vcx: &'a mut VisualTestContext,
    workspace: &'v Entity<Workspace>,
    cl: Entity<CommandLineState>,
    table: Entity<FileTable>,
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

/// The command line has the focus, the left panel is at a folder with `sub`
/// (and `sub/deep`), in each of which `./say` works.
fn with_lines(cx: &mut TestAppContext, f: impl FnOnce(Lines<'_, '_>)) {
    with_workspace(cx, |workspace, vcx| {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("root");
        for dir in ["", "sub", "sub/deep"] {
            let dir = root.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let say = dir.join("say");
            std::fs::write(&say, SAY).unwrap();
            std::fs::set_permissions(&say, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // SAFETY: nextest runs each test in its own process.
        unsafe { std::env::set_var("SAY_LOG", tmp.path().join("log")) };
        focus_left_panel_at(&workspace, vcx, &root);
        let table = active_table_on(&workspace, vcx, PanelSide::Left);
        let cl = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
        let mut lines = Lines {
            vcx,
            workspace: &workspace,
            cl,
            table,
            _tmp: tmp,
            root,
        };
        lines.focus();
        f(lines);
    });
}

impl Lines<'_, '_> {
    fn focus(&mut self) {
        let handle = self.cl.read_with(self.vcx, |cl, cx| cl.focus_handle(cx));
        self.vcx.update(|window, cx| {
            window.focus(&handle);
            let _ = window.draw(cx);
        });
    }

    fn type_text(&mut self, text: &str) {
        self.vcx.simulate_input(text);
    }

    fn enter(&mut self, line: &str) {
        self.type_text(line);
        self.vcx.simulate_keystrokes("enter");
    }

    /// `cd dir` does not arrive before the result is dropped.
    fn slow(&self, dir: &str) -> Held {
        listing_gate::hold(&listing_gate::opening(&self.root.join(dir)))
    }

    fn log(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self._tmp.path().join("log"));
        log.unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn field(&mut self) -> String {
        self.cl.read_with(self.vcx, |cl, cx| cl.value(cx))
    }

    fn waiting(&mut self) -> Vec<String> {
        self.cl.read_with(self.vcx, |cl, _| {
            cl.waiting_lines().iter().map(|l| l.to_string()).collect()
        })
    }

    fn waiting_text(&mut self) -> String {
        self.cl
            .read_with(self.vcx, |cl, _| cl.waiting_text().to_string())
    }

    fn not_run(&mut self) -> String {
        self.cl
            .read_with(self.vcx, |cl, _| cl.not_run_text().to_string())
    }

    #[track_caller]
    fn wait_log(&mut self, expected: &[&str]) {
        let path = self._tmp.path().join("log");
        let count = expected.len();
        wait_until_no_draw(self.vcx, |_| {
            std::fs::read_to_string(&path).is_ok_and(|log| log.lines().count() >= count)
        });
        self.settle();
        assert_eq!(self.log(), expected);
    }

    /// The command that wrote the last line of the log has ended, and the
    /// command line has heard of it.
    #[track_caller]
    fn wait_over(&mut self) {
        let cl = self.cl.clone();
        wait_until_no_draw(self.vcx, |vcx| cl.read_with(vcx, |cl, _| !cl.is_running()));
    }

    /// Whatever would still run has run.
    fn settle(&mut self) {
        let until = std::time::Instant::now() + Duration::from_millis(400);
        wait_until_no_draw(self.vcx, |_| std::time::Instant::now() > until);
    }

    #[track_caller]
    fn wait_at(&mut self, dir: &str) {
        let place = self.root.join(dir);
        wait_at(self.vcx, &self.table, &place);
    }

    fn keys(&mut self, keys: &str) {
        self.vcx.simulate_keystrokes(keys);
    }

    fn copy(&mut self, text: &str) {
        self.vcx
            .write_to_clipboard(gpui::ClipboardItem::new_string(text.into()));
    }

    fn notices(&mut self) -> usize {
        draw(self.vcx);
        self.vcx.update(|window, cx| window.notifications(cx).len())
    }

    fn history(&mut self) -> Vec<String> {
        self.cl.read_with(self.vcx, |cl, _| {
            let history = cl.history();
            (0..history.len())
                .filter_map(|ix| history.get(ix).map(str::to_string))
                .collect()
        })
    }
}

/// As reported: `touch AAA` and `touch BBB` after a slow `cd` ran as
/// `touch AAAtouch BBB`.
#[gpui::test]
fn lines_after_a_slow_cd_run_one_by_one_in_the_new_folder(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.enter("./say AAA");
        assert_eq!(t.field(), "", "Enter empties the field");
        t.enter("./say BBB");
        t.enter("./say CCC");
        assert_eq!(t.waiting(), ["./say AAA", "./say BBB", "./say CCC"]);
        t.settle();
        assert!(t.log().is_empty(), "{:?}", t.log());
        drop(slow);
        t.wait_log(&["AAA@sub", "BBB@sub", "CCC@sub"]);
        assert_eq!(t.field(), "");
        assert_eq!(t.not_run(), "");
        assert!(t.waiting().is_empty());
        let history = t.history();
        assert_eq!(
            history,
            ["cd sub", "./say AAA", "./say BBB", "./say CCC"],
            "each as typed"
        );
        // Each command's output is still there.
        t.cl.read_with(t.vcx, |cl, _| {
            let lines: Vec<&str> = cl.output_lines().collect();
            assert_eq!(lines, ["$ ./say BBB", "$ ./say CCC"]);
        });
    });
}

#[gpui::test]
fn cds_typed_fast_are_taken_one_after_the_other(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let (slow, slower) = (t.slow("sub"), t.slow("sub/deep"));
        t.enter("cd sub");
        t.enter("./say 1");
        t.enter("cd deep");
        t.enter("./say 2");
        t.enter("cd ..");
        t.enter("./say 3");
        drop(slow);
        t.wait_log(&["1@sub"]);
        wait_until_no_draw(t.vcx, |vcx| {
            let next = ["./say 2", "cd ..", "./say 3"];
            t.cl.read_with(vcx, |cl, _| cl.waiting_lines() == next)
        });
        t.settle();
        assert_eq!(t.log(), ["1@sub"], "the second cd is still on its way");
        drop(slower);
        t.wait_log(&["1@sub", "2@deep", "3@sub"]);
        t.wait_at("sub");
    });
}

/// The `cd` arrives in the middle of the next line, or before its Enter:
/// that line is not cut in two, and those before it run first.
#[gpui::test]
fn a_cd_arriving_while_a_line_is_typed_leaves_it_whole(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.enter("./say A");
        t.type_text("./say");
        drop(slow);
        t.wait_at("sub");
        t.settle();
        assert!(t.log().is_empty(), "it would take the keyboard");
        t.enter(" B");
        t.wait_log(&["A@sub", "B@sub"]);
    });
}

/// A line begun and cleared again, before or after the `cd` arrives, to be
/// typed anew: the waiting command does not start and take the new line for
/// its input. Enter, in the empty field or after the new line, starts it.
#[gpui::test]
fn a_line_typed_anew_is_no_input_for_a_waiting_command(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let greedy = "./say A; read x; ./say \"got $x\"";
        for cleared_first in [true, false] {
            let _ = std::fs::remove_file(t._tmp.path().join("log"));
            let slow = t.slow("sub");
            t.enter("cd sub");
            t.enter(greedy);
            t.type_text("x");
            if cleared_first {
                t.vcx.simulate_keystrokes("backspace");
                drop(slow);
                t.wait_at("sub");
            } else {
                drop(slow);
                t.wait_at("sub");
                assert!(t.waiting_text().starts_with("Enter: these run first"));
                t.vcx.simulate_keystrokes("backspace");
            }
            t.settle();
            assert!(t.log().is_empty(), "{:?}", t.log());
            assert!(t.waiting_text().starts_with("Enter runs next"));
            t.type_text("./say B");
            assert_eq!(t.field(), "./say B", "whole, in the command field");
            t.vcx.simulate_keystrokes("enter");
            t.wait_log(&["A@sub"]);
            assert_eq!(t.waiting(), ["./say B"]);
            t.enter("yes");
            t.wait_log(&["A@sub", "got yes@sub", "B@sub"]);
            t.enter("cd ..");
            let (table, root) = (t.table.clone(), t.root.clone());
            wait_at(t.vcx, &table, &root);
        }

        let slow = t.slow("sub");
        t.enter("cd sub");
        t.enter("./say C");
        t.type_text(" ");
        drop(slow);
        t.wait_at("sub");
        t.settle();
        assert_eq!(t.waiting(), ["./say C"], "a line may begin with a space");
        t.vcx.simulate_keystrokes("enter");
        t.wait_log(&["A@sub", "got yes@sub", "B@sub", "C@sub"]);
    });
}

/// The `cd` fails: nothing entered after it runs, nor the line begun before
/// it failed. They are shown, whole, and Up recalls them one by one. What
/// is typed after that is a line of its own.
#[gpui::test]
fn nothing_runs_after_a_cd_that_fails(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let slow = t.slow("nowhere");
        t.enter("cd nowhere");
        t.enter("./say A");
        t.enter("cd sub");
        t.enter("./say B");
        t.type_text("./say");
        drop(slow);
        wait_until_no_draw(t.vcx, |vcx| {
            t.cl.read_with(vcx, |cl, _| !cl.not_run_text().is_empty())
        });
        assert!(t.waiting().is_empty());
        assert_eq!(
            t.not_run(),
            "Not run (3, Up recalls): \u{201c}./say A\u{201d}, \
             \u{201c}cd sub\u{201d}, \u{201c}./say B\u{201d}"
        );
        // Begun for the folder that isn't there.
        t.enter(" C");
        t.settle();
        assert!(t.log().is_empty(), "{:?}", t.log());
        assert!(t.not_run().contains("./say C"));
        assert_eq!(where_is(t.vcx, &t.table.clone()), t.root.to_string_lossy());

        for line in ["./say C", "./say B", "cd sub", "./say A"] {
            t.vcx.simulate_keystrokes("up");
            assert_eq!(t.field(), line);
            assert_eq!(t.not_run(), "", "it has been brought back");
        }
        // Recalled, seen and entered: that is the user's word.
        t.vcx.simulate_keystrokes("enter");
        t.wait_log(&["A@root"]);
        assert_eq!(t.not_run(), "");
        t.enter("./say D");
        t.wait_log(&["A@root", "D@root"]);
    });
}

/// Esc gives up the `cd`, the lines after it and the one being typed.
#[gpui::test]
fn esc_gives_up_a_cd_and_all_that_waits_for_it(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.enter("./say A");
        t.type_text("./say B");
        t.vcx.simulate_keystrokes("escape");
        assert_eq!(t.field(), "");
        assert!(t.waiting().is_empty());
        assert!(t.not_run().contains("./say A"), "{}", t.not_run());
        assert!(t.not_run().contains("./say B"), "{}", t.not_run());
        t.enter("./say C");
        t.wait_log(&["C@root"]);
        drop(slow);
        t.wait_log(&["C@root"]);
        assert_eq!(where_is(t.vcx, &t.table.clone()), t.root.to_string_lossy());
    });
}

/// Esc right after `cd` is the way back to the panel: the `cd` goes on, and
/// so does what is entered for its folder then. With a line begun after the
/// `cd`, Esc gives up both.
#[gpui::test]
fn esc_leaves_a_cd_alone_that_nothing_waits_for(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.vcx.simulate_keystrokes("escape");
        assert_eq!(t.not_run(), "");
        t.focus();
        t.enter("./say A");
        assert_eq!(t.waiting(), ["./say A"]);
        drop(slow);
        t.wait_log(&["A@sub"]);
        t.wait_over();

        let slow = t.slow("sub/deep");
        t.enter("cd deep");
        t.type_text("./say B");
        t.vcx.simulate_keystrokes("escape");
        assert_eq!(t.field(), "");
        assert!(t.not_run().contains("./say B"), "{}", t.not_run());
        drop(slow);
        t.enter("./say C");
        t.wait_log(&["A@sub", "C@sub"]);
        let sub = t.root.join("sub");
        assert_eq!(where_is(t.vcx, &t.table.clone()), sub.to_string_lossy());
    });
}

/// The same keys in the panel: Ctrl+Enter puts nothing in, Esc gives up what
/// was entered.
#[gpui::test]
fn the_panel_s_keys_while_a_cd_is_on_its_way(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        t.table.update(t.vcx, |table, cx| {
            table.select_file_by_name("say", cx);
        });
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.enter("./say A");
        let panel = t.table.read_with(t.vcx, |table, cx| table.focus_handle(cx));
        t.vcx.update(|window, cx| {
            window.focus(&panel);
            let _ = window.draw(cx);
        });
        t.keys("ctrl-enter");
        assert_eq!(t.field(), "");
        assert_eq!(t.waiting(), ["./say A"]);
        t.keys("escape");
        assert!(t.waiting().is_empty());
        assert!(t.not_run().contains("./say A"), "{}", t.not_run());
        drop(slow);
        t.settle();
        assert!(t.log().is_empty(), "{:?}", t.log());
        let root = t.root.clone();
        assert_eq!(where_is(t.vcx, &t.table.clone()), root.to_string_lossy());
    });
}

/// A name with a line break is refused with a notice, wherever the key or
/// command comes from: the workspace is being updated in most of them.
#[gpui::test]
fn a_name_with_a_line_break_is_refused(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let odd = t.root.join("two\nlines");
        std::fs::create_dir(&odd).unwrap();
        std::fs::write(odd.join("a\nb"), "").unwrap();
        focus_left_panel_at(t.workspace, t.vcx, &odd);
        let table = active_table_on(t.workspace, t.vcx, PanelSide::Left);
        wait_until(t.vcx, |vcx| {
            table.update(vcx, |table, cx| {
                table.select_file_by_name("a\nb", cx);
                table.cursor_file_name(cx).as_deref() == Some("a\nb")
            })
        });
        for from_the_line in [false, true] {
            if from_the_line {
                t.focus();
            }
            for key in ["ctrl-enter", "ctrl-shift-enter"] {
                let before = t.notices();
                t.keys(key);
                assert_eq!(t.field(), "", "{key}");
                assert_eq!(t.notices(), before + 1, "{key}");
            }
        }
        // The last one has no row in the palette.
        for id in [
            "cmdline.insert_name",
            "cmdline.insert_path",
            "cmdline.insert_current_path",
        ] {
            let before = t.notices();
            t.workspace.update_in(t.vcx, |ws, window, cx| {
                ws.palette_target_panel = PanelSide::Left;
                ws.dispatch_palette_command(&CommandId::new(id).unwrap(), id, window, cx);
            });
            t.vcx.run_until_parked();
            assert_eq!(t.field(), "", "{id}");
            assert_eq!(t.notices(), before + 1, "{id}");
        }
    });
}

/// The palette's commands for the command line run while the workspace is
/// being updated; those that give a `cd` up ask it back.
#[gpui::test]
fn the_palette_s_commands_work_while_a_cd_is_on_its_way(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let ids: Vec<String> = t.workspace.read_with(t.vcx, |ws, _| {
            let ids = ws.palette_index.iter().map(|e| e.id.as_str());
            ids.filter(|id| id.starts_with("cmdline."))
                .map(str::to_string)
                .collect()
        });
        assert!(ids.iter().any(|id| id == "cmdline.interrupt"), "{ids:?}");
        for id in &ids {
            let slow = t.slow("sub");
            t.enter("cd sub");
            t.enter("./say A");
            run_from_palette(t.workspace, t.vcx, id);
            t.vcx.run_until_parked();
            if id == "cmdline.interrupt" {
                assert!(t.waiting().is_empty(), "given up");
                assert!(t.not_run().contains("./say A"), "{}", t.not_run());
            }
            // Until nothing is on its way any more.
            questions_take_keys(t.vcx);
            t.focus();
            t.keys("ctrl-c ctrl-c");
            assert!(t.waiting().is_empty(), "{id}");
            drop(slow);
            t.settle();
        }
        assert!(t.log().is_empty(), "{:?}", t.log());
    });
}

/// Another tab, in another folder, before or after the `cd` arrives.
#[gpui::test]
fn nothing_runs_in_another_tab(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let other = t.root.join("sub/deep");
        for arrived in [false, true] {
            let mut slow = Some(t.slow("sub"));
            t.enter("cd sub");
            // Keeps the next line waiting until the tab is another one.
            t.enter("until [ -e ../go ]; do sleep 0.02; done");
            t.enter("./say A");
            if arrived {
                slow = None;
                wait_until_no_draw(t.vcx, |vcx| t.cl.read_with(vcx, |cl, _| cl.is_running()));
            }
            let panel = t.workspace.read_with(t.vcx, |ws, _| ws.left_panel.clone());
            panel.update_in(t.vcx, |panel, window, cx| panel.new_tab(window, cx));
            let tab = active_table_on(t.workspace, t.vcx, PanelSide::Left);
            navigate_panel_to(t.vcx, &tab, other.clone());
            drop(slow);
            std::fs::write(t.root.join("go"), "").unwrap();
            wait_until_no_draw(t.vcx, |vcx| {
                t.cl.read_with(vcx, |cl, _| cl.not_run_text().contains("./say A"))
            });
            t.settle();
            assert!(t.log().is_empty(), "{:?}", t.log());
            std::fs::remove_file(t.root.join("go")).unwrap();
            panel.update_in(t.vcx, |panel, window, cx| panel.close_active(window, cx));
            navigate_panel_to(t.vcx, &t.table, t.root.clone());
            t.focus();
        }
    });
}

/// Ctrl+C on a command drops what waits for it, as a terminal does; a
/// command that merely fails does not.
#[gpui::test]
fn ctrl_c_stops_the_lines_after_it_too(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.enter("echo no; exit 3");
        t.enter("echo up; sleep 30");
        t.enter("./say A");
        drop(slow);
        wait_until_no_draw(t.vcx, |vcx| {
            t.cl.read_with(vcx, |cl, _| cl.output_lines().last() == Some("up"))
        });
        t.cl.read_with(t.vcx, |cl, _| {
            let lines: Vec<&str> = cl.output_lines().collect();
            assert_eq!(lines, ["no", "exit 3", "$ echo up; sleep 30", "up"]);
        });
        t.vcx.simulate_keystrokes("ctrl-c");
        wait_until_no_draw(t.vcx, |vcx| {
            t.cl.read_with(vcx, |cl, _| !cl.not_run_text().is_empty())
        });
        t.settle();
        assert!(t.log().is_empty(), "{:?}", t.log());
    });
}

/// An answer typed at a waiting line's prompt goes to that command only.
/// When the command ends first, the next line does not start until the rest
/// was discarded, and Enter pressed for it; the answer is not among the
/// lines shown.
#[gpui::test]
fn an_answer_left_over_holds_the_next_line(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.enter("printf 'Name: '; until [ -e ../go ]; do sleep 0.02; done");
        t.enter("./say A; cat");
        drop(slow);
        wait_until_no_draw(t.vcx, |vcx| {
            t.cl.read_with(vcx, |cl, _| cl.partial_line().is_some())
        });
        t.type_text("hunt");
        std::fs::write(t.root.join("go"), "").unwrap();
        wait_until_no_draw(t.vcx, |vcx| t.cl.read_with(vcx, |cl, _| cl.answer_ended()));
        t.settle();
        assert!(t.log().is_empty(), "the next command would get the rest");
        assert_eq!(t.waiting(), ["./say A; cat"]);
        t.enter("er2");
        t.settle();
        assert!(
            t.log().is_empty(),
            "nor does it start under the user's hands"
        );
        assert!(t.waiting_text().starts_with("Enter runs next"));
        t.vcx.simulate_keystrokes("enter");
        t.wait_log(&["A@sub"]);
        t.vcx.simulate_keystrokes("ctrl-d");
        wait_until_no_draw(t.vcx, |vcx| t.cl.read_with(vcx, |cl, _| !cl.is_running()));
        t.cl.read_with(t.vcx, |cl, cx| {
            for secret in ["hunt", "er2"] {
                assert!(!cl.output_lines().any(|l| l.contains(secret)));
                assert!(!cl.value(cx).contains(secret));
                assert!(!cl.not_run_text().contains(secret));
            }
        });
        assert!(
            !t.history()
                .iter()
                .any(|l| l.contains("hunt") || l.contains("er2"))
        );
    });
}

/// Tab's answer comes after Enter, or when the next line was begun: it was
/// for a line that is no longer there.
#[gpui::test]
fn a_late_completion_brings_no_line_back(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let folder = t.root.join("sub");
        let folder = Path::new("complete").join(folder.strip_prefix("/").unwrap());
        for next in ["", "./say NEXT"] {
            let _ = std::fs::remove_file(t._tmp.path().join("log"));
            let late = listing_gate::hold(&folder);
            t.type_text("./say sub/de");
            t.keys("tab enter");
            t.wait_log(&["sub/de@root"]);
            t.type_text(next);
            drop(late);
            t.settle();
            assert_eq!(t.field(), next);
        }
        t.keys("enter");
        t.wait_log(&["sub/de@root", "NEXT@root"]);
        // In time it does complete, and Undo takes that back.
        t.type_text("./say sub/de");
        t.keys("tab");
        wait_until_no_draw(t.vcx, |vcx| {
            t.cl.read_with(vcx, |cl, cx| cl.value(cx) == "./say sub/deep/")
        });
        t.keys("ctrl-z");
        assert_eq!(t.field(), "./say sub/de");
    });
}

/// A line begun for a `cd` that failed is still that after Up and Down, or
/// Up and Undo, whichever came first, the failure or Up.
#[gpui::test]
fn a_line_begun_for_a_failed_cd_is_refused_however_it_comes_back(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        t.enter("./say H");
        t.wait_log(&["H@root"]);
        for back in ["down", "ctrl-z"] {
            for up_first in [false, true] {
                let slow = t.slow("nowhere");
                t.enter("cd nowhere");
                t.type_text("./say B");
                if up_first {
                    t.keys("up");
                }
                drop(slow);
                t.settle();
                if !up_first {
                    t.keys("up");
                }
                assert_eq!(t.field(), "cd nowhere");
                t.keys(back);
                assert_eq!(t.field(), "./say B");
                t.keys("enter");
                t.settle();
                assert_eq!(t.log(), ["H@root"], "{back} {up_first}");
                assert!(t.not_run().contains("./say B"));
            }
        }
    });
}

/// Two lines pasted are two commands: neither is joined to the other or to
/// what stands in the field; they are refused. A line break at the end is
/// only dropped.
#[gpui::test]
fn a_paste_never_joins_lines(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        for end in ["\n", "\r\n", "\r"] {
            let _ = std::fs::remove_file(t._tmp.path().join("log"));
            let two = format!("./say AAA{end}./say BBB{end}");
            let menu = |t: &mut Lines| {
                t.vcx.dispatch_action(duet_widgets::input::Paste);
            };
            // The field empty, then with text, then during a `cd`.
            t.copy(&two);
            t.keys("ctrl-v");
            assert_eq!(t.field(), "", "{end:?}");
            menu(&mut t);
            assert_eq!(t.field(), "", "{end:?}");
            t.type_text("./say X");
            t.vcx.update(|window, cx| window.clear_notifications(cx));
            t.keys("ctrl-v");
            menu(&mut t);
            assert_eq!(t.field(), "./say X", "{end:?}");
            assert!(t.notices() > 0, "it says so");
            t.copy(&format!("YZ{end}"));
            t.keys("ctrl-v");
            assert_eq!(t.field(), "./say XYZ", "{end:?}");
            t.keys("enter");
            t.wait_log(&["XYZ@root"]);

            let slow = t.slow("sub");
            t.enter("cd sub");
            t.copy(&two);
            t.keys("ctrl-v enter");
            assert!(t.waiting().is_empty());
            t.copy(&format!("./say AAA{end}"));
            t.keys("ctrl-v enter");
            t.copy(&format!("./say BBB{end}"));
            t.keys("ctrl-v enter");
            drop(slow);
            t.wait_log(&["XYZ@root", "AAA@sub", "BBB@sub"]);

            // The answer to a command is one line too.
            t.enter("read x; ./say \"got $x\"");
            wait_until_no_draw(t.vcx, |vcx| t.cl.read_with(vcx, |cl, _| cl.is_running()));
            t.copy(&two);
            t.keys("ctrl-v");
            menu(&mut t);
            let answer = |t: &mut Lines| t.cl.read_with(t.vcx, |cl, cx| cl.answer_value(cx));
            assert_eq!(answer(&mut t).as_deref(), Some(""), "{end:?}");
            t.copy(&format!("CCC{end}"));
            t.keys("ctrl-v");
            assert_eq!(answer(&mut t).as_deref(), Some("CCC"), "{end:?}");
            t.keys("enter");
            t.wait_log(&["XYZ@root", "AAA@sub", "BBB@sub", "got CCC@sub"]);
            t.enter("cd ..");
            let (table, root) = (t.table.clone(), t.root.clone());
            wait_at(t.vcx, &table, &root);
        }
        // Nor is a line break taken from a file's name, or an input method.
        t.type_text("./say X");
        let cl = t.cl.clone();
        cl.update_in(t.vcx, |cl, window, cx| {
            cl.append_token("'a\nb'", window, cx)
        });
        assert_eq!(t.field(), "./say X");
        t.type_text("\n");
        assert_eq!(t.field(), "./say X");
    });
}

/// Undo and Redo stay within the line being typed: no entered line comes
/// back, let alone in front of another.
#[gpui::test]
fn undo_ends_at_enter(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        t.enter("./say A");
        t.wait_log(&["A@root"]);
        t.keys("ctrl-z");
        assert_eq!(t.field(), "");
        t.keys("ctrl-y");
        assert_eq!(t.field(), "");
        t.type_text("./say B");
        t.keys("ctrl-z");
        assert_eq!(t.field(), "");
        t.keys("ctrl-z ctrl-z ctrl-y ctrl-y ctrl-y");
        assert_eq!(t.field(), "./say B");
        // A recalled line is not taken apart by the steps of another.
        t.keys("up");
        assert_eq!(t.field(), "./say A");
        t.keys("ctrl-z");
        assert_eq!(t.field(), "./say B");
        t.keys("ctrl-y");
        assert_eq!(t.field(), "./say A");
        t.keys("ctrl-z enter");
        t.wait_log(&["A@root", "B@root"]);
        // Two steps before Enter: the text, then a name put in.
        t.table.update(t.vcx, |table, cx| {
            table.select_file_by_name("say", cx);
        });
        t.type_text("./say C");
        t.keys("ctrl-enter");
        assert_eq!(t.field(), "./say C say ");
        t.keys("enter");
        t.wait_log(&["A@root", "B@root", "C say@root"]);
        t.keys("ctrl-z");
        assert_eq!(t.field(), "");
        t.keys("ctrl-shift-enter");
        assert!(t.field().ends_with("/root/say "), "{}", t.field());
    });
}

/// Ctrl+Enter while a `cd` is on its way: the name alone would be a file of
/// the folder the line will run in.
#[gpui::test]
fn a_name_put_in_before_a_cd_arrives_has_its_folder(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        t.table.update(t.vcx, |table, cx| {
            table.select_file_by_name("say", cx);
        });
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.type_text("./say");
        t.keys("ctrl-enter");
        let path = t.root.join("say");
        assert_eq!(t.field(), format!("./say {} ", path.display()));
        drop(slow);
    });
}

/// Tab does nothing while a `cd` or lines wait: it would look in a folder
/// the line is not for.
#[gpui::test]
fn nothing_is_completed_from_the_old_folder(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.type_text("./say sub/de");
        t.keys("tab");
        t.settle();
        assert_eq!(t.field(), "./say sub/de");
        t.keys("escape");
        drop(slow);
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.enter("./say A");
        t.type_text("./say de");
        drop(slow);
        t.wait_at("sub");
        t.keys("tab");
        t.settle();
        assert_eq!(t.waiting(), ["./say A"]);
        assert_eq!(t.field(), "./say de");
        t.keys("enter");
        t.wait_log(&["A@sub", "de@sub"]);
    });
}

/// Ctrl+C stops what waits whenever it is pressed: before the process is
/// there, when it is over and the window has not heard of it, on a `cd`.
#[gpui::test]
fn ctrl_c_stops_the_lines_at_any_moment(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        for ended in [false, true] {
            let _ = std::fs::remove_file(t._tmp.path().join("log"));
            let slow = t.slow("sub");
            t.enter("cd sub");
            t.enter("./say A; sleep 0.2");
            t.enter("./say B");
            drop(slow);
            wait_until_no_draw(t.vcx, |vcx| t.cl.read_with(vcx, |cl, _| cl.is_running()));
            if ended {
                // The window's thread does nothing meanwhile.
                std::thread::sleep(Duration::from_millis(1500));
                assert_eq!(t.log(), ["A@sub"]);
                t.cl.read_with(t.vcx, |cl, _| assert!(cl.is_running(), "not heard of"));
            }
            t.keys("ctrl-c");
            t.settle();
            assert!(!t.log().contains(&"B@sub".to_string()), "{ended}");
            assert!(t.not_run().contains("./say B"), "{}", t.not_run());
            t.enter("cd ..");
            let (table, root) = (t.table.clone(), t.root.clone());
            wait_at(t.vcx, &table, &root);
        }
        let _ = std::fs::remove_file(t._tmp.path().join("log"));
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.enter("./say C");
        t.keys("ctrl-c");
        assert!(t.not_run().contains("./say C"), "{}", t.not_run());
        drop(slow);
        t.settle();
        assert!(t.log().is_empty(), "{:?}", t.log());
    });
}

fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            files.extend(files_below(&entry.path()));
        } else {
            files.push(entry.path());
        }
    }
    files
}

/// Enter, for the password typed ahead or by impatience, comes before the
/// window has heard of the prompt, or between two parts of it, and takes the
/// prompt away: the line behind it may still be the password.
#[gpui::test]
fn an_enter_before_the_prompt_is_heard_of_runs_no_password(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let whole = "printf 'Password: '; read x; ./say \"got $x\"";
        let halves = "printf Pass; until [ -e ../go ]; do sleep 0.02; done; \
                      printf 'word: '; read x; ./say \"got $x\"";
        for (command, keys, log) in [
            (whole, "enter", "got @sub"),
            (whole, "y enter", "got y@sub"),
            // Stopped instead: the script's own log shows nothing.
            (whole, "ctrl-c", ""),
            (halves, "enter", "got @sub"),
        ] {
            let _ = std::fs::remove_file(t._tmp.path().join("log"));
            let slow = t.slow("sub");
            t.enter("cd sub");
            t.enter(command);
            t.enter("./say hunter2");
            drop(slow);
            wait_until_no_draw(t.vcx, |vcx| t.cl.read_with(vcx, |cl, _| cl.is_running()));
            // The window's thread does nothing meanwhile.
            std::thread::sleep(Duration::from_millis(1500));
            assert_eq!(t.waiting(), ["./say hunter2"], "not heard of");
            // (No second half of the Enter that started it. Passing the time
            // here would let the prompt be heard of.)
            t.cl.update(t.vcx, |cl, _| cl.answer_was_seen());
            t.keys(keys);
            std::fs::write(t.root.join("go"), "").unwrap();
            if log.is_empty() {
                wait_until_no_draw(t.vcx, |vcx| t.cl.read_with(vcx, |cl, _| !cl.is_running()));
                t.settle();
                assert!(t.log().is_empty(), "{:?}", t.log());
            } else {
                t.wait_log(&[log]);
                t.wait_over();
            }
            assert!(t.waiting().is_empty());
            assert!(t.not_run().starts_with("1 line was not run: "));
            assert!(!t.history().iter().any(|l| l.contains("hunter2")));
            std::fs::remove_file(t.root.join("go")).unwrap();
            t.keys("escape");
            t.enter("cd ..");
            let (table, root) = (t.table.clone(), t.root.clone());
            wait_at(t.vcx, &table, &root);
        }
    });
}

/// A password typed before the command that will ask for it even runs: once
/// that command asks, or `sudo` says it couldn't, the lines behind it may be
/// the password. They are not run, kept in the history or shown.
#[gpui::test]
fn a_password_typed_ahead_is_neither_run_nor_recorded(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let asks = "printf 'Password: '; read x; ./say \"got $x\"";
        let missed = "echo 'sudo: a password is required'; ./say none";
        // Over at once, and no colon: only the missing line break tells.
        let gone = "./say none; printf 'Enter PIN'";
        let coloured = r"printf '\033[1mPassword:\033[0m '; ./say none; sleep 0.3";
        for command in [asks, missed, gone, coloured] {
            let _ = std::fs::remove_file(t._tmp.path().join("log"));
            let slow = t.slow("sub");
            t.enter("cd sub");
            t.enter(command);
            t.enter("./say hunter2");
            t.enter("./say C");
            drop(slow);
            wait_until_no_draw(t.vcx, |vcx| {
                t.cl.read_with(vcx, |cl, _| !cl.not_run_text().is_empty())
            });
            assert!(t.waiting().is_empty());
            assert!(t.not_run().starts_with("2 lines were not run: "));
            if command == asks {
                t.enter("pw");
                t.wait_log(&["got pw@sub"]);
            } else {
                t.wait_log(&["none@sub"]);
            }
            // Until it has ended, the next Enter is an answer to it.
            wait_until_no_draw(t.vcx, |vcx| t.cl.read_with(vcx, |cl, _| !cl.is_running()));
            t.settle();
            assert_eq!(t.log().len(), 1, "{:?}", t.log());
            t.cl.read_with(t.vcx, |cl, _| {
                assert!(!cl.output_lines().any(|l| l.contains("hunter2")));
                assert_eq!(cl.waiting_text(), "");
            });
            assert!(!t.not_run().contains("hunter2"));
            assert!(!t.history().iter().any(|l| l.contains("hunter2")));
            // The masked field of an ended command stays until it is discarded.
            t.keys("escape");
            t.enter("cd ..");
            let (table, root) = (t.table.clone(), t.root.clone());
            wait_at(t.vcx, &table, &root);
        }
        let history = duet_config::paths::cmdline_history_path().unwrap();
        wait_until_no_draw(t.vcx, |_| {
            std::fs::read_to_string(&history).is_ok_and(|h| h.contains("Enter PIN"))
        });
        for var in ["XDG_STATE_HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME"] {
            let dir = PathBuf::from(std::env::var_os(var).unwrap());
            for file in files_below(&dir) {
                let text = std::fs::read(&file).unwrap_or_default();
                let found = text.windows(7).any(|w| w == b"hunter2");
                assert!(!found, "{}", file.display());
            }
        }
    });
}
