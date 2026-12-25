// SPDX-License-Identifier: MIT
//! Names with a line break in them, the second with text of both directions:
//! every dialog draws them, and a field nobody changed hands over the name
//! exactly as it is.

use super::*;

/// The parts of a test: where everything is, a folder with the name in the
/// left panel's folder, a file with it in that one, and `into`, with the name
/// too, in the right panel.
struct Broken {
    _root: tempfile::TempDir,
    name: &'static str,
    /// The left panel's folder.
    from: PathBuf,
    /// The file the cursor is on.
    file: PathBuf,
    /// The right panel's folder.
    into: PathBuf,
}

/// Opens the panels on folders of that name, the cursor on a file of it.
fn on_broken_names(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    name: &'static str,
) -> Broken {
    let root = tempfile::tempdir().unwrap();
    let from = root.path().join("from").join(name);
    let into = root.path().join("into").join(name);
    std::fs::create_dir_all(&from).unwrap();
    std::fs::create_dir_all(&into).unwrap();
    let file = from.join(name);
    std::fs::write(&file, b"text").unwrap();
    let right = workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
    navigate_panel_to(vcx, &right, into.clone());
    focus_left_panel_at(workspace, vcx, &from);
    let left = left_active_table(workspace, vcx);
    left.update(vcx, |t, cx| t.select_file_by_name(name, cx));
    draw(vcx);
    Broken {
        _root: root,
        name,
        from,
        file,
        into,
    }
}

fn draw(vcx: &mut VisualTestContext) {
    for _ in 0..2 {
        let _ = vcx.update(|window, cx| window.draw(cx));
        vcx.run_until_parked();
    }
}

/// Moves the right panel to a folder with an ordinary name.
fn into_an_ordinary_folder(
    workspace: &Entity<Workspace>,
    vcx: &mut VisualTestContext,
    at: &mut Broken,
) {
    at.into = at.into.with_file_name("plain");
    std::fs::create_dir(&at.into).unwrap();
    let right = workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
    navigate_panel_to(vcx, &right, at.into.clone());
}

/// The names of the files in `dir`.
fn listed(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// One test for each name.
macro_rules! with_these_names {
    ($($(#[$doc:meta])* $test:ident($ws:ident, $vcx:ident, $at:ident) $body:block)*) => {
        $(
            $(#[$doc])*
            mod $test {
                use super::*;

                fn check(cx: &mut TestAppContext, name: &'static str) {
                    with_workspace(cx, |workspace, $vcx| {
                        #[allow(unused_mut)]
                        let mut $at = on_broken_names(&workspace, $vcx, name);
                        let $ws = &workspace;
                        $body
                    });
                }

                #[gpui::test]
                fn one_direction(cx: &mut TestAppContext) {
                    check(cx, "a\nb");
                }

                #[gpui::test]
                fn both_directions(cx: &mut TestAppContext) {
                    check(cx, "a\n\u{5d0}\u{5d1}\u{5d2}");
                }

                /// Not a line break for GPUI, but one for the shaping.
                #[gpui::test]
                fn carriage_return(cx: &mut TestAppContext) {
                    check(cx, "a\r\u{5d0}\u{5d1}\u{5d2}");
                }
            }
        )*
    };
}

with_these_names! {
    f5_copies_into_the_folder(ws, vcx, at) {
        vcx.dispatch_action(CopyDialog);
        draw(vcx);
        press_enter(vcx);
        wait_until(vcx, |vcx| {
            at.into.join(at.name).is_file()
                && ws.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
        });
        draw(vcx);
        assert_eq!(listed(&at.into), [at.name]);
        assert_eq!(listed(&at.from), [at.name]);
    }

    f6_moves_into_the_folder(ws, vcx, at) {
        vcx.dispatch_action(MoveDialog);
        draw(vcx);
        press_enter(vcx);
        wait_until(vcx, |vcx| {
            !at.file.exists() && ws.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
        });
        draw(vcx);
        assert_eq!(listed(&at.into), [at.name]);
    }

    /// Enter at once changes nothing; a letter typed at the end is all that
    /// changes otherwise.
    shift_f6_keeps_the_line_break(ws, vcx, at) {
        vcx.dispatch_action(RenameDialog);
        open_rename_dialog_state(ws, vcx);
        draw(vcx);
        press_enter(vcx);
        wait_until(vcx, |vcx| ws.read_with(vcx, |ws, _| ws.rename_dialog.is_none()));
        assert_eq!(listed(&at.from), [at.name]);
        let (queue, ..) = queue_state_dir_and_handle(ws, vcx);
        assert!(queue.snapshot().is_empty());

        vcx.dispatch_action(RenameDialog);
        open_rename_dialog_state(ws, vcx);
        draw(vcx);
        vcx.simulate_input("x");
        draw(vcx);
        press_enter(vcx);
        wait_until(vcx, |_| !at.file.exists());
        assert_eq!(listed(&at.from), [format!("{}x", at.name)]);
        draw(vcx);
    }

    f7_makes_the_folder_in_this_one(ws, vcx, at) {
        vcx.dispatch_action(MkdirDialog);
        open_mkdir_dialog_state(ws, vcx);
        draw(vcx);
        vcx.simulate_input("new");
        draw(vcx);
        press_enter(vcx);
        wait_until(vcx, |_| at.from.join("new").is_dir());
        draw(vcx);
    }

    a_symlink_leads_to_the_name(ws, vcx, at) {
        vcx.dispatch_action(SymlinkDialog);
        open_link_dialog_state(ws, vcx);
        draw(vcx);
        press_enter(vcx);
        let link = at.into.join(at.name);
        wait_until(vcx, |_| link.is_symlink());
        assert_eq!(std::fs::read_link(&link).unwrap(), at.file);
        draw(vcx);
    }

    /// Of a copy; the new name is the old one and a letter.
    the_conflict_dialog_keeps_the_line_break(ws, vcx, at) {
        into_an_ordinary_folder(ws, vcx, &mut at);
        std::fs::write(at.into.join(at.name), b"other text").unwrap();
        vcx.dispatch_action(CopyDialog);
        draw(vcx);
        press_enter(vcx);
        wait_until(vcx, |vcx| ws.read_with(vcx, |ws, _| ws.conflict_dialog.is_some()));
        draw(vcx);
        vcx.dispatch_action(ConflictRename);
        draw(vcx);
        vcx.dispatch_action(duet_widgets::input::MoveEnd);
        vcx.simulate_input("x");
        draw(vcx);
        press_enter(vcx);
        let renamed = format!("{}x", at.name);
        wait_until(vcx, |_| at.into.join(&renamed).is_file());
        assert_eq!(listed(&at.into), [at.name.to_string(), renamed]);
        assert_eq!(std::fs::read(at.into.join(at.name)).unwrap(), b"other text");
    }

    the_attributes_dialog_is_drawn(ws, vcx, at) {
        vcx.dispatch_action(AttributesDialog);
        open_attributes_dialog_state(ws, vcx);
        draw(vcx);
        assert!(at.file.exists());
    }

    open_with_is_drawn(ws, vcx, at) {
        let data = tempfile::tempdir().unwrap();
        OpenerFixture::install(data.path(), vcx);
        // Of a type the fixture's program opens.
        let text = at.from.join(format!("{}.txt", at.name));
        std::fs::rename(&at.file, &text).unwrap();
        let left = left_active_table(ws, vcx);
        let name = text.file_name().unwrap().to_str().unwrap().to_string();
        wait_until(vcx, |vcx| table_names(vcx, &left) == [name.as_str()]);
        left.update(vcx, |t, cx| t.select_file_by_name(&name, cx));
        vcx.dispatch_action(OpenWith);
        wait_until(vcx, |vcx| ws.read_with(vcx, |ws, _| ws.open_with.is_some()));
        draw(vcx);
    }

    /// In a folder of that name, for a file of that name.
    the_search_finds_it(ws, vcx, at) {
        let dialog = open_search_dialog_state(ws, vcx);
        draw(vcx);
        run_search(vcx, &dialog, "a*", "");
        draw(vcx);
        vcx.dispatch_action(crate::search_dialog::SearchFeedToPanel);
        wait_until(vcx, |vcx| ws.read_with(vcx, |ws, _| ws.search_dialog.is_none()));
        draw(vcx);
        let left = left_active_table(ws, vcx);
        assert_eq!(table_names(vcx, &left), [at.name]);
    }

    the_viewer_and_quick_view_are_drawn(ws, vcx, at) {
        vcx.dispatch_action(ViewFile);
        open_viewer_state(ws, vcx);
        draw(vcx);
        press_escape(vcx);
        draw(vcx);
        focus_left_panel(ws, vcx);
        vcx.dispatch_action(QuickViewToggle);
        draw(vcx);
        assert!(at.file.exists());
    }

    the_delete_question_is_drawn(ws, vcx, at) {
        vcx.dispatch_action(DeletePermanentDialog);
        open_delete_dialog_state(ws, vcx);
        draw(vcx);
        vcx.dispatch_action(ConfirmDelete);
        wait_until(vcx, |_| !at.file.exists());
        draw(vcx);
        assert_eq!(listed(&at.from), [""; 0]);
    }

    /// With a drive of that name, mounted at a folder of that name.
    the_drive_menu_is_drawn(ws, vcx, at) {
        let volume = crate::drive_menu::fake::stick("sdb1", at.name, at.from.to_str());
        install_fake_drives(ws, vcx, vec![volume]);
        ws.update_in(vcx, |ws, window, cx| {
            ws.open_drive_menu(PanelSide::Left, window, cx);
        });
        draw(vcx);
        ws.read_with(vcx, |ws, _| assert!(ws.drive_menu.is_some()));
    }

    the_hotlist_is_drawn(ws, vcx, at) {
        vcx.dispatch_action(AddCurrentDirToHotlist);
        draw(vcx);
        vcx.dispatch_action(OpenHotlist);
        draw(vcx);
        ws.read_with(vcx, |ws, _| {
            assert_eq!(ws.hotlist_entries[0].path, at.from.to_str().unwrap());
        });
    }

    the_operation_manager_is_drawn(ws, vcx, at) {
        into_an_ordinary_folder(ws, vcx, &mut at);
        vcx.dispatch_action(CopyDialog);
        press_enter(vcx);
        wait_until(vcx, |_| at.into.join(at.name).is_file());
        vcx.dispatch_action(OpenOperationManager);
        draw(vcx);
    }

    /// Its field holds the folder's path.
    the_path_bar_is_drawn(ws, vcx, at) {
        let bar = open_path_bar_state(ws, vcx);
        draw(vcx);
        bar.read_with(vcx, |bar, cx| {
            assert_eq!(bar.value(cx), at.from.to_str().unwrap());
        });
    }
}

/// Of `x\ny` and `x\u{2424}y`, whose names look the same in a field, the path
/// bar opens the one whose path was typed or pasted over the other's.
#[gpui::test]
fn a_path_over_another_that_looks_the_same(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let root = tempfile::tempdir().unwrap();
        let broken = root.path().join("x\ny");
        let sign = root.path().join("x\u{2424}y");
        std::fs::create_dir(&broken).unwrap();
        std::fs::create_dir(&sign).unwrap();
        for pasted in [true, false] {
            focus_left_panel_at(&workspace, vcx, &broken);
            let bar = open_path_bar_state(&workspace, vcx);
            assert_eq!(
                bar.read_with(vcx, |bar, cx| bar.value(cx)),
                broken.to_str().unwrap()
            );
            vcx.dispatch_action(duet_widgets::input::SelectAll);
            let path = sign.to_str().unwrap();
            if pasted {
                vcx.write_to_clipboard(gpui::ClipboardItem::new_string(path.into()));
                vcx.dispatch_action(duet_widgets::input::Paste);
            } else {
                vcx.simulate_input(path);
            }
            assert_eq!(bar.read_with(vcx, |bar, cx| bar.value(cx)), path);
            press_enter(vcx);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.path_bar.is_none())
            });
            let table = left_active_table(&workspace, vcx);
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, _| *t.location() == *sign.as_path())
            });
        }
    });
}

/// The folder whose name ends with the line break, not the other.
#[gpui::test]
fn the_path_bar_keeps_a_line_break_at_the_end(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let root = tempfile::tempdir().unwrap();
        let broken = root.path().join("a\n");
        std::fs::create_dir(root.path().join("a")).unwrap();
        std::fs::create_dir(&broken).unwrap();
        focus_left_panel_at(&workspace, vcx, &broken);
        open_path_bar_state(&workspace, vcx);
        press_enter(vcx);
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.path_bar.is_none())
        });
        let table = left_active_table(&workspace, vcx);
        table.read_with(vcx, |t, _| assert_eq!(*t.location(), *broken.as_path()));
    });
}

/// Every kind of line break pasted into a new name; those around the text
/// are not part of it.
#[gpui::test]
fn a_line_break_pasted_into_a_name_is_kept(cx: &mut TestAppContext) {
    with_workspace(cx, |workspace, vcx| {
        let dir = tempfile::tempdir().unwrap();
        focus_left_panel_at(&workspace, vcx, dir.path());
        for c in ['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'] {
            vcx.dispatch_action(MkdirDialog);
            open_mkdir_dialog_state(&workspace, vcx);
            let name = format!("a{c}\u{5d0}");
            vcx.write_to_clipboard(gpui::ClipboardItem::new_string(format!("{name}{c}")));
            vcx.dispatch_action(duet_widgets::input::Paste);
            draw(vcx);
            press_enter(vcx);
            wait_until(vcx, |vcx| {
                dir.path().join(&name).is_dir()
                    && workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_none())
            });
        }
        assert_eq!(listed(dir.path()).len(), 5);
    });
}
