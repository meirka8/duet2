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
        listing_gate::hold(&listing_gate::lookup(&self.root.join(dir)))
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

        // Taken back instead of entered: nothing holds the first up.
        let slow = t.slow("sub/deep");
        t.enter("cd deep");
        t.enter("./say C");
        t.type_text("x");
        drop(slow);
        t.wait_at("sub/deep");
        t.vcx.simulate_keystrokes("backspace");
        t.wait_log(&["A@sub", "B@sub", "C@deep"]);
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
            "Not run: \u{201c}./say A\u{201d}, \u{201c}cd sub\u{201d}, \
             \u{201c}./say B\u{201d} (Up recalls)"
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

/// A password typed at a waiting line's prompt goes to that command only.
/// When the prompt is over first, the next line does not start until the
/// rest of it was discarded, and it is not among the lines shown.
#[gpui::test]
fn a_password_is_never_a_waiting_line(cx: &mut TestAppContext) {
    with_lines(cx, |mut t| {
        let slow = t.slow("sub");
        t.enter("cd sub");
        t.enter("printf 'Password: '; until [ -e ../go ]; do sleep 0.02; done");
        t.enter("./say A; cat");
        drop(slow);
        wait_until_no_draw(t.vcx, |vcx| t.cl.read_with(vcx, |cl, _| cl.is_masked()));
        t.type_text("hunt");
        std::fs::write(t.root.join("go"), "").unwrap();
        wait_until_no_draw(t.vcx, |vcx| t.cl.read_with(vcx, |cl, _| cl.answer_ended()));
        t.settle();
        assert!(t.log().is_empty(), "the next command would get the rest");
        assert_eq!(t.waiting(), ["./say A; cat"]);
        t.enter("er2");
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
