// SPDX-License-Identifier: MIT
//! Panels in archives (T-6.1.1, T-6.1.2): real archives in real folders,
//! opened through the app's own mount table.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::time::Duration;

use duet_vfs::LocalFs;

use super::stale_rows::{what_file_keys_do, with_no_confirmation};
use super::*;
use crate::archives::Archives;

// -- making archives ------------------------------------------------------

pub(super) fn zip(members: &[(&str, &[u8])]) -> Vec<u8> {
    let (mut out, mut directory) = (Vec::new(), Vec::new());
    let u16s = |v: &mut Vec<u8>, xs: &[u16]| xs.iter().for_each(|x| v.extend(x.to_le_bytes()));
    let u32s = |v: &mut Vec<u8>, xs: &[u32]| xs.iter().for_each(|x| v.extend(x.to_le_bytes()));
    for (name, data) in members {
        let offset = out.len() as u32;
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let mut common = Vec::new();
        // Version, flags (UTF-8 names), stored, 2020-01-02 03:04:06.
        u16s(&mut common, &[20, 1 << 11, 0, 0x1883, 0x5022]);
        let size = data.len() as u32;
        u32s(&mut common, &[crc.sum(), size, size]);
        u16s(&mut common, &[name.len() as u16, 0]);
        u32s(&mut out, &[0x0403_4b50]);
        out.extend(&common);
        out.extend(name.as_bytes());
        out.extend(*data);
        u32s(&mut directory, &[0x0201_4b50]);
        u16s(&mut directory, &[(3 << 8) | 20]);
        directory.extend(&common);
        u16s(&mut directory, &[0, 0, 0]);
        u32s(&mut directory, &[0o100_644 << 16, offset]);
        directory.extend(name.as_bytes());
    }
    let (at, len) = (out.len() as u32, directory.len() as u32);
    out.extend(directory);
    u32s(&mut out, &[0x0605_4b50]);
    let count = members.len() as u16;
    u16s(&mut out, &[0, 0, count, count]);
    u32s(&mut out, &[len, at]);
    u16s(&mut out, &[0]);
    out
}

pub(super) fn tar_gz(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, data) in members {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..108].copy_from_slice(b"0000644\0");
        header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].fill(b' ');
        header[156] = b'0';
        header[257..265].copy_from_slice(b"ustar\x0000");
        let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        tar.extend(header);
        tar.extend(*data);
        tar.resize(tar.len().next_multiple_of(512), 0);
    }
    tar.resize(tar.len() + 1024, 0);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

/// A folder with `files` in it.
fn folder(files: &[(&str, Vec<u8>)]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in files {
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

// -- driving a panel ------------------------------------------------------

pub(super) fn where_is(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> String {
    table.read_with(vcx, |t, _| t.location().path_text())
}

fn cursor(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> Option<String> {
    table.read_with(vcx, |t, cx| t.cursor_entry_name(cx))
}

fn names(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> Vec<String> {
    table.read_with(vcx, |t, cx| {
        let model = t.state().read(cx).delegate().model();
        let name = |ix: &u32| {
            model
                .entries()
                .name(duet_types::EntryId::new(*ix))
                .to_string()
        };
        model.order().iter().map(name).collect()
    })
}

fn settled(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> bool {
    table.read_with(vcx, |t, cx| {
        !t.is_opening() && !t.state().read(cx).delegate().loading(cx)
    })
}

/// Waits until `table` shows `place`, listed.
#[track_caller]
pub(super) fn wait_at(vcx: &mut VisualTestContext, table: &Entity<FileTable>, place: &Path) {
    let place = place.to_string_lossy().into_owned();
    wait_until_no_draw(vcx, |vcx| {
        settled(vcx, table) && where_is(vcx, table) == place
    });
}

/// Puts the cursor on `name` and presses `key`.
#[track_caller]
pub(super) fn press_on(
    vcx: &mut VisualTestContext,
    table: &Entity<FileTable>,
    name: &str,
    key: &str,
) {
    table.update(vcx, |t, cx| {
        t.select_file_by_name(name, cx);
        assert_eq!(t.cursor_entry_name(cx).as_deref(), Some(name));
    });
    vcx.simulate_keystrokes(key);
}

fn left_at(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    dir: &Path,
) -> Entity<FileTable> {
    focus_left_panel_at(workspace, vcx, dir);
    active_table_on(workspace, vcx, PanelSide::Left)
}

fn last_notice(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> String {
    table.read_with(vcx, |t, _| {
        t.last_live_notice().unwrap_or_default().to_string()
    })
}

pub(super) fn archives(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Archives {
    workspace.update(vcx, |ws, cx| Archives::current(&ws.tokio_handle, cx))
}

/// Every archive is closed: no lease was forgotten.
#[track_caller]
pub(super) fn wait_all_closed(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    let archives = archives(workspace, vcx);
    wait_until_no_draw(vcx, |_| archives.table().live().is_empty());
}

// -- the decoy: no action reaches a real file -----------------------------

/// A real tree, and an archive in it whose members' names spell that very
/// tree's absolute paths: whatever turns a place inside the archive into a
/// path on disk hits the real files.
struct Decoy {
    _dir: tempfile::TempDir,
    root: PathBuf,
    before: BTreeMap<PathBuf, (bool, u32, Vec<u8>)>,
}

impl Decoy {
    fn new() -> Self {
        let (dir, root) = folder(&[("a.txt", b"decoy".to_vec())]);
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/deep.txt"), b"deep").unwrap();
        let inner = root.to_str().unwrap().trim_start_matches('/').to_string();
        let bytes = zip(&[
            (&format!("{inner}/a.txt"), b"from the archive"),
            (&format!("{inner}/sub/deep.txt"), b"from the archive too"),
        ]);
        std::fs::write(root.join("box.zip"), bytes).unwrap();
        let before = Self::read(&root);
        Decoy {
            _dir: dir,
            root,
            before,
        }
    }

    /// Every entry below `root`: folder or not, mode, contents.
    fn read(root: &Path) -> BTreeMap<PathBuf, (bool, u32, Vec<u8>)> {
        use std::os::unix::fs::PermissionsExt as _;
        let mut out = BTreeMap::new();
        let mut todo = vec![root.to_path_buf()];
        while let Some(path) = todo.pop() {
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let bytes = if meta.is_dir() {
                todo.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
                Vec::new()
            } else {
                match std::fs::read(&path) {
                    Ok(bytes) => bytes,
                    // Renamed into place just now: a file Duet writes.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => panic!("{path:?}: {e}"),
                }
            };
            out.insert(path, (meta.is_dir(), meta.permissions().mode(), bytes));
        }
        out
    }

    fn location(&self) -> PanelLocation {
        let container = crate::file_table::local_vpath(&self.root.join("box.zip"));
        let mount = duet_types::MountId::Nested {
            scheme: duet_types::Scheme::new("zip").unwrap(),
            parent: Arc::new(container.unwrap()),
        };
        let inner = UnixPathBuf::new(self.root.to_str().unwrap()).unwrap();
        PanelLocation::Virtual(VPath::new(mount, inner))
    }

    /// Puts `side` inside the archive, the cursor on `a.txt`.
    #[track_caller]
    fn enter(&self, ws: &Entity<Workspace>, vcx: &mut VisualTestContext, side: PanelSide) {
        let table = active_table_on(ws, vcx, side);
        let inside = self.location();
        table.update_in(vcx, |table, window, cx| {
            table.navigate_to_path(inside.clone(), window, cx);
        });
        wait_until_no_draw(vcx, |vcx| {
            settled(vcx, &table) && table.read_with(vcx, |t, _| *t.location() == inside)
        });
        table.update(vcx, |table, cx| {
            table.select_file_by_name("a.txt", cx);
            assert_eq!(table.cursor_entry_name(cx).as_deref(), Some("a.txt"));
        });
    }

    /// What of the real tree is not as it was, put back for the next check.
    fn damage(&self) -> Option<String> {
        let now = Self::read(&self.root);
        if now == self.before {
            return None;
        }
        let changed: Vec<_> = self
            .before
            .iter()
            .filter(|(path, was)| now.get(*path) != Some(was))
            .map(|(path, _)| path)
            .chain(now.keys().filter(|path| !self.before.contains_key(*path)))
            .collect();
        let text = format!("the real tree changed: {changed:?}");
        for path in now.keys().rev().filter(|p| **p != self.root) {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_dir(path);
        }
        for (path, (is_dir, _, bytes)) in &self.before {
            if *is_dir {
                let _ = std::fs::create_dir(path);
            } else {
                std::fs::write(path, bytes).unwrap();
            }
        }
        Some(text)
    }

    #[track_caller]
    fn assert_untouched(&self, what: &str) {
        assert_eq!(self.damage(), None, "after {what}");
    }
}

/// The action refused since the last call, if one was.
fn take_refusal(vcx: &mut VisualTestContext) -> Option<LocalAction> {
    vcx.update(|_, cx| cx.default_global::<crate::location::LastRefusal>().0.take())
}

/// Whatever is open or queued that acts on files, closed for the next check.
fn started(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Vec<&'static str> {
    workspace.update(vcx, |ws, cx| {
        let mut open = Vec::new();
        let mut look = |is_open: bool, what| {
            if is_open {
                open.push(what);
            }
        };
        look(ws.copy_move_dialog.take().is_some(), "copy/move dialog");
        look(ws.delete_dialog.take().is_some(), "delete dialog");
        look(ws.mkdir_dialog.take().is_some(), "new folder dialog");
        look(ws.rename_dialog.take().is_some(), "rename dialog");
        look(ws.link_dialog.take().is_some(), "link dialog");
        look(ws.attributes_dialog.take().is_some(), "attributes dialog");
        look(ws.search_dialog.take().is_some(), "search dialog");
        look(ws.open_with.take().is_some(), "Open With");
        look(!ws.queue.snapshot().is_empty(), "a job");
        cx.notify();
        open
    })
}

/// Deleting asks nothing here, so a delete that got through would run.
const DELETE_UNASKED: &str = "[operations]\nconfirm_delete = \"never\"\n";

/// Right after the folder was entered, an Enter goes into an archive, and what
/// is only named like one is not given to a program.
#[gpui::test]
fn enter_at_once_opens_an_archive_but_no_program(cx: &mut TestAppContext) {
    with_configured_workspace(cx, None, |workspace, vcx, _| {
        install_no_applications(vcx);
        let z = zip(&[("inside.txt", b"in".as_slice())]);
        let files = [("fake.zip", b"plain text".to_vec()), ("real.zip", z)];
        let (_dir, dir) = folder(&files);
        let table = left_at(&workspace, vcx, &dir);
        let go = |vcx: &mut VisualTestContext| {
            table.update_in(vcx, |t, window, cx| {
                t.navigate_to_path(dir.clone(), window, cx);
            });
            wait_at(vcx, &table, &dir);
            table.update(vcx, |t, _| t.forget_live_notice());
        };
        vcx.simulate_keystrokes("backspace");
        wait_at(vcx, &table, dir.parent().unwrap());
        go(vcx);
        press_on(vcx, &table, "fake.zip", "enter");
        fast_keys::give_it_time(vcx, Duration::from_millis(300));
        assert_eq!(last_notice(vcx, &table), "");
        press_on(vcx, &table, "real.zip", "enter");
        wait_at(vcx, &table, &dir.join("real.zip"));
        go(vcx);
        questions_take_keys(vcx);
        press_on(vcx, &table, "fake.zip", "enter");
        wait_until_no_draw(vcx, |vcx| !last_notice(vcx, &table).is_empty());
    });
}

#[gpui::test]
fn every_file_key_is_refused_inside_an_archive(cx: &mut TestAppContext) {
    with_configured_workspace(cx, Some(DELETE_UNASKED), |workspace, vcx, _| {
        let decoy = Decoy::new();
        decoy.enter(&workspace, vcx, PanelSide::Left);
        focus_left_panel(&workspace, vcx);
        take_refusal(vcx);
        vcx.update(|_, cx| clipboard::write_text(cx, "before".into()));
        let mut wrong = Vec::new();
        for (key, action) in [
            ("f5", LocalAction::CopyFrom),
            ("f6", LocalAction::MoveFrom),
            ("f7", LocalAction::CreateFolder),
            ("f8", LocalAction::Delete),
            ("delete", LocalAction::Delete),
            ("shift-f8", LocalAction::Delete),
            ("shift-delete", LocalAction::Delete),
            ("shift-f6", LocalAction::Rename),
            ("ctrl-shift-s", LocalAction::LinkTo),
            ("ctrl-shift-h", LocalAction::LinkTo),
            ("ctrl-a", LocalAction::Attributes),
            ("alt-f7", LocalAction::Search),
            ("ctrl-f10", LocalAction::TreeView),
            ("ctrl-c", LocalAction::CopyFilesToClipboard),
            ("ctrl-x", LocalAction::CutFilesToClipboard),
            ("ctrl-v", LocalAction::Paste),
            ("ctrl-enter", LocalAction::InsertName),
            ("ctrl-shift-enter", LocalAction::InsertName),
            ("enter", LocalAction::Open),
        ] {
            vcx.simulate_keystrokes(key);
            vcx.run_until_parked();
            let refused = take_refusal(vcx);
            if refused != Some(action) {
                wrong.push(format!("{key}: refused {refused:?}, not {action:?}"));
            }
            let open = started(&workspace, vcx);
            if !open.is_empty() {
                wrong.push(format!("{key}: started {open:?}"));
            }
            wrong.extend(decoy.damage().map(|damage| format!("{key}: {damage}")));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        for open_with in [false, true] {
            workspace.update_in(vcx, |ws, window, cx| {
                if open_with {
                    ws.open_open_with(window, cx);
                } else {
                    ws.open_cursor_default(window, cx);
                }
            });
            assert_eq!(take_refusal(vcx), Some(LocalAction::Open));
        }
        // Whatever a key set going without saying so has ended by now, and
        // has harmed nothing either.
        let queue = workspace.read_with(vcx, |ws, _| ws.queue.clone());
        let until = std::time::Instant::now() + Duration::from_millis(500);
        wait_until_no_draw(vcx, |_| {
            let jobs = queue.snapshot();
            let running = |state: &JobState| !matches!(state, JobState::Terminal { .. });
            std::time::Instant::now() > until && !jobs.iter().any(|job| running(&job.state))
        });
        assert_eq!(started(&workspace, vcx), Vec::<&str>::new());
        assert_eq!(decoy.damage(), None);
        workspace.read_with(vcx, |ws, cx| {
            assert_eq!(ws.command_line.read(cx).value(cx), "");
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("before".to_string())
            );
            let table = ws.left_panel.read(cx).active_table().read(cx);
            assert_eq!(*table.location(), decoy.location());
            assert_eq!(table.view_mode(), ViewMode::Full);
        });
    });
}

/// Commands that must say no in an archive, and what they say.
const REFUSED_COMMANDS: &[(&str, LocalAction)] = &[
    ("clipboard.copy", LocalAction::CopyFilesToClipboard),
    ("clipboard.cut", LocalAction::CutFilesToClipboard),
    ("clipboard.paste", LocalAction::Paste),
    ("cmdline.execute", LocalAction::RunCommand),
    ("cmdline.insert_name", LocalAction::InsertName),
    ("cmdline.insert_path", LocalAction::InsertName),
    ("file.open_default", LocalAction::Open),
    ("file.open_with", LocalAction::Open),
    ("tool.search", LocalAction::Search),
];

/// Every command of the palette, with the archive's panel its target. Three
/// things are checked on their own, each for every command: those that need
/// a folder on disk refuse; nothing that acts on files opens or is queued;
/// and the real tree of the same path stays as it is.
#[gpui::test]
fn no_palette_command_reaches_a_real_file_from_an_archive(cx: &mut TestAppContext) {
    with_configured_workspace(cx, Some(DELETE_UNASKED), |workspace, vcx, _| {
        let fake = install_fake_drives(&workspace, vcx, vec![]);
        install_no_applications(vcx);
        let decoy = Decoy::new();
        let ids: Vec<CommandId> = workspace.read_with(vcx, |ws, _| {
            ws.palette_index.iter().map(|e| e.id.clone()).collect()
        });
        assert!(ids.len() > 50);
        focus_left_panel(&workspace, vcx);
        let (mut not_refused, mut got_through, mut damaged) = (vec![], vec![], vec![]);
        let mut refused_ids = Vec::new();
        for id in &ids {
            let left = active_table_on(&workspace, vcx, PanelSide::Left);
            let ready = settled(vcx, &left)
                && left.read_with(vcx, |t, cx| {
                    *t.location() == decoy.location()
                        && t.fed_listing().is_none()
                        && t.cursor_entry_name(cx).as_deref() == Some("a.txt")
                });
            if !ready {
                decoy.enter(&workspace, vcx, PanelSide::Left);
            }
            take_refusal(vcx);
            let history = |vcx: &mut VisualTestContext| {
                workspace.read_with(vcx, |ws, cx| ws.command_line.read(cx).history().len())
            };
            let recorded_before = history(vcx);
            // One update per command, so one frame at most.
            workspace.update_in(vcx, |ws, window, cx| {
                window.clear_notifications(cx);
                ws.palette_target_panel = PanelSide::Left;
                ws.last_active_side = PanelSide::Left;
                ws.trash_dialog = None;
                ws.operation_manager = None;
                ws.drive_menu = None;
                ws.hotlist = None;
                ws.viewer = None;
                ws.quick_view = None;
                // Run in the real folder, it would delete the decoy. (The
                // history keeps equal lines once: each is another.)
                ws.command_line.update(cx, |cl, cx| {
                    cl.replace_text(format!("rm a.txt # {id}"), window, cx);
                });
                ws.dispatch_palette_command(id, id.as_str(), window, cx);
            });
            let refused = take_refusal(vcx);
            let expected = REFUSED_COMMANDS
                .iter()
                .find(|(command, _)| *command == id.as_str())
                .map(|(command, action)| {
                    refused_ids.push(*command);
                    *action
                });
            if expected.is_some() && refused != expected {
                not_refused.push(format!("{id}: {refused:?}, not {expected:?}"));
            }
            let mut open: Vec<String> = started(&workspace, vcx)
                .into_iter()
                .map(str::to_string)
                .collect();
            // Whatever ran would be in the history, not said to be refused,
            // or have an answer field, before its process did anything.
            workspace.read_with(vcx, |ws, cx| {
                let cl = ws.command_line.read(cx);
                let recorded =
                    cl.history().len() != recorded_before && cl.not_run_text().is_empty();
                if recorded || cl.run_info().is_some() || cl.answer_entity().is_some() {
                    open.push("the command line".to_string());
                }
            });
            if !open.is_empty() {
                got_through.push(format!("{id}: {open:?}"));
            }
            damaged.extend(decoy.damage().map(|damage| format!("{id}: {damage}")));
        }
        // Whatever a command did off the UI thread has landed.
        vcx.run_until_parked();
        damaged.extend(decoy.damage().map(|damage| format!("at the end: {damage}")));
        got_through.extend(started(&workspace, vcx).iter().map(|s| s.to_string()));
        assert!(damaged.is_empty(), "{damaged:#?}");
        assert!(got_through.is_empty(), "{got_through:#?}");
        assert!(not_refused.is_empty(), "{not_refused:#?}");
        assert_eq!(
            refused_ids.len(),
            REFUSED_COMMANDS.len(),
            "a command to be refused is not in the catalogue: {refused_ids:?}"
        );
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    });
}

/// The other panel is the archive: nothing goes into it, and nothing into
/// the real folder of the same path.
#[gpui::test]
fn nothing_is_copied_moved_linked_or_pasted_into_an_archive(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let decoy = Decoy::new();
        let (_source, source) = folder(&[("new.txt", b"new".to_vec())]);
        decoy.enter(&workspace, vcx, PanelSide::Right);
        focus_left_panel_at(&workspace, vcx, &source);
        for (key, action) in [
            ("f5", LocalAction::CopyInto),
            ("f6", LocalAction::MoveInto),
            ("ctrl-shift-s", LocalAction::LinkInto),
            ("ctrl-shift-h", LocalAction::LinkInto),
        ] {
            vcx.simulate_keystrokes(key);
            vcx.run_until_parked();
            assert_eq!(take_refusal(vcx), Some(action), "{key}");
            assert_eq!(started(&workspace, vcx), Vec::<&str>::new(), "{key}");
        }
        vcx.simulate_keystrokes("ctrl-x");
        assert_eq!(take_refusal(vcx), None);
        focus_right_panel(&workspace, vcx);
        vcx.simulate_keystrokes("ctrl-v");
        vcx.run_until_parked();
        assert_eq!(take_refusal(vcx), Some(LocalAction::Paste));
        assert_eq!(started(&workspace, vcx), Vec::<&str>::new());
        assert!(source.join("new.txt").exists());
        decoy.assert_untouched("everything");
    });
}

/// Only `cd` works in the command line, and it moves within the archive as
/// it does on disk.
#[gpui::test]
fn the_command_line_runs_only_cd_in_an_archive(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let decoy = Decoy::new();
        decoy.enter(&workspace, vcx, PanelSide::Left);
        focus_left_panel(&workspace, vcx);
        let table = active_table_on(&workspace, vcx, PanelSide::Left);
        let cl = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
        let run = |vcx: &mut VisualTestContext, line: &str, in_terminal| {
            cl.update_in(vcx, |cl, window, cx| {
                cl.replace_text(line.to_string(), window, cx);
                cl.execute(in_terminal, window, cx);
            });
        };
        for in_terminal in [false, true] {
            run(vcx, "rm a.txt", in_terminal);
            vcx.run_until_parked();
            assert_eq!(take_refusal(vcx), Some(LocalAction::RunCommand));
            cl.read_with(vcx, |cl, cx| {
                assert_eq!(cl.value(cx), "", "nothing can be joined to it");
                assert!(cl.not_run_text().contains("rm a.txt"));
                assert_eq!(cl.history().get(0), Some("rm a.txt"), "Up recalls it");
            });
        }
        decoy.assert_untouched("commands");
        let inside = PathBuf::from(where_is(vcx, &table));
        run(vcx, "cd sub", false);
        wait_at(vcx, &table, &inside.join("sub"));
        run(vcx, "cd ..", false);
        wait_at(vcx, &table, &inside);
        assert!(table.read_with(vcx, |t, _| t.location().is_virtual()));

        // Nowhere: it says so and stays.
        run(vcx, "cd nowhere", false);
        wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
        assert_eq!(where_is(vcx, &table), inside.to_string_lossy());

        run(vcx, &format!("cd {}", decoy.root.display()), false);
        wait_at(vcx, &table, &decoy.root);
        assert!(!table.read_with(vcx, |t, _| t.location().is_virtual()));
        assert_eq!(take_refusal(vcx), None);
        decoy.assert_untouched("cd");
        wait_all_closed(&workspace, vcx);
    });
}

/// Moving about: F2, Ctrl+B, Space, the other panel, tabs, going up and the
/// history. All of it shows the archive, never the real folder of the same
/// path.
#[gpui::test]
fn moving_about_in_an_archive_never_lands_in_the_real_folder(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let decoy = Decoy::new();
        let (_start, start) = folder(&[]);
        focus_left_panel_at(&workspace, vcx, &start);
        decoy.enter(&workspace, vcx, PanelSide::Left);
        draw(vcx);
        let table = active_table_on(&workspace, vcx, PanelSide::Left);
        let inside = decoy.location();
        let inside_text = PathBuf::from(inside.path_text());
        workspace.read_with(vcx, |ws, _| {
            assert_eq!(ws.window_title_dir, None);
            assert!(ws.window_title_text.contains("/box.zip/"));
        });
        let footer = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, cx| panel_footer_text(t, cx).to_string())
        };
        assert!(footer(vcx).contains("Archive, read-only"));
        for key in ["f2", "ctrl-r"] {
            vcx.simulate_keystrokes(key);
            vcx.run_until_parked();
            assert_eq!(names(vcx, &table), ["sub", "a.txt"], "{key}");
            table.read_with(vcx, |t, _| {
                assert_eq!(*t.location(), inside, "{key}");
                assert!(t.volume_stats().is_none());
                assert_eq!(t.watching().map(|(dir, _)| dir), Some(decoy.root.as_path()));
            });
        }

        // Ctrl+B lists the archive's own files, and goes back.
        vcx.simulate_keystrokes("ctrl-b");
        wait_until_no_draw(vcx, |vcx| table.read_with(vcx, |t, _| t.branch_done()));
        assert_eq!(names(vcx, &table), ["a.txt", "sub/deep.txt"]);
        vcx.simulate_keystrokes("ctrl-b");
        wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
        assert_eq!(names(vcx, &table), ["sub", "a.txt"]);

        // Space selects the folder and measures nothing.
        vcx.simulate_keystrokes("home down");
        assert_eq!(cursor(vcx, &table).as_deref(), Some("sub"));
        vcx.simulate_keystrokes("space");
        table.update(vcx, |t, cx| {
            t.state().update(cx, |state, _| {
                let delegate = state.delegate_mut();
                assert_eq!(delegate.selected_names().len(), 1);
                let pending = delegate.begin_cursor_dir_size().is_none();
                assert!(!pending, "no walk was pending");
            });
        });

        // The other panel and a new tab are inside too, each on its own.
        vcx.simulate_keystrokes("ctrl-right");
        let right = active_table_on(&workspace, vcx, PanelSide::Right);
        wait_at(vcx, &right, &inside_text.join("sub"));
        assert_eq!(names(vcx, &right), ["deep.txt"]);
        vcx.simulate_keystrokes("ctrl-t");
        let tab = active_table_on(&workspace, vcx, PanelSide::Left);
        assert_ne!(tab, table);
        wait_until_no_draw(vcx, |vcx| settled(vcx, &tab));
        assert_eq!(names(vcx, &tab), ["sub", "a.txt"]);
        vcx.simulate_keystrokes("ctrl-w");
        vcx.run_until_parked();

        // Up to the archive's root, out of it, and back in with Alt+Left.
        while table.read_with(vcx, |t, _| {
            t.location()
                .parent()
                .is_some_and(|_| t.location().is_virtual())
        }) {
            let up = table.read_with(vcx, |t, _| t.location().up().unwrap());
            vcx.simulate_keystrokes("ctrl-pageup");
            wait_at(vcx, &table, Path::new(&up.0.path_text()));
            assert_eq!(cursor(vcx, &table), up.1);
        }
        vcx.simulate_keystrokes("ctrl-pageup");
        wait_at(vcx, &table, &decoy.root);
        assert_eq!(cursor(vcx, &table).as_deref(), Some("box.zip"));
        assert!(!footer(vcx).contains("Archive"));
        vcx.simulate_keystrokes("alt-left");
        wait_at(vcx, &table, &decoy.root.join("box.zip"));
        assert!(table.read_with(vcx, |t, _| t.location().is_virtual()));
        vcx.simulate_keystrokes("alt-right");
        wait_at(vcx, &table, &decoy.root);
        decoy.assert_untouched("moving about");
    });
}

/// `session.json` holds folders only: a tab inside an archive, and one
/// locked there, come back beside the archive.
#[gpui::test]
fn the_session_saves_the_archives_folder(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let decoy = Decoy::new();
        decoy.enter(&workspace, vcx, PanelSide::Left);
        let left = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        for locked in [false, true] {
            if locked {
                left.update(vcx, |panel, cx| panel.toggle_lock_dir_change(cx));
            }
            let tab = left.read_with(vcx, |panel, cx| panel.snapshot(cx).tabs.remove(0));
            assert_eq!(tab.dir, decoy.root);
            assert_eq!(tab.cursor_name.as_deref(), Some("box.zip"));
            assert_eq!(tab.lock_dir_change, locked);
            // F8 is not to take the whole archive for the file in it.
            let inside = tab.cursor_moved_from.unwrap();
            assert!(inside.starts_with("box.zip/") && inside.ends_with("/a.txt"));
        }
    });
}

// -- going in and out -----------------------------------------------------

#[gpui::test]
fn enter_goes_into_an_archive_and_backspace_out_onto_it(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let inner = tar_gz(&[("docs/note.txt", b"note"), ("top.txt", b"top")]);
        let outer = zip(&[("in/inner.tar.gz", &inner), ("readme", b"hello")]);
        let (_dir, dir) = folder(&[
            ("outer.zip", outer),
            ("x.txt", b"x".to_vec()),
            ("z.txt", b"z".to_vec()),
        ]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "outer.zip", "enter");
        let outer = dir.join("outer.zip");
        wait_at(vcx, &table, &outer);
        assert_eq!(names(vcx, &table), ["in", "readme"]);
        press_on(vcx, &table, "in", "enter");
        wait_at(vcx, &table, &outer.join("in"));
        press_on(vcx, &table, "inner.tar.gz", "enter");
        let inner = outer.join("in/inner.tar.gz");
        wait_at(vcx, &table, &inner);
        assert_eq!(names(vcx, &table), ["docs", "top.txt"]);
        press_on(vcx, &table, "docs", "enter");
        wait_at(vcx, &table, &inner.join("docs"));

        for (place, on) in [
            (inner.clone(), "docs"),
            (outer.join("in"), "inner.tar.gz"),
            (outer.clone(), "in"),
            (dir.clone(), "outer.zip"),
        ] {
            vcx.simulate_keystrokes("backspace");
            wait_at(vcx, &table, &place);
            assert_eq!(cursor(vcx, &table).as_deref(), Some(on));
        }
        assert!(table.read_with(vcx, |t, _| t.mount().is_none()));
        wait_all_closed(&workspace, vcx);

        // The history opens it again, both levels.
        for place in [&outer, &outer.join("in"), &inner] {
            vcx.simulate_keystrokes("alt-left");
            wait_at(vcx, &table, place);
        }
        for place in [&outer.join("in"), &outer, &dir] {
            vcx.simulate_keystrokes("alt-right");
            wait_at(vcx, &table, place);
        }
        wait_all_closed(&workspace, vcx);
    });
}

/// Enter goes by the name; Ctrl+PgDn by the content alone.
#[gpui::test]
fn enter_and_ctrl_pgdn_per_kind_of_file(cx: &mut TestAppContext) {
    with_configured_workspace(
        cx,
        Some("[associations.overrides]\n\"*.tgz\" = \"true %f\"\n"),
        |workspace, vcx, _| {
            install_no_applications(vcx);
            vcx.update(|_, cx| {
                let command = ("*.tgz".to_string(), "true %f".to_string());
                LaunchSettings::install(cx, [command].into_iter().collect());
            });
            let z = zip(&[("inside.txt", b"i")]);
            let t = tar_gz(&[("inside.txt", b"i")]);
            let enters = ["a.zip", "B.ZIP", "a.tar.gz", "a.tar"];
            let launches = [
                "a.jar", "a.docx", "a.odt", "a.epub", "a.cbz", "noext", "a.tgz", "fake.zip",
            ];
            let files: Vec<(&str, Vec<u8>)> = enters
                .iter()
                .chain(&launches)
                .map(|name| {
                    let bytes = match *name {
                        "fake.zip" => b"plain text".to_vec(),
                        n if n.contains(".t") => t.clone(),
                        _ => z.clone(),
                    };
                    (*name, bytes)
                })
                .collect();
            let (_dir, dir) = folder(&files);
            let table = left_at(&workspace, vcx, &dir);
            for key in ["enter", "ctrl-pagedown"] {
                for name in enters.iter().chain(&launches) {
                    let goes_in = match *name {
                        // Named so, but plain text.
                        "fake.zip" => false,
                        n => key == "ctrl-pagedown" || enters.contains(&n),
                    };
                    questions_take_keys(vcx);
                    table.update(vcx, |t, _| t.forget_live_notice());
                    press_on(vcx, &table, name, key);
                    if goes_in {
                        wait_at(vcx, &table, &dir.join(name));
                        assert_eq!(names(vcx, &table), ["inside.txt"], "{key} on {name}");
                        vcx.simulate_keystrokes("backspace");
                        wait_at(vcx, &table, &dir);
                        continue;
                    }
                    if *name == "a.tgz" {
                        // The override wins, and starts without a word.
                        wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
                        vcx.run_until_parked();
                    } else {
                        wait_until_no_draw(vcx, |vcx| !last_notice(vcx, &table).is_empty());
                    }
                    assert_eq!(where_is(vcx, &table), dir.to_string_lossy(), "{key} {name}");
                    assert_eq!(cursor(vcx, &table).as_deref(), Some(*name));
                    let notice = last_notice(vcx, &table);
                    let expected = match (*name, key) {
                        ("a.tgz", _) => "",
                        // A zip by its name alone: like any other file.
                        ("fake.zip", "ctrl-pagedown") => "isn\u{2019}t an archive",
                        ("fake.zip", _) => "",
                        _ => "Press Ctrl+PgDn",
                    };
                    assert!(notice.contains(expected), "{key} on {name}: {notice}");
                }
            }
            wait_all_closed(&workspace, vcx);
        },
    );
}

/// Esc while an archive is being opened: nothing has moved, and nothing
/// moves later. So does any other navigation.
#[gpui::test]
fn esc_cancels_opening_and_leaves_everything_as_it_was(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("f", b"f")])), ("b.txt", b"b".to_vec())]);
        let table = left_at(&workspace, vcx, &dir);
        let history = table.read_with(vcx, |t, _| t.history_back_len_for_test());
        let archives = archives(&workspace, vcx);
        let local = duet_types::MountId::local();
        let slow = SlowLocalFs {
            inner: LocalFs,
            delay: Duration::from_secs(3600),
        };
        archives
            .table()
            .register_root(local.clone(), Arc::new(slow));
        press_on(vcx, &table, "a.zip", "enter");
        let status = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, cx| {
                assert!(t.is_opening());
                panel_footer_text(t, cx).to_string()
            })
        };
        assert!(!status(vcx).contains("Opening"), "not at once");
        vcx.background_executor
            .advance_clock(Duration::from_millis(350));
        vcx.run_until_parked();
        let text = status(vcx);
        assert!(text.contains("Opening \u{201c}a.zip\u{201d}"), "{text}");

        vcx.simulate_keystrokes("escape");
        let as_it_was = |vcx: &mut VisualTestContext| {
            assert!(settled(vcx, &table));
            assert_eq!(where_is(vcx, &table), dir.to_string_lossy());
            assert_eq!(cursor(vcx, &table).as_deref(), Some("a.zip"));
            let back = table.read_with(vcx, |t, _| t.history_back_len_for_test());
            assert_eq!(back, history);
        };
        as_it_was(vcx);

        // A new tab there has nothing else to show: it goes beside it.
        archives
            .table()
            .register_root(local.clone(), Arc::new(LocalFs));
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &dir.join("a.zip"));
        let slow = SlowLocalFs {
            inner: LocalFs,
            delay: Duration::from_secs(3600),
        };
        vcx.simulate_keystrokes("backspace");
        wait_at(vcx, &table, &dir);
        wait_all_closed(&workspace, vcx);
        std::fs::write(dir.join("a.zip"), zip(&[("g", b"changed")])).unwrap();
        archives.table().register_root(local, Arc::new(slow));
        vcx.simulate_keystrokes("alt-left");
        vcx.run_until_parked();
        assert!(table.read_with(vcx, |t, _| t.is_opening()));
        vcx.simulate_keystrokes("alt-home");
        assert!(!table.read_with(vcx, |t, _| t.is_opening()));
        run_until_idle(vcx);
        assert!(!table.read_with(vcx, |t, _| t.location().is_virtual()));
        wait_all_closed(&workspace, vcx);
    });
}

#[gpui::test]
fn an_archive_that_cannot_be_opened_says_why_and_nothing_moves(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let mut damaged = zip(&[("f", b"f"), ("g", b"g")]);
        let end = damaged.len() - 22;
        damaged.truncate(end);
        let mut nested = zip(&[("deepest", b"d")]);
        for _ in 0..duet_vfs::mount::DEFAULT_MAX_NESTING {
            nested = zip(&[("n.zip", &nested)]);
        }
        let (_dir, dir) = folder(&[("bad.zip", damaged), ("n.zip", nested)]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "bad.zip", "enter");
        wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
        let notice = last_notice(vcx, &table);
        assert!(
            notice.starts_with("\u{201c}bad.zip\u{201d} can\u{2019}t be opened: "),
            "{notice}"
        );
        assert_eq!(cursor(vcx, &table).as_deref(), Some("bad.zip"));

        let mut place = dir.clone();
        for _ in 0..duet_vfs::mount::DEFAULT_MAX_NESTING {
            place.push("n.zip");
            press_on(vcx, &table, "n.zip", "enter");
            wait_at(vcx, &table, &place);
        }
        press_on(vcx, &table, "n.zip", "enter");
        wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
        let notice = last_notice(vcx, &table);
        assert!(notice.contains("vfs.max_nesting"), "{notice}");
        assert_eq!(where_is(vcx, &table), place.to_string_lossy());
    });
}

/// Names that would leave the archive, and a name used twice, are left out
/// of the listing: said once, on the way in.
#[gpui::test]
fn entries_left_out_of_an_archive_are_counted(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let members: &[(&str, &[u8])] = &[
            ("d/ok", b"1"),
            ("../evil", b"2"),
            ("twice", b"old"),
            ("twice", b"new"),
        ];
        let (_dir, dir) = folder(&[
            ("a.zip", zip(members)),
            ("one.zip", zip(&members[..2])),
            ("fine.zip", zip(&members[..1])),
        ]);
        let table = left_at(&workspace, vcx, &dir);
        for (archive, notice) in [
            ("a.zip", "2 entries not shown (unsafe or duplicate names)."),
            ("one.zip", "1 entry not shown (unsafe or duplicate name)."),
            ("fine.zip", ""),
        ] {
            press_on(vcx, &table, archive, "enter");
            wait_at(vcx, &table, &dir.join(archive));
            assert_eq!(last_notice(vcx, &table), notice);
            assert!(!names(vcx, &table).contains(&"evil".to_string()));
            table.update(vcx, |t, _| t.forget_live_notice());
            press_on(vcx, &table, "d", "enter");
            wait_at(vcx, &table, &dir.join(archive).join("d"));
            vcx.simulate_keystrokes("backspace backspace");
            wait_at(vcx, &table, &dir);
            assert_eq!(last_notice(vcx, &table), "");
        }
    });
}

/// Tabs share one open archive, each keeping it open for itself; a locked
/// tab opens it in a new one.
#[gpui::test]
fn tabs_share_an_archive_and_the_last_closes_it(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("d/f", b"f"), ("top", b"t")]))]);
        let table = left_at(&workspace, vcx, &dir);
        let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        panel.update(vcx, |panel, cx| panel.toggle_lock(cx));
        press_on(vcx, &table, "a.zip", "enter");
        wait_until_no_draw(vcx, |vcx| {
            active_table_on(&workspace, vcx, PanelSide::Left) != table
        });
        let first = active_table_on(&workspace, vcx, PanelSide::Left);
        wait_at(vcx, &first, &dir.join("a.zip"));
        assert_eq!(where_is(vcx, &table), dir.to_string_lossy(), "locked");
        vcx.simulate_keystrokes("ctrl-t");
        let second = active_table_on(&workspace, vcx, PanelSide::Left);
        wait_at(vcx, &second, &dir.join("a.zip"));
        let archives = archives(&workspace, vcx);
        let live = archives.table().live();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].leases, 2);
        // Hidden, the first keeps its own.
        vcx.simulate_keystrokes("backspace");
        wait_at(vcx, &second, &dir);
        assert_eq!(archives.table().live()[0].leases, 1);
        assert_eq!(names(vcx, &first), ["d", "top"]);
        vcx.simulate_keystrokes("ctrl-shift-tab");
        press_on(vcx, &first, "d", "enter");
        wait_at(vcx, &first, &dir.join("a.zip/d"));
        // Nothing of the test may keep the closed tab alive.
        drop(first);
        vcx.simulate_keystrokes("ctrl-w");
        vcx.run_until_parked();
        wait_all_closed(&workspace, vcx);
    });
}

// -- the archive changes --------------------------------------------------

/// Replaced: the new version, the cursor kept, nothing marked. Half-written:
/// the old listing, one notice. Deleted: the folder it was in.
#[gpui::test]
fn a_panel_follows_changes_to_its_archive(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("d/f", b"f"), ("k", b"k"), ("old", b"o")]))]);
        let file = dir.join("a.zip");
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &file);
        press_on(vcx, &table, "k", "insert");
        table.update(vcx, |t, cx| t.select_file_by_name("k", cx));
        wait_until_live(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.watching().is_some_and(|(_, ready)| ready))
        });

        // As a program saving it does: a new file moved into place.
        let replace = |bytes: Vec<u8>| {
            let part = dir.join("part");
            std::fs::write(&part, bytes).unwrap();
            std::fs::rename(&part, &file).unwrap();
        };
        replace(zip(&[("d/f", b"f"), ("aaa", b"a"), ("k", b"k2")]));
        wait_until_live(vcx, |vcx| names(vcx, &table) == ["d", "aaa", "k"]);
        assert_eq!(cursor(vcx, &table).as_deref(), Some("k"));
        // This `k` is not the one that was marked.
        assert_eq!(selected_names_of(vcx, &table), Vec::<String>::new());

        // Its folder is gone in the new version.
        press_on(vcx, &table, "d", "enter");
        wait_at(vcx, &table, &file.join("d"));
        replace(zip(&[("k", b"k")]));
        wait_until_live(vcx, |vcx| where_is(vcx, &table) == file.to_string_lossy());
        assert_eq!(names(vcx, &table), ["k"]);
        assert!(last_notice(vcx, &table).contains("no longer in the archive"));

        let footer = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, cx| panel_footer_text(t, cx).to_string())
        };
        replace(b"half".to_vec());
        wait_until_live(vcx, |vcx| footer(vcx).contains("F2 retries"));
        assert_eq!(names(vcx, &table), ["k"]);
        assert!(last_notice(vcx, &table).contains("can\u{2019}t be read now"));
        std::fs::write(&file, zip(&[("whole", b"w")])).unwrap();
        vcx.simulate_keystrokes("f2");
        wait_until_live(vcx, |vcx| names(vcx, &table) == ["whole"]);
        assert!(!footer(vcx).contains("F2 retries"));

        // A new mode alone is a new version too, without a word.
        table.update(vcx, |t, _| t.forget_live_notice());
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        vcx.simulate_keystrokes("f2");
        vcx.run_until_parked();
        assert_eq!(names(vcx, &table), ["whole"]);
        assert_eq!(last_notice(vcx, &table), "");

        std::fs::remove_file(&file).unwrap();
        wait_until_live(vcx, |vcx| where_is(vcx, &table) == dir.to_string_lossy());
        assert!(last_notice(vcx, &table).contains("no longer exists"));
        wait_all_closed(&workspace, vcx);

        // The history leads to an archive that is gone: beside it, and not
        // stuck there.
        wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
        let before = table.read_with(vcx, |t, _| t.history_back_len_for_test());
        vcx.simulate_keystrokes("alt-left");
        wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
        // On no file: the archive is not there, and nobody asked for the
        // first one.
        table.read_with(vcx, |t, cx| {
            assert!(t.state().read(cx).delegate().cursor_on_parent());
        });
        assert_eq!(cursor(vcx, &table), None);
        let after = table.read_with(vcx, |t, _| t.history_back_len_for_test());
        assert_eq!(after, before - 1);
        assert_eq!(where_is(vcx, &table), dir.to_string_lossy());
    });
}

/// Unmounting a drive leaves and closes the archives on it first: hidden
/// tabs, the other panel and the quick view included, by symlink too.
#[gpui::test]
fn unmounting_leaves_the_archives_on_the_drive_first(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_stick, stick) = folder(&[("a.tar.gz", tar_gz(&[("f.txt", b"text")]))]);
        let (_home, home) = folder(&[("b.zip", zip(&[("g", b"g")]))]);
        std::os::unix::fs::symlink(&stick, home.join("link")).unwrap();
        let fake = install_fake_drives(
            &workspace,
            vcx,
            vec![crate::drive_menu::fake::stick(
                "sdb1",
                "STICK",
                stick.to_str(),
            )],
        );
        let right = active_table_on(&workspace, vcx, PanelSide::Right);
        navigate_panel_to(vcx, &right, home.clone());
        focus_right_panel(&workspace, vcx);
        press_on(vcx, &right, "b.zip", "enter");
        wait_at(vcx, &right, &home.join("b.zip"));
        let hidden = left_at(&workspace, vcx, &home.join("link"));
        press_on(vcx, &hidden, "a.tar.gz", "enter");
        wait_at(vcx, &hidden, &home.join("link/a.tar.gz"));
        vcx.simulate_keystrokes("ctrl-t");
        let shown = active_table_on(&workspace, vcx, PanelSide::Left);
        navigate_panel_to(vcx, &shown, stick.clone());
        press_on(vcx, &shown, "a.tar.gz", "enter");
        wait_at(vcx, &shown, &stick.join("a.tar.gz"));
        press_on(vcx, &shown, "f.txt", "ctrl-q");
        let archives = archives(&workspace, vcx);
        wait_until_live(vcx, |vcx| {
            workspace.read_with(vcx, |ws, cx| {
                let viewer = &ws.quick_view.as_ref().unwrap().viewer;
                viewer.read(cx).visible_rows() == ["text"]
            })
        });

        let answer = fake.hold_next();
        workspace.update_in(vcx, |ws, window, cx| {
            let id = duet_platform::mounts::VolumeId::new("sdb1");
            ws.start_drive_action(DriveAction::Unmount, id, "STICK".into(), None, window, cx);
        });
        wait_until_no_draw(vcx, |_| !fake.calls().is_empty());
        // At the moment the drive is asked to go, only the other archive
        // is open.
        let live = archives.table().live();
        assert_eq!(live.len(), 1, "{live:?}");
        assert_eq!(where_is(vcx, &right), home.join("b.zip").to_string_lossy());
        assert_eq!(where_is(vcx, &shown), stick.to_string_lossy());
        assert_eq!(where_is(vcx, &hidden), home.join("link").to_string_lossy());
        // Not on the archive: a key meant for a file in it must not hit it.
        assert_eq!(cursor(vcx, &shown), None);
        answer.send(Ok(None)).unwrap();
        vcx.run_until_parked();
    });
}

// -- looking at files -----------------------------------------------------

fn view_status(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Option<String> {
    workspace.read_with(vcx, |ws, cx| {
        let viewer = ws.viewer.as_ref()?.read(cx);
        viewer.status().map(str::to_string)
    })
}

fn viewed(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Vec<String> {
    workspace.read_with(vcx, |ws, cx| {
        let viewer = ws.viewer.as_ref().map(|v| v.read(cx).visible_rows());
        viewer.unwrap_or_default()
    })
}

/// `zip` of a file `name` with `text`, packed.
fn deflated(name: &str, text: &[u8]) -> Vec<u8> {
    let level = flate2::Compression::fast();
    let mut packer = flate2::write::DeflateEncoder::new(Vec::new(), level);
    packer.write_all(text).unwrap();
    let packed = packer.finish().unwrap();
    let mut crc = flate2::Crc::new();
    crc.update(text);
    let mut out = zip(&[(name, &packed)]);
    let directory = 30 + name.len() + packed.len();
    // The method, the checksum and the size of the text, twice.
    for at in [8, directory + 10] {
        out[at..at + 2].copy_from_slice(&8u16.to_le_bytes());
        out[at + 6..at + 10].copy_from_slice(&crc.sum().to_le_bytes());
        out[at + 14..at + 18].copy_from_slice(&(text.len() as u32).to_le_bytes());
    }
    out
}

/// While a jump far into a packed file is under way it is said where to, and
/// another key takes its place at once; the lines counted meanwhile, or another
/// size, don't. One pressed before the file is open is made when it is.
#[gpui::test]
fn a_jump_in_a_packed_file_waits_for_it_and_gives_way_to_another(cx: &mut TestAppContext) {
    use crate::file_table::listing_gate;
    use crate::viewer::worker::page_gate;
    let text: String = (0..400_000).map(|n| format!("line {n}\n")).collect();
    let (_dir, dir) = folder(&[("a.zip", deflated("jump.txt", text.as_bytes()))]);
    with_workspace(cx, |workspace, vcx| {
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &dir.join("a.zip"));
        let last = |vcx: &mut VisualTestContext| {
            viewed(&workspace, vcx).last().cloned().unwrap_or_default()
        };
        let first = |vcx: &mut VisualTestContext| {
            viewed(&workspace, vcx).first().cloned().unwrap_or_default()
        };
        press_on(vcx, &table, "jump.txt", "f3");
        vcx.simulate_keystrokes("ctrl-end");
        wait_until(vcx, |vcx| last(vcx) == "line 399999");
        let viewer = workspace.read_with(vcx, |ws, _| ws.viewer.clone().unwrap());
        let notice = |vcx: &mut VisualTestContext| {
            draw(vcx);
            viewer.read_with(vcx, |viewer, _| viewer.drawn_status().0)
        };
        vcx.simulate_keystrokes("ctrl-home");
        wait_until(vcx, |vcx| first(vcx) == "line 0");
        wait_until(vcx, |vcx| {
            viewer.read_with(vcx, |viewer, _| !viewer.is_counting())
        });
        assert_eq!(notice(vcx), "");

        let held = listing_gate::hold(&page_gate("jump.txt"));
        vcx.simulate_keystrokes("ctrl-end");
        assert_eq!(notice(vcx), "", "not said of a short wait");
        wait_until_live(vcx, |vcx| notice(vcx) == "Going to the end\u{2026}");
        assert_eq!(first(vcx), "line 0");
        // At once, though the page at the end is still not there.
        vcx.simulate_keystrokes("ctrl-home");
        wait_until(vcx, |vcx| notice(vcx).is_empty());
        assert_eq!(first(vcx), "line 0");

        vcx.simulate_keystrokes("ctrl-end");
        viewer.update(vcx, |viewer, cx| {
            use crate::viewer::worker::Reply;
            let (fraction, complete) = (1.0, true);
            viewer.on_reply(Reply::IndexProgress { fraction, complete }, cx);
        });
        vcx.simulate_resize(gpui::size(px(700.), px(500.)));
        wait_until_live(vcx, |vcx| notice(vcx) == "Going to the end\u{2026}");
        drop(held);
        wait_until(vcx, |vcx| last(vcx) == "line 399999");
        // (It was asked for once more, for the other size.)
        wait_until(vcx, |vcx| notice(vcx).is_empty());
    });
}

/// A step to the next row that is asked for once more, for another size of the
/// window, goes no further for a page that came meanwhile.
#[gpui::test]
fn a_step_asked_for_twice_is_one_step(cx: &mut TestAppContext) {
    use crate::file_table::listing_gate;
    use crate::viewer::text::{Page, Position};
    use crate::viewer::worker::{Reply, page_gate};
    let text: String = (0..1000).map(|n| format!("line {n}\n")).collect();
    let (_dir, dir) = folder(&[("a.zip", zip(&[("step.txt", text.as_bytes())]))]);
    with_workspace(cx, |workspace, vcx| {
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &dir.join("a.zip"));
        press_on(vcx, &table, "step.txt", "f3");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        let viewer = workspace.read_with(vcx, |ws, _| ws.viewer.clone().unwrap());
        let under_way = |vcx: &mut VisualTestContext| {
            viewer.read_with(vcx, |viewer, _| viewer.page_under_way())
        };
        wait_until(vcx, |vcx| {
            under_way(vcx).is_none() && !viewer.read_with(vcx, |viewer, _| viewer.is_counting())
        });
        for mode in ["ctrl-1", "ctrl-2"] {
            vcx.simulate_keystrokes(mode);
            wait_until(vcx, |vcx| under_way(vcx).is_none());
            let rows = viewed(&workspace, vcx);
            let held = listing_gate::hold(&page_gate("step.txt"));
            // Both from the first row, as none of them came yet.
            vcx.simulate_keystrokes("down down");
            let second = under_way(vcx).unwrap();
            viewer.update(vcx, |viewer, cx| {
                let id = second - 1;
                viewer.on_reply(
                    match mode {
                        "ctrl-1" => Reply::Text {
                            id,
                            page: Page {
                                rows: Vec::new(),
                                top: Position {
                                    row_start: 7,
                                    piece: 0,
                                },
                                at_start: false,
                                at_end: false,
                            },
                            encoding: viewer.encoding().unwrap(),
                            line: None,
                            total_lines: None,
                        },
                        _ => Reply::Hex {
                            id,
                            rows: Vec::new(),
                            first_row: 1,
                            row_count: 500,
                        },
                    },
                    cx,
                );
            });
            let width = if mode == "ctrl-1" { 700. } else { 720. };
            vcx.simulate_resize(gpui::size(px(width), px(500.)));
            draw(vcx);
            assert!(under_way(vcx) > Some(second), "it was asked for again");
            drop(held);
            wait_until(vcx, |vcx| under_way(vcx).is_none());
            assert_eq!(viewed(&workspace, vcx)[0], rows[1], "{mode}");
            vcx.simulate_keystrokes("ctrl-home");
            wait_until(vcx, |vcx| viewed(&workspace, vcx).first() == rows.first());
        }
    });
}

/// A key pressed before the file is open is for nothing if that is a picture,
/// or is shown as one: nothing waits for it, and the text begins at the top.
#[gpui::test]
fn a_jump_kept_for_a_picture_is_dropped(cx: &mut TestAppContext) {
    let mut png = std::io::Cursor::new(Vec::new());
    let noise = |x: u32, y: u32| {
        let n = (x * 7919 + y * 104_729).wrapping_mul(2_654_435_761);
        image::Rgba([(n >> 8) as u8, (n >> 16) as u8, (n >> 24) as u8, 255])
    };
    image::RgbaImage::from_fn(200, 200, noise)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let text: String = (0..1000).map(|n| format!("line {n}\n")).collect();
    let (_dir, dir) = folder(&[("a.txt", text.into_bytes()), ("pic.png", png.into_inner())]);
    with_workspace(cx, |workspace, vcx| {
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.txt", "f3");
        wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
        let viewer = workspace.read_with(vcx, |ws, _| ws.viewer.clone().unwrap());
        for (name, to_it) in [("pic.png", "view.next_file"), ("a.txt", "view.prev_file")] {
            // In one go, so that the file can't be open before the key.
            viewer.update_in(vcx, |viewer, window, cx| {
                viewer.run_command(to_it, window, cx);
                viewer.go(crate::viewer::Move::End, cx);
                if name == "a.txt" {
                    viewer.run_command("view.mode_image", window, cx);
                }
            });
            // Shown, or it is said why not.
            wait_until(vcx, |vcx| {
                viewer.read_with(vcx, |viewer, _| {
                    viewer.has_image() || viewer.status().is_some()
                })
            });
            vcx.background_executor
                .advance_clock(Duration::from_secs(1));
            draw(vcx);
            let (notice, _) = viewer.read_with(vcx, |viewer, _| viewer.drawn_status());
            assert!(!notice.starts_with("Going"), "{name}: {notice}");
            vcx.simulate_keystrokes("ctrl-1");
            wait_until(vcx, |vcx| {
                !viewed(&workspace, vcx).is_empty()
                    && viewer.read_with(vcx, |viewer, _| viewer.page_under_way().is_none())
            });
            let at = viewer.read_with(vcx, |viewer, _| viewer.current_offset());
            assert_eq!(at, 0, "{name}");
            viewer.update_in(vcx, |viewer, window, cx| {
                viewer.run_command("view.mode_auto", window, cx);
            });
        }
    });
}

/// A text that is damaged further on shows its first page, and says for as long
/// as it is shown that the rest can't be read, beside the keys.
#[gpui::test]
fn a_text_that_is_damaged_further_on_says_so(cx: &mut TestAppContext) {
    use crate::viewer::worker::{Reply, Unproven};
    const SAYS: &str = "The file can\u{2019}t be read to its end: it is damaged or cut short.";
    let text: String = (0..400_000).map(|n| format!("line {n}\n")).collect();
    let whole = deflated("a.txt", text.as_bytes());
    let damaged = |mut archive: Vec<u8>| {
        let at = archive.len() * 9 / 10;
        archive[at] ^= 0xff;
        archive
    };
    let (_dir, dir) = folder(&[
        ("packed.zip", damaged(whole.clone())),
        ("stored.zip", damaged(zip(&[("a.txt", text.as_bytes())]))),
        ("whole.zip", whole),
    ]);
    with_workspace(cx, |workspace, vcx| {
        let table = left_at(&workspace, vcx, &dir);
        let viewer = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |ws, _| ws.viewer.clone().unwrap())
        };
        let position = |vcx: &mut VisualTestContext| {
            let viewer = viewer(vcx);
            viewer.read_with(vcx, |viewer, _| viewer.position_text())
        };
        for name in ["packed.zip", "stored.zip", "whole.zip"] {
            press_on(vcx, &table, name, "enter");
            wait_at(vcx, &table, &dir.join(name));
            press_on(vcx, &table, "a.txt", "f3");
            wait_until(vcx, |vcx| !viewed(&workspace, vcx).is_empty());
            wait_until(vcx, |vcx| !position(vcx).contains("indexing"));
            draw(vcx);
            assert_eq!(viewed(&workspace, vcx)[0], "line 0", "{name}");
            let (notice, keys) = viewer(vcx).read_with(vcx, |viewer, _| viewer.drawn_status());
            assert!(keys.starts_with("Esc close"), "{name}: {keys}");
            if name == "whole.zip" {
                assert_eq!(notice, "");
                wait_until(vcx, |vcx| position(vcx) == "Line 1 of 400,000 \u{b7} 0%");
                // Nor is it counted on when a password can't be checked.
                viewer(vcx).update(vcx, |viewer, cx| {
                    let (fraction, complete) = (0.5, false);
                    viewer.on_reply(Reply::IndexProgress { fraction, complete }, cx);
                    viewer.on_reply(Reply::Unproven(Some(Unproven::Checking)), cx);
                    assert!(viewer.is_counting());
                    viewer.on_reply(Reply::Unproven(Some(Unproven::Unread)), cx);
                    assert!(!viewer.is_counting());
                    // Counted once more, it isn't known yet that it can't be.
                    viewer.on_reply(Reply::Unproven(None), cx);
                    viewer.on_reply(Reply::Unread(SAYS.to_string()), cx);
                });
                draw(vcx);
                let notice = |vcx: &mut VisualTestContext| {
                    viewer(vcx).read_with(vcx, |viewer, _| viewer.drawn_status().0)
                };
                assert_eq!(notice(vcx), SAYS);
                viewer(vcx).update(vcx, |viewer, cx| {
                    let (fraction, complete) = (0.0, false);
                    viewer.on_reply(Reply::IndexProgress { fraction, complete }, cx);
                });
                draw(vcx);
                assert_eq!(notice(vcx), "");
            } else {
                assert_eq!(notice, SAYS, "{name}");
                assert_eq!(position(vcx), "Line 1 \u{b7} 0%", "{name}");
            }
            if name == "packed.zip" {
                // The end can't be shown: that is said until a page is there.
                let notice = |vcx: &mut VisualTestContext| {
                    draw(vcx);
                    viewer(vcx).read_with(vcx, |viewer, _| viewer.drawn_status().0)
                };
                vcx.simulate_keystrokes("ctrl-end");
                wait_until(vcx, |vcx| notice(vcx) != SAYS);
                assert_eq!(
                    notice(vcx),
                    "That part can\u{2019}t be read: the file is damaged or cut short."
                );
                assert_eq!(viewed(&workspace, vcx)[0], "line 0");
                vcx.simulate_keystrokes("ctrl-home");
                wait_until(vcx, |vcx| notice(vcx) == SAYS);
            }
            vcx.simulate_keystrokes("escape");
            vcx.simulate_keystrokes("backspace");
            wait_at(vcx, &table, &dir);
        }
    });
}

#[gpui::test]
fn f3_and_ctrl_q_show_files_inside_an_archive(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(3, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let members: &[(&str, &[u8])] = &[
            ("one.txt", b"first\nsecond"),
            ("pic.png", png.get_ref()),
            ("two.txt", b"other"),
        ];
        let (_dir, dir) = folder(&[("a.zip", zip(members)), ("a.tar.gz", tar_gz(members))]);
        let table = left_at(&workspace, vcx, &dir);
        for archive in ["a.zip", "a.tar.gz"] {
            press_on(vcx, &table, archive, "enter");
            wait_at(vcx, &table, &dir.join(archive));
            press_on(vcx, &table, "one.txt", "f3");
            wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["first", "second"]);
            vcx.dispatch_action(crate::viewer::ViewerNextFile);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, cx| {
                    let viewer = ws.viewer.as_ref().unwrap().read(cx);
                    viewer.mode() == Some(crate::viewer::Mode::Image) && viewer.has_image()
                })
            });
            vcx.dispatch_action(crate::viewer::ViewerNextFile);
            wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["other"]);
            assert_eq!(cursor(vcx, &table).as_deref(), Some("two.txt"));
            vcx.dispatch_action(crate::viewer::ViewerClose);

            vcx.simulate_keystrokes("ctrl-q");
            let quick = |vcx: &mut VisualTestContext| {
                workspace.read_with(vcx, |ws, cx| {
                    let viewer = &ws.quick_view.as_ref().unwrap().viewer;
                    viewer.read(cx).visible_rows()
                })
            };
            wait_until_live(vcx, |vcx| {
                draw(vcx);
                quick(vcx) == ["other"]
            });
            vcx.simulate_keystrokes("ctrl-q");
            vcx.simulate_keystrokes("backspace");
            wait_at(vcx, &table, &dir);
            wait_all_closed(&workspace, vcx);
        }
    });
}

/// What no password helps with says why, and none is asked for. And
/// an archive replaced under an open viewer is said in plain words.
#[gpui::test]
fn the_viewer_says_why_a_file_in_an_archive_cannot_be_read(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let plain = zip(&[("one.txt", b"first"), ("two.txt", b"second")]);
        // PKWARE strong encryption: bits 0 and 6 of the flags, in the local
        // header and in the directory.
        let mut strong = zip(&[("s.txt", b"xxxxxxxxxxxxxxxx")]);
        let entry = strong.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        for flags in [6, entry + 8] {
            strong[flags] |= 0x41;
        }
        let (_dir, dir) = folder(&[("plain.zip", plain), ("strong.zip", strong)]);
        let table = left_at(&workspace, vcx, &dir);
        // A password would not help with this one, and it is not said to.
        press_on(vcx, &table, "strong.zip", "enter");
        wait_at(vcx, &table, &dir.join("strong.zip"));
        press_on(vcx, &table, "s.txt", "f3");
        wait_until(vcx, |vcx| view_status(&workspace, vcx).is_some());
        let status = view_status(&workspace, vcx).unwrap();
        assert!(status.contains("strong encryption"), "{status}");
        assert!(!status.contains("password-protected"), "{status}");
        assert!(workspace.read_with(vcx, |ws, _| ws.password_dialog.is_none()));
        vcx.dispatch_action(crate::viewer::ViewerClose);
        vcx.simulate_keystrokes("backspace");
        wait_at(vcx, &table, &dir);

        press_on(vcx, &table, "plain.zip", "enter");
        wait_at(vcx, &table, &dir.join("plain.zip"));
        press_on(vcx, &table, "one.txt", "f3");
        wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["first"]);
        std::fs::write(
            dir.join("plain.zip"),
            zip(&[("one.txt", b"FIRST and more")]),
        )
        .unwrap();
        vcx.dispatch_action(crate::viewer::ViewerNextFile);
        wait_until(vcx, |vcx| view_status(&workspace, vcx).is_some());
        let status = view_status(&workspace, vcx).unwrap();
        assert!(status.starts_with("The archive changed."), "{status}");
    });
}

// -- typed paths, bookmarks -----------------------------------------------

#[gpui::test]
fn the_path_bar_and_the_hotlist_lead_into_archives(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let inner = zip(&[("deep/f", b"f")]);
        let (_dir, dir) = folder(&[
            ("a.zip", zip(&[("docs/inner.zip", &inner), ("t", b"t")])),
            ("text", b"text".to_vec()),
        ]);
        let table = left_at(&workspace, vcx, &dir);
        let type_path = |vcx: &mut VisualTestContext, text: &str| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.open_path_bar(PanelSide::Left, window, cx);
            });
            let bar = workspace.read_with(vcx, |ws, _| ws.path_bar.clone().unwrap());
            bar.update_in(vcx, |bar, window, cx| {
                bar.set_value_for_test(text, window, cx);
                bar.confirm(window, cx);
            });
            wait_until_no_draw(vcx, |vcx| {
                workspace.read_with(vcx, |ws, cx| match &ws.path_bar {
                    None => true,
                    Some(bar) => bar.read(cx).error().is_some(),
                })
            });
            let error = workspace.update_in(vcx, |ws, window, cx| {
                let bar = ws.path_bar.clone()?;
                let error = bar.read(cx).error().map(str::to_string);
                ws.close_path_bar(window, cx);
                error
            });
            error.unwrap_or_default()
        };
        let deep = dir.join("a.zip/docs/inner.zip/deep");
        assert_eq!(type_path(vcx, deep.to_str().unwrap()), "");
        wait_at(vcx, &table, &deep);
        // Relative to where the panel is, inside the archive.
        assert_eq!(type_path(vcx, "../../.."), "");
        wait_at(vcx, &table, &dir.join("a.zip"));
        assert_eq!(type_path(vcx, "docs"), "");
        wait_at(vcx, &table, &dir.join("a.zip/docs"));
        for (nowhere, why) in [
            ("nowhere", "No such folder or archive"),
            ("../t/x", "Not a folder or an archive"),
        ] {
            let error = type_path(vcx, nowhere);
            assert!(error.starts_with(why), "{nowhere}: {error}");
            wait_at(vcx, &table, &dir.join("a.zip/docs"));
        }
        let text = dir.join("text");
        let error = type_path(vcx, text.to_str().unwrap());
        assert!(error.starts_with("Not a folder or an archive"), "{error}");

        // Bookmarked in the archive, and gone back to.
        vcx.simulate_keystrokes("ctrl-shift-d");
        let bookmark = workspace.read_with(vcx, |ws, _| ws.hotlist_entries[0].path.clone());
        assert_eq!(Path::new(&bookmark), dir.join("a.zip/docs"));
        navigate_panel_to(vcx, &table, dir.clone());
        workspace.update_in(vcx, |ws, window, cx| {
            ws.hotlist_target_panel = PanelSide::Left;
            ws.navigate_to_hotlist_entry(bookmark, window, cx);
        });
        wait_at(vcx, &table, &dir.join("a.zip/docs"));
        assert_eq!(names(vcx, &table), ["inner.zip"]);
    });
}

// -- commands that take the focus -----------------------------------------

/// Run from the palette, each of these opens something to type or choose
/// in: it must have the keyboard once the palette is closed, and give it
/// back to the panel.
#[gpui::test]
fn what_the_palette_opens_has_the_keyboard(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.txt", b"a".to_vec())]);
        let data = tempfile::tempdir().unwrap();
        OpenerFixture::install(data.path(), vcx);
        let table = left_at(&workspace, vcx, &dir);
        let (mut lost, mut not_back) = (Vec::new(), Vec::new());
        for id in [
            "cmdline.focus",
            "hotlist.open",
            "tool.search",
            "file.open_with",
            "view.open",
        ] {
            focus_left_panel(&workspace, vcx);
            table.update(vcx, |t, cx| t.select_file_by_name("a.txt", cx));
            draw(vcx);
            run_from_palette(&workspace, vcx, id);
            // Open With looks its programs up first.
            wait_until(vcx, |vcx| {
                id != "file.open_with" || workspace.read_with(vcx, |ws, _| ws.open_with.is_some())
            });
            let panel = table.read_with(vcx, |t, cx| t.focus_handle(cx));
            if vcx.update(|window, cx| panel.contains_focused(window, cx)) {
                lost.push(id);
            }
            workspace.update_in(vcx, |ws, window, cx| match id {
                "hotlist.open" => ws.close_hotlist(window, cx),
                "tool.search" => ws.close_search_dialog_from_outside(window, cx),
                "view.open" => ws.close_viewer(window, cx),
                "file.open_with" => ws.close_open_with(window, cx),
                _ => ws.focus_active_panel(window, cx),
            });
            let back = vcx.update(|window, _| panel.is_focused(window));
            if !back {
                not_back.push(id);
            }
        }
        assert!(
            lost.is_empty() && not_back.is_empty(),
            "the panel kept the keyboard: {lost:?}; it did not get it back: {not_back:?}"
        );
    });
}

// -- commands and navigations that follow each other ----------------------

/// From now on reading a file on disk takes an hour to begin: an archive
/// being opened stays so.
pub(super) fn stall(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    let slow = SlowLocalFs {
        inner: LocalFs,
        delay: Duration::from_secs(3600),
    };
    let archives = archives(workspace, vcx);
    archives
        .table()
        .register_root(duet_types::MountId::local(), Arc::new(slow));
}

/// Types `line` into the command line and presses Enter.
fn run_line(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, line: &str) {
    let cl = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
    cl.update_in(vcx, |cl, window, cx| {
        cl.replace_text(line.to_string(), window, cx);
        cl.execute(false, window, cx);
    });
}

fn not_run(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> String {
    workspace.read_with(vcx, |ws, cx| {
        ws.command_line.read(cx).not_run_text().to_string()
    })
}

fn typed_line(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> String {
    workspace.read_with(vcx, |ws, cx| ws.command_line.read(cx).value(cx))
}

/// What is typed right after `cd` runs where the `cd` leads, and nowhere
/// else: relative `cd`s one after the other, and then a command.
#[gpui::test]
fn a_command_typed_after_cd_runs_in_the_new_folder(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[]);
        std::fs::create_dir_all(dir.join("sub/deep")).unwrap();
        let table = left_at(&workspace, vcx, &dir);
        for (cds, place) in [
            (&["cd sub"][..], dir.join("sub")),
            (&["cd ..", "cd sub", "cd deep"][..], dir.join("sub/deep")),
        ] {
            for cd in cds {
                run_line(&workspace, vcx, cd);
                if *cd == "cd .." {
                    wait_at(vcx, &table, &dir);
                }
            }
            if cds.len() > 1 {
                wait_at(vcx, &table, &place);
                run_line(&workspace, vcx, "cd ../..");
                wait_at(vcx, &table, &dir);
                run_line(&workspace, vcx, "cd sub/deep");
            }
            run_line(&workspace, vcx, "echo x > made");
            wait_until_no_draw(vcx, |_| {
                place.join("made").exists() || dir.join("made").exists()
            });
            assert!(place.join("made").exists());
            assert!(!dir.join("made").exists());
            wait_until_no_draw(vcx, |vcx| {
                workspace.read_with(vcx, |ws, cx| {
                    ws.command_line.read(cx).answer_entity().is_none()
                })
            });
            assert_eq!(typed_line(&workspace, vcx), "");
        }
    });
}

/// The `cd` fails, is cancelled, is overtaken by another navigation, or
/// the user goes to the other panel: the command does not run at all, and
/// is shown as not run.
#[gpui::test]
fn a_command_typed_after_a_cd_that_leads_nowhere_does_not_run(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("f", b"f")]))]);
        let (_other, other) = folder(&[]);
        let right = active_table_on(&workspace, vcx, PanelSide::Right);
        navigate_panel_to(vcx, &right, other.clone());
        let table = left_at(&workspace, vcx, &dir);
        let nothing_ran = |vcx: &mut VisualTestContext, what: &str| {
            for _ in 0..20 {
                vcx.run_until_parked();
                std::thread::sleep(Duration::from_millis(10));
            }
            for place in [&dir, &other] {
                assert!(!place.join("made").exists(), "{what}: {}", place.display());
            }
            assert_eq!(typed_line(&workspace, vcx), "", "{what}");
            assert!(not_run(&workspace, vcx).contains("echo x > made"), "{what}");
        };
        run_line(&workspace, vcx, "cd nowhere");
        run_line(&workspace, vcx, "echo x > made");
        nothing_ran(vcx, "failed");

        stall(&workspace, vcx);
        for what in ["Esc", "a navigation", "the other panel"] {
            focus_left_panel(&workspace, vcx);
            run_line(&workspace, vcx, "cd a.zip");
            run_line(&workspace, vcx, "echo x > made");
            match what {
                "Esc" => vcx.simulate_keystrokes("escape"),
                "a navigation" => table.update_in(vcx, |t, window, cx| {
                    t.navigate_to_path(dir.clone(), window, cx);
                }),
                _ => {
                    focus_right_panel(&workspace, vcx);
                    draw(vcx);
                    archives(&workspace, vcx)
                        .table()
                        .register_root(duet_types::MountId::local(), Arc::new(LocalFs));
                    table.update_in(vcx, |t, window, cx| {
                        t.navigate_to_path(dir.clone(), window, cx);
                    });
                }
            }
            nothing_ran(vcx, what);
        }
        // Nothing is waited for any more: it runs now, here.
        focus_left_panel(&workspace, vcx);
        draw(vcx);
        run_line(&workspace, vcx, "echo x > made");
        wait_until_no_draw(vcx, |_| dir.join("made").exists());
    });
}

/// The folder for temporary copies can be changed by other users: that is
/// said, not that the archive cannot be read.
#[gpui::test]
fn an_unsafe_cache_folder_is_named(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    with_workspace(cx, |workspace, vcx| {
        let root = tempfile::tempdir().unwrap();
        let cache = std::fs::canonicalize(root.path()).unwrap().join("cache");
        std::fs::create_dir(&cache).unwrap();
        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o777)).unwrap();
        workspace.update(vcx, |ws, cx| {
            let config = duet_vfs::MountTableConfig {
                spill_root: Some(cache.join("mounts")),
                ..duet_vfs::MountTableConfig::default()
            };
            let limits = duet_archive::ArchiveLimits::DEFAULT;
            cx.set_global(Archives::new(config, limits, ws.tokio_handle.clone()));
        });
        let inner = zip(&[("f", b"f")]);
        let (_dir, dir) = folder(&[("outer.tar.gz", tar_gz(&[("inner.zip", &inner)]))]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "outer.tar.gz", "enter");
        wait_at(vcx, &table, &dir.join("outer.tar.gz"));
        // By its path, whose failure is told where the test can read it.
        let inner = dir.join("outer.tar.gz/inner.zip");
        run_line(&workspace, vcx, &format!("cd {}", inner.display()));
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| !ws.told.is_empty())
        });
        let told = workspace.read_with(vcx, |ws, _| ws.told.join("\n"));
        assert!(told.contains("inner.zip"), "{told}");
        assert!(told.contains(&*cache.to_string_lossy()), "{told}");
        assert!(told.contains("other users can change"), "{told}");
        assert!(!told.contains("permission to read"), "{told}");
    });
}

/// Esc right after `cd` is the way back to the panel: the `cd` goes on.
#[gpui::test]
fn esc_right_after_cd_goes_to_the_panel_and_not_back(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[]);
        std::fs::create_dir(dir.join("sub")).unwrap();
        let table = left_at(&workspace, vcx, &dir);
        let line = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
        for (cd, place) in [("cd sub", dir.join("sub")), ("cd ..", dir.clone())] {
            // Both keys before the answer can come.
            line.update_in(vcx, |line, window, cx| {
                line.focus(window, cx);
                line.replace_text(cd.to_string(), window, cx);
                line.execute(false, window, cx);
                assert_eq!(line.value(cx), "");
            });
            assert!(table.read_with(vcx, |t, _| t.is_leaving() || t.current_dir() == place));
            line.update_in(vcx, |line, window, cx| line.escape(window, cx));
            wait_at(vcx, &table, &place);
            workspace.update_in(vcx, |ws, window, cx| {
                assert_eq!(
                    ws.panel_side_with_focus(window, cx),
                    Some(PanelSide::Left),
                    "{cd}"
                );
            });
        }
        assert_eq!(workspace.read_with(vcx, |ws, _| ws.told.clone()), [""; 0]);
    });
}

/// `cd` was entered and is being looked up: the panel still has the old
/// folder's rows, and no file key acts on them. An Esc for the panel does
/// not stop the `cd`. When it takes long, the footer says so; from then on
/// the keys work, and Esc gives it up.
#[gpui::test]
fn file_keys_do_nothing_until_the_panel_says_where_cd_goes(cx: &mut TestAppContext) {
    with_no_confirmation(cx, |workspace, vcx| {
        let files = [("a.zip", zip(&[("f", b"f")])), ("b.txt", b"b".to_vec())];
        let (_dir, dir) = folder(&files);
        let table = left_at(&workspace, vcx, &dir);
        table.update(vcx, |t, cx| t.select_file_by_name("b.txt", cx));
        stall(&workspace, vcx);
        run_line(&workspace, vcx, "cd a.zip");
        assert!(table.read_with(vcx, |t, _| t.is_leaving()));

        assert_eq!(what_file_keys_do(&workspace, vcx), [""; 0]);
        vcx.simulate_keystrokes("insert");
        vcx.simulate_keystrokes("space");
        vcx.simulate_keystrokes("enter");
        assert_eq!(selected_names_of(vcx, &table), [""; 0]);
        assert!(dir.join("b.txt").exists());
        vcx.simulate_keystrokes("escape");
        assert!(table.read_with(vcx, |t, _| t.is_leaving()), "goes on");

        let line = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
        for from in ["the panel", "the command line"] {
            if from == "the command line" {
                run_line(&workspace, vcx, "cd a.zip");
            }
            vcx.executor().advance_clock(Duration::from_secs(1));
            vcx.run_until_parked();
            table.read_with(vcx, |t, _| {
                assert!(t.is_opening() && !t.is_leaving());
                assert!(t.archive_status_text().unwrap().contains("a.zip"));
            });
            focus_left_panel(&workspace, vcx);
            vcx.simulate_keystrokes("ctrl-c");
            let copied = vcx.update(|_, cx| crate::clipboard::read_files(cx));
            assert!(copied.is_some(), "the panel is where it says");
            if from == "the command line" {
                line.update_in(vcx, |line, window, cx| line.focus(window, cx));
            }
            vcx.simulate_keystrokes("escape");
            assert!(!table.read_with(vcx, |t, _| t.is_opening()), "{from}");
            let told = workspace.read_with(vcx, |ws, _| ws.told.clone());
            let told = told
                .iter()
                .any(|m| m == "\u{201c}cd a.zip\u{201d} was given up.");
            // Esc in the panel does what the footer says it does.
            assert_eq!(told, from == "the command line");
            workspace.update(vcx, |ws, _| ws.told.clear());
            vcx.run_until_parked();
        }
    });
}

/// The history of a locked tab leads to an archive that is gone: the tab
/// stays, and a new one shows the folder the archive was in.
#[gpui::test]
fn a_locked_tab_stays_when_its_history_leads_to_a_deleted_archive(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("f", b"f")]))]);
        let (_home, home) = folder(&[]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &dir.join("a.zip"));
        navigate_panel_to(vcx, &table, home.clone());
        std::fs::remove_file(dir.join("a.zip")).unwrap();
        let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        panel.update(vcx, |panel, cx| panel.toggle_lock(cx));
        vcx.simulate_keystrokes("alt-left");
        wait_until_no_draw(vcx, |vcx| settled(vcx, &table));
        vcx.run_until_parked();
        assert_eq!(where_is(vcx, &table), home.to_string_lossy());
        let shown = active_table_on(&workspace, vcx, PanelSide::Left);
        assert_ne!(shown, table);
        wait_at(vcx, &shown, &dir);
    });
}

/// A tab in an archive on the drive that is opening another one elsewhere
/// is still in the first: unmounting leaves it.
#[gpui::test]
fn unmounting_leaves_an_archive_whose_tab_is_opening_another(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_stick, stick) = folder(&[("a.zip", zip(&[("f", b"f")]))]);
        let (_home, home) = folder(&[("b.zip", zip(&[("g", b"g")]))]);
        let volume = crate::drive_menu::fake::stick("sdb1", "STICK", stick.to_str());
        let fake = install_fake_drives(&workspace, vcx, vec![volume]);
        let table = left_at(&workspace, vcx, &home);
        navigate_panel_to(vcx, &table, stick.clone());
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &stick.join("a.zip"));
        stall(&workspace, vcx);
        workspace.update_in(vcx, |ws, window, cx| {
            let place = home.join("b.zip");
            ws.go_to_typed_path(PanelSide::Left, place, |_, _, _| {}, window, cx);
        });
        assert!(table.read_with(vcx, |t, _| t.is_opening()));
        workspace.update_in(vcx, |ws, window, cx| {
            let id = duet_platform::mounts::VolumeId::new("sdb1");
            ws.start_drive_action(DriveAction::Unmount, id, "STICK".into(), None, window, cx);
        });
        wait_until_no_draw(vcx, |_| !fake.calls().is_empty());
        let live = archives(&workspace, vcx).table().live();
        let on_stick = live
            .iter()
            .filter(|m| format!("{:?}", m.id).contains("a.zip"));
        assert_eq!(on_stick.count(), 0, "{live:?}");
        assert_eq!(where_is(vcx, &table), stick.to_string_lossy());
        assert!(table.read_with(vcx, |t, _| t.is_opening()), "goes on");
    });
}

/// The path bar waits for the archive it asked for; when something else
/// takes the panel elsewhere it stops waiting.
#[gpui::test]
fn the_path_bar_hears_that_its_archive_was_given_up(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("f", b"f")]))]);
        let table = left_at(&workspace, vcx, &dir);
        stall(&workspace, vcx);
        workspace.update_in(vcx, |ws, window, cx| {
            ws.open_path_bar(PanelSide::Left, window, cx);
        });
        let bar = workspace.read_with(vcx, |ws, _| ws.path_bar.clone().unwrap());
        bar.update_in(vcx, |bar, window, cx| {
            bar.set_value_for_test("a.zip", window, cx);
            bar.confirm(window, cx);
        });
        assert!(table.read_with(vcx, |t, _| t.is_opening()));
        assert!(bar.read_with(vcx, |bar, _| bar.is_awaiting()));
        table.update_in(vcx, |t, window, cx| {
            t.navigate_to_path(dir.clone(), window, cx);
        });
        wait_until_no_draw(vcx, |vcx| !bar.read_with(vcx, |bar, _| bar.is_awaiting()));
        assert!(bar.read_with(vcx, |bar, _| bar.error().is_none()));
    });
}

/// The drive with the archive is pulled out: that is not the archive being
/// deleted, and the notice must not say so.
#[gpui::test]
fn an_archive_whose_folder_went_with_it_cannot_be_reached(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_base, base) = folder(&[]);
        let stick = base.join("STICK");
        std::fs::create_dir(&stick).unwrap();
        std::fs::write(stick.join("a.zip"), zip(&[("f", b"f")])).unwrap();
        let table = left_at(&workspace, vcx, &stick);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &stick.join("a.zip"));
        std::fs::rename(&stick, base.join("gone")).unwrap();
        vcx.simulate_keystrokes("f2");
        let mut notices = Vec::new();
        wait_until_live(vcx, |vcx| {
            let notice = last_notice(vcx, &table);
            if notices.last() != Some(&notice) {
                notices.push(notice);
            }
            where_is(vcx, &table) == base.to_string_lossy()
        });
        let about = notices.iter().find(|n| n.contains("a.zip")).cloned();
        let about = about.unwrap_or_default();
        assert!(about.contains("can\u{2019}t be reached"), "{notices:?}");
    });
}

/// Enter held down, or pressed again out of impatience, goes on opening
/// the same archive; Enter on another one opens that instead.
#[gpui::test]
fn asking_for_the_archive_being_opened_does_not_start_over(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[
            ("a.zip", zip(&[("f", b"f")])),
            ("b.zip", zip(&[("g", b"g")])),
        ]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &dir.join("a.zip"));
        vcx.simulate_keystrokes("backspace");
        wait_at(vcx, &table, &dir);
        wait_all_closed(&workspace, vcx);
        // The index is not to be had from the cache.
        std::fs::write(dir.join("a.zip"), zip(&[("f", b"changed")])).unwrap();
        stall(&workspace, vcx);
        let started = |vcx: &mut VisualTestContext| table.read_with(vcx, |t, _| t.openings());
        press_on(vcx, &table, "a.zip", "enter");
        let first = started(vcx);
        vcx.simulate_keystrokes("enter enter");
        assert_eq!(started(vcx), first);
        press_on(vcx, &table, "b.zip", "enter");
        assert!(started(vcx) > first);
        vcx.simulate_keystrokes("alt-left");
        let back = started(vcx);
        vcx.simulate_keystrokes("alt-left");
        assert_eq!(started(vcx), back);
        assert!(table.read_with(vcx, |t, _| t.is_opening()));
    });
}

/// Names a hostile archive chose: shown written out, so that a name can
/// neither read as another nor break the row; opened by their real name.
#[gpui::test]
fn control_and_bidi_characters_in_names_are_written_out(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let hostile = "exe\u{202e}gpj.\u{202e}t";
        let (_dir, dir) = folder(&[("a.zip", zip(&[(hostile, b"text"), ("plain.t", b"p")]))]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &dir.join("a.zip"));
        assert!(names(vcx, &table).contains(&hostile.to_string()));
        let shown = table.read_with(vcx, |t, cx| t.state().read(cx).delegate().shown_names());
        assert_eq!(shown, ["exe[U+202E]gpj.[U+202E]t", "plain.t"]);
        press_on(vcx, &table, hostile, "f3");
        wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["text"]);
    });
}

/// An archive being written is opened again and again: the longer that
/// takes, the longer until the next time. A folder shown next is not held
/// back by it.
#[gpui::test]
fn reopening_a_slow_archive_backs_off(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("f", b"f")]))]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &dir.join("a.zip"));
        let wait = |vcx: &mut VisualTestContext| table.read_with(vcx, |t, _| t.live_interval());
        assert_eq!(wait(vcx), Duration::from_millis(500));
        let slow = SlowLocalFs {
            inner: LocalFs,
            delay: Duration::from_millis(700),
        };
        let mounts = archives(&workspace, vcx);
        mounts
            .table()
            .register_root(duet_types::MountId::local(), Arc::new(slow));
        std::fs::write(dir.join("a.zip"), zip(&[("f", b"f"), ("g", b"g")])).unwrap();
        vcx.simulate_keystrokes("f2");
        wait_until_live(vcx, |vcx| names(vcx, &table) == ["f", "g"]);
        // Eight times what it took, and beyond what a folder may take.
        // That look, that is: one after it found nothing new and was quick.
        let longest = table.read_with(vcx, |t, _| t.longest_archive_interval());
        assert!(longest > Duration::from_secs(5), "{longest:?}");
        vcx.simulate_keystrokes("backspace");
        wait_at(vcx, &table, &dir);
        assert!(wait(vcx) <= Duration::from_secs(5));
    });
}

/// A job starts on the drive while its archives are being closed: the
/// unmount is refused as if it had been there from the start.
#[gpui::test]
fn a_job_that_starts_while_archives_close_keeps_the_drive(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_stick, stick) = folder(&[("a.zip", zip(&[("f", b"f")])), ("big", vec![1; 4096])]);
        let (_home, home) = folder(&[]);
        let volume = crate::drive_menu::fake::stick("sdb1", "STICK", stick.to_str());
        let fake = install_fake_drives(&workspace, vcx, vec![volume]);
        let table = left_at(&workspace, vcx, &stick);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &stick.join("a.zip"));
        // Something that does not let go of the archive in time.
        let mounts = archives(&workspace, vcx);
        let id = table.read_with(vcx, |t, _| match t.location() {
            PanelLocation::Virtual(at) => at.mount().clone(),
            PanelLocation::Local(_) => panic!("on disk"),
        });
        let runtime = workspace.read_with(vcx, |ws, _| ws.tokio_handle.clone());
        let ticket = crate::archives::OpenTicket::default();
        let held = runtime.block_on(mounts.mount(&id, &ticket)).unwrap();
        workspace.update_in(vcx, |ws, window, cx| {
            let id = duet_platform::mounts::VolumeId::new("sdb1");
            ws.start_drive_action(DriveAction::Unmount, id, "STICK".into(), None, window, cx);
        });
        wait_until_no_draw(vcx, |vcx| where_is(vcx, &table) == stick.to_string_lossy());
        let (queue, state_dir) = workspace.read_with(vcx, |ws, _| {
            (ws.queue.clone(), ws.state_dir.clone().unwrap())
        });
        let _held = hold_file(&stick.join("big"));
        let slow: Arc<dyn FileSystem> = Arc::new(SlowLocalFs {
            inner: LocalFs,
            delay: Duration::ZERO,
        });
        let source = crate::file_table::local_vpath(&stick.join("big")).unwrap();
        let to = crate::file_table::local_vpath(&home).unwrap();
        enqueue_slow_copy(&runtime, queue, slow, source, to, state_dir);
        wait_until_no_draw(vcx, |vcx| !drive_notices(&workspace, vcx).is_empty());
        let said = drive_notices(&workspace, vcx);
        assert!(said[0].contains("not unmounted"), "{said:?}");
        assert!(fake.calls().is_empty());
        drop(held);
    });
}

/// A zip in an archive that is one by its name alone: said so, and how to
/// see what it is.
#[gpui::test]
fn enter_on_a_member_named_like_an_archive_says_it_is_none(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("x.zip", b"plain text")]))]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "a.zip", "enter");
        wait_at(vcx, &table, &dir.join("a.zip"));
        press_on(vcx, &table, "x.zip", "enter");
        wait_until_no_draw(vcx, |vcx| !last_notice(vcx, &table).is_empty());
        assert_eq!(
            last_notice(vcx, &table),
            "\u{201c}x.zip\u{201d} isn\u{2019}t an archive Duet can open. F3 views it."
        );
    });
}

/// What does not fit beside "Opening…" and in the path bar's error is the
/// folder, which the user knows.
#[gpui::test]
fn opening_and_its_error_name_the_file_alone(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("f", b"f")]))]);
        let table = left_at(&workspace, vcx, &dir);
        let missing = not_a_folder(&OpenError::Missing, &dir.join("no.zip")).unwrap();
        assert_eq!(missing, "No such folder or archive: no.zip");
        stall(&workspace, vcx);
        workspace.update_in(vcx, |ws, window, cx| {
            let place = dir.join("a.zip");
            ws.go_to_typed_path(PanelSide::Left, place, |_, _, _| {}, window, cx);
        });
        let status = |vcx: &mut VisualTestContext| {
            table.read_with(vcx, |t, _| t.archive_status_text().unwrap_or_default())
        };
        wait_until_live(vcx, |vcx| !status(vcx).is_empty());
        let text = status(vcx);
        assert!(!text.contains('/'), "{text}");
        assert!(text.contains("a.zip"), "{text}");
        assert!(text.contains("Esc cancels"), "{text}");
    });
}

/// In a locked tab a `cd` opens a new tab, a moment later, and that one
/// opens the archive: a command typed after it waits for both, and never
/// runs in the locked folder.
#[gpui::test]
fn a_command_typed_after_cd_in_a_locked_tab_runs_in_the_new_tab(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let (_dir, dir) = folder(&[("a.zip", zip(&[("f", b"f")]))]);
        std::fs::create_dir(dir.join("sub")).unwrap();
        let locked = left_at(&workspace, vcx, &dir);
        let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
        panel.update(vcx, |panel, cx| panel.toggle_lock(cx));
        run_line(&workspace, vcx, "cd sub");
        run_line(&workspace, vcx, "echo x > made");
        wait_until_live(vcx, |_| {
            dir.join("sub/made").exists() || dir.join("made").exists()
        });
        assert!(!dir.join("made").exists());
        wait_until_live(vcx, |vcx| {
            workspace.read_with(vcx, |ws, cx| {
                ws.command_line.read(cx).answer_entity().is_none()
            })
        });
        assert_eq!(where_is(vcx, &locked), dir.to_string_lossy());

        // Into an archive: there the command is refused, not run beside it.
        panel.update_in(vcx, |panel, window, cx| panel.close_active(window, cx));
        assert_eq!(active_table_on(&workspace, vcx, PanelSide::Left), locked);
        take_refusal(vcx);
        run_line(&workspace, vcx, "cd a.zip");
        run_line(&workspace, vcx, "echo x > made");
        wait_until_live(vcx, |vcx| {
            take_refusal(vcx) == Some(LocalAction::RunCommand)
        });
        assert!(!dir.join("made").exists());
        assert_eq!(typed_line(&workspace, vcx), "");
        assert!(not_run(&workspace, vcx).contains("echo x > made"));
        let shown = active_table_on(&workspace, vcx, PanelSide::Left);
        assert_eq!(where_is(vcx, &shown), dir.join("a.zip").to_string_lossy());
    });
}

/// Unmounting waits for an opening still in progress on the drive, and for
/// the archive it opened; not for one on another drive.
#[test]
fn closing_waits_for_an_opening_in_progress() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (_dir, dir) = folder(&[("a.zip", zip(&[("k", b"k")]))]);
    let config = duet_vfs::MountTableConfig {
        spill_root: None,
        ..Default::default()
    };
    let limits = duet_archive::ArchiveLimits::DEFAULT;
    let archives = Archives::new(config, limits, runtime.handle().clone());
    let held = hold_file(&dir.join("a.zip"));
    archives.table().register_root(
        duet_types::MountId::local(),
        Arc::new(SlowLocalFs {
            inner: LocalFs,
            delay: Duration::ZERO,
        }),
    );
    let id = duet_types::MountId::Nested {
        scheme: duet_types::Scheme::new("zip").unwrap(),
        parent: Arc::new(crate::archives::container_path(&dir.join("a.zip")).unwrap()),
    };
    runtime.block_on(async {
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let opening = tokio::spawn({
            let (archives, closed) = (archives.clone(), closed.clone());
            async move {
                let ticket = crate::archives::OpenTicket::default();
                let lease = archives.mount(&id, &ticket).await.unwrap();
                // Whoever opened it is a little late in letting go.
                tokio::time::sleep(Duration::from_millis(100)).await;
                closed.store(true, std::sync::atomic::Ordering::SeqCst);
                drop(lease);
            }
        });
        while archives.table().busy().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(archives.table().live().is_empty(), "still being opened");
        let limit = Duration::from_secs(60);
        archives.wait_closed(&[dir.join("b.zip")], limit).await;
        assert!(!opening.is_finished(), "another file is not waited for");
        assert!(!closed.load(std::sync::atomic::Ordering::SeqCst));
        drop(held);
        archives.wait_closed(&[dir.join("a.zip")], limit).await;
        assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(archives.table().live().is_empty());
        opening.await.unwrap();
    });
}

/// An archive inside a compressed one is read through a copy in the cache
/// folder.
#[gpui::test]
fn an_archive_in_a_tar_gz_opens_through_the_cache_folder(cx: &mut TestAppContext) {
    let cache = tempfile::tempdir().unwrap();
    with_workspace(cx, |workspace, vcx| {
        workspace.update(vcx, |ws, cx| {
            let config = duet_vfs::MountTableConfig {
                spill_root: Some(cache.path().join("mounts")),
                ..duet_vfs::MountTableConfig::default()
            };
            let limits = duet_archive::ArchiveLimits::DEFAULT;
            cx.set_global(Archives::new(config, limits, ws.tokio_handle.clone()));
        });
        let inner = zip(&[("docs/note.txt", b"first\nsecond"), ("top.txt", b"top")]);
        let inner_len = inner.len() as u64;
        let (_dir, dir) = folder(&[("outer.tar.gz", tar_gz(&[("inner.zip", &inner)]))]);
        let table = left_at(&workspace, vcx, &dir);
        press_on(vcx, &table, "outer.tar.gz", "enter");
        let outer = dir.join("outer.tar.gz");
        wait_at(vcx, &table, &outer);
        press_on(vcx, &table, "inner.zip", "enter");
        let inner = outer.join("inner.zip");
        wait_at(vcx, &table, &inner);
        assert_eq!(names(vcx, &table), ["docs", "top.txt"]);
        let copied = archives(&workspace, vcx).table().spill_bytes();
        assert_eq!(copied, inner_len, "through the cache folder");
        press_on(vcx, &table, "docs", "enter");
        wait_at(vcx, &table, &inner.join("docs"));
        press_on(vcx, &table, "note.txt", "f3");
        wait_until(vcx, |vcx| viewed(&workspace, vcx) == ["first", "second"]);
        vcx.simulate_keystrokes("escape");
        for place in [&inner, &outer, &dir] {
            vcx.simulate_keystrokes("backspace");
            wait_at(vcx, &table, place);
        }
        wait_all_closed(&workspace, vcx);
    });
}

mod password;
mod search;
