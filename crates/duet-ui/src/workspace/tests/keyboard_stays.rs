// SPDX-License-Identifier: MIT
//! The keyboard stays in what is open over the panels, and the command line
//! behind it takes no keys.

use super::exactly_what_was_chosen::{at, folder, with_policy};
use super::fast_keys::{give_it_time, settle};
use super::*;

/// Every field of the workspace that may hold something with the keyboard is
/// a [`Layer`], or is known to be none.
#[test]
fn every_dialog_of_the_workspace_is_a_layer() {
    let source = include_str!("../../workspace.rs");
    let begin = source.find("pub struct Workspace {").unwrap();
    let end = begin + source[begin..].find("\n}\n").unwrap();
    let mut found: Vec<&str> = source[begin..end]
        .lines()
        .map(|line| line.trim().trim_start_matches("pub(crate) "))
        .filter(|line| !line.starts_with("//"))
        .filter_map(|line| line.split_once(": Option<Entity<"))
        .map(|(field, _)| field)
        // In a panel, over nothing.
        .filter(|field| *field != "path_bar")
        .collect();
    found.sort_unstable();
    let mut layers: Vec<&str> = Layer::ALL.iter().map(|layer| layer.field()).collect();
    layers.sort_unstable();
    assert_eq!(found, layers, "add the new one to `layers!`");
}

/// The one drawn last lies on top and is the one with the keyboard: a
/// conflict question, which comes by itself, under nothing else.
#[test]
fn the_layers_are_drawn_in_the_order_of_the_list() {
    let source = include_str!("../../workspace.rs");
    let drawn: Vec<&str> = source
        .lines()
        .filter_map(|line| line.trim().strip_prefix(".when_some(self."))
        .filter_map(|line| line.split_once(".clone(), |this, state| {"))
        .map(|(field, _)| field)
        .filter(|field| Layer::ALL.iter().any(|layer| layer.field() == *field))
        .collect();
    let listed: Vec<&str> = Layer::ALL
        .iter()
        // Not part of the window's own overlays.
        .filter(|layer| **layer != Layer::DriveMenu)
        .map(|layer| layer.field())
        .collect();
    assert_eq!(drawn, listed);
    assert_eq!(Layer::ALL.last(), Some(&Layer::Conflict));
}

/// The palette covers the panels while its command runs, and the command is
/// still for them.
#[gpui::test]
fn the_palette_inserts_the_name_and_the_path(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "").unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        let left = workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
        wait_until(vcx, |vcx| {
            left.read_with(vcx, |t, cx| t.cursor_entry_name(cx).as_deref() == Some("a"))
        });
        run_from_palette(&workspace, vcx, "cmdline.insert_name");
        assert_eq!(command_line(&workspace, vcx), "a ");
        run_from_palette(&workspace, vcx, "cmdline.insert_path");
        let path = crate::command_line::shell_quote(&dir.path().join("a").to_string_lossy());
        assert_eq!(command_line(&workspace, vcx), format!("a {path} "));
    });
}

/// Opens `layer` as the user, a job or the start does. A new layer needs a
/// line here.
fn open(layer: Layer, workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    match layer {
        Layer::DriveMenu => {
            install_fake_drives(workspace, vcx, vec![]);
            vcx.dispatch_action(DriveChangeLeft);
        }
        Layer::Search => vcx.dispatch_action(OpenSearchDialog),
        Layer::Viewer => vcx.dispatch_action(ViewFile),
        Layer::CommandPalette => vcx.dispatch_action(OpenCommandPalette),
        Layer::Hotlist => vcx.dispatch_action(OpenHotlist),
        // No application is installed here.
        Layer::OpenWith => workspace.update_in(vcx, |ws, window, cx| {
            let app = launcher::AppChoice {
                id: "none.desktop".into(),
                name: "None".into(),
                is_default: true,
                terminal: false,
            };
            ws.show_open_with(vec!["/nowhere/x".into()], vec![app], window, cx);
        }),
        Layer::CopyMove => vcx.dispatch_action(CopyDialog),
        Layer::Delete => vcx.dispatch_action(DeleteDialog),
        Layer::Mkdir => vcx.dispatch_action(MkdirDialog),
        Layer::Password => ask_for_a_password(workspace, vcx),
        Layer::Mask => vcx.dispatch_action(file_table::SelectGroup),
        Layer::Rename => vcx.dispatch_action(RenameDialog),
        Layer::Link => vcx.dispatch_action(SymlinkDialog),
        Layer::Attributes => vcx.dispatch_action(AttributesDialog),
        Layer::OperationManager => vcx.dispatch_action(OpenOperationManager),
        Layer::JobReport => {
            let path = crate::file_table::local_vpath(Path::new("/nowhere/x")).unwrap();
            let report = duet_ops::JobReport {
                skipped: vec![duet_ops::SkipEntry {
                    step_index: 0,
                    path,
                    reason: String::new(),
                }],
                ..duet_ops::JobReport::default()
            };
            let job = duet_ops::Job {
                id: JobId(1),
                kind: JobKind::Move,
                plan: Arc::new(duet_ops::Plan::new(
                    vec![],
                    duet_ops::PlanOptions::default(),
                )),
                state: JobState::Terminal {
                    outcome: JobOutcome::CompletedWithSkips,
                    report,
                },
                priority: 0,
            };
            workspace.update_in(vcx, |ws, window, cx| {
                ws.open_job_report_dialog(job, window, cx);
            });
        }
        Layer::Conflict => ask_about_a_conflict(workspace, vcx),
        Layer::Recovery => workspace.update_in(vcx, |ws, window, cx| {
            ws.recovery_dialog_previous_focus = window.focused(cx);
            let (weak, tokio) = (cx.entity().downgrade(), ws.tokio_handle.clone());
            let (queue, dir) = (ws.queue.clone(), ws.state_dir.clone().unwrap());
            let resolver = ws.conflict_resolver.clone();
            ws.recovery_dialog = Some(cx.new(|cx| {
                RecoveryDialogState::new(vec![], weak, tokio, queue, dir, resolver, window, cx)
            }));
            cx.notify();
        }),
        Layer::Trash => vcx.dispatch_action(OpenTrashDialog),
    }
    let opened = std::time::Instant::now();
    wait_until(vcx, |vcx| {
        assert!(opened.elapsed().as_secs() < 20, "{layer:?} does not open");
        workspace.read_with(vcx, |ws, _| layer.is_open(ws))
    });
    draw(vcx);
    // A job's question takes no key at first, nor does the list of those that
    // were interrupted.
    vcx.executor().advance_clock(Duration::from_millis(310));
}

/// As the panel in use does it for an archive that is not there.
fn ask_for_a_password(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    let file = crate::file_table::local_vpath(Path::new("/nowhere/x.7z")).unwrap();
    let mount = duet_types::MountId::Nested {
        scheme: duet_types::Scheme::new("sevenz").unwrap(),
        parent: Arc::new(file.clone()),
    };
    let (answer, _) = tokio::sync::oneshot::channel();
    let (wants_it, wanted) = tokio::sync::watch::channel(());
    std::mem::forget(wants_it);
    let question = Question {
        need: crate::archives::PasswordNeed {
            at: crate::archives::root_of(mount),
            why: crate::archives::Why::Missing,
        },
        what: crate::archives::ToUnlock::Open(crate::archives::Destination::Container(file)),
        answer,
        wanted,
    };
    workspace.update_in(vcx, |ws, window, cx| {
        let table = ws.focused_table(window, cx);
        let who = Asking::Panel {
            table: &table,
            by_path: false,
        };
        assert!(ws.ask_password(question, who, window, cx));
    });
}

/// As a job does it, at any moment.
pub(super) fn ask_about_a_conflict(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    let path = |path| crate::file_table::local_vpath(Path::new(path)).unwrap();
    let (response_tx, answer) = std::sync::mpsc::channel();
    // Nobody waits for the answer.
    std::mem::forget(answer);
    let request = ConflictRequest {
        prompt: duet_ops::ConflictPrompt {
            step_index: 0,
            source: path("/from/x"),
            dest: path("/to/x"),
            source_meta: Metadata::minimal(EntryKind::File),
            dest_meta: Metadata::minimal(EntryKind::File),
        },
        response_tx,
    };
    workspace.update(vcx, |ws, cx| ws.open_conflict_dialog_deferred(request, cx));
}

fn draw(vcx: &mut VisualTestContext) {
    vcx.run_until_parked();
    let _ = vcx.update(|window, cx| window.draw(cx));
}

fn command_line(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> String {
    workspace.read_with(vcx, |ws, cx| ws.command_line.read(cx).value(cx))
}

fn focus_command_line(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    let line = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
    let handle = line.read_with(vcx, gpui::Focusable::focus_handle);
    vcx.update(|window, _| window.focus(&handle));
}

/// In every dialog: Tab and Shift+Tab stay in it, and the command line behind
/// it neither runs what is in it nor takes a letter, however the focus got
/// there; Esc is still the dialog's.
#[gpui::test]
fn no_key_leaves_a_dialog(cx: &mut TestAppContext) {
    const LEFT_OVER: &str = "touch PROOF";
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        let proof = dir.path().join("PROOF");
        for &layer in Layer::ALL {
            let table = at(&workspace, vcx, dir.path(), "a");
            workspace.update_in(vcx, |ws, window, cx| {
                ws.command_line
                    .update(cx, |l, cx| l.replace_text(LEFT_OVER.into(), window, cx));
            });
            let handle = table.read_with(vcx, gpui::Focusable::focus_handle);
            vcx.update(|window, _| window.focus(&handle));
            open(layer, &workspace, vcx);
            let inside = |vcx: &mut VisualTestContext| {
                vcx.update(|window, _| layer.has_the_keyboard(window))
            };
            assert!(inside(vcx), "{layer:?} opens without the keyboard");
            let start = vcx.update(|window, cx| window.focused(cx));
            for key in ["tab", "shift-tab"] {
                for times in 1..=12 {
                    vcx.simulate_keystrokes(key);
                    draw(vcx);
                    assert!(inside(vcx), "{layer:?}: {key}, {times} times");
                    if vcx.update(|window, cx| window.focused(cx)) == start {
                        break;
                    }
                }
            }

            // Whatever put the focus there.
            let line = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
            let line = line.read_with(vcx, gpui::Focusable::focus_handle);
            vcx.update(|window, cx| {
                // Before anything is drawn again.
                window.focus(&line);
                let enter = duet_widgets::input::Enter { secondary: false };
                window.dispatch_action(Box::new(enter), cx);
            });
            assert!(
                workspace.read_with(vcx, |ws, _| layer.is_open(ws)),
                "{layer:?}: Enter"
            );
            assert_eq!(command_line(&workspace, vcx), LEFT_OVER, "{layer:?}");
            for key in ["x", "backspace"] {
                focus_command_line(&workspace, vcx);
                vcx.simulate_keystrokes(key);
                assert_eq!(command_line(&workspace, vcx), LEFT_OVER, "{layer:?}: {key}");
            }
            give_it_time(vcx, Duration::from_millis(50));
            assert!(!proof.exists(), "{layer:?}");
            focus_command_line(&workspace, vcx);
            vcx.update(|window, _| window.refresh());
            draw(vcx);
            draw(vcx);
            assert!(inside(vcx), "{layer:?} has the keyboard back");

            vcx.simulate_keystrokes("escape");
            draw(vcx);
            assert!(
                !workspace.read_with(vcx, |ws, _| ws.is_covered()),
                "{layer:?}: Esc"
            );
        }
        // And without a dialog it is what it was.
        focus_command_line(&workspace, vcx);
        draw(vcx);
        press_enter(vcx);
        wait_until(vcx, |_| proof.exists());
        settle(vcx);
    });
}

/// A job asks something while a command is typed: the letters that follow go
/// nowhere, and the line goes on where it was once that is answered.
#[gpui::test]
fn a_question_that_comes_while_a_command_is_typed(cx: &mut TestAppContext) {
    count_no_draws();
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "a");
        focus_command_line(&workspace, vcx);
        draw(vcx);
        vcx.simulate_input("touch PRO");
        ask_about_a_conflict(&workspace, vcx);
        vcx.simulate_input("OF");
        vcx.simulate_keystrokes("shift-enter");
        assert_eq!(command_line(&workspace, vcx), "touch PRO");
        assert!(workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some()));
        vcx.executor().advance_clock(Duration::from_millis(310));
        vcx.simulate_keystrokes("escape");
        // At once, but for Enter and Esc: they would be for the question too.
        vcx.simulate_keystrokes("enter escape");
        vcx.simulate_input("OF");
        vcx.simulate_keystrokes("enter escape");
        assert_eq!(command_line(&workspace, vcx), "touch PROOF");
        give_it_time(vcx, Duration::from_millis(50));
        assert!(!dir.path().join("PROOF").exists());
    });
}

/// Over the whole keymap, whatever is bound now or later: with a dialog open
/// no binding acts but its own, and what is typed goes into it.
fn no_binding_acts_behind(layers: &[Layer], cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        for &layer in layers {
            let table = at(&workspace, vcx, dir.path(), "a");
            let handle = table.read_with(vcx, gpui::Focusable::focus_handle);
            vcx.update(|window, _| window.focus(&handle));
            open(layer, &workspace, vcx);
            let which_are_open = |vcx: &mut VisualTestContext| -> Vec<Layer> {
                workspace.read_with(vcx, |ws, _| {
                    Layer::ALL
                        .iter()
                        .filter(|l| l.is_open(ws))
                        .copied()
                        .collect()
                })
            };
            assert_eq!(which_are_open(vcx), [layer]);

            // What is found with the whole window, but not with the dialog
            // alone, is somebody else's.
            let stack = vcx.update(|window, _| window.context_stack());
            let begin = stack
                .iter()
                .position(|c| c.get("layer").is_some())
                .expect("in the layer");
            let mut others = Vec::new();
            vcx.update(|_, cx| {
                let keymap = cx.key_bindings();
                let keymap = keymap.borrow();
                assert!(keymap.bindings().len() > 150);
                for binding in keymap.bindings() {
                    let keys: Vec<gpui::Keystroke> = binding
                        .keystrokes()
                        .iter()
                        .map(|k| k.inner().clone())
                        .collect();
                    let of = |stack| keymap.bindings_for_input(&keys, stack).0;
                    let own = of(&stack[begin..]);
                    let key = keys[0].unparse();
                    for found in of(&stack) {
                        let action = found.action().name();
                        let is_own = own.iter().any(|b| b.action().partial_eq(found.action()));
                        // The two that are bound for both on purpose; they
                        // come before the window's own.
                        let is_tab = ["tab", "shift-tab"].contains(&key.as_str())
                            && (action.ends_with("NextField")
                                || action.ends_with("PreviousField")
                                || found.predicate().is_some_and(|p| p.to_string() == "Root"));
                        assert!(is_own || is_tab, "{layer:?}: {key} is {action}");
                    }
                    if keys.len() == 1 && own.is_empty() && !others.contains(&key) {
                        others.push(key);
                    }
                }
            });
            for key in ["ctrl-`", "alt-f8", "ctrl-o"] {
                assert!(others.iter().any(|k| k == key), "{layer:?}: {key}");
            }

            // Pressed one after the other, they do nothing.
            let focused = |vcx: &mut VisualTestContext| {
                vcx.update(|window, cx| window.focused(cx).expect("somewhere"))
            };
            let field = focused(vcx);
            for key in &others {
                vcx.simulate_keystrokes(key);
                assert_eq!(which_are_open(vcx), [layer], "{key}");
                if key.ends_with("tab") {
                    vcx.update(|window, _| window.focus(&field));
                }
                assert!(focused(vcx) == field, "{layer:?}: {key} took the focus");
            }
            vcx.simulate_input("zq");
            if let Some(typed) = super::while_planning::chosen(&workspace, vcx)
                && !matches!(layer, Layer::Attributes)
            {
                assert!(typed.contains("zq"), "{layer:?}: {typed}");
            }
            assert_eq!(command_line(&workspace, vcx), "", "{layer:?}");
            workspace.update(vcx, |ws, cx| {
                let line = ws.command_line.read(cx);
                assert_eq!(line.history_len(), 0, "{layer:?}");
            });

            // Behind it, whatever is pressed: it goes nowhere, and the next
            // one is the dialog's again.
            for key in ["f8", "tab", "ctrl-a", "x"] {
                vcx.update(|window, _| window.focus(&handle));
                vcx.simulate_keystrokes(key);
                assert_eq!(which_are_open(vcx), [layer], "{key}");
                assert!(focused(vcx) == field, "{layer:?}: {key}");
            }
            let selected =
                table.read_with(vcx, |t, cx| t.state().read(cx).delegate().selected_names());
            assert!(selected.is_empty(), "{layer:?}");

            // Closed, not confirmed.
            for _ in 0..2 {
                if !which_are_open(vcx).is_empty() {
                    vcx.simulate_keystrokes("escape");
                    draw(vcx);
                }
            }
            assert_eq!(which_are_open(vcx), []);
        }
        settle(vcx);
        assert_eq!(
            workspace.read_with(vcx, |ws, _| ws.queue.snapshot().len()),
            0
        );
    });
}

// In parts: every key of the keymap is a frame, for every dialog.

#[gpui::test]
fn no_binding_of_the_keymap_acts_behind_a_dialog_1(cx: &mut TestAppContext) {
    no_binding_acts_behind(part(0), cx);
}

#[gpui::test]
fn no_binding_of_the_keymap_acts_behind_a_dialog_2(cx: &mut TestAppContext) {
    no_binding_acts_behind(part(1), cx);
}

#[gpui::test]
fn no_binding_of_the_keymap_acts_behind_a_dialog_3(cx: &mut TestAppContext) {
    no_binding_acts_behind(part(2), cx);
}

fn part(nth: usize) -> &'static [Layer] {
    let size = Layer::ALL.len().div_ceil(3);
    Layer::ALL.chunks(size).nth(nth).unwrap_or(&[])
}

/// Of the workspace's keys the viewer has one: its commands are in the
/// palette, and after that it has the keyboard again.
#[gpui::test]
fn the_palette_opens_over_the_viewer(cx: &mut TestAppContext) {
    with_policy(cx, "always", |workspace, vcx| {
        let dir = folder();
        at(&workspace, vcx, dir.path(), "a");
        open(Layer::Viewer, &workspace, vcx);
        vcx.simulate_keystrokes("ctrl-o ctrl-d ctrl-shift-p");
        draw(vcx);
        workspace.read_with(vcx, |ws, _| {
            assert!(ws.command_palette.is_some() && ws.viewer.is_some());
            assert!(ws.operation_manager.is_none() && ws.hotlist.is_none());
        });
        assert!(vcx.update(|window, _| Layer::CommandPalette.has_the_keyboard(window)));
        vcx.simulate_keystrokes("escape");
        draw(vcx);
        assert!(vcx.update(|window, _| Layer::Viewer.has_the_keyboard(window)));
        vcx.simulate_keystrokes("escape");
        assert!(!workspace.read_with(vcx, |ws, _| ws.is_covered()));
    });
}

/// A letter pressed just as a job's question comes up answers nothing, nor
/// one held down since before, nor one that waited while the question was
/// drawn; the next question of the queue the same.
#[gpui::test]
fn a_question_takes_no_key_before_it_can_be_read(cx: &mut TestAppContext) {
    count_no_draws();
    with_workspace(cx, |workspace, vcx| {
        let path = |path| crate::file_table::local_vpath(Path::new(path)).unwrap();
        let mut answers = Vec::new();
        for _ in 0..2 {
            let (response_tx, answer) = std::sync::mpsc::channel();
            answers.push(answer);
            let request = ConflictRequest {
                prompt: sample_conflict_prompt(path("/one"), path("/two"), 1, 2),
                response_tx,
            };
            workspace.update_in(vcx, |ws, window, cx| {
                ws.open_conflict_dialog_deferred(request, cx);
                // In the same breath, before anything is drawn.
                let handle = ws.conflict_dialog.as_ref().unwrap().focus_handle(cx);
                window.focus(&handle);
            });
        }
        let keys = ["alt-a", "alt-y", "alt-b", "escape", "enter"];
        for answer in &answers {
            for wait in [0, 200, 90] {
                vcx.executor().advance_clock(Duration::from_millis(wait));
                for key in keys {
                    vcx.simulate_keystrokes(key);
                }
                assert!(answer.try_recv().is_err(), "answered at once");
            }
            vcx.executor().advance_clock(Duration::from_millis(20));
            // Held down.
            vcx.simulate_event(gpui::KeyDownEvent {
                keystroke: gpui::Keystroke::parse("alt-a").unwrap(),
                is_held: true,
            });
            vcx.run_until_parked();
            assert!(answer.try_recv().is_err(), "a key held down answered");
            vcx.simulate_keystrokes("alt-y");
            let given = answer.try_recv().expect("an answer");
            assert_eq!(given.policy, duet_ops::ConflictPolicy::Overwrite);
            draw(vcx);
        }
        assert!(!workspace.read_with(vcx, |ws, _| ws.is_covered()));
    });
}

/// Nor does a click answer it before that: it may be the second of a
/// double-click, on the question before this one or on what was there.
#[gpui::test]
fn a_question_takes_no_click_before_it_can_be_read(cx: &mut TestAppContext) {
    count_no_draws();
    with_workspace(cx, |workspace, vcx| {
        let path = |path| crate::file_table::local_vpath(Path::new(path)).unwrap();
        let mut answers = Vec::new();
        for _ in 0..2 {
            let (response_tx, answer) = std::sync::mpsc::channel();
            answers.push(answer);
            let request = ConflictRequest {
                prompt: sample_conflict_prompt(path("/one"), path("/two"), 1, 2),
                response_tx,
            };
            workspace.update(vcx, |ws, cx| ws.open_conflict_dialog_deferred(request, cx));
        }
        draw(vcx);
        let at = vcx.debug_bounds("conflict-overwrite-0").unwrap().center();
        let click = |vcx: &mut VisualTestContext| {
            vcx.simulate_click(at, gpui::Modifiers::none());
            draw(vcx);
        };
        for answer in &answers {
            for wait in [0, 200, 90] {
                vcx.executor().advance_clock(Duration::from_millis(wait));
                click(vcx);
                assert!(answer.try_recv().is_err(), "answered after {wait} ms");
            }
            vcx.executor().advance_clock(Duration::from_millis(20));
            click(vcx);
            let given = answer.try_recv().expect("an answer");
            assert_eq!(given.policy, duet_ops::ConflictPolicy::Overwrite);
        }
        assert!(!workspace.read_with(vcx, |ws, _| ws.is_covered()));
    });
}
