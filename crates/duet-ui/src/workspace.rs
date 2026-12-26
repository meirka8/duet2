// SPDX-License-Identifier: MIT
//! The root view: window and theme, and the workspace shell of
//! T-4.1.4/T-4.1.5: a draggable/keyboard-resizable dual-pane splitter, a
//! command-line row with the operation tray at its end, and a function-key
//! bar, all themed by [`crate::theme_controller`].

mod file_keys;
mod layers;
mod paste;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use duet_commands::keymap::{self, tc_csv};
use duet_commands::palette::PaletteIndex;
use duet_commands::{CommandId, CommandRegistry, register_builtin_commands};
use duet_config::{HotlistEntry, SessionTab};
use duet_ops::{
    ConflictPolicy, ConflictResolver, JobEvent, JobId, JobKind, JobOutcome, JobReport,
    JournalReader, MountScan, PlanOptions, ProgressSnapshot, QueueManager, RecoveryReport,
    ShownFolder, Target, list_trash_with_mounts, plan_copy, plan_move,
};
use duet_platform::clipboard::CutMarkerConvention;
use duet_types::VPath;
use duet_vfs::{FileSystem, LocalFs};
use duet_widgets::{
    layout::{ClickOutside as _, Root, TitleBar, WindowExt, h_flex, v_flex},
    list::{IndexPath, List, ListState},
    resizable::{ResizableState, h_resizable, resizable_panel, v_resizable},
    theme::{ActiveTheme as _, TokenPalette},
    toast,
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Application, Bounds, Context, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Pixels, Render,
    SharedString, Styled as _, Subscription, Window, WindowBounds, WindowOptions, actions, px,
    size,
};

#[cfg(test)]
use self::file_keys::PANEL_CHANGED;
use self::file_keys::{
    DeleteOf, GoingFiles, NOT_AS_SHOWN, PreparingDialog, ShownThen, StartingDelete,
    WRITE_PROTECTED, some_going,
};
use self::layers::Layer;
use crate::archives::{Archives, OpenError};
use crate::as_shown::{Act, AsShown};
use crate::attributes_dialog::{
    AttributesDialogState, AttributesPrefill, bind_attributes_dialog_keys,
};
use crate::clipboard::{self, CutMarks};
use crate::columns::{ColumnLayout, ColumnLayoutStore};
use crate::command_line::CommandLineState;
use crate::command_palette::CommandPaletteDelegate;
use crate::conflict_dialog::{
    ConflictDialogState, ConflictRequest, InteractiveConflictResolver, bind_conflict_dialog_keys,
};
use crate::copy_move_dialog::{ConflictChoice, CopyMoveDialogState, bind_copy_move_dialog_keys};
use crate::delete_dialog::{
    DeleteDialogState, DeleteStart, ENTER_HELD, Known, Listed, bind_delete_dialog_keys,
};
use crate::dialog_job::Plans;
use crate::drive_menu::{
    DriveAction, DriveBackend, DriveMenu, DriveMenuEvent, bind_drive_menu_keys,
};
use crate::file_table::{
    self, FileTable, FileTableSettings, MouseMode, QuickSearchMode, write_byte_count,
};
use crate::function_bar::{self, FKeySlot};
use crate::hotlist::HotlistDelegate;
use crate::job_report_dialog::{JobReportDialogState, bind_job_report_dialog_keys};
use crate::launcher::{self, LaunchSettings};
use crate::link_dialog::{LinkDialogState, LinkKind};
use crate::location::{LocalAction, PanelLocation};
use crate::mask_dialog::{MaskDialogState, MaskMode, bind_mask_dialog_keys, mask_dialog_overlay};
use crate::mkdir_dialog::MkdirDialogState;
use crate::open_with::OpenWithDelegate;
use crate::operation_manager::{OperationManagerState, bind_operation_manager_keys};
use crate::panel::{Panel, bind_panel_keys};
use crate::recovery_dialog::{RecoveryDialogState, bind_recovery_dialog_keys};
use crate::rename_dialog::RenameDialogState;
use crate::search_dialog::{SearchDialogState, SearchMemory, bind_search_dialog_keys};
use crate::theme_controller::{ThemeController, ThemeFiles};
use crate::trash_dialog::{TrashDialogState, bind_trash_dialog_keys};
use crate::view_mode::ViewMode;
use crate::viewer::{QuickTarget, ViewTarget, ViewerState};
use duet_platform::mounts::{DriveError, VolumeId};

// FR-NAV-01's "keyboard resize": while a panel has focus, adjust the
// splitter ratio without touching the mouse. Bound below to
// `ctrl-shift-left`/`ctrl-shift-right` (and `ctrl-shift-up`/`-down`, which
// act only when the panels are stacked) -- a Duet addition (design.md
// Appendix A.4): TC 11 has no splitter keys, and the plain `ctrl-left`/
// `ctrl-right` these first used belong to TC's `cm_TransferLeft`/
// `cm_TransferRight` (`TransferLeft`/`TransferRight` below).
// `gpui-component`'s `ResizablePanelGroup` (T-4.1.2's
// `duet_widgets::resizable` façade) has no keyboard-resize API of its own
// to call into (verified by reading `gpui-component-0.5.1`'s
// `resizable/mod.rs`: every size-mutating method is `pub(crate)`, so even
// this façade crate cannot reach it) -- this is the "or add a reasonable
// one" half of the task brief.
//
// `FocusOtherPanel` (T-4.3.2, FR-NAV-02's "Tab switches"): handled here,
// not in `panel.rs`, because answering "which panel isn't focused" needs
// both panels at once -- something neither `Panel` nor `FileTable` has
// any reason to know about the other. Bound to plain `Tab` in the
// `"FileTable"` context (see `bind_workspace_keys`) rather than
// `"Workspace"`/`"Panel"`: it only makes sense to fire while a panel's
// table genuinely holds focus, the same reasoning `docs/keymap-tc.csv`
// gives (`focus.other_panel`'s context column is `panel`).
//
// `OpenCommandPalette` (T-4.3.6, FR-TOOL-11): `Ctrl+Shift+P` is my own
// reasonable-default choice, not a verified TC binding -- Total Commander
// predates the "command palette" UX pattern entirely (this app's own
// `docs/keymap-tc.csv` survey has no row for it, same situation
// `NavigateHome`'s Alt+Home and `TabReopenClosed`'s Ctrl+Shift+T were
// already in). Chosen for being the same chord VSCode/Sublime/most
// Electron-era editors already use for this exact feature, and unclaimed
// by anything else in this app's keymap.
actions!(
    duet_workspace,
    [
        ResizeSplitterLeft,
        ResizeSplitterRight,
        ResizeSplitterUp,
        ResizeSplitterDown,
        FocusOtherPanel,
        OpenCommandPalette
    ]
);

// TC 11's `cm_TransferLeft`/`cm_TransferRight` (`Ctrl+Left`/`Ctrl+Right`,
// `panel.transfer_left`/`_right`): open the directory under the cursor --
// or the panel's current directory, when the cursor is on a file or `..`
// -- in the left (top, when stacked) or right (bottom) panel. The
// direction is absolute, not "the other panel". Handled here because it
// needs both panels; bound in the `"FileTable"` context, so a focused
// command line keeps `Ctrl+Left`/`Right` for word movement.
actions!(duet_workspace, [TransferLeft, TransferRight]);

// T-4.3.5's directory hotlist (FR-NAV-08). `OpenHotlist` (`Ctrl+D`) is the
// one binding `docs/keymap-tc.csv` actually documents (`hotlist.open`,
// "known" confidence). `AddCurrentDirToHotlist` (`Ctrl+Shift+D`),
// `HotlistRemoveEntry` (`Delete`), `HotlistMoveUp`/`HotlistMoveDown`
// (`Ctrl+Up`/`Ctrl+Down`) are this codebase's own reasonable defaults --
// `docs/commands.md`'s `hotlist.add`/`remove`/`reorder` rows exist but
// carry no keybinding anywhere in the repo (confirmed: neither
// `keymap-tc.csv` nor design.md's own keymap appendix names one). The
// Ctrl+Shift+`<letter>` pairing mirrors this app's own established
// convention (Ctrl+T new tab / Ctrl+Shift+T reopen closed tab): the
// shift variant is the more consequential sibling of the same key.
// Ctrl+Up/Ctrl+Down for reorder is deliberately *not* plain arrow keys --
// confirmed by reading `gpui-component-0.5.1/src/list/list.rs`'s own
// `list::init` that `List`'s internal `SelectUp`/`SelectDown` navigation
// is bound to the bare, unmodified `"up"`/`"down"` keystrokes, so a
// `Ctrl+Up`/`Ctrl+Down` binding is a genuinely different keystroke that
// never competes with it.
// T-5.3.4 (FR-TOOL-08): `file.open_default` / `file.open_with`. No
// default chord -- Total Commander has none for "Open With" either --
// but both are in the command palette and the row context menu, and
// Enter on a file is `OpenDefault`'s everyday form.
actions!(duet_workspace, [OpenDefault, OpenWith]);

// T-5.3.5 (FR-TOOL-06): the command line's panel-side keys. `Ctrl+Enter`
// / `Ctrl+Shift+Enter` insert the cursor entry (TC's `cmdline.insert_name`
// / `insert_path`); `Alt+F8` (TC's `cmdline.history`) focuses the command
// line with the newest entry recalled. `Ctrl+P` (`cmdline.insert_
// current_path`, an *inferred* TC chord) is deliberately not bound: it is
// the quick-filter toggle here (FR-NAV-07, UAT'd); the command is in the
// palette.
actions!(
    duet_workspace,
    [
        CmdlineInsertName,
        CmdlineInsertPath,
        CmdlineFocusHistory,
        CmdlineToggleFocus,
        NextField,
        PreviousField
    ]
);

// T-5.3.3 (FR-CFG-05): the file clipboard. `Ctrl+C`/`Ctrl+X`/`Ctrl+V`
// are bound in the `FileTable` context only (design.md Appendix A.1.1:
// in an editable field they stay text copy/cut/paste); `Ctrl+Insert` /
// `Shift+Insert` are the classic alternates. `clipboard.copy_path` /
// `copy_name` are palette-only.
actions!(
    duet_workspace,
    [CopyFiles, CutFiles, PasteFiles, CopyPaths, CopyNames]
);

actions!(
    duet_workspace,
    [
        OpenHotlist,
        AddCurrentDirToHotlist,
        HotlistRemoveEntry,
        HotlistMoveUp,
        HotlistMoveDown
    ]
);

// T-5.2.1's F5/F6 copy/move dialog (FR-OPS-01). `docs/keymap-tc.csv` rows
// 5 and 7 (`ops.copy`/`ops.move_or_rename`) are both "known" TC bindings
// -- unlike `OpenCommandPalette`/the hotlist bindings above, these two are
// verified, not this codebase's own reasonable default. `Shift+F5`
// ("copy into the same dir, prompting for a new name") and `Shift+F6`
// ("rename in place, no dialog") are separate, narrower commands this
// task's own scope doesn't cover -- see `crate::copy_move_dialog`'s
// module doc comment for the full list of what this dialog does and
// doesn't do.
actions!(duet_workspace, [CopyDialog, MoveDialog]);

// T-5.2.6's F8/Shift+F8 delete confirmation (FR-OPS-01).
// `docs/keymap-tc.csv` rows 10-13 (`ops.delete` on both `F8` and `Delete`,
// `ops.delete_permanent` on both `Shift+F8` and `Shift+Delete`) are all
// "known" TC bindings, not this codebase's own defaults -- so all four are
// bound, each pair to the same action. The `"Workspace"` scope matches
// `CopyDialog`/`MoveDialog`'s: these open an overlay that isn't a panel's
// or a table's concern. `Delete` is also bound (to `HotlistRemoveEntry`)
// in the deeper `"HotlistOverlay"` context, which therefore wins whenever
// that overlay actually holds focus -- exactly the context-scoping
// `docs/keymap-tc.csv`'s own row 143 comment calls out as the point of
// design.md §9.4.
actions!(duet_workspace, [DeleteDialog, DeletePermanentDialog]);

// T-5.2.2's expandable operation manager (FR-OPS-02/03, design.md §9.3).
// `OpenOperationManager` is this codebase's own reasonable-default choice
// -- TC itself has no single canonical keystroke for "open the background
// transfer manager" (`docs/keymap-tc.csv` has no row for it, same
// situation `OpenCommandPalette`'s `Ctrl+Shift+P` and the hotlist
// bindings above were already in), and `Ctrl+O` ("Operations") is
// unclaimed by any other `KeyBinding::new` call site in this crate.
// Everything the overlay itself needs once it's already open
// (`CloseOperationManager`, the cursor/pause/resume/cancel actions) is
// declared in `crate::operation_manager`, not here -- same split
// `CopyDialog`/`MoveDialog` (open-the-overlay, here) versus
// `copy_move_dialog::SetConflictSkip`/friends (overlay-internal, there)
// already establishes.
actions!(duet_workspace, [OpenOperationManager]);

// T-5.2.7's four "create one thing" dialogs (FR-OPS-01). Two of the four
// chords are verified TC bindings from `docs/keymap-tc.csv`: row 9
// (`ops.mkdir`, `F7`) and row 8 (`ops.rename_in_place`, `Shift+F6`), both
// "known" confidence.
//
// The other two are **this codebase's own reasonable defaults, not
// verified TC chords** -- `docs/commands.md` catalogues
// `ops.create_symlink`/`ops.create_hardlink`, but `docs/keymap-tc.csv`
// (the TC survey, and the only source of "known" bindings here) has no row
// for either, so there is no Total Commander binding to match.
// `Ctrl+Shift+S` (Symlink) / `Ctrl+Shift+H` (Hardlink) are chosen for the
// obvious mnemonic and confirmed unclaimed against every other
// `KeyBinding::new` call site in this crate -- the same disclosed-default
// situation `OpenCommandPalette`'s `Ctrl+Shift+P`, `NavigateHome`'s
// `Alt+Home` and the hotlist's `Ctrl+D`/`Ctrl+Shift+D` are already in. See
// `crate::link_dialog`'s module doc comment for the rest of that
// reasoning, including the disclosed "cursor entry only, not a
// multi-selection" scope boundary both link dialogs sit inside.
//
// The `"Workspace"` scope matches `CopyDialog`/`DeleteDialog`'s: all four
// open an overlay that is neither a panel's nor a table's concern.
// Everything the overlays need once open (Enter, Escape) needs no binding
// from this crate at all -- see `crate::mkdir_dialog`'s module doc comment
// for why, which is also why there is no `bind_mkdir_dialog_keys`/
// `bind_rename_dialog_keys`/`bind_link_dialog_keys` alongside
// `bind_copy_move_dialog_keys`/`bind_delete_dialog_keys` below.
actions!(
    duet_workspace,
    [MkdirDialog, RenameDialog, SymlinkDialog, HardlinkDialog]
);

// T-5.2.8's Ctrl+A attributes/permissions dialog (FR-OPS-12). Unlike the
// two link chords right above, this one is a **verified TC binding**:
// `docs/keymap-tc.csv` row 16 (`ops.change_attributes`, "known"
// confidence) with the note "Single most-cited keybinding 'gotcha' in TC"
// -- in Total Commander, Ctrl+A opens Change Attributes, it does *not*
// select all. This app deliberately follows that, which costs nothing
// here: "select all" is `Ctrl++` (`file_table::SelectAll`, per
// `docs/keymap-tc.csv`'s own `sel.all` row), so Ctrl+A was genuinely
// unclaimed by every `KeyBinding::new` call site in this crate.
//
// `gpui-component`'s `InputState` binds Ctrl+A to a select-all inside its
// own `"Input"` key context, which is strictly deeper than `"Workspace"`
// -- so a focused text field still gets select-all, and only a focused
// panel opens this dialog. That is the correct behaviour for both, not a
// conflict.
//
// `docs/commands.md` catalogues the same command as `file.attributes`
// (`panel && selection.nonempty`) -- a known, pre-existing id mismatch
// with the CSV's `ops.change_attributes`, not something this task
// reconciles. Its `file.chmod_recursive`/`file.set_timestamps` neighbours
// are this same dialog's own internals (the Ctrl+R toggle, the two
// timestamp fields), not separate top-level commands.
actions!(duet_workspace, [AttributesDialog]);

// T-5.3.2 phase 2's trash browser (`trash.open_browser`, `docs/commands.md`'s
// `app`-context row -- no panel focus required, same reasoning `Ctrl+D`
// (`OpenHotlist`)/`Ctrl+Shift+P` (`OpenCommandPalette`) already establish
// for a Workspace-scoped trigger that must fire regardless of which panel
// currently holds focus). `Alt+T` is this module's own disclosed default:
// Total Commander has no comparable trash-browser feature, so
// `docs/keymap-tc.csv` has no row to follow, and `Alt+T` is unclaimed by
// every `KeyBinding::new` call site in this crate at *any* scope (checked
// directly, not just at `"Workspace"`) -- unlike, say, `Ctrl+T` (`Panel`'s
// own "new tab"), which would silently never fire here while a panel holds
// focus, since the nearer context's binding always wins first.
actions!(duet_workspace, [OpenTrashDialog]);

// T-4.3.4's path bar (`nav.goto_path`, `docs/commands.md`'s Navigation
// row, FR-NAV-09): focus the active panel's header as an editable path
// input. `Ctrl+L` is this module's own disclosed default -- Total Commander
// has no equivalent (its title bar isn't editable), so `docs/keymap-tc.csv`
// has no row to follow, and `Ctrl+L` is what every GTK file chooser,
// Nautilus, Dolphin and every browser use for exactly this; it is unclaimed
// by every `KeyBinding::new` call site in this crate at any scope. Bound in
// the `FileTable` context (the panel), not `Workspace`, so it cannot fire
// from inside a dialog or the command line.
actions!(duet_workspace, [GotoPath]);

// T-5.3.6's internal viewer (`view.open`, FR-TOOL-01): F3 in the panel,
// Total Commander's own key (design.md Appendix A). Bound in the
// `FileTable` context so it cannot fire from inside a dialog, the
// command line, or the viewer itself (where F3 closes).
actions!(duet_workspace, [ViewFile]);

// T-5.3.8's quick view (`panel.quick_view`, FR-TOOL-02): Ctrl+Q turns the
// inactive panel into a live preview of the cursor entry, Total
// Commander's own key. `Workspace` context so a second Ctrl+Q from inside
// the preview turns it off again.
actions!(duet_workspace, [QuickViewToggle]);

// T-5.3.7's Find Files dialog (`tool.search`, FR-TOOL-04): Alt+F7, Total
// Commander's own key (`docs/keymap-tc.csv`, "known"), in the `Workspace`
// context like every other dialog-opening chord. GNOME's window manager
// grabs Alt+F7 for "move window" by default, so bare F9 opens it too
// (design.md Appendix A.4): TC's F9 activates the menu above the source
// panel, and Duet has no menu bar. Not Ctrl+F: every text input
// (gpui-component's) binds that to its own find and swallows it, so it
// would only work with a panel focused.
actions!(duet_workspace, [OpenSearchDialog]);

// T-6.1.14's drive menu (`drive.change_left` / `drive.change_right`,
// FR-NAV-11): TC's Alt+F1 / Alt+F2 open a drive list for the left /
// right panel whichever panel has the focus (`docs/keymap-tc.csv`,
// "known"). GNOME grabs both by default (`panel-main-menu`,
// `panel-run-dialog`; KDE takes them for its launcher and KRunner), so
// Alt+Shift+F1 / Alt+Shift+F2 open the same menus too (design.md
// Appendix A.4). The menu's own keys are in `crate::drive_menu`.
actions!(duet_workspace, [DriveChangeLeft, DriveChangeRight]);

/// The default keymap.
fn bind_all_keys(cx: &mut App) {
    bind_workspace_keys(cx);
    crate::command_line::bind_command_line_keys(cx);
    crate::viewer::bind_viewer_keys(cx);
    crate::file_table::bind_file_table_keys(cx);
    bind_panel_keys(cx);
    bind_copy_move_dialog_keys(cx);
    bind_delete_dialog_keys(cx);
    bind_operation_manager_keys(cx);
    bind_job_report_dialog_keys(cx);
    bind_conflict_dialog_keys(cx);
    bind_attributes_dialog_keys(cx);
    bind_recovery_dialog_keys(cx);
    bind_trash_dialog_keys(cx);
    bind_search_dialog_keys(cx);
    bind_mask_dialog_keys(cx);
    bind_drive_menu_keys(cx);
}

/// Registers the workspace's own keybindings. Called once from [`run`],
/// before any window opens. `Some("Workspace")` scopes the splitter
/// bindings to elements tagged with that key context -- see the root
/// view's `.key_context("Workspace")` in [`Workspace::render`].
fn bind_workspace_keys(cx: &mut App) {
    cx.bind_keys([
        // Not while a row's context menu is open over the table: the
        // menu keeps its own keys.
        KeyBinding::new("ctrl-left", TransferLeft, Some("FileTable && !PopupMenu")),
        KeyBinding::new("ctrl-right", TransferRight, Some("FileTable && !PopupMenu")),
        KeyBinding::new(
            "ctrl-shift-left",
            ResizeSplitterLeft,
            Some("FileTable && !PopupMenu"),
        ),
        KeyBinding::new(
            "ctrl-shift-right",
            ResizeSplitterRight,
            Some("FileTable && !PopupMenu"),
        ),
        KeyBinding::new(
            "ctrl-shift-up",
            ResizeSplitterUp,
            Some("FileTable && !PopupMenu"),
        ),
        KeyBinding::new(
            "ctrl-shift-down",
            ResizeSplitterDown,
            Some("FileTable && !PopupMenu"),
        ),
        KeyBinding::new("tab", FocusOtherPanel, Some("FileTable && !PopupMenu")),
        // Before the window's own, which know no dialogs.
        KeyBinding::new("tab", NextField, Some(layers::ANY)),
        KeyBinding::new("shift-tab", PreviousField, Some(layers::ANY)),
        KeyBinding::new(
            "ctrl-shift-p",
            OpenCommandPalette,
            Some("Workspace && !PopupMenu"),
        ),
        // The viewer does not have the workspace's keys, but its commands are
        // in the palette.
        KeyBinding::new("ctrl-shift-p", OpenCommandPalette, Some("Viewer")),
        KeyBinding::new("ctrl-d", OpenHotlist, Some("Workspace && !PopupMenu")),
        KeyBinding::new(
            "ctrl-shift-d",
            AddCurrentDirToHotlist,
            Some("Workspace && !PopupMenu"),
        ),
        // Scoped to "HotlistOverlay" (the overlay card's own key context,
        // not "Workspace") -- these three should only ever fire while the
        // overlay is actually open and its list has an entry to act on.
        KeyBinding::new("delete", HotlistRemoveEntry, Some("HotlistOverlay")),
        KeyBinding::new("ctrl-up", HotlistMoveUp, Some("HotlistOverlay")),
        KeyBinding::new("ctrl-down", HotlistMoveDown, Some("HotlistOverlay")),
        KeyBinding::new("f5", CopyDialog, Some("Workspace && !PopupMenu")),
        KeyBinding::new("f6", MoveDialog, Some("Workspace && !PopupMenu")),
        KeyBinding::new(
            "ctrl-o",
            OpenOperationManager,
            Some("Workspace && !PopupMenu"),
        ),
        KeyBinding::new("f8", DeleteDialog, Some("Workspace && !PopupMenu")),
        KeyBinding::new(
            "delete",
            DeleteDialog,
            Some("Workspace && !PopupMenu && !Input"),
        ),
        KeyBinding::new(
            "shift-f8",
            DeletePermanentDialog,
            Some("Workspace && !PopupMenu"),
        ),
        KeyBinding::new(
            // Cut, in a text field.
            "shift-delete",
            DeletePermanentDialog,
            Some("Workspace && !PopupMenu && !Input"),
        ),
        KeyBinding::new("f7", MkdirDialog, Some("Workspace && !PopupMenu")),
        KeyBinding::new("shift-f6", RenameDialog, Some("Workspace && !PopupMenu")),
        KeyBinding::new(
            "ctrl-shift-s",
            SymlinkDialog,
            Some("Workspace && !PopupMenu"),
        ),
        KeyBinding::new(
            "ctrl-shift-h",
            HardlinkDialog,
            Some("Workspace && !PopupMenu"),
        ),
        KeyBinding::new("ctrl-a", AttributesDialog, Some("Workspace && !PopupMenu")),
        KeyBinding::new("alt-t", OpenTrashDialog, Some("Workspace && !PopupMenu")),
        KeyBinding::new("ctrl-l", GotoPath, Some("FileTable && !PopupMenu")),
        // Again, to replace what is in the open bar.
        KeyBinding::new("ctrl-l", GotoPath, Some("PathBar")),
        KeyBinding::new("f3", ViewFile, Some("FileTable && !PopupMenu")),
        KeyBinding::new("ctrl-q", QuickViewToggle, Some("Workspace && !PopupMenu")),
        KeyBinding::new("alt-f7", OpenSearchDialog, Some("Workspace && !PopupMenu")),
        KeyBinding::new("alt-f1", DriveChangeLeft, Some("Workspace && !PopupMenu")),
        KeyBinding::new("alt-f2", DriveChangeRight, Some("Workspace && !PopupMenu")),
        KeyBinding::new(
            "alt-shift-f1",
            DriveChangeLeft,
            Some("Workspace && !PopupMenu"),
        ),
        KeyBinding::new(
            "alt-shift-f2",
            DriveChangeRight,
            Some("Workspace && !PopupMenu"),
        ),
        // In the open drive menu (a `PopupMenu`): the same keys switch it
        // to the other panel, or close it when it is already that panel's.
        KeyBinding::new("alt-f1", DriveChangeLeft, Some("DriveMenu")),
        KeyBinding::new("alt-f2", DriveChangeRight, Some("DriveMenu")),
        KeyBinding::new("alt-shift-f1", DriveChangeLeft, Some("DriveMenu")),
        KeyBinding::new("alt-shift-f2", DriveChangeRight, Some("DriveMenu")),
        KeyBinding::new("f9", OpenSearchDialog, Some("Workspace && !PopupMenu")),
        // Tab from inside the quick view goes back to the file panel;
        // "QuickView" is only on the embedded viewer, never the F3 one.
        KeyBinding::new("tab", FocusOtherPanel, Some("QuickView")),
        KeyBinding::new("ctrl-c", CopyFiles, Some("FileTable && !PopupMenu")),
        KeyBinding::new("ctrl-insert", CopyFiles, Some("FileTable && !PopupMenu")),
        KeyBinding::new("ctrl-x", CutFiles, Some("FileTable && !PopupMenu")),
        KeyBinding::new("ctrl-v", PasteFiles, Some("FileTable && !PopupMenu")),
        KeyBinding::new("shift-insert", PasteFiles, Some("FileTable && !PopupMenu")),
        KeyBinding::new(
            "ctrl-enter",
            CmdlineInsertName,
            Some("FileTable && !PopupMenu"),
        ),
        KeyBinding::new(
            "ctrl-shift-enter",
            CmdlineInsertPath,
            Some("FileTable && !PopupMenu"),
        ),
        KeyBinding::new(
            "alt-f8",
            CmdlineFocusHistory,
            Some("Workspace && !PopupMenu"),
        ),
        // Duet addition (design.md Appendix A.4): a plain focus toggle
        // between the active panel and the command line. TC needs none
        // because typed letters go to its command line; here they are
        // quick-search (FR-NAV-13). The VS Code / terminal-toggle chord.
        KeyBinding::new(
            "ctrl-`",
            CmdlineToggleFocus,
            Some("Workspace && !PopupMenu"),
        ),
    ]);
}

/// Everything the shell reads from disk to start: `settings.toml`, the
/// session's tabs, the hotlist, the interrupted-operation scan and both
/// theme files. [`run`] loads it once, before the window opens and before
/// the UI thread is marked ("the UI thread does no I/O"); `run` and
/// [`Workspace::new`] then read fields instead of files. Later changes
/// reach the running app through `duet_config::watch` (sort settings,
/// theme files) or are written by the app itself.
pub(crate) struct StartupConfig {
    settings_path: Option<PathBuf>,
    settings: duet_config::Settings,
    session_path: Option<PathBuf>,
    /// Each panel's restored tabs and active index
    /// ([`resolve_panel_session`]: tabs whose directory is gone are
    /// dropped, which takes a `stat` each, so it is done here too; the
    /// fallback tab opens in the process's working directory).
    left_tabs: (Vec<SessionTab>, usize),
    right_tabs: (Vec<SessionTab>, usize),
    /// A `session.json` that exists but did not load (T-4.3.7).
    session_notice: Option<String>,
    hotlist_path: Option<PathBuf>,
    hotlist_entries: Vec<HotlistEntry>,
    state_dir: Option<PathBuf>,
    /// T-5.2.5's startup recovery scan (FR-OPS-07).
    recovery_reports: Vec<RecoveryReport>,
    recovery_scan_notice: Option<String>,
    themes: ThemeFiles,
}

impl StartupConfig {
    /// Reads every startup document from its XDG location. Blocking I/O:
    /// call it before marking the UI thread, or off it. Never fails: each
    /// document degrades to its default the way its loader documents.
    pub(crate) fn load() -> Self {
        let settings_path = duet_config::paths::settings_path().ok();
        let settings = settings_path
            .as_deref()
            .map(read_settings)
            .unwrap_or_default();
        let initial_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let session_path = duet_config::paths::session_path().ok();
        let (session, session_notice) = session_path
            .as_deref()
            .map(load_session_with_notice)
            .unwrap_or((None, None));
        let left_tabs = resolve_panel_session(session.as_ref().map(|s| &s.left), &initial_dir);
        let right_tabs = resolve_panel_session(session.as_ref().map(|s| &s.right), &initial_dir);
        let hotlist_path = duet_config::paths::hotlist_path().ok();
        let hotlist_entries = hotlist_path
            .as_deref()
            .map(load_hotlist_entries)
            .unwrap_or_default();
        let state_dir = duet_config::paths::duet_state_dir().ok();
        let (recovery_reports, recovery_scan_notice) = state_dir
            .as_deref()
            .map(scan_startup_recovery_reports)
            .unwrap_or_default();
        Self {
            settings_path,
            settings,
            session_path,
            left_tabs,
            right_tabs,
            session_notice,
            hotlist_path,
            hotlist_entries,
            state_dir,
            recovery_reports,
            recovery_scan_notice,
            themes: ThemeFiles::load(),
        }
    }
}

/// Opens the Duet application window.
pub fn run() {
    // Every config document the shell needs to start, read here, before
    // the UI thread is marked below: `Workspace::new` and the app-wide
    // installs read fields of this, not files.
    let mut startup = StartupConfig::load();

    // T-3.1.6's UI-thread blocking guard, armed. `duet-vfs`'s every
    // `LocalFs` syscall wrapper `debug_assert!`s that it is *not* on the
    // thread flagged here, so a directory listing, `stat`, or copy that
    // accidentally runs on the GPUI thread panics in a debug build
    // instead of silently stalling the UI (zero cost in release). This is
    // the one call the guard's own doc comment says "lands wherever the
    // GPUI shell boots" -- and until 2026-09-04 it never had: the 28
    // assertion sites existed, nothing ever armed them. `Application::run`
    // drives the UI on this same thread, so marking it here is marking
    // the UI thread.
    duet_vfs::local::mark_ui_thread();
    // The same guard for `duet-config`, which reads and writes with
    // `std::fs` below `duet-vfs`: config I/O on this thread from here on
    // panics in a debug build.
    duet_config::guard::mark_ui_thread();

    // Kept alive for the whole process lifetime by living in this
    // function's stack frame, which does not return until
    // `Application::run` does (i.e. until the app quits).
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(std::cmp::min(
            8,
            std::thread::available_parallelism().map_or(4, |n| n.get()),
        ))
        .enable_all()
        .thread_name("duet-io")
        .build()
        .expect("failed to start the core's Tokio runtime");
    let tokio_handle = tokio_rt.handle().clone();
    // Declared after the runtime, so dropped before it.
    let _quit_icons = crate::svg_helper::QuitIcons(&crate::svg_helper::ICONS);

    // T-6.1.1: the mount table archives are opened through. What a crashed
    // instance left of its temporary copies is removed now, this one's when
    // the window is gone.
    let (max_nesting, limits) = crate::archives::limits_from(&startup.settings.vfs);
    let config = duet_vfs::MountTableConfig {
        max_nesting,
        ..duet_vfs::MountTableConfig::default()
    };
    let archives = Archives::new(config, limits, tokio_handle.clone());
    archives.sweep(&tokio_handle);
    let at_exit = archives.clone();

    let app = Application::new().with_assets(duet_widgets::assets::Assets);
    app.run(move |cx: &mut App| {
        duet_widgets::init(cx);
        cx.set_global(archives);
        bind_all_keys(cx);

        // T-4.2.6: the icon tables load on the Tokio runtime; every
        // window refreshes once they are in.
        let (icon_theme, show_icons) = icon_settings(&startup.settings);
        crate::icons::IconCache::install(cx, tokio_handle.clone(), icon_theme, show_icons);
        // FR-NAV-06: the three sort settings, read and watched off the UI
        // thread; tables re-sort when they arrive or change.
        crate::file_table::SortPrefs::install(cx, &tokio_handle);
        // T-5.3.3: which cut markers to emit, read once like the rest.
        CutMarks::install(
            cx,
            CutMarkerConvention::from_settings_str(
                &startup.settings.clipboard.cut_marker_convention,
            ),
        );
        // T-5.3.4: `[associations.overrides]`, read once like the rest.
        LaunchSettings::install(cx, startup.settings.associations.overrides.clone());

        let bounds = Bounds::centered(None, size(px(1024.0), px(700.0)), cx);
        // The window's own titlebar text/traffic-light metadata --
        // `TitleBar::title_bar_options()`'s own defaults
        // (`appears_transparent`/`traffic_light_position`) are tuned to
        // match the `duet_widgets::layout::TitleBar` element this window
        // renders as its own root child when client-decorated (see
        // `Workspace::draws_own_title_bar`); only `title` is overridden
        // here since that default is deliberately `None` (a bare-bones
        // titlebar embedder has nowhere to put a title string, so the
        // element itself renders one instead -- see this window's root
        // `TitleBar::new().child(...)` call).
        let mut titlebar = TitleBar::title_bar_options();
        titlebar.title = Some(SharedString::from("Duet"));
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(titlebar),
                // Ask the compositor to decorate the window (GPUI's own
                // default, spelled out): where it agrees (COSMIC, KDE,
                // X11 window managers) its title bar is the only one, and
                // where it can't (GNOME's Mutter) the window stays
                // client-decorated and draws `TitleBar` itself -- see
                // `Workspace::draws_own_title_bar`.
                window_decorations: Some(gpui::WindowDecorations::Server),
                window_min_size: Some(size(px(640.0), px(420.0))),
                app_id: Some("duet".into()),
                ..Default::default()
            },
            |window, cx| {
                // T-4.1.1's pre-window-existed sync (inside `duet_widgets::init`)
                // plus this post-window re-sync, per `compat::sync_theme_with_window`'s
                // doc comment (the Linux `App::window_appearance()` reliability
                // caveat). `ThemeController::install` (T-4.1.5) takes over from
                // here for the *live* follow-system + theme-file-hot-reload
                // behaviour this one-shot call cannot provide on its own.
                duet_widgets::compat::sync_theme_with_window(window, cx);

                let themes = std::mem::take(&mut startup.themes);
                let workspace =
                    cx.new(|cx| Workspace::new(window, cx, tokio_handle.clone(), startup));
                let theme = ThemeController::install(
                    window,
                    cx,
                    workspace.clone(),
                    themes,
                    tokio_handle.clone(),
                );
                workspace.update(cx, |ws, cx| {
                    ws.theme = Some(theme);
                    // T-6.1.14: the drives service starts now, so the
                    // first Alt+F1 already has the volumes. No I/O here:
                    // it reads and watches on the core runtime.
                    ws.drive_backend = Some(Arc::new(duet_platform::mounts::Drives::start(
                        &tokio_handle,
                        duet_platform::mounts::DrivesConfig::default(),
                    )));
                    cx.notify();
                });

                // Focuses the left panel's active tab directly, not the
                // workspace root -- T-4.2.2's cursor movement is bound to
                // `FileTable`'s own key context, and this is the only way
                // to reach it before any click lands (T-4.3.8's mouse
                // support). `Workspace`'s own "Workspace"-context bindings
                // (Ctrl+Left/Right splitter resize) still fire from here:
                // GPUI's action dispatch walks the focused element's whole
                // ancestor chain, and `Workspace`'s root div stays an
                // ancestor of the left panel regardless of which of the
                // two (or which tab within it) holds focus.
                let left_panel = workspace.read(cx).left_panel.clone();
                let handle = left_panel.read(cx).active_focus_handle(cx);
                window.focus(&handle);

                spawn_window_chrome_cycle_if_requested(window, cx);

                // `gpui-component` widgets (the command-line `Input` among
                // them -- see `duet_widgets::layout::Root`'s doc comment)
                // call into `Root::read`/`Root::update` internally and
                // panic if the window's actual root view isn't one, so the
                // real render root wraps `workspace`, not `workspace`
                // itself.
                cx.new(|cx| Root::new(workspace, window, cx))
            },
        )
        .expect("failed to open the Duet window");
    });

    // Every way out of the app comes through here. Not on this thread: it
    // is the UI thread, which does no I/O.
    let tidying = std::thread::Builder::new()
        .name("duet-tidy".to_string())
        .spawn(move || at_exit.shut_down());
    if let Ok(tidying) = tidying {
        let _ = tidying.join();
    }
}

/// Diagnostics-only hook for the Wayland out-of-date swapchain freeze
/// (ADR-007, `vendor/README.md`'s verification recipe): when
/// `DUET_DEBUG_CHROME_CYCLE_MS=<ms>` is set, the window toggles fullscreen
/// on, off, then maximize, restore, every `<ms>` milliseconds for the life
/// of the process. Each of those transitions makes GNOME/Mutter re-send
/// the surface's dmabuf feedback, which is what retires the swapchain --
/// the actual trigger otherwise depends on pointer/focus timing that is
/// awkward to drive by hand, so this exists to make the bump gate (ADR-003)
/// reproducible without clicking. Inert unless the variable is set; the
/// value is parsed leniently (anything unparsable means 4000ms) because a
/// diagnostics switch that panics on a typo helps nobody.
fn spawn_window_chrome_cycle_if_requested(window: &mut Window, cx: &mut App) {
    let Ok(raw) = std::env::var("DUET_DEBUG_CHROME_CYCLE_MS") else {
        return;
    };
    let period = Duration::from_millis(raw.trim().parse().unwrap_or(4000));
    tracing::warn!(
        ?period,
        "DUET_DEBUG_CHROME_CYCLE_MS set: cycling fullscreen/maximize for diagnostics"
    );
    window
        .spawn(cx, async move |cx| {
            let mut step: u32 = 0;
            loop {
                cx.background_executor().timer(period).await;
                let fullscreen = step % 4 < 2;
                tracing::warn!(
                    step,
                    action = if fullscreen {
                        "toggle_fullscreen"
                    } else {
                        "zoom_window"
                    },
                    "DEBUG: step {step}: window chrome cycle"
                );
                let updated = cx.update(|window, _cx| {
                    if fullscreen {
                        window.toggle_fullscreen();
                    } else {
                        window.zoom_window();
                    }
                });
                if updated.is_err() {
                    // The window is gone; nothing left to cycle.
                    return;
                }
                step = step.wrapping_add(1);
            }
        })
        .detach();
}

/// A one-shot cooperative yield: returns `Pending` exactly once (waking
/// itself immediately), so a long-running async loop hands control back to
/// its executor between iterations. See `Workspace::new`'s queue-event
/// consumer for the concrete case this exists for. GPUI's executors have
/// no `yield_now` of their own; this is the minimal, executor-agnostic
/// equivalent.
pub(crate) fn yield_once() -> impl std::future::Future<Output = ()> {
    let mut yielded = false;
    std::future::poll_fn(move |cx| {
        if yielded {
            std::task::Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    })
}

/// The splitter ratio never collapses a panel entirely -- keeps at least
/// 15% of the workspace width visible on either side, mirroring the
/// underlying widget's own `PANEL_MIN_SIZE` floor in spirit (a fixed pixel
/// floor would fight a very narrow window; a ratio floor scales with it).
const SPLITTER_MIN_RATIO: f32 = 0.15;
const SPLITTER_MAX_RATIO: f32 = 0.85;
/// `Ctrl+Left`/`Ctrl+Right`'s step size per keypress.
const SPLITTER_KEYBOARD_STEP: f32 = 0.02;

/// FR-NAV-01: how the two panels are arranged. `settings.toml`'s
/// `panels.orientation`; `panel.toggle_horizontal_split` (TC 11's
/// "Horizontal panels", palette only -- TC has no default key for it)
/// switches between the two. `splitter_ratio` is the first panel's share
/// in either arrangement, and `Ctrl+Left`/`Ctrl+Right` move the splitter
/// in both: Left shrinks the first (left or top) panel, Right grows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PanelOrientation {
    /// Left and right of a vertical splitter (the default).
    #[default]
    SideBySide,
    /// One above the other, split by a horizontal bar.
    Stacked,
}

impl PanelOrientation {
    /// The `settings.toml` value; anything unknown reads as the default.
    fn from_settings_str(value: &str) -> Self {
        match value {
            "stacked" => Self::Stacked,
            _ => Self::SideBySide,
        }
    }

    fn as_settings_str(self) -> &'static str {
        match self {
            Self::SideBySide => "side_by_side",
            Self::Stacked => "stacked",
        }
    }

    fn toggled(self) -> Self {
        match self {
            Self::SideBySide => Self::Stacked,
            Self::Stacked => Self::SideBySide,
        }
    }

    /// `ratio` narrowed to what this arrangement allows. Stacked panels
    /// share the window's height, which is much less than its width, so
    /// each keeps at least a quarter of it -- room for the header, the
    /// footer and a few rows in a window of ordinary height.
    fn clamp_ratio(self, ratio: f32) -> f32 {
        match self {
            Self::SideBySide => ratio.clamp(SPLITTER_MIN_RATIO, SPLITTER_MAX_RATIO),
            Self::Stacked => ratio.clamp(STACKED_MIN_RATIO, STACKED_MAX_RATIO),
        }
    }
}

/// The app's writers of `settings.toml` (`duet_config::SettingsWriter`)
/// and of `hotlist.toml`/`session.json` (`duet_config::SerialWriter`):
/// one of each per app, shared by every window's [`Workspace`], so two
/// windows never race on the same file and quitting flushes once, not
/// once per window. A settings save error goes to every open window that
/// subscribed (each shows the notice once).
struct Persistence {
    /// The `settings.toml` the writer was started for; a different path
    /// (tests redirect `$XDG_CONFIG_HOME` per workspace) starts fresh
    /// writers.
    settings_path: Option<PathBuf>,
    settings: Option<duet_config::SettingsWriter>,
    state: Option<duet_config::SerialWriter>,
    error_subscribers: Arc<std::sync::Mutex<Vec<tokio::sync::mpsc::UnboundedSender<String>>>>,
    /// Whose session is saved once more on quitting: a cursor that was moved
    /// just before has not been.
    workspaces: Vec<gpui::WeakEntity<Workspace>>,
}

impl gpui::Global for Persistence {}

impl Persistence {
    /// The shared writers for `settings_path` (started on first use, with
    /// the one quit-time flush registered then), plus a receiver of
    /// settings save errors for the calling window.
    fn subscribe(
        settings_path: Option<PathBuf>,
        cx: &mut App,
    ) -> (
        Option<duet_config::SettingsWriter>,
        Option<duet_config::SerialWriter>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        let fresh = !cx.has_global::<Self>() || cx.global::<Self>().settings_path != settings_path;
        if fresh {
            let first = !cx.has_global::<Self>();
            cx.set_global(Self::start(settings_path));
            if first {
                // Quitting waits (at most `QUIT_FLUSH_BUDGET`, on this
                // thread: gpui gives quit futures only 100 ms) for queued
                // saves to land. Saves queued after this flush (a window
                // closing later in the quit) are best-effort.
                cx.on_app_quit(|cx| {
                    for workspace in cx.global::<Self>().workspaces.clone() {
                        let _ = workspace.update(cx, |ws, cx| ws.persist_session(cx));
                    }
                    let persistence = cx.global::<Self>();
                    let late = duet_config::writer::flush_all(
                        persistence.settings.as_ref(),
                        persistence.state.as_ref(),
                        QUIT_FLUSH_BUDGET,
                    );
                    if !late.is_empty() {
                        tracing::warn!(
                            target: "duet_ui::workspace",
                            "quit before these were saved: {}",
                            late.join(", ")
                        );
                    }
                    async {}
                })
                .detach();
            }
        }
        let persistence = cx.global::<Self>();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        persistence
            .error_subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        (persistence.settings.clone(), persistence.state.clone(), rx)
    }

    fn start(settings_path: Option<PathBuf>) -> Self {
        let error_subscribers: Arc<
            std::sync::Mutex<Vec<tokio::sync::mpsc::UnboundedSender<String>>>,
        > = Arc::default();
        let subscribers = error_subscribers.clone();
        let settings = settings_path.clone().and_then(|path| {
            duet_config::SettingsWriter::spawn(path, move |err| {
                let message = err.to_string();
                // Windows that closed drop out here.
                subscribers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|tx| tx.send(message.clone()).is_ok());
            })
            .map_err(|err| {
                tracing::warn!(
                    target: "duet_ui::workspace",
                    "settings writer not started; changes will not be saved: {err}"
                );
            })
            .ok()
        });
        // `hotlist.toml` and `session.json` are rewritten whole: one serial
        // writer, latest content per file, so an older save can never land
        // after a newer one.
        let state =
            duet_config::SerialWriter::spawn("state", |_: &str, _: &duet_config::ConfigError| {})
                .map_err(|err| {
                    tracing::warn!(
                        target: "duet_ui::workspace",
                        "state writer not started; hotlist and session will not be saved: {err}"
                    );
                })
                .ok();
        Self {
            settings_path,
            settings,
            state,
            error_subscribers,
            workspaces: Vec::new(),
        }
    }
}

/// How long quitting waits for queued settings and state saves.
const QUIT_FLUSH_BUDGET: Duration = Duration::from_millis(500);

/// The stacked arrangement's ratio range -- see
/// [`PanelOrientation::clamp_ratio`].
const STACKED_MIN_RATIO: f32 = 0.25;
const STACKED_MAX_RATIO: f32 = 0.75;

/// T-4.3.7's "kill -9 restores the full workspace": cursor position and
/// sort state change far more often (every arrow key, every header
/// click) than tab structure does. Hooking a dedicated event into every
/// single cursor-moving/sort-changing call site across `FileTable` (the
/// way `FileTableEvent::DirectoryChanged` does for directory changes)
/// would be a lot of invasive surface area for what's fundamentally a
/// "don't lose more than a few seconds of scrolling" guarantee, not a
/// pixel-perfect one. A periodic re-save (see [`Workspace::new`]'s
/// spawned loop) covers exactly that gap cheaply instead: every few
/// seconds, unconditionally re-persist whatever the current cursor/sort
/// state is, alongside the already-eager, event-driven saves structural
/// tab changes and real directory changes get. Short enough that a kill
/// -9 loses at most a few seconds of cursor movement, not imperceptible
/// enough to matter for a background file write nobody's watching.
const SESSION_PERIODIC_SAVE_INTERVAL: Duration = Duration::from_secs(3);

/// A reasonable, documented placeholder for how many T-5.2.1 copy/move
/// jobs the workspace's `QueueManager` runs at once -- there's no
/// user-facing concurrency setting yet (a future task's job, not this
/// one's); jobs beyond this bound simply wait `Queued` in priority order
/// (`QueueManager`'s own module doc comment), so this is a throughput
/// knob, not a correctness one.
const COPY_MOVE_QUEUE_MAX_CONCURRENT: usize = 2;

/// The root workspace view: the dual-pane splitter, the function-key bar,
/// and the command-line row (T-4.1.4), themed live by
/// [`ThemeController`] (T-4.1.5).
/// T-5.3.8: the quick view's bookkeeping -- see `Workspace::toggle_quick_view`.
struct QuickView {
    /// The panel the preview replaces; the other one is followed.
    side: PanelSide,
    viewer: Entity<ViewerState>,
    /// What the preview currently shows.
    shown: Option<QuickTarget>,
    /// Bumped per cursor change; a debounced update applies only if it
    /// is still the latest.
    generation: u64,
    observed_table: Option<Entity<FileTable>>,
    #[allow(dead_code)] // held for their Drop
    subscriptions: Vec<Subscription>,
}

/// How long an unmount waits for the archives on the drive to be closed.
/// Longer means something is stuck; the unmount then says the drive is busy.
const LEAVE_ARCHIVES_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

/// How long the cursor must rest before the quick view follows it.
const QUICK_VIEW_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(60);

pub struct Workspace {
    /// See [`Self::focus_lost`].
    _focus_lost: Subscription,
    /// Re-renders when the window's decoration mode changes (GPUI
    /// reports an xdg-decoration reconfigure as an appearance change), so
    /// Duet's own title bar comes and goes with it -- see
    /// [`Self::draws_own_title_bar`].
    _decorations_watch: Subscription,
    /// The folder the window title last named -- see
    /// [`Self::sync_window_title`].
    window_title_dir: Option<PathBuf>,
    /// The same for a panel inside an archive (one of the two is set).
    window_title_virtual: Option<VPath>,
    /// That title, formatted once per change, for Duet's own title bar
    /// on a client-decorated window (GNOME), so it reads the same as the
    /// task switcher.
    window_title_text: SharedString,
    /// Tests only: the decoration mode to render for, since GPUI's test
    /// window always reports server-side decorations.
    #[cfg(test)]
    force_client_decorations: Option<bool>,
    /// Where the trash browser (`Alt+T`, [`Self::open_trash_dialog`]) looks
    /// for per-mount trash roots. `MountScan::System` -- the real mount
    /// table -- everywhere except tests, which set `MountScan::Explicit`
    /// (see `with_configured_workspace_inner`) for the same reason they
    /// redirect `$XDG_DATA_HOME`: a test must never see, let alone act on,
    /// the developer's real trash. This can't be an environment redirect
    /// like the XDG ones because there is no environment knob for
    /// `/proc/self/mountinfo`; it has to be an explicit policy.
    trash_mount_scan: MountScan,
    /// Tests only: when set, each trash scan waits for one permit before
    /// it reads anything, so a test can act while a scan is running.
    #[cfg(test)]
    trash_scan_gate: Option<Arc<tokio::sync::Semaphore>>,
    /// Tests only: trash scan results that reached the workspace, whether
    /// used or dropped as stale, so a test can wait for a late one.
    #[cfg(test)]
    trash_scan_answers: usize,
    /// T-4.3.4: the path bar in its editing face, when open -- at most one
    /// across both panels (`PathBarState::side` says which); `None` means
    /// both headers show their breadcrumb. See `crate::path_bar`.
    path_bar: Option<Entity<crate::path_bar::PathBarState>>,
    /// Whatever had focus before the path bar opened (the panel's table,
    /// normally), restored by `close_path_bar`. Held here rather than in
    /// the bar so closing from inside one of the bar's own listeners never
    /// has to read the bar entity while it is leased.
    path_bar_previous_focus: Option<FocusHandle>,

    /// Side by side or stacked (FR-NAV-01); see [`PanelOrientation`].
    orientation: PanelOrientation,
    /// The dual-pane splitter's current first-panel (left, or top when
    /// stacked) fraction of the workspace width (height),
    /// `[SPLITTER_MIN_RATIO, SPLITTER_MAX_RATIO]`.
    /// Authoritative source of truth for the ratio; `resizable_state`
    /// below is rebuilt from it on every *programmatic* (keyboard) change
    /// -- see that field's doc comment for why.
    splitter_ratio: f32,
    /// Backing state for `duet_widgets::resizable`'s `ResizablePanelGroup`.
    ///
    /// A mouse drag mutates this entity's internal per-panel pixel sizes
    /// directly (that part of the upstream widget works exactly as
    /// intended -- see `on_resize` in [`Self::dual_pane`], which reads the
    /// post-drag sizes back into `splitter_ratio`). A *keyboard* resize,
    /// however, has no upstream entry point to call: every size-mutating
    /// method on the upstream `gpui-component` crate's `resizable`
    /// module's `ResizableState` is `pub(crate)` to that crate (confirmed
    /// by reading `gpui-component-0.5.1/src/resizable/mod.rs`), so
    /// nothing outside it -- not even this façade -- can push a new size
    /// into an existing entity. The workaround: replace this field with a **fresh**
    /// `ResizableState` entity whenever `splitter_ratio` changes by
    /// keyboard. A brand-new entity's panels start with `size: None`
    /// (`ResizableState::sync_panels_count`'s default), so the next
    /// render's explicit `ResizablePanel::size(...)` (computed from the
    /// new `splitter_ratio`) actually takes effect instead of being
    /// silently overridden by a stale internal size -- see
    /// `gpui-component-0.5.1/src/resizable/panel.rs`'s render, where
    /// `panel_state.size` (once `Some`) always wins over the `size()`
    /// builder argument.
    resizable_state: Entity<ResizableState>,

    /// T-4.2.1/T-4.3.2: both panels, each a real, independent tab
    /// container (`crate::panel::Panel`) over the virtualised directory
    /// table (`duet_index::DirectoryModel`/`EntryStore` backed). Neither
    /// is a placeholder any more -- see [`Self::new`]'s doc comment for
    /// why making the right panel real landed as part of T-4.3.2 rather
    /// than its own task.
    left_panel: Entity<Panel>,
    right_panel: Entity<Panel>,

    function_keys: Vec<FKeySlot>,
    /// T-5.3.5: the command line (`command_line.rs`).
    command_line: Entity<CommandLineState>,
    /// The panel that last held keyboard focus -- what the command line
    /// runs in and inserts from, since the panels have no focus while the
    /// command line is being typed into. Updated in `render`.
    last_active_side: PanelSide,

    /// The one writer of `~/.config/duet/settings.toml` while the app
    /// runs (`duet_config::SettingsWriter`): the splitter ratio, the
    /// panel orientation and column layouts go through it as patches, so
    /// overlapping saves cannot lose a change and a file that does not
    /// parse is never replaced. `None` if `$HOME`/`$XDG_CONFIG_HOME`
    /// can't be resolved -- persistence is then skipped, not fatal.
    settings_writer: Option<duet_config::SettingsWriter>,
    /// The serial writer of `hotlist.toml` and `session.json`
    /// (`duet_config::SerialWriter`): latest content per file wins, saves
    /// never overtake each other. `None` only if its thread could not
    /// start.
    state_writer: Option<duet_config::SerialWriter>,

    /// `~/.local/state/duet/session.json` (or `None` for the same reason
    /// `settings_writer` can be) -- T-4.3.2's tab-list persistence. Every
    /// structural tab change and every real directory change in either
    /// panel re-saves this (see [`Self::new`]'s `cx.observe` calls and
    /// `crate::file_table::FileTableEvent::DirectoryChanged`'s doc
    /// comment), plus a periodic re-save regardless of any event
    /// (`SESSION_PERIODIC_SAVE_INTERVAL`) for state that changes too
    /// often to hook individually (cursor position, sort -- T-4.3.7). Not
    /// just at graceful shutdown -- the AC ("kill -9 then restart
    /// restores the full workspace") only holds if saves are already
    /// this eager.
    session_path: Option<PathBuf>,

    /// Deferred toasts to surface via `window.push_notification` on the
    /// next render, then cleared -- T-4.3.7's "a corrupt session file
    /// degrades to defaults with a notice" originally needed only one of
    /// these (there was no `Window` yet at [`Self::new`] time --
    /// `gpui-component`'s `Root`, what `WindowExt::push_notification`
    /// routes through, doesn't exist until `Root::new(workspace, ..)`
    /// wraps `workspace` *after* `Workspace::new` returns, the same
    /// one-frame gap `theme` bridges for `ThemeController`). T-5.2.1
    /// added a second source with the identical "no live `Window`"
    /// problem -- the copy/move dialog's `QueueManager` event-consumer
    /// task (spawned in [`Self::new`], runs for the app's whole
    /// lifetime) -- and a *queue*, not the original `Option<String>`,
    /// because that second source can fire more than once between
    /// renders (two jobs finishing in the same tick, `max_concurrent >
    /// 1`): an `Option` would silently drop every notice but the last.
    /// [`Self::push_pending_notice`] is the one push site; [`Self::render`]
    /// drains and fires all of them, in order, every render.
    pending_notice: Vec<PendingNotice>,
    /// The same for [`Self::set_theme_notice`].
    pending_theme_notice: Option<Option<String>>,
    /// The left and the right header's breadcrumb as last drawn.
    crumbs: std::cell::RefCell<[KeptCrumbs; 2]>,
    /// What the notices said, for the tests.
    #[cfg(test)]
    told: Vec<String>,
    /// A `FocusHandle` to restore via `window.focus` on the next render,
    /// then cleared -- the exact same "no live `Window`" problem
    /// `pending_notice` documents, for the one close path that hits it:
    /// [`Self::close_copy_move_dialog_deferred`], called from the copy/
    /// move dialog's async plan/enqueue success callback. The ordinary
    /// Escape/Enter-with-a-live-`Window` close path
    /// ([`Self::close_copy_move_dialog`]) restores focus immediately and
    /// never touches this field.
    pending_focus_restore: Option<FocusHandle>,
    /// `pending_focus_restore` is for later: something lay over the dialog
    /// that closed.
    pub(crate) focus_restore_waits: bool,
    /// `true` when a T-5.2.1 copy/move job has finished since the last
    /// render and both panels need to re-list their current directory to
    /// reflect what it actually did on disk -- same "no live `Window`"
    /// problem `pending_notice`/`pending_focus_restore` document (the
    /// `QueueManager` event-consumer task that sets this has neither),
    /// drained by [`Self::render`] the same way. Deliberately not scoped
    /// to *which* directories the finished job touched: `JobEvent::
    /// Finished` carries a `JobReport` (counts/bytes), not the plan's
    /// source/dest paths, and re-listing whichever directory each panel
    /// already happens to be showing is always safe -- a panel unrelated
    /// to the job just re-reads the same, unchanged listing. Set on
    /// *every* `JobEvent::Finished`, regardless of outcome (even a
    /// `Failed`/`Cancelled` job can have made real, partial progress
    /// before stopping).
    pending_panel_refresh: bool,
    /// Whether the pending reread keeps each panel's selection (FR-SEL-04):
    /// set by every refresh that is not a job's, and by a finished job when
    /// `restore_selection_after_operation` is on. A frame that has both
    /// keeps it.
    pending_refresh_keeps_selection: bool,
    /// `selection.restore_selection_after_operation` (FR-SEL-04), read
    /// once at startup: whether the reread after a finished job keeps the
    /// selection. The cursor stays on its entry either way.
    restore_selection_after_operation: bool,

    /// T-4.3.6's command palette: the fuzzy-searchable index over every
    /// registered command (`docs/commands.md`'s 302-entry catalogue) plus
    /// its currently resolved keybinding(s). Built once, here, rather
    /// than on every `Ctrl+Shift+P` -- parsing the catalogue and the TC
    /// keymap CSV isn't free, and "opening is instant with 200+ commands"
    /// is this task's own AC; commands/bindings never change at runtime
    /// in this app yet, so there's nothing that would ever need this
    /// rebuilt later. `Rc`, not a bare value, so each palette-open can
    /// hand a cheap clone to a fresh `CommandPaletteDelegate` without
    /// `Workspace` giving up ownership.
    palette_index: Rc<PaletteIndex>,
    /// `Some` while the palette overlay is open -- constructed fresh on
    /// every `open_command_palette` (so a reopened palette always starts
    /// with an empty query, matching every other command palette's
    /// convention) and dropped on close. The `Entity` itself owns the
    /// live search state (query text, current matches, selection).
    command_palette: Option<Entity<ListState<CommandPaletteDelegate>>>,
    /// Saved by `open_command_palette`, restored and cleared by
    /// `close_command_palette` -- so closing the palette (Escape, or
    /// after invoking a command) gives keyboard focus back to whichever
    /// panel had it before, rather than leaving focus stranded on an
    /// overlay that no longer exists.
    palette_previous_focus: Option<FocusHandle>,
    /// Which panel a palette-invoked tab command applies to -- captured
    /// once, at `open_command_palette` time (before focus moves onto the
    /// palette's own query input, at which point neither panel would
    /// read as focused any more). When neither panel had focus as the
    /// palette opened (it was invoked from the command line, say), the
    /// active panel (`focused_panel_side`'s fallback).
    palette_target_panel: PanelSide,

    /// `~/.config/duet/hotlist.toml`, or `None` if `$HOME`/
    /// `$XDG_CONFIG_HOME` can't be resolved -- hotlist persistence is then
    /// skipped, not fatal, same tolerance every other config path in this
    /// struct already has.
    hotlist_path: Option<PathBuf>,
    /// T-4.3.5's directory hotlist (FR-NAV-08): the canonical, in-memory,
    /// persisted list of bookmarks. Loaded once at startup; every
    /// add/remove/reorder updates this field *and* writes it back to
    /// `hotlist_path` immediately (`persist_hotlist`) -- eager, matching
    /// `session.json`'s own "don't lose more than the last action"
    /// convention, not just-at-shutdown.
    hotlist_entries: Vec<HotlistEntry>,
    /// `Some` while the hotlist overlay is open -- constructed fresh on
    /// every `open_hotlist` from the current `hotlist_entries`, dropped on
    /// close. Mirrors `command_palette`'s own field exactly.
    hotlist: Option<Entity<ListState<HotlistDelegate>>>,
    /// Saved by `open_hotlist`, restored and cleared by `close_hotlist` --
    /// same reasoning as `palette_previous_focus`.
    hotlist_previous_focus: Option<FocusHandle>,
    /// Which panel `hotlist.navigate`/`AddCurrentDirToHotlist` apply to --
    /// same capture-at-open-time reasoning as `palette_target_panel`.
    /// Reused for `AddCurrentDirToHotlist` too even though that action
    /// doesn't open the overlay, since it needs the exact same "which
    /// panel is the user actually working in" answer.
    hotlist_target_panel: PanelSide,
    /// T-6.1.14: the drives service (udisks2, the mount table, GVFS),
    /// started by `run` once the window is up, or on the first drive menu
    /// if nothing started it (tests put a double here instead).
    pub(crate) drive_backend: Option<Arc<dyn DriveBackend>>,
    /// `Some` while the drive menu (Alt+F1 / Alt+F2) is open.
    pub(crate) drive_menu: Option<Entity<DriveMenu>>,
    /// Where the focus goes back to when the drive menu closes.
    drive_menu_previous_focus: Option<FocusHandle>,
    /// The workspace's subscription to the open menu's events.
    drive_menu_events: Option<Subscription>,
    /// Counts drive menu openings: a mount navigates only for the opening
    /// that asked for it.
    drive_menu_serial: u64,
    /// Drive actions in flight, by volume. Owned here, not by the menu,
    /// so their outcome is reported after the menu closed too.
    drive_pending: HashMap<VolumeId, DrivePending>,
    /// Every drive notice shown, for the tests.
    #[cfg(test)]
    drive_notices: Vec<String>,
    /// T-5.3.4: `Some` while the "Open With" chooser is up -- see
    /// `open_with.rs`.
    open_with: Option<Entity<ListState<OpenWithDelegate>>>,
    open_with_previous_focus: Option<FocusHandle>,

    /// `Some` while the F5/F6 copy/move dialog (T-5.2.1, FR-OPS-01) is
    /// open -- constructed fresh on every `open_copy_move_dialog`, dropped
    /// on close. Mirrors `hotlist`/`command_palette`'s own fields, except
    /// there's no upstream `ListState<D>` to wrap: see
    /// `crate::copy_move_dialog`'s module doc comment for why this is a
    /// small, hand-rolled `Render`-implementing view instead.
    copy_move_dialog: Option<Entity<CopyMoveDialogState>>,
    /// Saved by `open_copy_move_dialog`, restored and cleared by
    /// `close_copy_move_dialog`/`close_copy_move_dialog_deferred` -- same
    /// reasoning as `hotlist_previous_focus`.
    copy_move_dialog_previous_focus: Option<FocusHandle>,

    /// `Some` while the F8/Shift+F8 delete confirmation (T-5.2.6,
    /// FR-OPS-01) is open -- constructed fresh on every
    /// `open_delete_dialog` that actually decides to confirm, dropped on
    /// close. Mirrors `copy_move_dialog`'s own field exactly; see
    /// `crate::delete_dialog`'s module doc comment for the overlay's own
    /// architecture. Stays `None` for the whole life of a delete run under
    /// `confirm_delete = "never"` (and under `"non_empty_dirs"` when
    /// nothing warned about was found) -- those paths enqueue directly.
    delete_dialog: Option<Entity<DeleteDialogState>>,
    /// A file key was pressed and what its dialog needs is being read.
    preparing_dialog: Option<PreparingDialog>,
    /// Deletes Esc can still stop. They hold up no key: the next F8 need
    /// not wait for the last one's plan.
    starting_deletes: Vec<StartingDelete>,
    /// Pastes Esc can still stop: see [`paste`].
    starting_pastes: Vec<paste::StartingPaste>,
    /// The field that had the focus last in the open dialog.
    layer_focus: Option<(Layer, FocusHandle)>,
    was_drawn: bool,
    _keys_go_to_the_layer: Subscription,
    /// What the notice about them says, while there is one.
    paste_notice: Option<String>,
    /// Cuts that were pasted while another program had the focus: they may
    /// still be on the clipboard, and are not pasted again.
    pasted_cuts: Vec<duet_platform::clipboard::FileClipboard>,
    _activation_watch: gpui::Subscription,
    /// See [`GoingFiles`].
    files_going: Vec<GoingFiles>,
    /// F8 opened no dialog and said why. The Enter for that dialog may be on
    /// its way: until then it is not for the file under the cursor.
    enter_held_until: Option<Instant>,
    /// How many were prepared: tells one [`PreparingDialog`] from the next.
    dialogs_prepared: u64,
    /// Saved by `open_delete_dialog`, restored and cleared by
    /// `close_delete_dialog`/`close_delete_dialog_deferred` -- same
    /// reasoning as `copy_move_dialog_previous_focus`. Only ever set on the
    /// path that actually shows the dialog: there is no previous focus to
    /// restore when nothing took focus away in the first place.
    delete_dialog_previous_focus: Option<FocusHandle>,

    /// `Some` while T-5.2.7's F7 "create directory" dialog is open.
    /// Mirrors `copy_move_dialog`'s own field exactly; see
    /// `crate::mkdir_dialog`'s module doc comment.
    mkdir_dialog: Option<Entity<MkdirDialogState>>,
    /// Saved by `open_mkdir_dialog`, restored and cleared by
    /// `close_mkdir_dialog`/`close_mkdir_dialog_deferred` -- same reasoning
    /// as `copy_move_dialog_previous_focus`.
    mkdir_dialog_previous_focus: Option<FocusHandle>,

    /// `Some` while the Num + / Num − mask dialog is open (FR-SEL-03);
    /// see `crate::mask_dialog`.
    mask_dialog: Option<Entity<MaskDialogState>>,
    mask_dialog_previous_focus: Option<FocusHandle>,
    /// The masks applied so far, newest first. Read from
    /// `$XDG_STATE_HOME/duet/mask_history.toml` on the core runtime at startup and written
    /// back there after every applied mask.
    mask_history: crate::mask_dialog::MaskHistoryStore,

    /// `Some` while T-5.2.7's Shift+F6 in-place rename dialog is open.
    /// See `crate::rename_dialog`'s module doc comment, in particular for
    /// why the extension is a fixed label rather than unselected text.
    rename_dialog: Option<Entity<RenameDialogState>>,
    /// Saved by `open_rename_dialog`, restored and cleared by
    /// `close_rename_dialog`/`close_rename_dialog_deferred`.
    rename_dialog_previous_focus: Option<FocusHandle>,

    /// `Some` while T-5.3.6's internal viewer (F3) is open -- see
    /// `crate::viewer`'s module doc comment. A full-window overlay, not a
    /// dialog: Esc/F3 return to exactly the panel state it left.
    viewer: Option<Entity<ViewerState>>,
    viewer_previous_focus: Option<FocusHandle>,

    /// `Some` while T-5.3.8's quick view replaces one panel.
    quick_view: Option<QuickView>,

    /// `Some` while T-5.2.7's symlink *or* hardlink dialog is open -- one
    /// field for both, since one `LinkDialogState` type serves both
    /// commands (see `crate::link_dialog`'s module doc comment) and, like
    /// every other overlay here, only one can be open at a time anyway.
    link_dialog: Option<Entity<LinkDialogState>>,
    /// Saved by `open_link_dialog`, restored and cleared by
    /// `close_link_dialog`/`close_link_dialog_deferred`.
    link_dialog_previous_focus: Option<FocusHandle>,

    /// `Some` while T-5.2.8's `Ctrl+A` attributes/permissions dialog is
    /// open. Mirrors `copy_move_dialog`'s own field exactly; see
    /// `crate::attributes_dialog`'s module doc comment, in particular for
    /// why `Ctrl+A` is Change Attributes here and not "select all".
    attributes_dialog: Option<Entity<AttributesDialogState>>,
    /// Saved by `open_attributes_dialog` on the path that actually shows
    /// the dialog, restored and cleared by `close_attributes_dialog`/
    /// `close_attributes_dialog_deferred`.
    attributes_dialog_previous_focus: Option<FocusHandle>,

    /// `Some` while T-5.2.5's startup interrupted-operation recovery
    /// dialog is open. Unlike every other dialog above, this one is never
    /// opened by a user keystroke -- `Self::new` constructs it directly
    /// (see that method's own startup-scan section) when a fresh
    /// `JournalReader::scan` finds at least one report still needing
    /// attention, and it is otherwise `None` for the rest of the process's
    /// life once closed. See `crate::recovery_dialog`'s module doc comment
    /// for the full architecture.
    recovery_dialog: Option<Entity<RecoveryDialogState>>,
    /// Saved by `Self::new` on the path that actually shows the dialog,
    /// restored and cleared by `close_recovery_dialog` -- this dialog has
    /// no `_deferred` sibling; see `crate::recovery_dialog`'s module doc
    /// comment for why its own async continuations never need one.
    recovery_dialog_previous_focus: Option<FocusHandle>,

    /// `Some` while T-5.3.2 phase 2's trash browser is open. See
    /// `crate::trash_dialog`'s module doc comment for the full
    /// architecture, including why (unlike `recovery_dialog` above) it has
    /// no `_deferred` close sibling.
    trash_dialog: Option<Entity<TrashDialogState>>,
    /// Saved by `open_trash_dialog`'s continuation on the path that
    /// actually shows the dialog, restored and cleared by
    /// `close_trash_dialog`.
    trash_dialog_previous_focus: Option<FocusHandle>,

    /// `Some` while T-5.3.7's Find Files dialog is open. See
    /// `crate::search_dialog`'s module doc comment.
    search_dialog: Option<Entity<SearchDialogState>>,
    /// Restored and cleared by `close_search_dialog` -- unless the dialog
    /// closed by feeding a panel or going to a result, which focus that
    /// panel instead.
    search_dialog_previous_focus: Option<FocusHandle>,
    /// The panel the dialog was opened from: where "go to file" and
    /// "feed to panel" land.
    search_target_side: PanelSide,
    /// The fields and switches of the last search, restored on the next
    /// Alt+F7 (session-only).
    search_memory: SearchMemory,

    /// `operations.confirm_delete` (`"always"` | `"non_empty_dirs"` |
    /// `"never"`), read once at startup the same way every other
    /// `settings.toml`-derived field in this struct is (see
    /// `StartupConfig`). Kept as the raw string, matching
    /// `duet_config::Operations`'s own representation -- there is no
    /// `duet-ui`-side enum for it and one value's worth of `match` doesn't
    /// earn one.
    confirm_delete: String,
    /// The effective default for a plain F8's trash-versus-permanent
    /// choice: `operations.delete_default == "permanent"`, *or*
    /// `!trash.enabled` (`docs/config-schema.md`: "when `trash.enabled ==
    /// false`, `delete_default` cannot be `trash`" -- treated here as a
    /// defensive fallback to permanent, not an error). Irrelevant to
    /// Shift+F8, which forces permanent regardless.
    delete_default_permanent: bool,
    /// `appearance.reduce_motion`, read once at startup: whether the
    /// operation manager's indeterminate bar stays still.
    reduce_motion: bool,
    /// `operations.default_conflict_policy`, read once at startup (see
    /// `StartupConfig`): the choice the F5/F6 dialog opens
    /// with.
    default_conflict_choice: ConflictChoice,

    /// The core's Tokio runtime handle, threaded down from [`run`] into
    /// `Panel`/`FileTable` (each keeps its own clone for directory
    /// listings) -- retained here too, as of T-5.2.1, since the copy/move
    /// dialog is the first thing constructed *after* `Workspace::new`
    /// returns (in response to a later F5/F6 keypress) that still needs
    /// to spawn real background I/O (`plan_copy`/`plan_move`/
    /// `QueueManager::enqueue`) and had no other way to reach a handle.
    tokio_handle: tokio::runtime::Handle,
    /// T-5.2.1: the in-memory, real, running multi-job scheduler every
    /// copy/move dialog confirmation ultimately calls `enqueue` on.
    /// Constructed once, here, with its own dedicated `JobEvent` channel
    /// (`Self::new`'s consumer loop is the only reader). `Arc`, not a bare
    /// value: `CopyMoveDialogState::confirm` needs to call `enqueue` (a
    /// `&self` method) from inside a spawned Tokio task on a different
    /// thread, and `QueueManager` itself isn't `Clone` -- an `Arc` around
    /// it is the standard way to share a `&self`-only handle across
    /// threads without giving every caller its own independent scheduler.
    queue: Arc<QueueManager>,
    /// `~/.local/state/duet`, resolved once here -- `None` under the same
    /// rare XDG-resolution failure `settings_path`/`session_path`/
    /// `hotlist_path` already tolerate. Passed to every
    /// `CopyMoveDialogState` this workspace opens; `confirm` refuses to
    /// enqueue (with a toast) rather than guessing a job journal location
    /// when this is `None`.
    state_dir: Option<PathBuf>,
    /// T-5.2.2: the latest [`ProgressSnapshot`] sample for every job that
    /// has ever emitted a `JobEvent::Progress` and not yet finished --
    /// populated by [`Self::new`]'s `QueueManager` event-consumer loop
    /// (broadened, as of this task, beyond just `Finished`), read by the
    /// operation tray and `crate::operation_manager` for the byte-level
    /// numbers (`bytes_done`, `throughput_bytes_per_sec`, `eta_secs`, ...)
    /// that `duet_ops::Job`/`JobState` themselves deliberately do not
    /// carry (see `duet_ops::job`'s own module doc comment: `Job` is the
    /// queue-visible snapshot type, `ProgressSnapshot` is the separate,
    /// higher-frequency sample). This is the *only* place that data
    /// lives -- `crate::operation_manager` never duplicates it into a
    /// second cache, it only ever reads through
    /// [`Self::job_progress_snapshot`], so there is exactly one source of
    /// truth for "what did the last 100 ms sample say" and one for "what
    /// is this job's lifecycle state" (`self.queue.snapshot()`), matching
    /// this task's own instruction not to let the two responsibilities
    /// blur together. A finished job's entry is removed the moment its
    /// `Finished` event lands (same loop) -- without that eviction this
    /// map would grow for as long as the process runs, one entry per job
    /// ever enqueued, never freed.
    job_progress: HashMap<JobId, ProgressSnapshot>,

    /// The queue-wide out-of-space pause (FR-OPS-02, T-5.1.10): its
    /// toast, the manager's banner and what `resume_queue` clears. See
    /// `crate::space_pause`.
    space_pause: crate::space_pause::SpacePause,

    /// `Some` while the T-5.2.2 operation manager overlay (FR-OPS-02/03)
    /// is open -- constructed fresh on every `open_operation_manager`,
    /// dropped on close. Mirrors `copy_move_dialog`'s own field exactly,
    /// including the "no upstream `ListState<D>` to wrap" reasoning --
    /// see `crate::operation_manager`'s module doc comment.
    operation_manager: Option<Entity<OperationManagerState>>,
    /// Saved by `open_operation_manager`, restored and cleared by
    /// `close_operation_manager` -- same reasoning as
    /// `copy_move_dialog_previous_focus`.
    operation_manager_previous_focus: Option<FocusHandle>,

    /// `Some` while T-5.2.4's error/skip report overlay is open -- opened
    /// from the operation manager's own Enter/`O` on a terminal row
    /// (`ops.queue.show_errors`), which this app deliberately treats as
    /// *replacing* the manager rather than stacking on top of it; see
    /// `crate::job_report_dialog`'s module doc comment for that disclosed
    /// judgment call and the two concrete reasons behind it.
    job_report_dialog: Option<Entity<JobReportDialogState>>,
    /// Saved by `open_job_report_dialog`, restored and cleared by
    /// `close_job_report_dialog`/`close_job_report_dialog_deferred`. Since
    /// opening the report closes the operation manager underneath it, this
    /// inherits the *manager's* own saved handle (the panel Ctrl+O was
    /// pressed in) rather than the manager's about-to-be-dropped one --
    /// see `open_job_report_dialog`.
    job_report_dialog_previous_focus: Option<FocusHandle>,

    /// T-5.2.3's live conflict dialog (FR-OPS-04): `Some` while a real,
    /// unresolved conflict from any running copy/move job is waiting on a
    /// human answer. See `crate::conflict_dialog`'s module doc comment for
    /// the full request/response bridge. Constructed by
    /// [`Self::spawn_conflict_dialog_entity`] (called either from the
    /// conflict-request consumer loop below, with no live `Window`, or
    /// from [`Self::close_conflict_dialog`] itself when advancing to the
    /// next queued conflict, which does have one), dropped on close.
    conflict_dialog: Option<Entity<ConflictDialogState>>,
    /// Captured the moment a conflict dialog first takes over keyboard
    /// focus -- [`Self::render`]'s `pending_conflict_focus` drain is the
    /// only place with both a live `Window` and the guarantee that focus
    /// hasn't moved yet, so *that* is where this is set, not at
    /// construction time (unlike every other `*_previous_focus` field in
    /// this struct). Restored once every queued conflict has been
    /// answered and `conflict_dialog` goes back to `None` with nothing
    /// left in `pending_conflict_requests`.
    conflict_dialog_previous_focus: Option<FocusHandle>,
    /// A `FocusHandle` to focus via `window.focus` on the next render,
    /// then cleared -- the same "no live `Window`" problem
    /// `pending_focus_restore` documents (see that field's own doc
    /// comment), for the one *open* path that hits it: a conflict is
    /// detected on a background executor thread at an unpredictable
    /// moment, so `Self::new`'s conflict-request consumer loop (a
    /// `cx.spawn` async block, no `Window`) is the only place that can
    /// react to it.
    pending_conflict_focus: Option<FocusHandle>,
    /// Every [`ConflictRequest`] that arrived while a conflict dialog was
    /// already open -- concurrent jobs (up to
    /// `COPY_MOVE_QUEUE_MAX_CONCURRENT` of them) can each hit their own
    /// first conflict around the same time, and each is genuinely blocked
    /// (`InteractiveConflictResolver::resolve`'s `block_in_place`) until
    /// answered, so none can simply be dropped. Bounded in practice by the
    /// number of concurrently *running* jobs (a small constant), not by
    /// conflict count within one job -- T-5.2.3's own AC ("a 10k-conflict
    /// run is survivable using apply-to-all") is a statement about the
    /// *existing*, already-tested sticky `ConflictScope::AllRemaining`
    /// mechanism (`duet_ops::executor::resolve_conflict`'s own
    /// `sticky_conflict`) answering every conflict after the first
    /// without ever consulting this resolver -- and therefore this queue
    /// -- again, not about this field's own size.
    pending_conflict_requests: std::collections::VecDeque<ConflictRequest>,
    /// The single, live [`duet_ops::ConflictResolver`] shared by every
    /// copy/move dialog this workspace opens
    /// (`CopyMoveDialogState::confirm` passes
    /// `Some(Arc::clone(&self.conflict_resolver))` instead of T-5.2.1's
    /// original, always-`None` placeholder) -- constructed once, here,
    /// alongside `queue`, with its own dedicated request channel
    /// (`conflict_request_rx`'s consumer loop, in [`Self::new`], is the
    /// only reader).
    conflict_resolver: Arc<InteractiveConflictResolver>,

    /// Set once, right after construction, by [`run`] (needs a `Window`
    /// and this view's own `Entity` to exist first -- see
    /// `ThemeController::install`'s doc comment). `Option` only to bridge
    /// that one-frame gap; every render after startup sees `Some`.
    theme: Option<ThemeController>,
}

/// Severity for one deferred toast in [`Workspace::pending_notice`] --
/// mirrors three of `duet_widgets::toast::Notification`'s four
/// constructors (everything but `info`, which no current caller of
/// `push_pending_notice` needs -- the "Nothing selected." case has a live
/// `Window` already and calls `window.push_notification` directly rather
/// than going through this deferred queue at all), so [`Workspace::render`]'s
/// drain loop can pick the right one without guessing from the message
/// text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeLevel {
    Success,
    Warning,
    /// Stays until dismissed, as an error does.
    WarningThatStays,
    Error,
}

/// The toast after copy names / copy paths. Whole sentences per count
/// (one message id each once Fluent lands, T-9.1.14), never assembled
/// from fragments.
fn copied_text_notice(count: usize, names_only: bool) -> String {
    match (names_only, count) {
        (true, 1) => "Copied 1 name".to_string(),
        (true, n) => format!("Copied {n} names"),
        (false, 1) => "Copied 1 path".to_string(),
        (false, n) => format!("Copied {n} paths"),
    }
}

/// One deferred toast -- see [`Workspace::pending_notice`]'s doc comment
/// for why these queue instead of overwriting.
pub(crate) struct PendingNotice {
    level: NoticeLevel,
    message: String,
}

/// A drive action in flight (`Workspace::drive_pending`).
struct DrivePending {
    action: DriveAction,
    /// The menu opening that asked, and its panel; `None` from elsewhere.
    from_menu: Option<(u64, PanelSide)>,
}

/// Which of the two panels a palette-dispatched tab command should apply
/// to -- see the `palette_target_panel` field's doc comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PanelSide {
    Left,
    Right,
}

impl PanelSide {
    pub(crate) fn other(self) -> Self {
        match self {
            PanelSide::Left => PanelSide::Right,
            PanelSide::Right => PanelSide::Left,
        }
    }
}

impl Workspace {
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        tokio_handle: tokio::runtime::Handle,
        startup: StartupConfig,
    ) -> Self {
        let StartupConfig {
            settings_path,
            settings,
            session_path,
            left_tabs: (left_tabs, left_active),
            right_tabs: (right_tabs, right_active),
            session_notice: pending_notice,
            hotlist_path,
            hotlist_entries,
            state_dir,
            recovery_reports,
            recovery_scan_notice,
            themes: _,
        } = startup;
        let orientation = panel_orientation(&settings);
        // The stored ratio, raw; the stacked range applies when drawing
        // (`Self::effective_ratio`), so stacking never rewrites it.
        let splitter_ratio = settings
            .panels
            .splitter_ratio
            .clamp(SPLITTER_MIN_RATIO, SPLITTER_MAX_RATIO);
        // The app-wide writers (one per app, not per window, so windows
        // never race each other on the same file); a failed settings save
        // is surfaced once as a notice (the loop below). The change is
        // then dropped, and the next one is written once the file is
        // fixed.
        let (settings_writer, state_writer, mut errors_rx) =
            Persistence::subscribe(settings_path.clone(), cx);
        cx.spawn(async move |this, cx| {
            while let Some(err) = errors_rx.recv().await {
                let alive = this.update(cx, |ws, cx| {
                    ws.push_pending_notice(
                        NoticeLevel::Warning,
                        format!(
                            "The setting wasn\u{2019}t saved, because settings.toml \
                             can\u{2019}t be read: {err}. Fix the file, then change the \
                             setting again."
                        ),
                        cx,
                    );
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        let file_table_settings = file_table_settings(&settings);
        // T-4.2.4: the one column layout every tab in both panels renders
        // from (see `columns.rs`), read once from `[panels.layouts.full]`
        // (built-in default when absent or unusable). Owned by the two
        // `Panel`s (every tab holds a handle); observed here to persist
        // each change any table publishes to `settings.toml` through the
        // settings writer, like `splitter_ratio`.
        let column_layouts = cx.new(|_| ColumnLayoutStore::new(column_layout(&settings)));
        cx.observe(&column_layouts, |this, store, cx| {
            let layout = store.read(cx).full().to_config();
            this.persist_column_layout(layout);
        })
        .detach();
        // T-5.2.6: the two `[operations]`/`[trash]` values F8 needs, read
        // once here alongside every other `settings.toml`-derived default.
        let confirm_delete = settings.operations.confirm_delete.clone();
        let delete_default_permanent = delete_default_permanent(&settings);
        let reduce_motion = settings.appearance.reduce_motion;
        let default_conflict_choice =
            ConflictChoice::from_setting(&settings.operations.default_conflict_policy);
        let restore_selection_after_operation =
            settings.selection.restore_selection_after_operation;

        // T-5.3.5: the command line runs `terminal.shell` with the active
        // panel's directory as cwd; its history lives under the state dir.
        let shell = crate::command_line::resolve_shell(&settings.terminal.shell);
        let history_path = duet_config::paths::cmdline_history_path().ok();
        let mask_history =
            crate::mask_dialog::MaskHistoryStore::new(duet_config::paths::mask_history_path().ok());
        if let Some(path) = mask_history.path().map(Path::to_path_buf) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio_handle.spawn_blocking(move || {
                let _ = tx.send(duet_config::mask_history::load(&path));
            });
            cx.spawn(async move |this, cx| match rx.await {
                Ok(Ok(loaded)) => {
                    let _ = this.update(cx, |ws, cx| {
                        if ws.mask_history.merge_loaded(&loaded) {
                            ws.save_mask_history(cx);
                        }
                    });
                }
                Ok(Err(err)) => {
                    tracing::warn!(target: "duet_ui::mask_dialog", "mask history not loaded: {err}");
                    let _ = this.update(cx, |ws, cx| {
                        ws.push_pending_notice(
                            NoticeLevel::Warning,
                            format!(
                                "The mask history could not be read and will be replaced \
                                 when you next apply a mask: {err}"
                            ),
                            cx,
                        );
                    });
                }
                Err(_) => {}
            })
            .detach();
        }
        let weak_workspace = cx.weak_entity();
        let command_line = cx.new(|cx| {
            CommandLineState::new(
                weak_workspace,
                tokio_handle.clone(),
                shell,
                history_path,
                window,
                cx,
            )
        });

        // T-4.2.1: the process's current directory is every fallback tab's
        // fallback directory (`StartupConfig::load`).

        // T-4.3.2: both panels are real now (the right one was still
        // `placeholder_panel` through T-4.2.x -- closing that gap landed
        // here rather than its own task since "each panel hosts N tabs"
        // can't be demonstrated on a panel that doesn't exist yet).
        // `session.json`'s tab list restores both from the last run;
        // `resolve_panel_session` degrades to one fresh tab at
        // `initial_dir` on first launch, a missing/corrupt file, or every
        // saved tab's directory having since vanished.
        //
        // T-4.3.7: a missing file (first launch, or `session.json` never
        // written yet) is the ordinary case and gets no user-facing
        // notice, only a log line -- but a file that *exists* and still
        // failed to load (corrupt JSON, a schema version this build
        // predates, permission denied, ...) is a real "we lost your
        // session" event, surfaced via `pending_notice` once a window
        // exists to show it in (see that field's doc comment). All of it
        // was read by `StartupConfig::load`, before the window opened.

        let left_panel = cx.new(|cx| {
            Panel::new(
                left_tabs,
                left_active,
                tokio_handle.clone(),
                file_table_settings,
                column_layouts.clone(),
                window,
                cx,
            )
        });
        let right_panel = cx.new(|cx| {
            Panel::new(
                right_tabs,
                right_active,
                tokio_handle.clone(),
                file_table_settings,
                column_layouts.clone(),
                window,
                cx,
            )
        });
        // Every structural tab change (`Panel::new_tab`/`close_active`/...)
        // and every real per-tab directory change (via each `FileTable`'s
        // `DirectoryChanged` event, which `Panel` already re-notifies on --
        // see `Panel::add_tab_entry`'s doc comment) calls `cx.notify()` on
        // the panel entity, which is exactly what these observers fire on.
        cx.observe(&left_panel, |this, _panel, cx| this.persist_session(cx))
            .detach();
        cx.observe(&right_panel, |this, _panel, cx| this.persist_session(cx))
            .detach();
        if cx.has_global::<Persistence>() {
            let this = cx.entity().downgrade();
            cx.global_mut::<Persistence>().workspaces.push(this);
        }
        // The window goes before the app quits. Not said for the button in
        // Duet's own title bar, which saves the session itself.
        let this = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = this.update(cx, |this, cx| this.persist_session(cx));
            true
        });

        // T-4.3.7's periodic catch-up save -- see
        // `SESSION_PERIODIC_SAVE_INTERVAL`'s doc comment for why this
        // exists alongside the event-driven saves above rather than
        // instead of them. Runs for the process's whole lifetime (there's
        // no "stop" -- it simply stops being polled once `Workspace` is
        // dropped, at which point `this.update` starts failing and the
        // loop exits on its own).
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(SESSION_PERIODIC_SAVE_INTERVAL)
                    .await;
                if this
                    .update(cx, |this, cx| this.persist_session(cx))
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();

        // T-4.3.6: see the `palette_index` field's doc comment for why
        // this is built once, here, rather than per-open. Same
        // catalogue-plus-TC-keymap-CSV pattern `function_bar.rs`'s
        // `build_function_bar` already establishes.
        let palette_index = {
            let mut registry = CommandRegistry::new();
            register_builtin_commands(&mut registry).expect(
                "docs/commands.md's catalogue is embedded at compile time and covered by \
                 duet-commands' own parse tests -- registration failing here would mean the \
                 checked-in document itself is malformed",
            );
            let loaded = tc_csv::load();
            let resolved = keymap::resolve_with_locations([loaded.layer]);
            let mut index = PaletteIndex::build(&registry, &resolved);
            // Second keys Duet binds besides TC's (design.md Appendix
            // A.4), shown next to them.
            for (id, key) in [
                ("drive.change_left", "alt-shift-f1"),
                ("drive.change_right", "alt-shift-f2"),
            ] {
                if let (Ok(id), Ok(key)) = (CommandId::new(id), keymap::KeyChord::parse(key)) {
                    index.add_binding(&id, key);
                }
            }
            Rc::new(index)
        };

        // T-4.3.5: loaded once, here, same "no live-reload path yet"
        // story as `palette_index` -- every add/remove/reorder updates
        // `hotlist_entries` and `hotlist_path` in lockstep from then on
        // (see `Self::persist_hotlist`), so there's nothing to re-read.
        // Read by `StartupConfig::load`.

        // T-4.3.7's original notice (see `pending_notice`'s doc comment)
        // becomes the queue's first, possible entry.
        let mut pending_notice: Vec<PendingNotice> = pending_notice
            .into_iter()
            .map(|message| PendingNotice {
                level: NoticeLevel::Warning,
                message,
            })
            .collect();

        // T-5.2.1: the copy/move dialog's `QueueManager` and the event
        // channel every job it enqueues reports through. `state_dir`
        // shares `settings_path`/`session_path`/`hotlist_path`'s own "best
        // -effort, `None` under a rare XDG failure" tolerance -- see that
        // field's own doc comment for what happens when it's `None`.
        let (queue_events_tx, mut queue_events_rx) =
            tokio::sync::mpsc::unbounded_channel::<JobEvent>();
        let queue = Arc::new(QueueManager::with_runtime(
            COPY_MOVE_QUEUE_MAX_CONCURRENT,
            queue_events_tx,
            tokio_handle.clone(),
        ));
        crate::own_removals::register(&queue, cx);
        duet_widgets::compat::track_key_repeats(cx);

        // T-5.2.5: the startup interrupted-operation recovery scan
        // (FR-OPS-07), run by `StartupConfig::load` before the window
        // opened. Folded into `pending_notice` exactly the way T-4.3.7's
        // own `session.json` load failure is -- "a file that exists and
        // failed to load is a real event" applies just as much to a
        // corrupt journal as to a corrupt session file.
        if let Some(message) = recovery_scan_notice {
            pending_notice.push(PendingNotice {
                level: NoticeLevel::Error,
                message,
            });
        }

        // T-5.2.3: the live conflict dialog's own request channel --
        // `InteractiveConflictResolver::resolve` (called synchronously
        // from deep inside a `tokio::spawn`'d executor task, potentially
        // blocking) sends here; the consumer loop just below is the only
        // reader, running on GPUI's own executor via `cx.spawn` -- see
        // `crate::conflict_dialog`'s module doc comment for the full
        // bridge this implements.
        let (conflict_request_tx, mut conflict_request_rx) =
            tokio::sync::mpsc::unbounded_channel::<ConflictRequest>();
        let conflict_resolver = Arc::new(InteractiveConflictResolver::new(conflict_request_tx));

        // T-5.2.5: if the scan above found anything needing attention,
        // build the dialog right here -- a live `Window`/`Context<Self>`
        // are both already in scope (unlike `pending_notice`'s own
        // `push_notification` path, this constructs an `Entity` directly
        // rather than calling anything that needs `gpui-component`'s
        // `Root`, so there is no "no live Window yet" problem to work
        // around). `window.focused(cx)` is almost certainly `None` this
        // early in construction -- that is fine and expected, the same
        // way every other `close_*_dialog`'s `Option<FocusHandle>` already
        // tolerates a `None` previous focus.
        let recovery_dialog_previous_focus = window.focused(cx);
        let recovery_dialog = if recovery_reports.is_empty() {
            None
        } else {
            // `recovery_reports` is only ever non-empty when `state_dir`
            // resolved to `Some` -- `scan_startup_recovery_reports` only
            // ran against a real path in that case (see just above). This
            // documents an invariant, not a guess.
            let dir = state_dir
                .clone()
                .expect("a non-empty recovery scan implies state_dir resolved");
            let recovery_workspace = cx.entity().downgrade();
            let recovery_tokio_handle = tokio_handle.clone();
            let recovery_queue = queue.clone();
            let recovery_conflict_resolver = conflict_resolver.clone();
            Some(cx.new(|cx| {
                RecoveryDialogState::new(
                    recovery_reports,
                    recovery_workspace,
                    recovery_tokio_handle,
                    recovery_queue,
                    dir,
                    recovery_conflict_resolver,
                    window,
                    cx,
                )
            }))
        };

        // The conflict-request consumer loop: mirrors `queue_events_rx`'s
        // own loop below in every structural respect (a `cx.spawn` task
        // with no live `Window`, `this.update` per message, ends when
        // `Workspace` is dropped) but handles a request/response
        // exchange rather than a fire-and-forget event --
        // `Self::open_conflict_dialog_deferred` is the one place that
        // either opens the dialog immediately (setting
        // `pending_conflict_focus` for `Self::render` to drain) or, if
        // one is already open, queues this request in
        // `pending_conflict_requests` instead.
        cx.spawn(async move |this, cx| {
            while let Some(request) = conflict_request_rx.recv().await {
                let updated = this.update(cx, |this, cx| {
                    this.open_conflict_dialog_deferred(request, cx);
                });
                if updated.is_err() {
                    return;
                }
            }
        })
        .detach();

        // The queue's event-consumer loop: drains every job's `JobEvent`s
        // in one `this.update` per event (not one per handled variant --
        // see the loop body's own comment) and always ends with
        // `cx.notify()`, so the tray/manager's next render always reflects
        // whatever just happened. T-5.2.1 originally handled only
        // `Finished` here (toast + `pending_panel_refresh`, see that
        // field's own doc comment for why *every* `Finished`, not just a
        // successful one, triggers a refresh); T-5.2.2 broadens it to also
        // cache `Progress` samples (`job_progress`) for the tray/manager's
        // live byte-level numbers. Every other variant (`Queued`,
        // `Started`, `Paused`, `StepStarted`, `ConflictDetected`, ...)
        // still needs no *state* update of its own -- `self.queue.
        // snapshot()` already reflects a job's current `JobState` the
        // moment the event that caused it was sent (the executor updates
        // `Job::state` before emitting the corresponding event) -- but
        // still triggers the unconditional `cx.notify()` below, since
        // that's what actually wakes a redraw to pick the new snapshot up.
        // Runs for the app's whole lifetime, same "stops polling once
        // `Workspace` is dropped" shape as the periodic session-save loop
        // just above.
        cx.spawn(async move |this, cx| {
            while let Some(event) = queue_events_rx.recv().await {
                let updated = this.update(cx, |this, cx| {
                    match event {
                        JobEvent::Progress { job_id, snapshot } => {
                            this.job_progress.insert(job_id, snapshot);
                        }
                        JobEvent::Finished {
                            job_id,
                            outcome,
                            report,
                        } => {
                            let notice = summarize_job_finished(outcome, &report);
                            if let Some((level, message)) = notice {
                                this.push_pending_notice(level, message, cx);
                            }
                            this.request_panel_refresh_after_job();
                            // A finished job stops sampling `Progress` for
                            // good -- see `job_progress`'s own doc comment
                            // for why this eviction matters (an
                            // unboundedly growing map otherwise).
                            this.job_progress.remove(&job_id);
                        }
                        JobEvent::QueuePausedForSpace {
                            path, shows_free, ..
                        } => {
                            this.on_queue_paused_for_space(path, shows_free, cx);
                        }
                        JobEvent::ConflictDetected { job_id, prompt } => {
                            // A real interactive answer is T-5.2.3's own
                            // scope, not this task's -- logged (deliberately
                            // just the step index and source path, not the
                            // full `Metadata` payload `prompt` also
                            // carries) so a conflict occurring today isn't
                            // entirely silent in the meantime.
                            tracing::debug!(
                                target: "duet_ui::workspace",
                                job_id = job_id.0,
                                step_index = prompt.step_index,
                                source = %prompt.source,
                                "conflict detected with no live prompt UI yet"
                            );
                        }
                        _ => {}
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    return;
                }
                // Hand the executor back between events. `recv().await`
                // resolves immediately while events are queued, so without
                // this the loop above runs every queued event inside a
                // single poll -- harmless in the real app (a notify is
                // cheap; the platform draws once per frame), but GPUI's
                // test-mode `flush_effects` draws the whole window on
                // every `update`, and a progress sample lands every 100ms
                // while a job runs. On a machine where a debug-build draw
                // takes longer than that, the poll never ends, the test
                // executor never returns to the test, and anything
                // waiting on the UI (a conflict answer, say) waits
                // forever: `two_concurrent_conflicts_are_both_served_not_
                // dropped` hung this way on a 4-core CI runner and on this
                // workstation pinned to 2 cores (2026-09-04, thread dump).
                yield_once().await;
            }
        })
        .detach();

        Self {
            _focus_lost: cx.on_focus_lost(window, Self::focus_lost),
            trash_mount_scan: MountScan::System,
            #[cfg(test)]
            trash_scan_gate: None,
            #[cfg(test)]
            trash_scan_answers: 0,
            path_bar: None,
            path_bar_previous_focus: None,
            orientation,
            splitter_ratio,
            resizable_state: cx.new(|_| ResizableState::default()),
            left_panel,
            right_panel,
            function_keys: function_bar::build_function_bar(),
            command_line,
            last_active_side: PanelSide::Left,
            settings_writer,
            state_writer,
            session_path,
            pending_notice,
            crumbs: Default::default(),
            pending_theme_notice: None,
            pending_focus_restore: None,
            focus_restore_waits: false,
            pending_panel_refresh: false,
            pending_refresh_keeps_selection: false,
            restore_selection_after_operation,
            palette_index,
            command_palette: None,
            palette_previous_focus: None,
            palette_target_panel: PanelSide::Left,
            hotlist_path,
            hotlist_entries,
            hotlist: None,
            hotlist_previous_focus: None,
            hotlist_target_panel: PanelSide::Left,
            drive_backend: None,
            drive_menu: None,
            drive_menu_previous_focus: None,
            drive_menu_events: None,
            drive_menu_serial: 0,
            drive_pending: HashMap::new(),
            #[cfg(test)]
            drive_notices: Vec::new(),
            open_with: None,
            open_with_previous_focus: None,
            copy_move_dialog: None,
            copy_move_dialog_previous_focus: None,
            delete_dialog: None,
            #[cfg(test)]
            told: Vec::new(),
            preparing_dialog: None,
            starting_deletes: Vec::new(),
            starting_pastes: Vec::new(),
            layer_focus: None,
            was_drawn: false,
            _keys_go_to_the_layer: layers::keys_go_to_the_layer(window, cx),
            paste_notice: None,
            pasted_cuts: Vec::new(),
            _activation_watch: cx
                .observe_window_activation(window, Self::take_pasted_cuts_off_the_clipboard),
            files_going: Vec::new(),
            enter_held_until: None,
            dialogs_prepared: 0,
            delete_dialog_previous_focus: None,
            mkdir_dialog: None,
            mkdir_dialog_previous_focus: None,
            mask_dialog: None,
            mask_dialog_previous_focus: None,
            mask_history,
            rename_dialog: None,
            rename_dialog_previous_focus: None,
            viewer: None,
            viewer_previous_focus: None,
            quick_view: None,
            link_dialog: None,
            link_dialog_previous_focus: None,
            attributes_dialog: None,
            attributes_dialog_previous_focus: None,
            recovery_dialog,
            recovery_dialog_previous_focus,
            trash_dialog: None,
            trash_dialog_previous_focus: None,
            search_dialog: None,
            search_dialog_previous_focus: None,
            search_target_side: PanelSide::Left,
            search_memory: SearchMemory::default(),
            confirm_delete,
            delete_default_permanent,
            reduce_motion,
            default_conflict_choice,
            tokio_handle: tokio_handle.clone(),
            queue,
            state_dir,
            job_progress: HashMap::new(),
            space_pause: Default::default(),
            operation_manager: None,
            operation_manager_previous_focus: None,
            job_report_dialog: None,
            job_report_dialog_previous_focus: None,
            conflict_dialog: None,
            conflict_dialog_previous_focus: None,
            pending_conflict_focus: None,
            pending_conflict_requests: std::collections::VecDeque::new(),
            conflict_resolver,
            theme: None,
            _decorations_watch: cx.observe_window_appearance(window, |_, _, cx| cx.notify()),
            window_title_dir: None,
            window_title_virtual: None,
            window_title_text: SharedString::from("Duet"),
            #[cfg(test)]
            force_client_decorations: None,
        }
    }

    /// Keeps the window title at "Duet — <active panel's folder>", as TC
    /// names its window after the source path; what the compositor's
    /// title bar and the task switcher show. Compares one path per frame
    /// and formats only when it changed.
    fn sync_window_title(&mut self, window: &mut Window, cx: &App) {
        let panel = match self.active_side(cx) {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let table = panel.read(cx).active_table().read(cx);
        let title = match table.location() {
            PanelLocation::Local(dir) => {
                if self.window_title_dir.as_ref() == Some(dir) {
                    return;
                }
                self.window_title_dir = Some(dir.clone());
                self.window_title_virtual = None;
                window_title(dir)
            }
            location @ PanelLocation::Virtual(at) => {
                if self.window_title_virtual.as_ref() == Some(at) {
                    return;
                }
                self.window_title_dir = None;
                self.window_title_virtual = Some(at.clone());
                window_title_for(&location.display_text())
            }
        };
        window.set_window_title(&title);
        self.window_title_text = SharedString::from(title);
    }

    /// Whether this window draws Duet's own title bar: only when the
    /// compositor left the decorations to the client. GPUI asks for
    /// server-side decorations by default (xdg-decoration on Wayland,
    /// `_MOTIF_WM_HINTS` on X11); COSMIC, KDE and most X11 window managers
    /// grant them and draw their own title bar, so a second one inside
    /// the window was redundant (G3 UAT round 2). GNOME's Mutter offers no
    /// xdg-decoration, so the window stays client-decorated there and the
    /// bar below provides move, maximise and the window buttons.
    fn draws_own_title_bar(&self, window: &Window) -> bool {
        #[cfg(test)]
        if let Some(client) = self.force_client_decorations {
            return client;
        }
        duet_widgets::compat::is_client_decorated(window)
    }

    /// `ws.theme_mut()` is used only by [`crate::theme_controller`]'s live
    /// callbacks; panics before the first render completes theme
    /// installation (see the `theme` field's doc comment).
    pub(crate) fn theme_mut(&mut self) -> &mut ThemeController {
        self.theme
            .as_mut()
            .expect("ThemeController::install must run before any live theme callback fires")
    }

    /// `mode`'s theme file as last read, for the theme controller's
    /// light/dark switch.
    pub(crate) fn theme_files(
        &self,
        mode: duet_widgets::theme::ThemeMode,
    ) -> Option<&crate::theme_controller::ThemeFile> {
        self.theme
            .as_ref()
            .and_then(|theme| theme.files().get(mode))
    }

    /// `Ctrl+Shift+Left`/`Ctrl+Shift+Right` (and `Up`/`Down`): nudges
    /// `splitter_ratio` by `SPLITTER_KEYBOARD_STEP` and forces a fresh
    /// `resizable_state` (see that field's doc comment for why a fresh
    /// entity is required).
    /// Starts from the ratio as drawn ([`Self::effective_ratio`]), so a
    /// stacked panel moves on the first press even when the stored
    /// side-by-side ratio is outside the stacked range.
    fn resize_splitter_by(&mut self, delta: f32, cx: &mut Context<Self>) {
        let new_ratio = self.orientation.clamp_ratio(self.effective_ratio() + delta);
        if (new_ratio - self.splitter_ratio).abs() < f32::EPSILON {
            return;
        }
        self.splitter_ratio = new_ratio;
        self.resizable_state = cx.new(|_| ResizableState::default());
        self.persist_splitter_ratio();
        cx.notify();
    }

    /// `panel.toggle_horizontal_split` (FR-NAV-01): switches between
    /// side-by-side and stacked panels. The stored ratio is kept as it
    /// is (stacked panels draw it narrowed to their range, see
    /// [`Self::effective_ratio`]), so toggling back restores the
    /// side-by-side split. The widget's stored pixel sizes belong to the
    /// old axis, so `resizable_state` is replaced the same way a keyboard
    /// resize replaces it. Saved through the settings writer.
    fn toggle_panel_orientation(&mut self, cx: &mut Context<Self>) {
        self.orientation = self.orientation.toggled();
        self.resizable_state = cx.new(|_| ResizableState::default());
        self.save_setting(orientation_patch(self.orientation));
        cx.notify();
    }

    /// The first panel's share as drawn: the stored ratio, narrowed to
    /// the current arrangement's range.
    fn effective_ratio(&self) -> f32 {
        self.orientation.clamp_ratio(self.splitter_ratio)
    }

    /// After a mouse drag completes, reconcile `splitter_ratio` from the
    /// widget's own post-drag pixel sizes (no entity swap needed here --
    /// the drag already mutated `resizable_state` correctly; this just
    /// updates our own authoritative ratio to match, and persists it).
    fn sync_ratio_from_drag(&mut self, state: &Entity<ResizableState>, cx: &mut Context<Self>) {
        let sizes = state.read(cx).sizes().clone();
        if let [left, right] = sizes[..] {
            let total = left + right;
            if f32::from(total) > 0.0 {
                self.splitter_ratio = self.orientation.clamp_ratio(left / total);
                self.persist_splitter_ratio();
            }
        }
    }

    /// Queues `patch` on the settings writer (`duet_config::writer`):
    /// no I/O here (design.md §8.2, "main thread does no I/O, ever"). A
    /// failed save is reported once as a notice and retried with the
    /// next change; without a resolvable `settings.toml` path nothing is
    /// saved.
    fn save_setting(&self, patch: duet_config::SettingsPatch) {
        if let Some(writer) = &self.settings_writer {
            writer.send(patch);
        }
    }

    /// Saves `splitter_ratio` -- see [`Self::save_setting`].
    fn persist_splitter_ratio(&self) {
        self.save_setting(splitter_ratio_patch(self.splitter_ratio));
    }

    /// Saves the Full-view column layout -- see [`Self::save_setting`].
    fn persist_column_layout(&self, layout: duet_config::ColumnLayout) {
        self.save_setting(column_layout_patch(crate::columns::FULL_VIEW, &layout));
    }

    /// `Tab` (`focus.other_panel`): moves keyboard focus to whichever
    /// panel doesn't currently have it. "Doesn't currently have it" is
    /// derived from real focus state (`left_panel`'s active tab's
    /// `FocusHandle`), not a separately tracked "which side is active"
    /// field -- same reasoning as [`Self::dual_pane`]'s `left_active`/
    /// `right_active`, and for the same reason: one source of truth,
    /// nothing to drift out of sync. Defaults to focusing the left panel
    /// if, somehow, neither currently holds focus (e.g. the command line
    /// does) -- an arbitrary but reasonable landing spot, not a state that
    /// should be reachable in practice since nothing else binds `Tab`.
    fn focus_other_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let left_focused = self
            .left_panel
            .read(cx)
            .active_focus_handle(cx)
            .is_focused(window);
        let quick_view_focused = self
            .quick_view
            .as_ref()
            .is_some_and(|qv| qv.viewer.read(cx).focus_handle(cx).is_focused(window));
        let target_side = if quick_view_focused {
            // Back to the file panel the preview follows.
            self.quick_view
                .as_ref()
                .map(|qv| qv.side.other())
                .unwrap_or(self.last_active_side)
        } else if left_focused {
            PanelSide::Right
        } else {
            PanelSide::Left
        };
        // T-5.3.8: if the other side is the quick view, Tab lands there so
        // its keys (scroll, hex, wrap) work.
        self.focus_side(target_side, window, cx);
    }

    /// `Ctrl+Shift+P` (`OpenCommandPalette`, T-4.3.6): opens the command
    /// palette overlay. A no-op if it's already open (`Ctrl+Shift+P`
    /// twice shouldn't stack a second one, or discard whatever query the
    /// user already typed by rebuilding from scratch). Captures which
    /// panel currently has focus (before this moves focus onto the
    /// palette's own query input, at which point neither panel would read
    /// as focused any more -- see `palette_target_panel`'s doc comment)
    /// and the focus to restore on close.
    ///
    /// Nor while a dialog is open: its commands are for the panels, where
    /// nothing changes behind a dialog, and it would lie under it. The same
    /// goes for the hotlist and the drive menu.
    fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The viewer has commands of its own there.
        if self.a_dialog_is_open() || self.a_list_is_open() {
            return;
        }

        // The palette is not open yet, so this is the focused panel, or
        // the active one when the focus is elsewhere (the command line).
        self.palette_target_panel = self.focused_panel_side(window, cx);
        self.palette_previous_focus = window.focused(cx);

        let index = self.palette_index.clone();
        let weak_workspace = cx.entity().downgrade();
        let state = cx.new(|cx| {
            ListState::new(
                CommandPaletteDelegate::new(index, weak_workspace),
                window,
                cx,
            )
            .searchable(true)
        });
        state.update(cx, |state, cx| state.focus(window, cx));
        self.command_palette = Some(state);
        cx.notify();
    }

    /// Closes the command palette overlay (Escape, a click outside it, or
    /// right after a command is dispatched) and restores keyboard focus
    /// to whatever had it before the palette opened.
    pub(crate) fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.command_palette = None;
        if let Some(handle) = self.palette_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// Runs the confirmed palette entry, then closes the palette -- see
    /// `command_palette.rs`'s module doc comment for why this is a small,
    /// explicit `match` rather than going through `Command::handler`
    /// (every built-in handler is an intentional stub). Anything not
    /// covered here is a real registered command with no implementation
    /// yet, reported via a toast rather than silently doing nothing.
    ///
    /// The workspace is being updated while this runs, so a view that may
    /// update or read the workspace back (the command line, the viewer)
    /// is reached through [`update_after`], never `Entity::update`: GPUI
    /// panics on the second borrow.
    pub(crate) fn dispatch_palette_command(
        &mut self,
        id: &CommandId,
        title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = match self.palette_target_panel {
            PanelSide::Left => self.left_panel.clone(),
            PanelSide::Right => self.right_panel.clone(),
        };
        let handled = match id.as_str() {
            // This one, `hotlist.open`, `tool.search` and `view.open` open
            // something that takes the keyboard. The palette closes, giving
            // the focus back, after this returns; they start after that, so
            // they keep it and return it to the panel.
            "cmdline.focus" => {
                cx.defer_in(window, |this, window, cx| {
                    this.focus_command_line(false, window, cx);
                });
                true
            }
            "cmdline.execute" => {
                update_after(&self.command_line, window, cx, |cl, window, cx| {
                    cl.execute(false, window, cx);
                });
                true
            }
            "cmdline.insert_name" => {
                self.insert_cursor_name_into_command_line(false, window, cx);
                true
            }
            "cmdline.insert_path" => {
                self.insert_cursor_name_into_command_line(true, window, cx);
                true
            }
            "cmdline.insert_current_path" => {
                let (side, _, _) = self.command_line_context(cx);
                if let Some(dir) = self.require_local(side, LocalAction::InsertName, window, cx) {
                    let Some(dir) = dir.to_str() else {
                        window.push_notification(toast::warning(NOT_UTF8), cx);
                        return;
                    };
                    let quoted = crate::command_line::shell_quote(dir);
                    self.command_line
                        .update(cx, |cl, cx| cl.append_token(&quoted, window, cx));
                }
                true
            }
            "cmdline.history_prev" => {
                self.command_line
                    .update(cx, |cl, cx| cl.history_prev(window, cx));
                true
            }
            "cmdline.history_next" => {
                self.command_line
                    .update(cx, |cl, cx| cl.history_next(window, cx));
                true
            }
            "cmdline.complete" => {
                update_after(&self.command_line, window, cx, |cl, window, cx| {
                    cl.complete(false, window, cx);
                });
                true
            }
            "cmdline.clear" => {
                update_after(&self.command_line, window, cx, |cl, window, cx| {
                    cl.replace_text(String::new(), window, cx);
                });
                true
            }
            "cmdline.interrupt" => {
                update_after(&self.command_line, window, cx, |cl, window, cx| {
                    let _ = cl.interrupt(cx) || cl.interrupt_waiting(window, cx);
                });
                true
            }
            "cmdline.end_input" => {
                update_after(&self.command_line, window, cx, |cl, _, cx| {
                    cl.end_input(cx);
                });
                true
            }
            "clipboard.copy" => {
                self.copy_files_to_clipboard(self.palette_target_panel, false, window, cx);
                true
            }
            "clipboard.cut" => {
                self.copy_files_to_clipboard(self.palette_target_panel, true, window, cx);
                true
            }
            "clipboard.paste" => {
                // Not behind the open palette.
                let side = self.palette_target_panel;
                cx.defer_in(window, move |this, window, cx| {
                    this.paste_files_from_clipboard(side, window, cx);
                });
                true
            }
            "clipboard.copy_path" => {
                self.copy_text_to_clipboard(self.palette_target_panel, false, window, cx);
                true
            }
            "clipboard.copy_name" => {
                self.copy_text_to_clipboard(self.palette_target_panel, true, window, cx);
                true
            }
            "file.open_default" => {
                self.open_cursor_default(window, cx);
                true
            }
            "view.open" => {
                cx.defer_in(window, Self::open_viewer);
                true
            }
            "panel.quick_view" => {
                // Once the palette is closed.
                cx.defer_in(window, Self::quick_view_key);
                true
            }
            "panel.toggle_horizontal_split" => {
                self.toggle_panel_orientation(cx);
                true
            }
            "panel.resize_splitter_left" => {
                self.resize_splitter_by(-SPLITTER_KEYBOARD_STEP, cx);
                true
            }
            "panel.resize_splitter_right" => {
                self.resize_splitter_by(SPLITTER_KEYBOARD_STEP, cx);
                true
            }
            "panel.transfer_left" => {
                self.transfer_from(self.palette_target_panel, PanelSide::Left, window, cx);
                true
            }
            "panel.transfer_right" => {
                self.transfer_from(self.palette_target_panel, PanelSide::Right, window, cx);
                true
            }
            "trash.open_browser" => {
                cx.defer_in(window, Self::open_trash_dialog);
                true
            }
            "tool.search" => {
                cx.defer_in(window, Self::open_search_dialog);
                true
            }
            other if other.starts_with("view.") => match self.viewer.clone() {
                // `view.close` and `view.next_file`/`prev_file` update the
                // workspace, and `view.search` keeps the focus it takes.
                Some(viewer) => {
                    let (id, title) = (other.to_string(), title.to_string());
                    update_after(&viewer, window, cx, move |viewer, window, cx| {
                        if !viewer.run_command(&id, window, cx) {
                            notify_unwired(&title, window, cx);
                        }
                    });
                    true
                }
                None => {
                    window.push_notification(
                        toast::info("Open a file in the viewer (F3) first."),
                        cx,
                    );
                    true
                }
            },
            "archive.enter" => {
                let panel = match self.palette_target_panel {
                    PanelSide::Left => &self.left_panel,
                    PanelSide::Right => &self.right_panel,
                };
                let table = panel.read(cx).active_table().clone();
                table.update(cx, |table, cx| table.enter_archive(window, cx));
                true
            }
            "file.open_with" => {
                self.open_open_with(window, cx);
                true
            }
            "tab.new" => {
                panel.update(cx, |panel, cx| panel.new_tab(window, cx));
                true
            }
            "ops.queue.resume_all" => {
                self.resume_queue_after_space(cx);
                true
            }
            "ops.queue.reorder_up" | "ops.queue.reorder_down" => {
                // Acts on the operation manager's cursor row, so it needs
                // the manager open (the palette can be opened over it).
                let direction = if id.as_str() == "ops.queue.reorder_up" {
                    duet_ops::QueueMove::Earlier
                } else {
                    duet_ops::QueueMove::Later
                };
                match self.operation_manager.clone() {
                    Some(manager) => {
                        manager.update(cx, |manager, cx| manager.move_selected(direction, cx));
                    }
                    None => self.push_pending_notice(
                        NoticeLevel::Warning,
                        "Open the operation manager (Ctrl+O) and put the cursor on a waiting \
                         job to move it.",
                        cx,
                    ),
                }
                true
            }
            "tab.close" => {
                panel.update(cx, |panel, cx| panel.close_active(window, cx));
                true
            }
            "tab.next" => {
                panel.update(cx, |panel, cx| panel.next_tab(window, cx));
                true
            }
            "tab.prev" => {
                panel.update(cx, |panel, cx| panel.prev_tab(window, cx));
                true
            }
            "tab.duplicate" => {
                panel.update(cx, |panel, cx| panel.duplicate_active(window, cx));
                true
            }
            "tab.close_others" => {
                panel.update(cx, |panel, cx| panel.close_others(window, cx));
                true
            }
            "tab.reopen_closed" => {
                panel.update(cx, |panel, cx| panel.reopen_closed(window, cx));
                true
            }
            "tab.lock" => {
                panel.update(cx, |panel, cx| panel.toggle_lock(cx));
                true
            }
            "tab.lock_dir_change" => {
                panel.update(cx, |panel, cx| panel.toggle_lock_dir_change(cx));
                true
            }
            "tab.goto_locked_dir" => {
                panel.update(cx, |panel, cx| panel.go_to_locked_dir(window, cx));
                true
            }
            "tab.move_left" => {
                panel.update(cx, |panel, cx| panel.move_active_left(cx));
                true
            }
            "tab.move_right" => {
                panel.update(cx, |panel, cx| panel.move_active_right(cx));
                true
            }
            "focus.other_panel" => {
                self.focus_other_panel(window, cx);
                true
            }
            "hotlist.open" => {
                let side = self.palette_target_panel;
                cx.defer_in(window, move |this, window, cx| {
                    this.open_hotlist_for_panel(side, window, cx);
                });
                true
            }
            "hotlist.add" => {
                self.add_dir_to_hotlist_for_panel(self.palette_target_panel, window, cx);
                true
            }
            // The palette closes (restoring its focus) after this returns,
            // so the menu opens after that, keeping its own focus.
            "drive.change_left" | "drive.change_right" | "drive.open_bar" | "drive.mount"
            | "panel.change_drive" => {
                let side = match id.as_str() {
                    "drive.change_left" => PanelSide::Left,
                    "drive.change_right" => PanelSide::Right,
                    _ => self.palette_target_panel,
                };
                cx.defer_in(window, move |this, window, cx| {
                    this.open_drive_menu(side, window, cx);
                });
                true
            }
            "drive.unmount" | "drive.eject" => {
                let action = if id.as_str() == "drive.unmount" {
                    DriveAction::Unmount
                } else {
                    DriveAction::Eject
                };
                self.drive_action_on_panel_volume(self.palette_target_panel, action, window, cx);
                true
            }
            "panel.reread" => {
                let table = panel.read(cx).active_table().clone();
                table.update(cx, |table, cx| table.reread_current_dir(true, cx));
                true
            }
            "panel.branch_view" => {
                let table = panel.read(cx).active_table().clone();
                table.update(cx, |table, cx| table.toggle_branch_view(cx));
                true
            }
            "sel.same_name" | "sel.same_extension" => {
                let f = if id.as_str() == "sel.same_name" {
                    file_table::FileTableDelegate::select_same_name
                } else {
                    file_table::FileTableDelegate::select_same_extension
                };
                let table = panel.read(cx).active_table().clone();
                table.update(cx, |table, cx| table.with_selection(cx, f));
                true
            }
            "sort.by_name" | "sort.by_extension" | "sort.by_date" | "sort.by_size"
            | "sort.by_attributes" | "sort.unsorted" => {
                let column = match id.as_str() {
                    "sort.by_name" => duet_index::SortColumn::Name,
                    "sort.by_extension" => duet_index::SortColumn::Extension,
                    "sort.by_date" => duet_index::SortColumn::Modified,
                    "sort.by_size" => duet_index::SortColumn::Size,
                    "sort.by_attributes" => duet_index::SortColumn::Attributes,
                    _ => duet_index::SortColumn::Unsorted,
                };
                let table = panel.read(cx).active_table().clone();
                table.update(cx, |table, cx| table.sort_by_key(column, cx));
                true
            }
            _ => false,
        };
        if !handled {
            notify_unwired(title, window, cx);
        }
        self.close_command_palette(window, cx);
    }

    /// The panel a panel-targeted command acts on: the panel whose table
    /// has the focus; from inside the quick view, the panel it follows.
    /// When neither holds the focus (the palette, the command line, a
    /// dialog, a context menu, nothing at all), the panel the user is
    /// working in: `palette_target_panel` while the palette is open,
    /// else [`Self::active_side`] -- the panel whose header shows as
    /// active. It never falls back to a fixed side: a fixed left
    /// fallback sent the right panel's "Open With…", copy names/paths and
    /// clipboard commands to the left panel (G3 UAT).
    fn focused_panel_side(&self, window: &Window, cx: &App) -> PanelSide {
        if self
            .right_panel
            .read(cx)
            .active_focus_handle(cx)
            .is_focused(window)
        {
            PanelSide::Right
        } else if self
            .left_panel
            .read(cx)
            .active_focus_handle(cx)
            .is_focused(window)
        {
            PanelSide::Left
        } else if let Some(qv) = &self.quick_view
            && qv.viewer.read(cx).focus_handle(cx).is_focused(window)
        {
            // T-5.3.8: commands from inside the preview act on the panel
            // whose cursor it follows.
            qv.side.other()
        } else if self.command_palette.is_some() {
            self.palette_target_panel
        } else {
            self.active_side(cx)
        }
    }

    /// `Ctrl+D` (`OpenHotlist`, T-4.3.5, FR-NAV-08): opens the directory
    /// hotlist overlay, targeting whichever panel currently has focus.
    fn open_hotlist(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.focused_panel_side(window, cx);
        self.open_hotlist_for_panel(target, window, cx);
    }

    /// The `hotlist.open` half of [`Self::dispatch_palette_command`] and
    /// [`Self::open_hotlist`]'s shared implementation, taking `target`
    /// explicitly rather than deriving it from window focus: from the
    /// palette it is `palette_target_panel`, captured when the palette
    /// opened, and this runs once the palette has closed.
    ///
    /// A no-op if the overlay is already open (same reasoning as
    /// `open_command_palette`: reopening shouldn't stack a second one).
    fn open_hotlist_for_panel(
        &mut self,
        target: PanelSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.a_dialog_is_open() || self.a_list_is_open() {
            return;
        }

        self.hotlist_target_panel = target;
        self.hotlist_previous_focus = window.focused(cx);

        let entries = self.hotlist_entries.clone();
        let weak_workspace = cx.entity().downgrade();
        let state =
            cx.new(|cx| ListState::new(HotlistDelegate::new(entries, weak_workspace), window, cx));
        state.update(cx, |state, cx| state.focus(window, cx));
        self.hotlist = Some(state);
        cx.notify();
    }

    /// Closes the hotlist overlay (Escape, a click outside it, or right
    /// after Enter navigates) and restores keyboard focus to whatever had
    /// it before it opened. Mirrors `close_command_palette` exactly.
    pub(crate) fn close_hotlist(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hotlist = None;
        if let Some(handle) = self.hotlist_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// `hotlist.navigate` (Enter, inside the overlay, via
    /// `HotlistDelegate::confirm`): navigates the captured target panel's
    /// active tab to `dir`, then closes the overlay. Goes through
    /// `FileTable::navigate_to_path` (T-4.3.5's own new entry point --
    /// `navigate_to` itself is private to `file_table`'s module).
    /// T-5.3.3 `Ctrl+C` / `Ctrl+X`: `side`'s selection (or cursor entry)
    /// goes on the system clipboard as files; a cut marks them dimmed
    /// until pasted. `side` is the focused panel for a key, the panel
    /// captured when the palette opened for a palette entry (the palette
    /// holds focus while it runs one, so `focused_panel_side` would
    /// answer the left panel whatever the user was in).
    fn copy_files_to_clipboard(
        &mut self,
        side: PanelSide,
        cut: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // An entry of an archive is no file a `file://` URI could name.
        let action = if cut {
            LocalAction::CutFilesToClipboard
        } else {
            LocalAction::CopyFilesToClipboard
        };
        if self.require_local(side, action, window, cx).is_none() {
            return;
        }
        let panel = match side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let table = panel.read(cx).active_table().clone();
        if table.update(cx, |table, cx| table.tell_still_reading(window, cx)) {
            return;
        }
        if table.update(cx, |t, cx| t.tell_lossy_names(false, window, cx)) {
            return;
        }
        let paths = table.read(cx).clipboard_targets(cx);
        if paths.is_empty() {
            Self::notice_nothing_to_act_on(&table, "Nothing to copy.", window, cx);
            return;
        }
        let count = paths.len();
        let chosen = table.read(cx).file_targets(cx);
        clipboard::write_files(cx, paths, cut);
        self.pasted_cuts.clear();
        if cut && let Some(dir) = table.read(cx).local_dir().map(Path::to_path_buf) {
            CutMarks::set_listed(cx, crate::as_shown::listed(&chosen.files, &dir));
        }
        let what = if count == 1 {
            "1 item".to_string()
        } else {
            format!("{count} items")
        };
        let verb = if cut { "Cut" } else { "Copied" };
        let done = format!("{verb} {what} to the clipboard.");
        let why = chosen.why();
        if cut && !why.is_empty() {
            let message = format!("{done} {}", why.join(" "));
            #[cfg(test)]
            self.told.push(message.clone());
            window.push_notification(toast::warning(message), cx);
        } else {
            window.push_notification(toast::info(done), cx);
        }
        cx.notify();
    }

    /// A command found no file to act on in `table`: says so with
    /// `otherwise` -- or, when that is because the folder is still being
    /// read, with that. The key is not remembered for later.
    fn notice_nothing_to_act_on(
        table: &Entity<FileTable>,
        otherwise: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if table.update(cx, |table, cx| table.tell_still_reading(window, cx)) {
            return;
        }
        window.push_notification(toast::info(otherwise).id::<NothingToActOnNotice>(), cx);
    }

    /// `clipboard.copy_path` / `clipboard.copy_name`: `side`'s selection
    /// (or cursor entry) as text, one per line with no trailing newline
    /// (so a paste into a shell prompt does not run it). `side` as for
    /// `copy_files_to_clipboard`.
    fn copy_text_to_clipboard(
        &mut self,
        side: PanelSide,
        names_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = match side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let table = panel.read(cx).active_table().clone();
        if table.update(cx, |table, cx| table.tell_still_reading(window, cx)) {
            return;
        }
        // Its name is only text; its path would lead to nothing.
        if !names_only && table.update(cx, |t, cx| t.tell_lossy_names(false, window, cx)) {
            return;
        }
        let paths = table.read(cx).clipboard_locations(cx);
        if !names_only && paths.iter().any(PanelLocation::is_lossy) {
            window.push_notification(toast::warning(NOT_UTF8), cx);
            return;
        }
        if paths.is_empty() {
            Self::notice_nothing_to_act_on(&table, "Nothing to copy.", window, cx);
            return;
        }
        let mut text = String::new();
        for path in &paths {
            let line = if names_only {
                path.file_name().map(Cow::into_owned).unwrap_or_default()
            } else {
                path.path_text()
            };
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&line);
        }
        clipboard::write_text(cx, text);
        window.push_notification(toast::info(copied_text_notice(paths.len(), names_only)), cx);
        cx.notify();
    }

    /// T-5.3.3 `Ctrl+V`: the files on the system clipboard are copied
    /// (or moved, after a cut) into `side`'s directory through
    /// the same planner and queue the F5/F6 dialog uses, conflicts going
    /// to the interactive resolver. A cut is cleared once its move is
    /// queued, as Nautilus does.
    fn paste_files_from_clipboard(
        &mut self,
        side: PanelSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.file_key_refused(window, cx) {
            return;
        }
        let Some(dest_dir) = self.require_local(side, LocalAction::Paste, window, cx) else {
            return;
        };
        let Some(files) = clipboard::read_files(cx) else {
            window.push_notification(toast::info("The clipboard holds no files."), cx);
            return;
        };
        if self.pasted_cuts.contains(&files) {
            let message = "These files were cut and pasted already; nothing more was done.";
            #[cfg(test)]
            self.told.push(message.to_string());
            window.push_notification(toast::info(message), cx);
            return;
        }
        let Ok(dest) = crate::file_table::local_vpath(&dest_dir) else {
            window.push_notification(
                toast::warning("Files can\u{2019}t be pasted here: the folder\u{2019}s path isn\u{2019}t valid UTF-8. Rename the folder first."),
                cx,
            );
            return;
        };
        let sources: Vec<VPath> = files
            .paths
            .iter()
            .filter(|p| p.parent() != Some(dest_dir.as_path()) || !files.cut)
            .filter_map(|p| crate::file_table::local_vpath(p).ok())
            .collect();
        if sources.is_empty() {
            window.push_notification(toast::info("Those files are already here."), cx);
            return;
        }
        let kind = if files.cut {
            JobKind::Move
        } else {
            JobKind::Copy
        };
        let dest = (dest, self.shown_folder(side, &dest_dir, cx));
        self.start_paste(kind, files, sources, dest, window, cx);
    }

    /// Which folder `side` shows as `dir`, by its listing.
    pub(crate) fn shown_folder(
        &self,
        side: PanelSide,
        dir: &Path,
        cx: &App,
    ) -> Option<ShownFolder> {
        self.table_on(side, cx).read(cx).shown_folder(dir)
    }

    /// T-5.3.4: the files "Open"/"Open With" act on in the focused
    /// panel -- the selection when there is one, else the cursor
    /// file (see `FileTable::open_targets`).
    fn focused_open_targets(&self, window: &Window, cx: &App) -> Vec<PathBuf> {
        let panel = match self.focused_panel_side(window, cx) {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        panel
            .read(cx)
            .active_table()
            .read(cx)
            .open_targets(cx)
            .into_iter()
            .map(|t| t.path)
            .collect()
    }

    /// `OpenDefault` (`file.open_default`): the selection or the cursor
    /// file, each with its default application.
    fn open_cursor_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = match self.focused_panel_side(window, cx) {
            PanelSide::Left => self.left_panel.clone(),
            PanelSide::Right => self.right_panel.clone(),
        };
        let table = panel.read(cx).active_table().clone();
        table.update(cx, |table, cx| table.open_selection_or_cursor(window, cx));
    }

    /// `OpenWith` (`file.open_with`): lists the applications that can
    /// open every targeted file (looked up on the Tokio runtime) in the
    /// chooser overlay; Enter there launches, Esc closes.
    fn open_open_with(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_with.is_some() {
            return;
        }
        let side = self.focused_panel_side(window, cx);
        if self
            .require_local(side, LocalAction::Open, window, cx)
            .is_none()
        {
            return;
        }
        let table = self.table_on(side, cx);
        if table.update(cx, |table, cx| table.tell_still_reading(window, cx)) {
            return;
        }
        if table.update(cx, |t, cx| t.tell_lossy_names(false, window, cx)) {
            return;
        }
        let paths = self.focused_open_targets(window, cx);
        if paths.is_empty() {
            return;
        }
        let (tx, rx) = tokio::sync::oneshot::channel::<(Vec<String>, Vec<launcher::AppChoice>)>();
        let lookup_paths = paths.clone();
        let source = launcher::TablesSource::current(cx);
        self.tokio_handle.spawn(async move {
            let tables = source.resolve();
            let _ = tx.send(launcher::choices_for_many(&tables, &lookup_paths));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok((mimes, choices)) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if choices.is_empty() {
                    this.pending_notice.push(PendingNotice {
                        level: NoticeLevel::Warning,
                        message: if mimes.len() > 1 {
                            format!(
                                "No installed application handles all of: {}",
                                mimes.join(", ")
                            )
                        } else {
                            format!(
                                "No installed application is associated with {}",
                                mimes.join(", ")
                            )
                        },
                    });
                    cx.notify();
                    return;
                }
                // Not over a dialog that came up in the meantime.
                if !this.is_covered() {
                    this.show_open_with(paths, choices, window, cx);
                }
            });
        })
        .detach();
    }

    fn show_open_with(
        &mut self,
        paths: Vec<PathBuf>,
        choices: Vec<launcher::AppChoice>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_previous_focus = window.focused(cx);
        let weak_workspace = cx.entity().downgrade();
        let state = cx.new(|cx| {
            ListState::new(
                OpenWithDelegate::new(paths, choices, weak_workspace),
                window,
                cx,
            )
        });
        state.update(cx, |state, cx| {
            // The list's own index, not just the delegate's:
            // `ListState` only confirms on Enter with one set, so
            // without this Enter did nothing until an arrow key.
            state.set_selected_index(Some(IndexPath::new(0)), window, cx);
            state.focus(window, cx);
        });
        self.open_with = Some(state);
        cx.notify();
    }

    pub(crate) fn close_open_with(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_with = None;
        if let Some(handle) = self.open_with_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// The chooser's Enter: launch `paths` with the entry `id` (one
    /// instance, or one per file, per its `Exec`), off the UI thread,
    /// and report a failure as a toast.
    pub(crate) fn launch_open_with_choice(
        &mut self,
        id: String,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_open_with(window, cx);
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        let source = launcher::TablesSource::current(cx);
        self.tokio_handle.spawn(async move {
            let tables = source.resolve();
            let result = launcher::plans_for_choice_many(&tables, &id, &paths)
                .and_then(|plans| launcher::launch_all(&plans));
            let _ = tx.send(result);
        });
        cx.spawn(async move |this, cx| {
            let result = rx
                .await
                .unwrap_or_else(|_| Err(launcher::NOT_STARTED.to_string()));
            if let Err(message) = result {
                let _ = this.update(cx, |this, cx| {
                    this.pending_notice.push(PendingNotice {
                        level: NoticeLevel::Error,
                        message,
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn navigate_to_hotlist_entry(
        &mut self,
        dir: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let side = self.hotlist_target_panel;
        self.go_to_typed_path(side, dir.into(), |_, _, _| {}, window, cx);
        self.close_hotlist(window, cx);
    }

    /// The drives service, started here if `run` did not (it does no I/O
    /// itself: everything it reads runs on the core runtime).
    fn drive_backend(&mut self) -> Arc<dyn DriveBackend> {
        let tokio = self.tokio_handle.clone();
        self.drive_backend
            .get_or_insert_with(|| {
                Arc::new(duet_platform::mounts::Drives::start(
                    &tokio,
                    duet_platform::mounts::DrivesConfig::default(),
                ))
            })
            .clone()
    }

    /// Where `side`'s panel is.
    fn panel_location<'a>(&self, side: PanelSide, cx: &'a App) -> &'a PanelLocation {
        let panel = match side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        panel.read(cx).active_table().read(cx).location()
    }

    /// The folder on disk `side`'s panel shows, for `action` to work in; or
    /// `None`, after a notice saying why not, when the panel is inside an
    /// archive. Every action on a panel's files asks here first, before it
    /// opens a dialog, touches the clipboard or starts anything.
    pub(crate) fn require_local(
        &self,
        side: PanelSide,
        action: LocalAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PathBuf> {
        let location = self.panel_location(side, cx).clone();
        crate::location::require_local(&location, action, window, cx)
    }

    /// Alt+F1 / Alt+F2 (`drive.change_left` / `drive.change_right`): opens
    /// the drive menu for `side`; pressed again for the same panel it
    /// closes, for the other panel it moves there.
    fn toggle_drive_menu(&mut self, side: PanelSide, window: &mut Window, cx: &mut Context<Self>) {
        let open_for = self.drive_menu.as_ref().map(|m| m.read(cx).target());
        match open_for {
            Some(open) if open == side => self.close_drive_menu(window, cx),
            Some(_) => {
                // Closing gives the focus back first, so the reopened menu
                // returns it to the same place.
                self.close_drive_menu(window, cx);
                self.open_drive_menu(side, window, cx);
            }
            None if self.a_dialog_is_open() || self.an_overlay_is_open() => {}
            None => self.open_drive_menu(side, window, cx),
        }
    }

    /// The actions in flight, as the menu shows them.
    fn drive_pending_map(&self) -> HashMap<VolumeId, DriveAction> {
        self.drive_pending
            .iter()
            .map(|(id, p)| (id.clone(), p.action))
            .collect()
    }

    /// Opens the drive menu over `side`'s panel (a no-op if one is open).
    pub(crate) fn open_drive_menu(
        &mut self,
        side: PanelSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drive_menu.is_some() {
            return;
        }
        let backend = self.drive_backend();
        let tokio = self.tokio_handle.clone();
        let hotlist = self.hotlist_entries.clone();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        // Inside an archive: the drive its file is on. (The empty path is
        // below no mount point.)
        let panel_dir = self
            .panel_location(side, cx)
            .folder_on_disk()
            .unwrap_or_default();
        let pending = self.drive_pending_map();
        let menu = cx
            .new(|cx| DriveMenu::new(side, backend, tokio, hotlist, home, panel_dir, pending, cx));
        self.drive_menu_events = Some(cx.subscribe_in(&menu, window, Self::on_drive_menu_event));
        self.drive_menu_previous_focus = window.focused(cx);
        self.drive_menu_serial += 1;
        let handle = menu.read(cx).focus_handle(cx);
        window.focus(&handle);
        self.drive_menu = Some(menu);
        cx.notify();
    }

    /// Closes the drive menu and gives the focus back. Actions it asked
    /// for carry on and still report; a mount that finishes later no
    /// longer moves the panel.
    pub(crate) fn close_drive_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let menu = self.drive_menu.take();
        self.drive_menu_events = None;
        let previous = self.drive_menu_previous_focus.take();
        // A click beside the menu closes it and may have put the focus
        // where it landed already: it stays there.
        if let Some(handle) = previous
            && menu.is_none_or(|menu| menu.read(cx).focus_handle(cx).is_focused(window))
        {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// Shows `side`'s panel at `path` and gives it the focus, closing the
    /// menu (TC moves to the panel whose drive was changed).
    fn open_from_drive_menu(
        &mut self,
        side: PanelSide,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drive_menu = None;
        self.drive_menu_events = None;
        self.drive_menu_previous_focus = None;
        self.navigate_panel_to_path(side, path, window, cx);
        let panel = match side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let handle = panel.read(cx).active_focus_handle(cx);
        window.focus(&handle);
        cx.notify();
    }

    fn on_drive_menu_event(
        &mut self,
        menu: &Entity<DriveMenu>,
        event: &DriveMenuEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            DriveMenuEvent::Open(path) => {
                let side = menu.read(cx).target();
                self.open_from_drive_menu(side, path.clone(), window, cx);
            }
            DriveMenuEvent::Request { action, id, label } => {
                let side = menu.read(cx).target();
                let serial = self.drive_menu_serial;
                self.start_drive_action(
                    *action,
                    id.clone(),
                    label.clone(),
                    Some((serial, side)),
                    window,
                    cx,
                );
            }
            DriveMenuEvent::Dismiss => self.close_drive_menu(window, cx),
        }
    }

    /// A drive notice: a toast, and in tests a log to assert on.
    fn drive_notice(&mut self, level: NoticeLevel, message: String, cx: &mut Context<Self>) {
        #[cfg(test)]
        self.drive_notices.push(message.clone());
        self.push_pending_notice(level, message, cx);
    }

    fn sync_drive_menu_pending(&self, cx: &mut Context<Self>) {
        if let Some(menu) = &self.drive_menu {
            let pending = self.drive_pending_map();
            menu.update(cx, |m, cx| m.set_pending(pending, cx));
        }
    }

    /// Runs `action` on volume `id`, from the menu (`from_menu`: which
    /// opening of it, and its panel) or the palette. Unmount and eject
    /// first check Duet's own queue: an unfinished job reading or writing
    /// under one of the mounts it takes away would otherwise carry on
    /// against the folder the mount covered. The outcome is a notice
    /// whether or not the menu is still open; only a mount navigates, and
    /// only while the menu that asked is still open.
    fn start_drive_action(
        &mut self,
        action: DriveAction,
        id: VolumeId,
        label: String,
        from_menu: Option<(u64, PanelSide)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drive_pending.contains_key(&id) {
            return;
        }
        let backend = self.drive_backend();
        let mounts = crate::drive_menu::affected_mount_points(&backend.snapshot(), &id, action);
        let jobs = if action == DriveAction::Mount {
            Vec::new()
        } else {
            self.queue.snapshot()
        };
        self.drive_pending
            .insert(id.clone(), DrivePending { action, from_menu });
        self.sync_drive_menu_pending(cx);
        if from_menu.is_none() {
            window.push_notification(
                toast::info(crate::drive_menu::started_notice(action, &label)),
                cx,
            );
        }
        let tokio = self.tokio_handle.clone();
        // The archives open or being opened anywhere in the window: those on
        // the drive are left before it goes.
        let archive_files = if action == DriveAction::Mount {
            Vec::new()
        } else {
            self.open_archive_files(cx)
        };
        cx.spawn_in(window, async move |this, cx| {
            let blocking = tokio.spawn_blocking(move || {
                let job = crate::drive_menu::job_on_mounts(&jobs, &mounts);
                let files = crate::drive_menu::files_on_mounts(archive_files, &mounts);
                (job, files, mounts)
            });
            // Fail closed: a check that did not finish is not "no job".
            let mut checked = blocking.await.ok();
            if let Some((None, on_drive, mounts)) = &mut checked
                && !on_drive.is_empty()
            {
                let left = this.update_in(cx, |this, window, cx| {
                    this.leave_archives_in(on_drive, window, cx)
                });
                if let Ok((leases, archives)) = left {
                    // Dropped, and waited for, off the UI thread: a viewer's
                    // thread lets go of its own a moment later.
                    let on_drive = std::mem::take(on_drive);
                    let _ = tokio
                        .spawn(async move {
                            let _ = tokio::task::spawn_blocking(move || drop(leases)).await;
                            archives.wait_closed(&on_drive, LEAVE_ARCHIVES_WITHIN).await;
                        })
                        .await;
                }
                // A job may have started in that time.
                let jobs = this.update(cx, |this, _| this.queue.snapshot());
                let mounts = std::mem::take(mounts);
                checked = match jobs {
                    Ok(jobs) => {
                        let again = move || crate::drive_menu::job_on_mounts(&jobs, &mounts);
                        let job = tokio.spawn_blocking(again).await.ok();
                        job.map(|job| (job, Vec::new(), Vec::new()))
                    }
                    Err(_) => None,
                };
            }
            let Some((in_use, ..)) = checked else {
                let _ = this.update(cx, |this, cx| {
                    this.drive_pending.remove(&id);
                    this.sync_drive_menu_pending(cx);
                    let msg = crate::drive_menu::queue_check_failed(action, &label);
                    this.drive_notice(NoticeLevel::Error, msg, cx);
                });
                return;
            };
            if let Some(job) = in_use {
                let _ = this.update(cx, |this, cx| {
                    this.drive_pending.remove(&id);
                    this.sync_drive_menu_pending(cx);
                    let msg = crate::drive_menu::job_refusal(action, &label, &job);
                    this.drive_notice(NoticeLevel::Error, msg, cx);
                });
                return;
            }
            let rx = crate::drive_menu::spawn_drive_action(&backend, &tokio, action, &id);
            let result = rx.await.unwrap_or(Err(DriveError::Cancelled));
            let _ = this.update_in(cx, |this, window, cx| {
                this.finish_drive_action(action, &id, &label, result, window, cx)
            });
        })
        .detach();
    }

    /// The tab `side` shows.
    pub(crate) fn table_on(&self, side: PanelSide, cx: &App) -> Entity<FileTable> {
        let panel = match side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        panel.read(cx).active_table().clone()
    }

    /// Every tab of both panels.
    fn all_tables(&self, cx: &App) -> Vec<Entity<FileTable>> {
        [&self.left_panel, &self.right_panel]
            .into_iter()
            .flat_map(|panel| panel.read(cx).tables().cloned().collect::<Vec<_>>())
            .collect()
    }

    /// The archive files on disk that a tab or a viewer has open.
    fn open_archive_files(&self, cx: &App) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = self
            .all_tables(cx)
            .iter()
            .flat_map(|table| table.read(cx).archive_files())
            .chain(
                self.viewers()
                    .filter_map(|viewer| viewer.read(cx).archive_file()),
            )
            .collect();
        files.sort();
        files.dedup();
        files
    }

    /// The F3 viewer and the quick view's, whichever are open.
    fn viewers(&self) -> impl Iterator<Item = &Entity<ViewerState>> {
        self.viewer
            .iter()
            .chain(self.quick_view.iter().map(|qv| &qv.viewer))
    }

    /// Moves every tab out of the archives in `files`, to the folder each
    /// is in, and closes the viewers showing something in them. Returns the
    /// tabs' leases, to be dropped off the UI thread.
    fn leave_archives_in(
        &mut self,
        files: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Vec<duet_vfs::MountLease>, Archives) {
        let in_them = |file: Option<PathBuf>| file.is_some_and(|file| files.contains(&file));
        if let Some(viewer) = &self.viewer
            && in_them(viewer.read(cx).archive_file())
        {
            self.close_viewer(window, cx);
        }
        if let Some(qv) = &mut self.quick_view
            && in_them(qv.viewer.read(cx).archive_file())
        {
            qv.shown = Some(QuickTarget::Nothing);
            qv.generation += 1;
            qv.viewer
                .update(cx, |viewer, cx| viewer.show(QuickTarget::Nothing, cx));
        }
        let mut leases = Vec::new();
        for table in self.all_tables(cx) {
            leases.extend(table.update(cx, |table, cx| table.let_go_of(files, cx)));
        }
        (leases, Archives::current(&self.tokio_handle, cx))
    }

    fn finish_drive_action(
        &mut self,
        action: DriveAction,
        id: &VolumeId,
        label: &str,
        result: Result<Option<PathBuf>, DriveError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let from_menu = self.drive_pending.remove(id).and_then(|p| p.from_menu);
        self.sync_drive_menu_pending(cx);
        match result {
            Ok(Some(path)) => {
                // Navigate only for the menu that asked, still open.
                if let Some((serial, side)) = from_menu
                    && serial == self.drive_menu_serial
                    && self.drive_menu.is_some()
                {
                    self.open_from_drive_menu(side, path, window, cx);
                }
            }
            Ok(None) => {
                if let Some(msg) = crate::drive_menu::success_notice(action, label) {
                    self.drive_notice(NoticeLevel::Success, msg, cx);
                }
            }
            Err(err) => {
                if let Some(msg) = crate::drive_menu::failure_notice(action, label, &err) {
                    self.drive_notice(NoticeLevel::Error, msg, cx);
                }
            }
        }
    }

    /// The open drive menu, positioned over `side`'s panel, below its
    /// header; drawn after (on top of) both panels. The right panel's
    /// grows leftwards so a narrow panel does not push it off the window.
    fn drive_menu_anchor(&self, side: PanelSide, cx: &App) -> Option<gpui::AnyElement> {
        let menu = self.drive_menu.as_ref()?;
        if menu.read(cx).target() != side {
            return None;
        }
        let anchor = gpui::div()
            .absolute()
            .top(px(30.))
            .max_h(gpui::relative(0.9));
        let anchor = if side == PanelSide::Right && self.orientation == PanelOrientation::SideBySide
        {
            anchor.right(px(6.))
        } else {
            anchor.left(px(6.))
        };
        Some(
            gpui::deferred(Layer::DriveMenu.mark(anchor).child(menu.clone()))
                .with_priority(1)
                .into_any_element(),
        )
    }

    /// The palette's `drive.unmount` / `drive.eject`: finds, off the UI
    /// thread, the volume the panel's folder is really on (symlinks
    /// resolved, same filesystem), then opens the drive menu on it asking
    /// for a confirmation that names it. Refuses when it cannot tell.
    fn drive_action_on_panel_volume(
        &mut self,
        side: PanelSide,
        action: DriveAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let location = self.panel_location(side, cx).clone();
        let Some(dir) = location.folder_on_disk() else {
            return;
        };
        let backend = self.drive_backend();
        let snapshot = backend.snapshot();
        let tokio = self.tokio_handle.clone();
        // Where the focus is once the palette has closed: the question is
        // only asked if it is still there when the answer comes (resolving
        // can take seconds on a hung mount), so it never lands on top of
        // a dialog or menu opened meanwhile and takes its Enter.
        let expected_focus = self
            .palette_previous_focus
            .clone()
            .or_else(|| window.focused(cx));
        cx.spawn_in(window, async move |this, cx| {
            let resolution =
                crate::drive_menu::resolve_volume_off_thread(tokio, snapshot.clone(), dir.clone())
                    .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let moved_on = *this.panel_location(side, cx) != location
                    || expected_focus
                        .as_ref()
                        .is_none_or(|handle| !handle.is_focused(window));
                if moved_on {
                    let message = "Duet stopped before asking: the folder or the window changed \
                                   while it looked for the drive. Run the command again.";
                    #[cfg(test)]
                    this.drive_notices.push(message.to_owned());
                    window.push_notification(toast::info(message), cx);
                    return;
                }
                let volume = match &resolution {
                    crate::drive_menu::Resolution::Found(id) => snapshot.volume(id),
                    _ => None,
                };
                let allowed = volume.is_some_and(|v| crate::drive_menu::palette_may_act(v, action));
                let message = match (&resolution, allowed, action) {
                    (_, true, _) => None,
                    (crate::drive_menu::Resolution::Ambiguous, _, _) => {
                        Some("Duet can\u{2019}t tell which drive this folder is on.")
                    }
                    (_, _, DriveAction::Eject) => {
                        Some("The folder shown is not on a drive Duet can eject.")
                    }
                    _ => Some("The folder shown is not on a volume Duet can unmount."),
                };
                if let Some(message) = message {
                    #[cfg(test)]
                    this.drive_notices.push(message.to_owned());
                    window.push_notification(toast::info(message), cx);
                    return;
                }
                let Some(volume) = volume else {
                    return;
                };
                let (id, label) = (volume.id.clone(), crate::drive_menu::volume_label(volume));
                if this.drive_menu.is_some() {
                    this.close_drive_menu(window, cx);
                }
                this.open_drive_menu(side, window, cx);
                if let Some(menu) = this.drive_menu.clone() {
                    menu.update(cx, |m, cx| m.ask(action, id, label, cx));
                }
            });
        })
        .detach();
    }

    /// `Ctrl+Shift+D` (`AddCurrentDirToHotlist`, `hotlist.add`):
    /// bookmarks whichever panel currently has focus's active tab's
    /// current directory.
    fn add_current_dir_to_hotlist(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.focused_panel_side(window, cx);
        self.add_dir_to_hotlist_for_panel(target, window, cx);
    }

    /// The `hotlist.add` half of [`Self::dispatch_palette_command`] and
    /// [`Self::add_current_dir_to_hotlist`]'s shared implementation -- see
    /// [`Self::open_hotlist_for_panel`]'s doc comment for why `target` is
    /// taken explicitly rather than re-derived from window focus here. A
    /// no-op (with an explanatory toast, not silence) if `target`'s
    /// directory is already bookmarked -- TC's own hotlist doesn't allow
    /// duplicate entries either.
    fn add_dir_to_hotlist_for_panel(
        &mut self,
        target: PanelSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let location = self.panel_location(target, cx).clone();
        if location.is_lossy() {
            // Its text would lead to another folder.
            window.push_notification(toast::warning(NOT_UTF8), cx);
            return;
        }
        let (dir, shown) = (location.path_text(), location.display_text());

        if self.hotlist_entries.iter().any(|e| e.path == dir) {
            window.push_notification(
                toast::info(format!("{shown} is already in the hotlist.")),
                cx,
            );
            return;
        }

        self.hotlist_entries.push(HotlistEntry {
            path: dir,
            label: None,
        });
        self.persist_hotlist(cx);
        window.push_notification(toast::success(format!("Bookmarked {shown}")), cx);
    }

    /// `Delete` (`HotlistRemoveEntry`, `hotlist.remove`, inside the
    /// overlay): removes the selected entry, moves the selection to
    /// whatever now sits at (or nearest to) the same position, and
    /// persists the change immediately. A no-op if nothing is selected
    /// (an empty hotlist).
    fn remove_selected_hotlist_entry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.hotlist.clone() else {
            return;
        };
        let entries = state.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            let Some(selected) = delegate.selected else {
                return delegate.entries.clone();
            };
            delegate.entries.remove(selected);
            let new_selected = if delegate.entries.is_empty() {
                None
            } else {
                Some(selected.min(delegate.entries.len() - 1))
            };
            let entries = delegate.entries.clone();
            // `ListState::set_selected_index` (not writing
            // `delegate.selected` by hand) is what actually moves the
            // *rendered* highlight -- `ListState` tracks the real
            // selected index itself and only notifies the delegate of
            // changes via `ListDelegate::set_selected_index`, it doesn't
            // read the delegate's own copy back.
            state.set_selected_index(new_selected.map(IndexPath::new), window, cx);
            entries
        });
        self.hotlist_entries = entries;
        self.persist_hotlist(cx);
    }

    /// `Ctrl+Up`/`Ctrl+Down` (`HotlistMoveUp`/`HotlistMoveDown`,
    /// `hotlist.reorder`, inside the overlay): swaps the selected entry
    /// with its neighbor in `direction` (`-1` = up, `1` = down), a no-op
    /// at either end of the list or if nothing is selected. Persists
    /// immediately.
    fn move_selected_hotlist_entry(
        &mut self,
        direction: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.hotlist.clone() else {
            return;
        };
        let entries = state.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            let Some(selected) = delegate.selected else {
                return delegate.entries.clone();
            };
            let target = selected as isize + direction;
            if target < 0 || target as usize >= delegate.entries.len() {
                return delegate.entries.clone();
            }
            let target = target as usize;
            delegate.entries.swap(selected, target);
            let entries = delegate.entries.clone();
            state.set_selected_index(Some(IndexPath::new(target)), window, cx);
            entries
        });
        self.hotlist_entries = entries;
        self.persist_hotlist(cx);
    }

    /// Writes `self.hotlist_entries` to `hotlist_path` through the state
    /// writer (off the UI thread; the latest list wins). Best-effort: a
    /// failure is logged, never a crash. Called after every
    /// add/remove/reorder.
    fn persist_hotlist(&self, _cx: &mut Context<Self>) {
        let (Some(path), Some(writer)) = (self.hotlist_path.clone(), &self.state_writer) else {
            return;
        };
        let entries = self.hotlist_entries.clone();
        writer.send("hotlist.toml", move || {
            save_hotlist_entries(&path, &entries)
        });
    }

    /// Gathers both panels' *live* tab lists (real current directories,
    /// not whatever was last saved -- see `Panel::snapshot`'s doc comment)
    /// and writes them to `session.json` through the state writer (off
    /// the UI thread; the latest session wins, so a save that took long
    /// can never overwrite a newer one). Called by the
    /// `cx.observe` subscriptions [`Self::new`] sets up on both panels, so
    /// this fires on every structural tab change and every real directory
    /// change in either panel -- see the `session_path` field's doc
    /// comment for why that eagerness matters. Best-effort: a failure is
    /// logged, never surfaced as a crash.
    fn persist_session(&self, cx: &mut Context<Self>) {
        let Some(path) = self.session_path.clone() else {
            return;
        };
        let session = duet_config::Session {
            schema_version: duet_config::session::SESSION_SCHEMA_VERSION,
            left: self.left_panel.read(cx).snapshot(cx),
            right: self.right_panel.read(cx).snapshot(cx),
        };
        if let Some(writer) = &self.state_writer {
            writer.send("session.json", move || {
                duet_config::session::save(&path, &session)
            });
        }
    }

    /// The one notice that a theme file can't be used, which stays: line and
    /// column are of use while the file is being mended. `None` takes it away.
    pub(crate) fn set_theme_notice(&mut self, message: Option<String>, cx: &mut Context<Self>) {
        self.pending_theme_notice = Some(message);
        cx.notify();
    }

    /// Pushes one deferred toast and wakes the next render -- the
    /// `cx.notify()` here is load-bearing, not decorative: every caller of
    /// this method runs from a background-completion callback with no
    /// live `Window` (see `pending_notice`'s doc comment), so nothing else
    /// would otherwise schedule the render that actually fires the toast.
    pub(crate) fn push_pending_notice(
        &mut self,
        level: NoticeLevel,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let message = message.into();
        #[cfg(test)]
        self.told.push(message.clone());
        self.pending_notice.push(PendingNotice { level, message });
        cx.notify();
    }

    /// F5 (`CopyDialog`) / F6 (`MoveDialog`), T-5.2.1: resolves what to
    /// operate on from whichever panel currently has focus (selection, or
    /// the cursor row if nothing's selected -- `FileTable::file_targets`),
    /// defaults the destination to the *other* panel's current directory
    /// (`docs/keymap-tc.csv`'s own "F5 ... to the other panel's
    /// directory"), and opens the dialog. A no-op (with an explanatory
    /// toast) if there is nothing to operate on -- an empty directory with
    /// nothing selected and no cursor row to fall back to. A no-op,
    /// silently, if the dialog is already open (same "reopening shouldn't
    /// stack a second one" reasoning as `open_hotlist_for_panel`/
    /// `open_command_palette`).
    fn open_copy_move_dialog(
        &mut self,
        kind: JobKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.file_key_refused(window, cx) {
            return;
        }

        let source_side = self.focused_panel_side(window, cx);
        let dest_side = match source_side {
            PanelSide::Left => PanelSide::Right,
            PanelSide::Right => PanelSide::Left,
        };
        let (from, into) = if kind == JobKind::Move {
            (LocalAction::MoveFrom, LocalAction::MoveInto)
        } else {
            (LocalAction::CopyFrom, LocalAction::CopyInto)
        };
        let Some(current_dir) = self.require_local(source_side, from, window, cx) else {
            return;
        };
        let Some(dest_dir) = self.require_local(dest_side, into, window, cx) else {
            return;
        };
        let source_panel = match source_side {
            PanelSide::Left => self.left_panel.clone(),
            PanelSide::Right => self.right_panel.clone(),
        };

        let source_table = source_panel.read(cx).active_table().clone();
        let chosen = source_table.read(cx).file_targets(cx);
        let names = chosen.names();
        if names.is_empty() {
            Self::notice_nothing_to_act_on(&source_table, "Nothing selected.", window, cx);
            return;
        }
        if source_table.update(cx, |t, cx| t.tell_lossy_names(false, window, cx)) {
            return;
        }
        // Shown with another character it would be another folder.
        let Some(initial_destination) = dest_dir.to_str().map(str::to_owned) else {
            window.push_notification(toast::warning(NOT_UTF8), cx);
            return;
        };
        if kind == JobKind::Move {
            source_table.update(cx, |table, cx| table.expect_next(cx));
        }
        let sources: Vec<VPath> = names
            .iter()
            .filter_map(|name| crate::file_table::local_vpath(&current_dir.join(name)).ok())
            .collect();
        if sources.is_empty() {
            window.push_notification(toast::warning(NOT_UTF8), cx);
            return;
        }

        let listed = crate::as_shown::listed(&chosen.files, &current_dir);
        let shown = AsShown::new(Arc::new(listed), Act::of(kind));
        let panel = source_table.read(cx).state().entity_id();
        self.copy_move_dialog_previous_focus = window.focused(cx);
        let workspace = cx.entity().downgrade();
        let tokio_handle = self.tokio_handle.clone();
        let queue = self.queue.clone();
        let state_dir = self.state_dir.clone();
        // T-5.2.3's live, interactive resolver. The dialog hands it to the
        // job only when its conflict choice is Ask; any other choice
        // passes no resolver, so the chosen policy (the plan's
        // `default_conflict`) applies -- the executor asks a resolver
        // *before* that default, so passing it always would make the
        // choice dead (see `copy_move_dialog`'s module doc comment).
        // `Arc<InteractiveConflictResolver>` ->
        // `Arc<dyn ConflictResolver>` is an unsized coercion, not a clone
        // of the resolver's own state -- every dialog this workspace
        // opens shares the exact same resolver instance (and therefore
        // the same request channel back to this workspace's own consumer
        // loop).
        let conflict_resolver: Arc<dyn ConflictResolver> = self.conflict_resolver.clone();
        let conflict_choice = self.default_conflict_choice;
        let flat = crate::flat_source::FlatSource::of(source_table.read(cx));
        let dest_shown = self.shown_folder(dest_side, &dest_dir, cx);
        let state = cx.new(|cx| {
            let mut state = CopyMoveDialogState::new(
                kind,
                sources,
                initial_destination,
                workspace,
                tokio_handle,
                queue,
                state_dir,
                conflict_resolver,
                conflict_choice,
                window,
                cx,
            );
            state.set_flat_source(flat);
            state.set_why(chosen.why());
            state.set_shown(shown);
            state.set_panel(panel);
            state.set_shown_folder(dest_side, dest_shown);
            state.set_one_folder(
                matches!(&chosen.files[..], [only] if only.kind == duet_types::EntryKind::Directory),
            );
            state
        });
        self.show_dialog(|ws| &mut ws.copy_move_dialog, state, cx);
    }

    /// Closes the copy/move dialog (Escape, or a click outside it) and
    /// restores keyboard focus to whatever had it before it opened.
    /// Mirrors `close_hotlist` exactly -- always has a live `Window`.
    pub(crate) fn close_copy_move_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(dialog) = self.copy_move_dialog.take() {
            // It may be the dialog itself that is closing it.
            let workspace = cx.entity();
            cx.defer(move |cx| {
                dialog.update(cx, |dialog, _| dialog.planning().end());
                if dialog.read(cx).kind() == JobKind::Move {
                    workspace.update(cx, |this, cx| this.nothing_goes(cx));
                }
            });
        }
        if let Some(handle) = self.copy_move_dialog_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// The one close path with no live `Window` -- `CopyMoveDialogState::
    /// confirm`'s async plan/enqueue success callback. See
    /// `pending_focus_restore`'s doc comment: the actual `window.focus`
    /// call happens on `Self::render`'s next pass instead.
    pub(crate) fn close_copy_move_dialog_deferred(&mut self, cx: &mut Context<Self>) {
        self.copy_move_dialog = None;
        self.pending_focus_restore = self.copy_move_dialog_previous_focus.take();
        cx.notify();
    }

    /// F8 (`DeleteDialog`) / Shift+F8 (`DeletePermanentDialog`), T-5.2.6:
    /// resolves what to delete from whichever panel has focus (the same
    /// `FileTable::file_targets` F5/F6 use), then
    /// applies `operations.confirm_delete`:
    ///
    /// - `"never"` -- no dialog at all; the job starts immediately.
    /// - `"non_empty_dirs"` -- a dialog only if at least one directory
    ///   target turns out to be non-empty; otherwise the job starts
    ///   immediately, exactly like `"never"`. Empty directories and plain
    ///   files therefore need no confirmation under this policy, which is
    ///   the whole point of it.
    /// - anything else (`"always"`, the shipped default) -- always a
    ///   dialog.
    ///
    /// **Judgment call, disclosed:** `"always"` *also* runs the non-empty
    /// check when there's at least one directory target, purely to
    /// populate the warning line. It doesn't need the answer to decide
    /// whether to show the dialog, but this task's own AC asks for a
    /// "non-empty directory warning," and gating that on the
    /// `"non_empty_dirs"` policy alone would leave it dead code under the
    /// default configuration. The cost is one `getdents64` per directory
    /// target (`delete_dialog::non_empty_directory_names` stops at the
    /// first entry), off the UI thread.
    ///
    /// Unlike [`Self::open_copy_move_dialog`], which is synchronous top to
    /// bottom, that check makes this method's tail asynchronous
    /// (`tokio_handle.spawn` + a `oneshot`, bridged back through
    /// `Window::spawn` so the continuation still has a live `Window` to
    /// take focus with -- the same `window.spawn`/`update_in` dance
    /// `crate::panel::Panel::apply_lock_state` documents). A no-op (with
    /// an explanatory toast) if there is nothing to delete, and silently
    /// if a dialog is already open.
    fn open_delete_dialog(
        &mut self,
        permanent_forced: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // F8 held down is one F8.
        if duet_widgets::compat::key_is_held(cx) || self.file_key_refused(window, cx) {
            return;
        }

        let side = self.focused_panel_side(window, cx);
        let Some(current_dir) = self.require_local(side, LocalAction::Delete, window, cx) else {
            return;
        };
        let source_panel = match side {
            PanelSide::Left => self.left_panel.clone(),
            PanelSide::Right => self.right_panel.clone(),
        };
        let source_table = source_panel.read(cx).active_table().clone();
        let flat = crate::flat_source::FlatSource::of(source_table.read(cx));
        let chosen = source_table.read(cx).file_targets(cx);
        if chosen.files.is_empty() {
            Self::notice_nothing_to_act_on(&source_table, "Nothing selected.", window, cx);
            return;
        }
        if source_table.update(cx, |t, cx| t.tell_lossy_names(false, window, cx)) {
            return;
        }

        let since = source_table.read(cx).listed_since(cx);
        let going = self.going_files(since);
        let mut targets: Vec<VPath> = Vec::with_capacity(chosen.files.len());
        let mut listed = HashMap::with_capacity(chosen.files.len());
        let mut dir_targets: Vec<(String, VPath)> = Vec::new();
        let mut left_out: Vec<&str> = Vec::new();
        for file in &chosen.files {
            let Ok(vpath) = crate::file_table::local_vpath(&current_dir.join(&file.name)) else {
                continue;
            };
            if going.contains(&vpath) {
                left_out.push(&file.name);
                continue;
            }
            listed.insert(vpath.clone(), Listed::of(file));
            if file.kind == duet_types::EntryKind::Directory {
                dir_targets.push((file.name.clone(), vpath.clone()));
            }
            targets.push(vpath);
        }
        if targets.is_empty() {
            if let Some(name) = left_out.first() {
                let message = if chosen.files.len() == 1 {
                    format!(
                        "\u{201c}{}\u{201d} is already being deleted or moved; nothing was done.",
                        crate::location::escape_for_display(name)
                    )
                } else {
                    "The marked items are already being deleted or moved; nothing was done."
                        .to_string()
                };
                self.push_pending_notice(NoticeLevel::Warning, message, cx);
                self.enter_held_until = Some(cx.background_executor().now() + ENTER_HELD);
            } else {
                window.push_notification(toast::warning(NOT_UTF8), cx);
            }
            return;
        }
        let some_going = some_going(left_out.len(), chosen.files.len());
        source_table.update(cx, |table, cx| table.expect_next(cx));

        let shown = ShownThen::of(self, &source_table, window, cx);
        let permanent = permanent_forced || self.delete_default_permanent;
        // T-6.1.13: while a branch view is still listing, the row under the
        // cursor can change from one batch to the next -- always confirm,
        // naming what goes, whatever `confirm_delete` says. FR-SEL-04: the
        // same for a file the user did not choose.
        let still_listing = flat.as_ref().is_some_and(|f| f.still_listing);
        // In the dialog, if there is one.
        let why: Vec<String> = chosen.why().into_iter().chain(some_going.clone()).collect();
        let policy = if still_listing || !chosen.are_the_users_choice() {
            "always".to_string()
        } else {
            self.confirm_delete.clone()
        };

        let delete = DeleteOf {
            targets,
            listed: Arc::new(listed),
            permanent,
            permanent_forced,
            flat,
            panel: Some(source_table.read(cx).state().entity_id()),
            full_unsaid: self.confirm_delete == "never",
        };
        if policy == "never" {
            self.tell_some_going(some_going, cx);
            self.start_delete_job(delete, shown, window, cx);
            return;
        }
        if dir_targets.is_empty() {
            if policy == "non_empty_dirs" {
                self.tell_some_going(some_going, cx);
                self.start_delete_job(delete, shown, window, cx);
            } else {
                self.show_delete_dialog(delete, Vec::new(), why, window, cx);
            }
            return;
        }

        let what = match dir_targets.as_slice() {
            [(only, _)] => Some(only.clone()),
            _ => None,
        };
        let seq = self.prepare_dialog(shown.clone(), what, cx);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tokio_handle.spawn(async move {
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            let found =
                crate::delete_dialog::non_empty_directory_names(fs.as_ref(), &dir_targets).await;
            let _ = tx.send(found);
        });
        let weak_workspace = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                // A dropped sender (the runtime shutting down mid-check)
                // degrades to "nothing found," which under `"always"` still
                // confirms and under `"non_empty_dirs"` still deletes --
                // the same outcome as a genuinely empty set, and never a
                // silently swallowed delete request.
                let non_empty = rx.await.unwrap_or_default();
                let _ = weak_workspace.update_in(cx, |this: &mut Workspace, window, cx| {
                    let Some(shown) = this.take_prepared(seq, cx) else {
                        return;
                    };
                    if non_empty.is_empty() && policy == "non_empty_dirs" {
                        this.tell_some_going(some_going, cx);
                        this.start_delete_job(delete, shown, window, cx);
                    } else if this.dialog_still_fits(&shown, window, cx) {
                        this.show_delete_dialog(delete, non_empty, why, window, cx);
                        if let Some(dialog) = this.delete_dialog.clone() {
                            dialog.update(cx, |dialog, cx| {
                                if shown.early_enter {
                                    dialog.ignore_early_enter(cx);
                                } else if shown.is_late(cx) {
                                    dialog.hold_enter(cx);
                                }
                            });
                        }
                    }
                });
            })
            .detach();
    }

    /// Constructs, stores, and focuses the delete confirmation --
    /// [`Self::open_delete_dialog`]'s one "actually show it" path,
    /// reachable both synchronously (no directory targets to check) and
    /// from its spawned continuation. Captures the focus to restore here
    /// rather than in `open_delete_dialog` itself: the paths that never
    /// show a dialog never take focus away, so they have nothing to
    /// restore.
    fn show_delete_dialog(
        &mut self,
        delete: DeleteOf,
        non_empty_dir_names: Vec<String>,
        why: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.a_dialog_is_open() {
            return;
        }
        self.delete_dialog_previous_focus = window.focused(cx);
        let workspace = cx.entity().downgrade();
        let tokio_handle = self.tokio_handle.clone();
        let queue = self.queue.clone();
        let state_dir = self.state_dir.clone();
        let state = cx.new(|cx| {
            let mut state = DeleteDialogState::new(
                delete.targets,
                delete.permanent,
                delete.permanent_forced,
                non_empty_dir_names,
                workspace,
                tokio_handle,
                queue,
                state_dir,
                window,
                cx,
            );
            state.set_flat_source(delete.flat);
            state.set_panel(delete.panel);
            state.set_listed(delete.listed, delete.full_unsaid);
            state.set_why(why);
            state
        });
        self.show_dialog(|ws| &mut ws.delete_dialog, state, cx);
    }

    /// The no-confirmation delete path (`confirm_delete = "never"`, and
    /// `"non_empty_dirs"` with nothing to warn about): the exact same
    /// off-UI-thread plan-and-enqueue `DeleteDialogState::confirm` runs,
    /// through the same shared [`crate::delete_dialog::spawn_delete_job`],
    /// just with no dialog to close afterward. Deliberately silent on
    /// success -- `CopyMoveDialogState` doesn't toast when a job starts
    /// either, and the operation tray (T-5.2.2) already shows a running
    /// job; a failure still surfaces as a toast. Write-protected files in
    /// a permanent delete still get asked about (T-5.1.8): the dialog then
    /// opens straight onto that question.
    fn start_delete_job(
        &mut self,
        delete: DeleteOf,
        shown: ShownThen,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state_dir) = self.state_dir.clone() else {
            self.push_pending_notice(NoticeLevel::Error, crate::dialog_job::NO_STATE_DIR, cx);
            return;
        };
        let handover = crate::dialog_job::Handover::new().of_panel(delete.panel);
        self.dialogs_prepared += 1;
        let seq = self.dialogs_prepared;
        self.starting_deletes.push(StartingDelete {
            seq,
            targets: delete.targets.clone(),
            shown: shown.clone(),
            _quit: handover.given_up_at_quit(cx),
            handover: handover.clone(),
        });
        let rx = crate::delete_dialog::spawn_delete_job(
            &self.tokio_handle,
            crate::delete_dialog::DeleteRequest {
                targets: delete.targets.clone(),
                permanent: delete.permanent,
                flat: delete.flat.clone(),
                known: Known {
                    listed: delete.listed.clone(),
                    // Nobody was told of any.
                    said_full: (!delete.full_unsaid).then(HashSet::new),
                    ..Known::default()
                },
            },
            self.queue.clone(),
            state_dir,
            handover,
        );
        let queue = self.queue.clone();
        let workspace = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let started = rx.await;
                let given_up = workspace
                    .update(cx, |this: &mut Workspace, cx| {
                        let before = this.starting_deletes.len();
                        this.starting_deletes.retain(|delete| delete.seq != seq);
                        let given_up = this.starting_deletes.len() == before;
                        // Esc came after the job was handed over.
                        if let (true, Ok(Ok(DeleteStart::Enqueued(job)))) = (given_up, &started) {
                            let (level, message) = crate::dialog_job::stop_late(&queue, *job)
                                .unwrap_or((NoticeLevel::Warning, file_keys::DELETE_CANCELLED));
                            this.push_pending_notice(level, message, cx);
                        }
                        given_up
                    })
                    .unwrap_or(true);
                if given_up {
                    return;
                }
                let outcome = match started {
                    Ok(Ok(DeleteStart::WriteProtected {
                        plan,
                        paths,
                        permanent,
                    })) => {
                        let _ = workspace.update_in(cx, |this: &mut Workspace, window, cx| {
                            let ask = |dialog: &mut DeleteDialogState, cx: &mut Context<_>| {
                                dialog.ask_about_write_protected(*plan, paths, permanent, cx);
                            };
                            this.ask_after_all(delete, &shown, WRITE_PROTECTED, ask, window, cx);
                        });
                        return;
                    }
                    Ok(Ok(DeleteStart::Replaced(replaced))) => {
                        let _ = workspace.update_in(cx, |this: &mut Workspace, window, cx| {
                            let ask = |dialog: &mut DeleteDialogState, cx: &mut Context<_>| {
                                dialog.ask_about_replaced(replaced, cx);
                            };
                            this.ask_after_all(delete, &shown, NOT_AS_SHOWN, ask, window, cx);
                        });
                        return;
                    }
                    Ok(Ok(DeleteStart::Cancelled)) => return,
                    Ok(Ok(DeleteStart::Enqueued(job))) => {
                        let _ = workspace.update(cx, |this: &mut Workspace, cx| {
                            this.files_go(&delete.targets, job, cx)
                        });
                        Ok(Ok(job))
                    }
                    Ok(Err(message)) => Ok(Err(message)),
                    Err(e) => Err(e),
                };
                if let Err(why) = crate::dialog_job::outcome_of(outcome) {
                    let _ = workspace.update(cx, |this: &mut Workspace, cx| this.nothing_goes(cx));
                    crate::dialog_job::tell_not_prepared(why, &workspace, cx);
                }
            })
            .detach();
    }

    /// A delete that asks nothing has something to ask after all: opens its
    /// dialog and has it `ask` -- unless the user has gone on to something
    /// else, which is said (`why_not`: nothing was deleted because, for a
    /// dialog, a listing or a cursor that is in the way).
    fn ask_after_all(
        &mut self,
        delete: DeleteOf,
        shown: &ShownThen,
        why_not: [&'static str; 3],
        ask: impl FnOnce(&mut DeleteDialogState, &mut Context<DeleteDialogState>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let [dialog_open, listing_changed, user_went_on] = why_not;
        let why_not = if self.a_dialog_is_open() || self.an_overlay_is_open() {
            Some(dialog_open)
        } else if !shown.is_shown(self, cx) {
            Some(listing_changed)
        } else if !shown.is_untouched(self, window, cx) {
            Some(user_went_on)
        } else {
            None
        };
        if let Some(message) = why_not {
            self.nothing_goes(cx);
            self.push_pending_notice(NoticeLevel::Warning, message, cx);
            return;
        }
        self.show_delete_dialog(delete, Vec::new(), Vec::new(), window, cx);
        if let Some(dialog) = &self.delete_dialog {
            dialog.update(cx, ask);
        }
    }

    /// Closes the delete confirmation (Escape, or a click outside it) and
    /// restores keyboard focus to whatever had it before it opened.
    /// Mirrors `close_copy_move_dialog` exactly -- always has a live
    /// `Window`.
    pub(crate) fn close_delete_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        give_up_planning(self.delete_dialog.take(), cx);
        self.nothing_goes(cx);
        if let Some(handle) = self.delete_dialog_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// The one close path with no live `Window` --
    /// `DeleteDialogState::confirm`'s async plan/enqueue success callback.
    /// Mirrors `close_copy_move_dialog_deferred` exactly; see
    /// `pending_focus_restore`'s doc comment for why the actual
    /// `window.focus` call happens on `Self::render`'s next pass instead.
    pub(crate) fn close_delete_dialog_deferred(&mut self, cx: &mut Context<Self>) {
        self.delete_dialog = None;
        self.pending_focus_restore = self.delete_dialog_previous_focus.take();
        cx.notify();
    }

    /// T-6.1.13: the focused panel's flat listing, if it shows one (see
    /// `crate::flat_source`).
    fn focused_flat_source(
        &self,
        window: &Window,
        cx: &App,
    ) -> Option<crate::flat_source::FlatSource> {
        let panel = match self.focused_panel_side(window, cx) {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        crate::flat_source::FlatSource::of(panel.read(cx).active_table().read(cx))
    }

    /// The focused panel's active tab's *cursor* entry name, or `None` if
    /// there isn't one (an empty listing, or the cursor parked on the
    /// synthetic ".." row -- see `FileTableDelegate::cursor_entry_name`'s
    /// own doc comment). Shift+F6 and both link commands resolve their
    /// single target this way, deliberately *not* through
    /// `FileTable::file_targets`' selection-or-cursor
    /// fallback: each of them acts on exactly one entry (see
    /// `crate::rename_dialog`/`crate::link_dialog`'s module doc comments).
    fn focused_cursor_entry_name(&self, window: &Window, cx: &App) -> Option<String> {
        let panel = match self.focused_panel_side(window, cx) {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        panel.read(cx).active_table().read(cx).cursor_entry_name(cx)
    }

    /// The focused panel's active tab.
    fn focused_table(&self, window: &Window, cx: &App) -> Entity<FileTable> {
        let panel = match self.focused_panel_side(window, cx) {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        panel.read(cx).active_table().clone()
    }

    /// F3 (`ViewFile`, `view.open`, T-5.3.6): opens the internal viewer on
    /// the focused panel's cursor entry. Directories are refused with a
    /// notice (Total Commander's F3 on a directory counts its size, a
    /// different feature). The viewer also gets the listing's file names,
    /// so Ctrl+PgDn/PgUp can walk them without coming back here.
    fn open_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.viewer.is_some() || self.file_key_refused(window, cx) {
            return;
        }
        let side = self.focused_panel_side(window, cx);
        let panel = match side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let table = panel.read(cx).active_table().clone();
        let Some(name) = table.read(cx).cursor_file_name(cx) else {
            Self::notice_nothing_to_act_on(
                &table,
                "F3 views files; move the cursor onto one.",
                window,
                cx,
            );
            return;
        };
        if table.update(cx, |t, cx| t.tell_lossy_names(true, window, cx)) {
            return;
        }
        let Some(place) = table.read(cx).view_place() else {
            return;
        };
        let files = table.read(cx).sibling_file_names(cx);
        let Some(file_ix) = crate::viewer::file_index(&files, &name) else {
            return;
        };
        table.update(cx, |table, cx| table.accept_cursor(cx));
        self.show_viewer(place, files, file_ix, side, window, cx);
    }

    fn show_viewer(
        &mut self,
        place: crate::viewer::ViewPlace,
        files: Vec<String>,
        file_ix: usize,
        side: PanelSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.viewer_previous_focus = window.focused(cx);
        let workspace = cx.entity().downgrade();
        let state =
            cx.new(|cx| ViewerState::new(place, files, file_ix, side, workspace, window, cx));
        let handle = state.read(cx).focus_handle(cx);
        window.focus(&handle);
        self.show_dialog(|ws| &mut ws.viewer, state, cx);
    }

    pub(crate) fn close_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.viewer.take().is_none() {
            return;
        }
        match self.viewer_previous_focus.take() {
            Some(handle) => window.focus(&handle),
            None => self.focus_active_panel(window, cx),
        }
        cx.notify();
    }

    /// Ctrl+PgDn/PgUp in the viewer moved on to `name`: the panel's
    /// cursor follows, as Total Commander's Lister does.
    pub(crate) fn viewer_moved_to(&mut self, side: PanelSide, name: &str, cx: &mut Context<Self>) {
        let panel = match side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let table = panel.read(cx).active_table().clone();
        table.update(cx, |table, cx| table.select_file_by_name(name, cx));
    }

    /// The quick view's viewer when it sits on `side`.
    fn quick_view_on(&self, side: PanelSide) -> Option<&Entity<ViewerState>> {
        self.quick_view
            .as_ref()
            .filter(|qv| qv.side == side)
            .map(|qv| &qv.viewer)
    }

    /// Ctrl+Q: nothing changes behind a dialog, the viewer or anything else
    /// that covers the panels.
    fn quick_view_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.a_dialog_is_open() && !self.an_overlay_is_open() {
            self.toggle_quick_view(window, cx);
        }
    }

    /// Ctrl+Q (`QuickViewToggle`, `panel.quick_view`, T-5.3.8): the panel
    /// opposite the focused one becomes a live preview of the cursor
    /// entry; pressing it again (or Esc in the preview) restores the
    /// panel.
    fn toggle_quick_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(qv) = &self.quick_view {
            let focused = qv.viewer.read(cx).focus_handle(cx).is_focused(window);
            self.close_quick_view(focused, window, cx);
            return;
        }
        let source = self.focused_panel_side(window, cx);
        let side = source.other();
        let workspace = cx.entity().downgrade();
        let viewer = cx.new(|cx| ViewerState::new_embedded(side, workspace, window, cx));
        self.quick_view = Some(QuickView {
            side,
            viewer,
            shown: None,
            generation: 0,
            observed_table: None,
            subscriptions: Vec::new(),
        });
        self.resubscribe_quick_view_source(cx);
        self.sync_quick_view(cx);
        cx.notify();
    }

    /// `preview_focused` is passed in rather than read here: the viewer
    /// calls this from inside its own update (Esc), when reading it would
    /// panic.
    pub(crate) fn close_quick_view(
        &mut self,
        preview_focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(qv) = self.quick_view.take() else {
            return;
        };
        if preview_focused {
            let source = match qv.side.other() {
                PanelSide::Left => &self.left_panel,
                PanelSide::Right => &self.right_panel,
            };
            let handle = source.read(cx).active_focus_handle(cx);
            window.focus(&handle);
        }
        cx.notify();
    }

    /// Observes the source panel (tab switches), its active table
    /// (directory changes) and that table's widget state (every cursor
    /// move -- the `FileTable` entity itself does not notify for those)
    /// so the preview can follow; re-run whenever the panel notifies,
    /// since its active table may have changed.
    fn resubscribe_quick_view_source(&mut self, cx: &mut Context<Self>) {
        let Some(qv) = &self.quick_view else {
            return;
        };
        let panel = match qv.side.other() {
            PanelSide::Left => self.left_panel.clone(),
            PanelSide::Right => self.right_panel.clone(),
        };
        let table = panel.read(cx).active_table().clone();
        if qv.observed_table.as_ref() == Some(&table) {
            return;
        }
        let panel_sub = cx.observe(&panel, |this, _panel, cx| {
            this.resubscribe_quick_view_source(cx);
            this.sync_quick_view(cx);
        });
        let table_sub = cx.observe(&table, |this, _table, cx| this.sync_quick_view(cx));
        let state = table.read(cx).state_entity();
        let state_sub = cx.observe(&state, |this, _state, cx| this.sync_quick_view(cx));
        if let Some(qv) = self.quick_view.as_mut() {
            qv.observed_table = Some(table);
            qv.subscriptions = vec![panel_sub, table_sub, state_sub];
        }
    }

    /// What the source panel's cursor is on right now.
    fn quick_view_target(&self, cx: &App) -> Option<QuickTarget> {
        let qv = self.quick_view.as_ref()?;
        let panel = match qv.side.other() {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let table = panel.read(cx).active_table().read(cx);
        let Some(place) = table.view_place() else {
            return Some(QuickTarget::Nothing);
        };
        Some(match table.cursor_entry_name(cx) {
            None => QuickTarget::Nothing,
            Some(_) if table.refuse_lossy_names(true, cx).is_some() => QuickTarget::Nothing,
            Some(name) => {
                if table.cursor_file_name(cx).is_some() {
                    QuickTarget::File(ViewTarget { place, name })
                } else {
                    QuickTarget::Directory(crate::location::escape_for_display(&name).into_owned())
                }
            }
        })
    }

    /// Applies a cursor change to the preview after a short debounce, so
    /// a held Down key never opens a file per row; the read itself runs
    /// on the viewer's worker thread (AC: no stutter).
    fn sync_quick_view(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.quick_view_target(cx) else {
            return;
        };
        let Some(qv) = self.quick_view.as_mut() else {
            return;
        };
        if qv.shown.as_ref() == Some(&target) {
            return;
        }
        qv.generation += 1;
        let generation = qv.generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(QUICK_VIEW_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                let Some(qv) = this.quick_view.as_mut() else {
                    return;
                };
                if qv.generation != generation || qv.shown.as_ref() == Some(&target) {
                    return;
                }
                qv.shown = Some(target.clone());
                qv.viewer.update(cx, |viewer, cx| viewer.show(target, cx));
            });
        })
        .detach();
    }

    /// F7 (`MkdirDialog`, T-5.2.7, `ops.mkdir`): opens the create-directory
    /// dialog pre-filled with the focused panel's current directory plus a
    /// trailing `/`, so the user types only the new segment(s) --
    /// `duet_ops::plan_mkdir` handles a nested `a/b/c` in one job, which is
    /// this task's own "as TC does" AC clause.
    ///
    /// Unlike every other `open_*` here there is no selection or cursor to
    /// resolve: F7 makes something new, so there is nothing to act *on*.
    /// A no-op, silently, if the dialog is already open (the same
    /// "reopening shouldn't stack a second one" convention every sibling
    /// overlay follows).
    fn open_mkdir_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_key_refused(window, cx) {
            return;
        }

        let side = self.focused_panel_side(window, cx);
        let Some(dir) = self.require_local(side, LocalAction::CreateFolder, window, cx) else {
            return;
        };
        let Some(mut initial) = dir.to_str().map(str::to_owned) else {
            window.push_notification(toast::warning(NOT_UTF8), cx);
            return;
        };
        if !initial.ends_with('/') {
            initial.push('/');
        }

        self.mkdir_dialog_previous_focus = window.focused(cx);
        let workspace = cx.entity().downgrade();
        let tokio_handle = self.tokio_handle.clone();
        let queue = self.queue.clone();
        let state_dir = self.state_dir.clone();
        let conflict_resolver: Arc<dyn ConflictResolver> = self.conflict_resolver.clone();
        let state = cx.new(|cx| {
            MkdirDialogState::new(
                initial,
                workspace,
                tokio_handle,
                queue,
                state_dir,
                conflict_resolver,
                window,
                cx,
            )
        });
        self.show_dialog(|ws| &mut ws.mkdir_dialog, state, cx);
    }

    /// Num + / Num − (FR-SEL-03): opens the mask dialog on the focused
    /// panel's active table. A no-op if it is already open.
    fn open_mask_dialog(
        &mut self,
        mode: MaskMode,
        include_dirs: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.file_key_refused(window, cx) {
            return;
        }
        let panel = match self.focused_panel_side(window, cx) {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let target = panel.read(cx).active_table().downgrade();
        self.mask_dialog_previous_focus = window.focused(cx);
        let history = self.mask_history.masks().to_vec();
        let workspace = cx.entity().downgrade();
        let state = cx.new(|cx| {
            MaskDialogState::new(mode, include_dirs, history, target, workspace, window, cx)
        });
        self.show_dialog(|ws| &mut ws.mask_dialog, state, cx);
    }

    pub(crate) fn close_mask_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mask_dialog = None;
        if let Some(handle) = self.mask_dialog_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// Records an applied mask as the newest history entry and writes the
    /// history on the core runtime (the UI thread does no I/O). A failed
    /// write is reported as a warning; the in-memory history still has the
    /// mask for the rest of the session.
    pub(crate) fn record_mask(&mut self, mask: &str, cx: &mut Context<Self>) {
        self.mask_history.push(mask);
        self.save_mask_history(cx);
    }

    /// See `MaskHistoryStore::save`: serialised, newest list wins.
    fn save_mask_history(&mut self, cx: &mut Context<Self>) {
        let Some(rx) = self.mask_history.save(&self.tokio_handle) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            if let Ok(Err(err)) = rx.await {
                tracing::warn!(target: "duet_ui::mask_dialog", "mask history not saved: {err}");
                let _ = this.update(cx, |ws, cx| {
                    ws.push_pending_notice(
                        NoticeLevel::Warning,
                        format!("The mask history could not be saved: {err}"),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    /// Mirrors `close_copy_move_dialog` exactly -- always has a live
    /// `Window`.
    pub(crate) fn close_mkdir_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        give_up_planning(self.mkdir_dialog.take(), cx);
        if let Some(handle) = self.mkdir_dialog_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// Mirrors `close_copy_move_dialog_deferred` exactly; see
    /// `pending_focus_restore`'s doc comment for why the actual
    /// `window.focus` call happens on `Self::render`'s next pass instead.
    pub(crate) fn close_mkdir_dialog_deferred(&mut self, cx: &mut Context<Self>) {
        self.mkdir_dialog = None;
        self.pending_focus_restore = self.mkdir_dialog_previous_focus.take();
        cx.notify();
    }

    /// Shift+F6 (`RenameDialog`, T-5.2.7, `ops.rename_in_place`): opens the
    /// in-place rename dialog on the focused panel's *cursor* entry. A
    /// no-op with an explanatory toast if there is no cursor entry to
    /// rename, and silently if the dialog is already open.
    fn open_rename_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_key_refused(window, cx) {
            return;
        }

        let side = self.focused_panel_side(window, cx);
        let Some(dir) = self.require_local(side, LocalAction::Rename, window, cx) else {
            return;
        };
        let Some(name) = self.focused_cursor_entry_name(window, cx) else {
            let table = self.focused_table(window, cx);
            Self::notice_nothing_to_act_on(&table, "Nothing to rename.", window, cx);
            return;
        };
        let table = self.focused_table(window, cx);
        if table.update(cx, |t, cx| t.tell_lossy_names(true, window, cx)) {
            return;
        }
        let Ok(source) = crate::file_table::local_vpath(&dir.join(&name)) else {
            window.push_notification(toast::warning(NOT_UTF8), cx);
            return;
        };
        let file = table.read(cx).cursor_target(cx);
        let why = table.read(cx).cursor_why(cx);
        let listed = crate::as_shown::listed(&file, &dir);
        let shown = AsShown::new(Arc::new(listed), Act::Rename);
        // A fed search result is named by its relative path (T-5.3.7);
        // the rename happens in its own folder, so only the base name is
        // edited.
        let name = crate::file_table::base_name(&name).to_string();
        let is_folder = file.is_some_and(|file| file.kind.is_dir());

        self.rename_dialog_previous_focus = window.focused(cx);
        let workspace = cx.entity().downgrade();
        let tokio_handle = self.tokio_handle.clone();
        let queue = self.queue.clone();
        let state_dir = self.state_dir.clone();
        let conflict_resolver: Arc<dyn ConflictResolver> = self.conflict_resolver.clone();
        let flat = self.focused_flat_source(window, cx);
        let state = cx.new(|cx| {
            let mut state = RenameDialogState::new(
                source,
                name,
                is_folder,
                workspace,
                tokio_handle,
                queue,
                state_dir,
                conflict_resolver,
                window,
                cx,
            );
            state.set_flat_source(flat);
            state.set_shown(shown);
            state.set_why(why);
            state
        });
        self.show_dialog(|ws| &mut ws.rename_dialog, state, cx);
    }

    pub(crate) fn close_rename_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        give_up_planning(self.rename_dialog.take(), cx);
        if let Some(handle) = self.rename_dialog_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    pub(crate) fn close_rename_dialog_deferred(&mut self, cx: &mut Context<Self>) {
        self.rename_dialog = None;
        self.pending_focus_restore = self.rename_dialog_previous_focus.take();
        cx.notify();
    }

    /// `Ctrl+Shift+S` (`SymlinkDialog`) / `Ctrl+Shift+H`
    /// (`HardlinkDialog`), T-5.2.7: opens the link-creation dialog on the
    /// focused panel's *cursor* entry, defaulting the new link's own path
    /// to the **other** panel's current directory plus the same basename --
    /// F5/F6's own "destination defaults to the other panel" convention
    /// (`open_copy_move_dialog`'s `dest_panel` resolution). A no-op with an
    /// explanatory toast if there is no cursor entry, and silently if the
    /// dialog is already open. See `crate::link_dialog`'s module doc
    /// comment for both the unverified-by-TC keybindings and the disclosed
    /// "one entry, not a selection" scope boundary.
    fn open_link_dialog(&mut self, kind: LinkKind, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_key_refused(window, cx) {
            return;
        }

        let source_side = self.focused_panel_side(window, cx);
        let Some(source_dir) = self.require_local(source_side, LocalAction::LinkTo, window, cx)
        else {
            return;
        };
        let Some(dest_dir) =
            self.require_local(source_side.other(), LocalAction::LinkInto, window, cx)
        else {
            return;
        };
        let Some(name) = self.focused_cursor_entry_name(window, cx) else {
            let table = self.focused_table(window, cx);
            Self::notice_nothing_to_act_on(&table, "Nothing to link to.", window, cx);
            return;
        };
        let table = self.focused_table(window, cx);
        if table.update(cx, |t, cx| t.tell_lossy_names(true, window, cx)) {
            return;
        }
        let Ok(source) = crate::file_table::local_vpath(&source_dir.join(&name)) else {
            window.push_notification(toast::warning(NOT_UTF8), cx);
            return;
        };

        // The base name: a fed search result (T-5.3.7) is named by its
        // relative path, and the link goes straight into `dest_dir`.
        let link_path = dest_dir.join(crate::file_table::base_name(&name));
        let Some(initial_link_path) = link_path.to_str().map(str::to_owned) else {
            window.push_notification(toast::warning(NOT_UTF8), cx);
            return;
        };

        self.link_dialog_previous_focus = window.focused(cx);
        let workspace = cx.entity().downgrade();
        let tokio_handle = self.tokio_handle.clone();
        let queue = self.queue.clone();
        let state_dir = self.state_dir.clone();
        let conflict_resolver: Arc<dyn ConflictResolver> = self.conflict_resolver.clone();
        let flat = self.focused_flat_source(window, cx);
        let state = cx.new(|cx| {
            let mut state = LinkDialogState::new(
                kind,
                source,
                name,
                initial_link_path,
                workspace,
                tokio_handle,
                queue,
                state_dir,
                conflict_resolver,
                window,
                cx,
            );
            state.set_flat_source(flat);
            state
        });
        self.show_dialog(|ws| &mut ws.link_dialog, state, cx);
    }

    pub(crate) fn close_link_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        give_up_planning(self.link_dialog.take(), cx);
        if let Some(handle) = self.link_dialog_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    pub(crate) fn close_link_dialog_deferred(&mut self, cx: &mut Context<Self>) {
        self.link_dialog = None;
        self.pending_focus_restore = self.link_dialog_previous_focus.take();
        cx.notify();
    }

    /// `Ctrl+A` (`AttributesDialog`), T-5.2.8: opens the attributes/
    /// permissions dialog on the focused panel's selection -- or the cursor
    /// row, if nothing is selected, via the same
    /// `FileTable::file_targets` rule F5/F6/F8 use and
    /// that `docs/commands.md`'s own `panel && selection.nonempty`
    /// precondition for `file.attributes` implies. Deliberately *not* the
    /// "exactly one entry" scope T-5.2.7's link dialogs chose: changing
    /// permissions across a multi-selection is an ordinary thing to want,
    /// and `duet_ops::plan_attributes` takes a `&[VPath]` for exactly that
    /// reason.
    ///
    /// A no-op with an explanatory toast if there is nothing to act on, and
    /// silently if the dialog is already open.
    ///
    /// # Why this one is asynchronous
    ///
    /// With exactly one target the dialog opens pre-filled with that
    /// entry's *current* mode and timestamps, which needs a real `stat`.
    /// `Metadata::mode` is not part of the panel's already-loaded listing
    /// (`FileTableSettings`' own `ListFields` don't request it), so unlike
    /// `open_delete_dialog`'s directory check this cannot be answered from
    /// memory. The `stat` therefore runs on the ops runtime and the dialog
    /// is constructed in the continuation -- the same "`tokio_handle.spawn`,
    /// a `oneshot`, then `window.spawn`/`update_in`" shape
    /// [`Self::open_delete_dialog`] already uses, so the continuation still
    /// has a live `Window` to take focus with.
    ///
    /// With more than one target there is nothing to pre-fill from (see
    /// `AttributesDialogState::new`), so that path skips the `stat` and
    /// shows the dialog synchronously.
    fn open_attributes_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_key_refused(window, cx) {
            return;
        }

        let side = self.focused_panel_side(window, cx);
        let Some(current_dir) = self.require_local(side, LocalAction::Attributes, window, cx)
        else {
            return;
        };
        let source_panel = match side {
            PanelSide::Left => self.left_panel.clone(),
            PanelSide::Right => self.right_panel.clone(),
        };
        let source_table = source_panel.read(cx).active_table().clone();
        // With the names, not when the dialog opens: the panel may show
        // another listing by then, and the check would be against that.
        let flat = crate::flat_source::FlatSource::of(source_table.read(cx));
        let chosen = source_table.read(cx).file_targets(cx);
        let names = chosen.names();
        if names.is_empty() {
            Self::notice_nothing_to_act_on(&source_table, "Nothing selected.", window, cx);
            return;
        }

        if source_table.update(cx, |t, cx| t.tell_lossy_names(false, window, cx)) {
            return;
        }
        let mut targets: Vec<VPath> = Vec::with_capacity(names.len());
        let mut has_directory_target = false;
        for file in &chosen.files {
            let Ok(vpath) = crate::file_table::local_vpath(&current_dir.join(&file.name)) else {
                continue;
            };
            // Known from the listing, no I/O. Only used to make the
            // recursive hint line honest.
            has_directory_target |= file.kind == duet_types::EntryKind::Directory;
            targets.push(vpath);
        }
        if targets.is_empty() {
            window.push_notification(toast::warning(NOT_UTF8), cx);
            return;
        }

        let listed = crate::as_shown::listed(&chosen.files, &current_dir);
        let as_shown = AsShown::new(Arc::new(listed), Act::ChangeAttributes);
        let single_name = (targets.len() == 1).then(|| names[0].clone());
        if targets.len() > 1 {
            self.show_attributes_dialog(
                targets,
                single_name,
                has_directory_target,
                None,
                flat,
                as_shown,
                chosen.why(),
                window,
                cx,
            );
            return;
        }

        let why = chosen.why();
        let target = targets[0].clone();
        let shown = ShownThen::of(self, &source_table, window, cx);
        let seq = self.prepare_dialog(shown, single_name.clone(), cx);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tokio_handle.spawn(async move {
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            // `follow_symlinks: false`: a cursor parked on a symlink should
            // show the link's *own* attributes, matching what the panel row
            // beside it already reports.
            let prefill = fs
                .stat(&target, false)
                .await
                .ok()
                .map(|meta| AttributesPrefill {
                    mode: meta.mode,
                    modified_secs: meta.modified.map(|t| t.secs),
                    accessed_secs: meta.accessed.map(|t| t.secs),
                });
            let _ = tx.send(prefill);
        });
        let weak_workspace = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                // A failed `stat` (or a dropped sender during runtime
                // shutdown) degrades to "no pre-fill" -- four blank fields,
                // every one of which means "leave unchanged". Never a
                // silently swallowed Ctrl+A.
                let prefill = rx.await.unwrap_or(None);
                let _ = weak_workspace.update_in(cx, |this: &mut Workspace, window, cx| {
                    let Some(shown) = this.take_prepared(seq, cx) else {
                        return;
                    };
                    if !this.dialog_still_fits(&shown, window, cx) {
                        return;
                    }
                    this.show_attributes_dialog(
                        targets,
                        single_name,
                        has_directory_target,
                        prefill,
                        flat,
                        as_shown,
                        why,
                        window,
                        cx,
                    );
                    if let Some(dialog) = this.attributes_dialog.clone() {
                        dialog.update(cx, |dialog, cx| {
                            if shown.early_enter {
                                dialog.ignore_early_enter(cx);
                            } else if shown.is_late(cx) {
                                dialog.hold_enter(cx);
                            }
                        });
                    }
                });
            })
            .detach();
    }

    /// Constructs, stores and focuses the attributes dialog --
    /// [`Self::open_attributes_dialog`]'s one "actually show it" path,
    /// reachable both synchronously (a multi-selection, nothing to
    /// pre-fill) and from its spawned `stat` continuation. Captures the
    /// focus to restore here rather than in `open_attributes_dialog`, for
    /// the same reason `show_delete_dialog` does: the paths that never show
    /// a dialog never take focus away, so they have nothing to restore.
    #[allow(clippy::too_many_arguments)]
    fn show_attributes_dialog(
        &mut self,
        targets: Vec<VPath>,
        single_name: Option<String>,
        has_directory_target: bool,
        prefill: Option<AttributesPrefill>,
        flat: Option<crate::flat_source::FlatSource>,
        shown: AsShown,
        why: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.a_dialog_is_open() {
            return;
        }
        self.attributes_dialog_previous_focus = window.focused(cx);
        let workspace = cx.entity().downgrade();
        let tokio_handle = self.tokio_handle.clone();
        let queue = self.queue.clone();
        let state_dir = self.state_dir.clone();
        let conflict_resolver: Arc<dyn ConflictResolver> = self.conflict_resolver.clone();
        let state = cx.new(|cx| {
            let mut state = AttributesDialogState::new(
                targets,
                single_name,
                has_directory_target,
                prefill,
                workspace,
                tokio_handle,
                queue,
                state_dir,
                conflict_resolver,
                window,
                cx,
            );
            state.set_flat_source(flat);
            state.set_shown(shown);
            state.set_why(why);
            state
        });
        self.show_dialog(|ws| &mut ws.attributes_dialog, state, cx);
    }

    pub(crate) fn close_attributes_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        give_up_planning(self.attributes_dialog.take(), cx);
        if let Some(handle) = self.attributes_dialog_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    pub(crate) fn close_attributes_dialog_deferred(&mut self, cx: &mut Context<Self>) {
        self.attributes_dialog = None;
        self.pending_focus_restore = self.attributes_dialog_previous_focus.take();
        cx.notify();
    }

    /// Closes T-5.2.5's recovery dialog -- Escape's path, and the one every
    /// resume/discard success path also uses directly (see `crate::
    /// recovery_dialog`'s module doc comment for why that dialog's own
    /// async continuations always have a live `&mut Window` by the time
    /// they'd call this, unlike every sibling dialog's `cx.spawn`-based
    /// continuations). There is deliberately no `close_recovery_dialog_
    /// deferred`: nothing in this dialog ever needs one.
    pub(crate) fn close_recovery_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.recovery_dialog = None;
        if let Some(handle) = self.recovery_dialog_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// `trash.open_browser` (`Alt+T`, or the palette): opens T-5.3.2
    /// phase 2's browser at once, in its "Reading the trash…" state, and
    /// scans the real trash (`duet_ops::list_trash_entries`) off the UI
    /// thread to fill it in. See `crate::trash_dialog`'s module doc
    /// comment for why this is asynchronous and for why an empty scan
    /// still shows the dialog ("Trash is empty").
    ///
    /// A no-op if the dialog is already open. `$XDG_DATA_HOME` that can't
    /// be resolved, or a scan that fails, is a toast (the dialog closes
    /// again on a failed scan); a result that arrives after the user
    /// closed the dialog is dropped.
    fn open_trash_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_key_refused(window, cx) {
            return;
        }
        let xdg_data_home = match duet_config::paths::xdg_data_home() {
            Ok(dir) => dir,
            Err(err) => {
                window
                    .push_notification(toast::error(format!("Can't locate the trash: {err}")), cx);
                return;
            }
        };
        let dialog = self.show_trash_dialog(window, cx);

        let (tx, rx) = tokio::sync::oneshot::channel();
        let mounts = self.trash_mount_scan.clone();
        #[cfg(test)]
        let gate = self.trash_scan_gate.clone();
        self.tokio_handle.spawn(async move {
            #[cfg(test)]
            if let Some(gate) = gate {
                gate.acquire().await.expect("never closed").forget();
            }
            let result = list_trash_with_mounts(&xdg_data_home, &mounts);
            let _ = tx.send(result);
        });
        let weak_workspace = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let outcome = rx.await;
                let _ = weak_workspace.update_in(cx, |this: &mut Workspace, window, cx| {
                    #[cfg(test)]
                    {
                        this.trash_scan_answers += 1;
                    }
                    if this.trash_dialog.as_ref() != Some(&dialog) {
                        return; // closed (or reopened) while scanning
                    }
                    let message = match outcome {
                        Ok(Ok(listing)) => {
                            let unreadable = listing
                                .unreadable
                                .iter()
                                .map(crate::trash_dialog::trash_read_error)
                                .collect();
                            dialog.update(cx, |dialog, cx| {
                                dialog.finish_loading(listing.entries, unreadable, cx)
                            });
                            return;
                        }
                        Ok(Err(err)) => crate::trash_dialog::trash_read_error(&err),
                        Err(_) => "Couldn't read the trash. Try again.".to_string(),
                    };
                    this.close_trash_dialog(window, cx);
                    this.push_pending_notice(NoticeLevel::Error, message, cx);
                });
            })
            .detach();
    }

    /// Constructs, stores and focuses the trash dialog in its loading
    /// state -- [`Self::open_trash_dialog`]'s "show it" half.
    fn show_trash_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TrashDialogState> {
        self.trash_dialog_previous_focus = window.focused(cx);
        let workspace = cx.entity().downgrade();
        let tokio_handle = self.tokio_handle.clone();
        let queue = self.queue.clone();
        let state_dir = self.state_dir.clone();
        let conflict_resolver: Arc<dyn ConflictResolver> = self.conflict_resolver.clone();
        let state = cx.new(|cx| {
            TrashDialogState::new(
                None,
                workspace,
                tokio_handle,
                queue,
                state_dir,
                conflict_resolver,
                window,
                cx,
            )
        });
        self.show_dialog(|ws| &mut ws.trash_dialog, state.clone(), cx);
        state
    }

    /// Closes T-5.3.2 phase 2's trash browser -- Escape's path. There is
    /// deliberately no `close_trash_dialog_deferred`; see
    /// `crate::trash_dialog`'s module doc comment for why nothing in that
    /// dialog ever needs one.
    pub(crate) fn close_trash_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trash_dialog = None;
        if let Some(handle) = self.trash_dialog_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// Alt+F7 (`tool.search`): opens the Find Files dialog over the
    /// focused panel, its *Search in* field set to that panel's folder and
    /// everything else as the last search left it. A no-op if it is
    /// already open. See `crate::search_dialog`.
    fn open_search_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_key_refused(window, cx) {
            return;
        }
        let side = self.focused_panel_side(window, cx);
        let Some(base) = self.require_local(side, LocalAction::Search, window, cx) else {
            return;
        };
        self.search_target_side = side;
        self.search_dialog_previous_focus = window.focused(cx);
        let memory = self.search_memory.clone();
        let workspace = cx.entity().downgrade();
        let runtime = self.tokio_handle.clone();
        let state =
            cx.new(|cx| SearchDialogState::new(memory, base, runtime, workspace, window, cx));
        self.show_dialog(|ws| &mut ws.search_dialog, state, cx);
    }

    /// Closes the Find Files dialog (Escape with no search running),
    /// stopping any search and remembering `memory` -- its fields, which
    /// the dialog passes in because it is mid-update when it calls this
    /// and cannot be read -- and gives the focus back to where it was.
    pub(crate) fn close_search_dialog(
        &mut self,
        memory: SearchMemory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous_focus = self.search_dialog_previous_focus.take();
        self.dismiss_search_dialog(memory);
        if let Some(handle) = previous_focus {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// [`Self::close_search_dialog`] for a click outside the dialog, the
    /// one close path that does not start inside it.
    fn close_search_dialog_from_outside(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The viewer covers the dialog (F3 on a result).
        let (Some(dialog), None) = (&self.search_dialog, &self.viewer) else {
            return;
        };
        let memory = dialog.read(cx).memory(cx);
        self.close_search_dialog(memory, window, cx);
    }

    /// Drops the dialog (which cancels its search), keeping `memory`.
    fn dismiss_search_dialog(&mut self, memory: SearchMemory) {
        self.search_dialog = None;
        self.search_dialog_previous_focus = None;
        self.search_memory = memory;
    }

    /// The panel the search dialog acts on.
    fn search_target_panel(&self) -> Entity<Panel> {
        match self.search_target_side {
            PanelSide::Left => self.left_panel.clone(),
            PanelSide::Right => self.right_panel.clone(),
        }
    }

    /// Alt+L in the dialog ("feed to panel"): closes it and shows
    /// `model` -- named relative to `root` -- as a synthetic listing in
    /// the panel it was opened from (`Panel::feed_listing`, which also
    /// focuses that panel). A quick view on that side is closed first: the
    /// results are meant to be seen.
    pub(crate) fn feed_search_results(
        &mut self,
        memory: SearchMemory,
        root: PathBuf,
        label: String,
        model: duet_index::DirectoryModel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_search_dialog(memory);
        if self.quick_view_on(self.search_target_side).is_some() {
            self.toggle_quick_view(window, cx);
        }
        let panel = self.search_target_panel();
        panel.update(cx, |panel, cx| {
            panel.feed_listing(root, label, model, window, cx)
        });
        cx.notify();
    }

    /// Enter on a search result ("go to file"): closes the dialog and
    /// opens the result's folder in the panel it was opened from, with the
    /// cursor on the result, which may be in an archive.
    pub(crate) fn go_to_search_result(
        &mut self,
        memory: SearchMemory,
        found: &PanelLocation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_search_dialog(memory);
        let (Some(mut folder), Some(mut name)) = (found.parent(), found.entry_key()) else {
            return;
        };
        // Such a folder can't be listed: to it, in the one it is in.
        if let Some((above, broken)) = folder.up_to_valid() {
            let message = crate::file_table::refused_folder(crate::entry_key::listed_name(&broken));
            #[cfg(test)]
            self.told.push(message.clone());
            window.push_notification(toast::warning(message), cx);
            (folder, name) = (above, broken);
        }
        self.search_target_panel().update(cx, |panel, cx| {
            panel.go_to_found(folder, name, window, cx);
        });
        cx.notify();
    }

    /// Whether the search dialog has nothing above it. What it was asked for
    /// and took a while must not take the keyboard from there.
    pub(crate) fn search_dialog_is_on_top(&self) -> bool {
        !self.another_dialog_is_open() && !self.an_overlay_is_open()
    }

    /// How the panel the dialog acts on sorts.
    pub(crate) fn search_target_sort(&self, cx: &App) -> duet_index::SortOptions {
        let table = self.search_target_panel().read(cx).active_table().read(cx);
        table.state().read(cx).delegate().model().sort_options()
    }

    /// F3 on a search result: the viewer opens over the dialog, which is
    /// there again when it closes. `false` if something else is above it.
    pub(crate) fn view_search_result(
        &mut self,
        place: crate::viewer::ViewPlace,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let free = self.search_dialog_is_on_top();
        if free {
            self.show_viewer(place, vec![name], 0, self.search_target_side, window, cx);
        }
        free
    }

    /// [`crate::copy_move_dialog::CopyMoveDialogState::try_complete_destination`]'s
    /// "does `parent` match either panel's already-loaded directory" half
    /// -- see that method's own doc comment for the full picture (T-5.2.1's
    /// deliberately narrow Tab-completion). The actual name-matching logic
    /// (`complete_against_model`) is factored into `copy_move_dialog` so
    /// it stays unit-testable against a plain `DirectoryModel`, with no
    /// live `Workspace`/panel needed.
    pub(crate) fn completion_candidate(
        &self,
        parent: &Path,
        prefix: &str,
        cx: &App,
    ) -> Option<String> {
        for panel in [&self.left_panel, &self.right_panel] {
            let table_entity = panel.read(cx).active_table();
            let table = table_entity.read(cx);
            if table.local_dir() == Some(parent) {
                let model = table.state().read(cx).delegate().model();
                return crate::copy_move_dialog::complete_against_model(model, parent, prefix);
            }
        }
        None
    }

    /// T-4.3.4: one panel header, in whichever face applies -- the editing
    /// [`crate::path_bar::PathBarState`] if it is open on this side, else
    /// the breadcrumb whose segments navigate the panel and whose empty
    /// area (or pencil) opens the editor. See `crate::path_bar`.
    fn panel_header(
        &self,
        side: PanelSide,
        header: PanelHeader,
        tokens: &TokenPalette,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        if let Some(bar) = &self.path_bar
            && bar.read(cx).side() == side
        {
            return bar.clone().into_any_element();
        }
        let weak = cx.entity().downgrade();
        let on_segment: crate::path_bar::SegmentHandler = Rc::new({
            let weak = weak.clone();
            move |target, window, cx| {
                let target = target.clone();
                let _ = weak.update(cx, |this, cx| {
                    this.navigate_panel_to_path(side, target, window, cx);
                });
            }
        });
        let on_edit: crate::path_bar::EditHandler = Rc::new(move |window, cx| {
            let _ = weak.update(cx, |this, cx| this.open_path_bar(side, window, cx));
        });
        // The table is as wide as the header, and measured in every view.
        // Before the first frame half the window will do.
        let width = header
            .width
            .unwrap_or_else(|| f32::from(window.viewport_size().width) / 2.);
        // `panel_chrome`'s `px_2`.
        let available = width - f32::from(window.rem_size());
        let mut crumbs = self.crumbs.borrow_mut();
        let kept = match side {
            PanelSide::Left => &mut crumbs[0],
            PanelSide::Right => &mut crumbs[1],
        };
        let crumbs =
            crate::path_bar::Crumbs::of(kept, header.location, header.fed, available, window);
        crate::path_bar::breadcrumb_header(side, crumbs, tokens, on_segment, on_edit)
            .into_any_element()
    }

    /// `Ctrl+L` (`GotoPath`) or a click on the header: opens `side`'s path
    /// bar for editing, pre-filled with its current directory. Opening the
    /// other panel's bar while one is open moves the editor there (the
    /// original previous-focus is kept, so `Esc` still lands where the
    /// user started). This side's bar, if already open, gets the focus and
    /// its text selected.
    pub(crate) fn open_path_bar(
        &mut self,
        side: PanelSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(bar) = &self.path_bar
            && bar.read(cx).side() == side
        {
            bar.update(cx, |bar, cx| bar.focus_and_select(window, cx));
            return;
        }
        // Switching sides keeps the *original* previous focus, so `Esc`
        // still lands where the user started.
        let previous_focus = if self.path_bar.take().is_some() {
            self.path_bar_previous_focus.take()
        } else {
            window.focused(cx)
        };
        self.path_bar_previous_focus = previous_focus;
        let current = self.panel_location(side, cx).clone();
        let workspace = cx.entity().downgrade();
        let tokio_handle = self.tokio_handle.clone();
        let bar = cx.new(|cx| {
            crate::path_bar::PathBarState::new(side, current, workspace, tokio_handle, window, cx)
        });
        self.path_bar = Some(bar);
        cx.notify();
    }

    /// Closes the path bar (Enter, Esc, or a completed navigation) and
    /// hands focus back to whatever had it before it opened.
    pub(crate) fn close_path_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.path_bar = None;
        if let Some(handle) = self.path_bar_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// Whether `bar` is the path bar on the screen.
    pub(crate) fn shows_path_bar(&self, bar: &Entity<crate::path_bar::PathBarState>) -> bool {
        self.path_bar.as_ref() == Some(bar)
    }

    /// The path bar is open for as long as the user is at it. It goes when
    /// a panel or the command line takes the focus, and when its panel has
    /// gone elsewhere. (Another window in front, or a menu above it, is not
    /// leaving it.)
    fn let_path_bar_go(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bar) = &self.path_bar else {
            return;
        };
        let bar = bar.read(cx);
        if self.panel_side_with_focus(window, cx).is_some()
            || self.command_line.focus_handle(cx).is_focused(window)
        {
            // Who has the focus keeps it.
            self.path_bar = None;
            self.path_bar_previous_focus = None;
            return;
        }
        let moved = self.panel_location(bar.side(), cx) != bar.opened_at();
        if moved && !bar.is_awaiting() && bar.is_focused(window, cx) {
            self.close_path_bar(window, cx);
        }
    }

    /// Navigates `side`'s active tab to `dir` -- the same in-place
    /// navigation (history entry, locked-tab redirect, quick-search
    /// invalidation) any other "go to this directory" gesture uses.
    pub(crate) fn navigate_panel_to_path(
        &mut self,
        side: PanelSide,
        dir: impl Into<PanelLocation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = match side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let table = panel.read(cx).active_table().clone();
        table.update(cx, |table, cx| table.navigate_to_path(dir, window, cx));
    }

    /// Takes `side`'s panel where `path` leads: a folder on disk, an
    /// archive, or a folder inside one (the hotlist, `cd`). Says so when it
    /// leads nowhere. `then` hears, always, whether the panel in use now
    /// shows it: not when it failed or was given up, nor when the user has
    /// gone to another panel or tab meanwhile.
    pub(crate) fn go_to_typed_path(
        &mut self,
        side: PanelSide,
        path: PathBuf,
        then: impl FnOnce(bool, &mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let table = self.table_on(side, cx);
        // A locked tab stays, and what it leads to opens in a new tab.
        let locked = table.read(cx).is_locked();
        let weak = cx.weak_entity();
        let shown = path.clone();
        self.open_typed_path(
            side,
            path,
            Box::new(move |result, window, cx| {
                let there = weak.update(cx, |this, cx| match result {
                    Ok(()) => this.shows(side, &table, cx),
                    Err(err) => {
                        if let Some(message) = not_a_folder(&err, &shown) {
                            this.push_pending_notice(NoticeLevel::Error, message, cx);
                        }
                        false
                    }
                });
                let there = there.unwrap_or(false);
                if !(there && locked) {
                    then(there, window, cx);
                    return;
                }
                let tab = async move |cx: &mut gpui::AsyncWindowContext| {
                    let there = Self::new_tab_arrived(&weak, side, &table, cx).await;
                    let _ = cx.update(|window, cx| then(there, window, cx));
                };
                window.spawn(cx, tab).detach();
            }),
            window,
            cx,
        );
    }

    /// Whether `table` is what the user looks at: the shown tab of the panel
    /// in use, which is `side`'s.
    fn shows(&self, side: PanelSide, table: &Entity<FileTable>, cx: &App) -> bool {
        self.active_side(cx) == side && self.table_on(side, cx) == *table
    }

    /// Waits for the tab that a `locked` one was just told to open in its
    /// place, and for the archive that one may be opening. `false` if it
    /// does not come, does not get there, or the user has gone elsewhere.
    async fn new_tab_arrived(
        this: &gpui::WeakEntity<Self>,
        side: PanelSide,
        locked: &Entity<FileTable>,
        cx: &mut gpui::AsyncWindowContext,
    ) -> bool {
        const LOOK_EVERY: Duration = Duration::from_millis(20);
        /// The tab itself comes with the next task the window runs.
        const TAB_WITHIN: Duration = Duration::from_secs(1);
        let mut waited = Duration::ZERO;
        let (mut tab, mut was_opening) = (None, false);
        loop {
            let step = this.update(cx, |this, cx| {
                if tab.is_none() && this.shows(side, locked, cx) {
                    return (waited >= TAB_WITHIN).then_some(false);
                }
                let tab = tab.get_or_insert_with(|| this.table_on(side, cx));
                if !this.shows(side, tab, cx) {
                    return Some(false);
                }
                let table = tab.read(cx);
                if table.is_opening() {
                    was_opening = true;
                    return None;
                }
                // Not opened: it shows the folder the archive is in.
                Some(!was_opening || table.location().is_virtual())
            });
            match step {
                Ok(Some(there)) => return there,
                Ok(None) => {}
                Err(_) => return false,
            }
            cx.background_executor().timer(LOOK_EVERY).await;
            waited += LOOK_EVERY;
        }
    }

    /// Whether `side`'s footer says that something is being opened there;
    /// `None` when nothing is.
    pub(crate) fn opening_is_shown(&self, side: PanelSide, cx: &App) -> Option<bool> {
        let table = self.table_on(side, cx).read(cx);
        table.is_opening().then(|| !table.is_leaving())
    }

    /// Esc in the path bar while the archive it asked for is being opened.
    pub(crate) fn cancel_opening(&mut self, side: PanelSide, cx: &mut Context<Self>) {
        let panel = match side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let table = panel.read(cx).active_table().clone();
        table.update(cx, |table, cx| table.cancel_opening(cx));
    }

    /// [`Self::go_to_typed_path`] for a caller that says itself how it went.
    pub(crate) fn open_typed_path(
        &mut self,
        side: PanelSide,
        path: PathBuf,
        after: file_table::AfterOpening,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = match side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let table = panel.read(cx).active_table().clone();
        table.update(cx, |table, cx| {
            table.go_to_typed_path(path, after, window, cx);
        });
    }

    /// `Ctrl+O` (`OpenOperationManager`, T-5.2.2, FR-OPS-02/03): opens the
    /// expandable operation manager overlay listing every T-5.1.13 queue
    /// job (`self.queue.snapshot()`, read directly by the overlay itself
    /// once open) with live progress and per-job pause/resume/cancel --
    /// see `crate::operation_manager`'s module doc comment for the
    /// overlay's own architecture. A no-op if already open, mirroring
    /// every other overlay's "reopening shouldn't stack a second one"
    /// convention (`open_hotlist_for_panel`/`open_command_palette`/
    /// `open_copy_move_dialog`).
    pub(crate) fn open_operation_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // It lies over a dialog the user fills in, but under these.
        if self.operation_manager.is_some()
            || self.job_report_dialog.is_some()
            || self.conflict_dialog.is_some()
            || self.recovery_dialog.is_some()
            || self.trash_dialog.is_some()
        {
            return;
        }

        self.operation_manager_previous_focus = window.focused(cx);
        let weak_workspace = cx.entity().downgrade();
        let queue = self.queue.clone();
        let state = cx.new(|cx| OperationManagerState::new(weak_workspace, queue, cx));
        let handle = state.read(cx).focus_handle(cx);
        window.focus(&handle);
        self.operation_manager = Some(state);
        cx.notify();
    }

    /// Closes the operation manager overlay (Escape, or a click outside
    /// it) and restores keyboard focus to whatever had it before it
    /// opened. Mirrors `close_hotlist`/`close_copy_move_dialog` exactly --
    /// always has a live `Window` (nothing about closing this overlay
    /// needs the deferred, no-`Window` path `close_copy_move_dialog_
    /// deferred` exists for).
    pub(crate) fn close_operation_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.operation_manager = None;
        if let Some(handle) = self.operation_manager_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// T-5.2.4 (`ops.queue.show_errors`): opens the error/skip report for
    /// an already-finished `job` -- this task's own AC, "a job with 50
    /// permission errors ends with an actionable list, not 50 dialogs."
    /// Called only from `crate::operation_manager`'s Enter/`O` handler,
    /// which has already established that `job` is `Terminal` and that its
    /// report has something in it.
    ///
    /// **Opening the report closes the operation manager underneath it**
    /// -- a "drill down, replacing the view" feel rather than a stacked
    /// one. See `crate::job_report_dialog`'s module doc comment for the
    /// full disclosed reasoning (two stacked backdrops darken the
    /// workspace twice over, and the manager's window-wide
    /// `.on_mouse_down_out` would close it on the first click into this
    /// dialog anyway, stranding a saved focus handle). The manager's own
    /// saved previous focus is *inherited* rather than dropped, so Escape
    /// here lands back on the panel Ctrl+O was pressed in.
    ///
    /// A no-op, silently, if a report is already open -- the same
    /// "reopening shouldn't stack a second one" convention every sibling
    /// overlay follows.
    pub(crate) fn open_job_report_dialog(
        &mut self,
        job: duet_ops::Job,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.job_report_dialog.is_some() {
            return;
        }
        // Fully qualified rather than imported at the top of this file:
        // `workspace.rs`'s non-test code inspects a `JobState` in exactly
        // this one place (everywhere else it goes through
        // `crate::operation_manager`), and a bare `use` would be a
        // near-unused import -- see the test module's own note on the
        // same type.
        let duet_ops::JobState::Terminal { report, .. } = job.state else {
            return;
        };

        self.job_report_dialog_previous_focus = self
            .operation_manager_previous_focus
            .take()
            .or_else(|| window.focused(cx));
        self.operation_manager = None;

        let workspace = cx.entity().downgrade();
        let tokio_handle = self.tokio_handle.clone();
        let queue = self.queue.clone();
        let state_dir = self.state_dir.clone();
        let conflict_resolver: Arc<dyn ConflictResolver> = self.conflict_resolver.clone();
        let state = cx.new(|cx| {
            JobReportDialogState::new(
                job.kind,
                job.plan,
                report,
                workspace,
                tokio_handle,
                queue,
                state_dir,
                conflict_resolver,
                window,
                cx,
            )
        });
        self.job_report_dialog = Some(state);
        cx.notify();
    }

    /// Mirrors `close_delete_dialog` exactly -- always has a live
    /// `Window`.
    pub(crate) fn close_job_report_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        give_up_planning(self.job_report_dialog.take(), cx);
        if let Some(handle) = self.job_report_dialog_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// The one close path with no live `Window` --
    /// `JobReportDialogState::rerun`'s async enqueue success callback.
    /// Mirrors `close_delete_dialog_deferred` exactly; see
    /// `pending_focus_restore`'s doc comment for why the actual
    /// `window.focus` call happens on `Self::render`'s next pass instead.
    pub(crate) fn close_job_report_dialog_deferred(&mut self, cx: &mut Context<Self>) {
        self.job_report_dialog = None;
        self.pending_focus_restore = self.job_report_dialog_previous_focus.take();
        cx.notify();
    }

    /// Constructs a fresh [`ConflictDialogState`] entity for `request` and
    /// stores it as `self.conflict_dialog` -- the one piece of
    /// construction logic [`Self::open_conflict_dialog_deferred`] (no live
    /// `Window`) and [`Self::close_conflict_dialog`] (advancing to the
    /// next queued conflict, which *does* have one) both need. Doesn't
    /// touch focus itself -- callers differ on whether they can move focus
    /// immediately (a live `Window`) or must defer it
    /// (`pending_conflict_focus`), so that's left to them.
    fn spawn_conflict_dialog_entity(
        &mut self,
        request: ConflictRequest,
        cx: &mut Context<Self>,
    ) -> Entity<ConflictDialogState> {
        let workspace = cx.entity().downgrade();
        let tokio_handle = self.tokio_handle.clone();
        let state = cx.new(|cx| {
            ConflictDialogState::new(
                request.prompt,
                request.response_tx,
                workspace,
                tokio_handle,
                cx,
            )
        });
        self.conflict_dialog = Some(state.clone());
        state
    }

    /// T-5.2.3: the sole handler for the conflict-request consumer loop
    /// (`Self::new`) -- called with no live `Window` (see that field's own
    /// doc comment on `pending_conflict_focus`). Opens `request`
    /// immediately if no conflict dialog is already showing (deferring
    /// the actual `window.focus` call to `Self::render`'s next pass via
    /// `pending_conflict_focus`), or queues it in
    /// `pending_conflict_requests` otherwise -- see that field's own doc
    /// comment for why a second, concurrent conflict can't simply be
    /// dropped.
    fn open_conflict_dialog_deferred(&mut self, request: ConflictRequest, cx: &mut Context<Self>) {
        if self.conflict_dialog.is_some() {
            self.pending_conflict_requests.push_back(request);
            cx.notify();
            return;
        }
        let state = self.spawn_conflict_dialog_entity(request, cx);
        let handle = state.read(cx).focus_handle(cx);
        self.pending_conflict_focus = Some(handle);
        cx.notify();
    }

    /// Closes the conflict dialog (called from [`ConflictDialogState`]
    /// itself, once it has sent its one answer -- always has a live
    /// `Window`, unlike the open path above). If another conflict was
    /// already waiting (`pending_conflict_requests`), immediately opens
    /// and focuses it -- no need to defer via `pending_conflict_focus`
    /// here, since this call site already has a `Window`. Otherwise
    /// restores focus to whatever had it before the *first* conflict
    /// dialog in this burst took over (`conflict_dialog_previous_focus`,
    /// captured by `Self::render`'s `pending_conflict_focus` drain -- see
    /// that field's own doc comment for why capture happens there rather
    /// than at open time).
    pub(crate) fn close_conflict_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.conflict_dialog = None;
        if let Some(request) = self.pending_conflict_requests.pop_front() {
            let state = self.spawn_conflict_dialog_entity(request, cx);
            let handle = state.read(cx).focus_handle(cx);
            window.focus(&handle);
        } else if let Some(handle) = self.conflict_dialog_previous_focus.take() {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// A single job's latest T-5.1.11 progress sample, if any has landed
    /// yet -- see `job_progress`'s own doc comment. `None` covers both
    /// "not currently `Running`/`Paused`" and the real window between
    /// `JobEvent::Started` and that job's first 100 ms sample;
    /// `crate::operation_manager` treats both the same way ("no progress
    /// data yet") since there is nothing to synthesize for either.
    pub(crate) fn job_progress_snapshot(&self, id: JobId) -> Option<ProgressSnapshot> {
        self.job_progress.get(&id).copied()
    }

    /// `appearance.reduce_motion` (read at startup): the operation
    /// manager keeps its indeterminate bar still when set.
    pub(crate) fn reduce_motion(&self) -> bool {
        self.reduce_motion
    }

    /// `JobEvent::QueuePausedForSpace` (FR-OPS-02, T-5.1.10): records the
    /// pause and shows the generic toast at once, then names the full
    /// filesystem off the UI thread and replaces the toast when the name
    /// comes back. See `crate::space_pause`.
    fn on_queue_paused_for_space(
        &mut self,
        path: Option<VPath>,
        shows_free: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let generation = self.space_pause.begin();
        cx.notify();
        let Some(path) = path else {
            return;
        };
        let lookup = self
            .tokio_handle
            .spawn_blocking(move || crate::space_pause::full_drive(&path));
        cx.spawn(async move |this, cx| {
            let drive = lookup.await.ok();
            let _ = this.update(cx, |this, cx| {
                this.space_pause.resolved(generation, drive, shows_free);
                cx.notify();
            });
        })
        .detach();
    }

    /// `ops.queue.resume_all` (`Shift+R` in the operation manager, or the
    /// palette): releases the queue-wide space pause -- resumes the jobs
    /// the queue paused for space and lets held-back queued jobs start --
    /// and takes the toast and banner down. A job the user paused
    /// themselves stays paused (`QueueManager::resume_queue`).
    pub(crate) fn resume_queue_after_space(&mut self, cx: &mut Context<Self>) {
        // No I/O here: a job `resume_queue` starts is spawned onto the
        // queue's own runtime, which opens its journal there.
        self.queue.resume_queue();
        self.space_pause.clear();
        cx.notify();
    }

    /// The operation manager's banner text while the queue is paused for
    /// space.
    pub(crate) fn space_pause_banner(&self) -> Option<String> {
        self.space_pause.banner_text()
    }

    /// The operation tray's own aggregate line (T-5.2.2, FR-OPS-02), shown
    /// at the end of the command line's row. `None`
    /// renders nothing at all -- see [`crate::operation_manager::
    /// tray_summary`]'s own doc comment for the full aggregation rule
    /// and why "nothing," not a "0 operations" placeholder, is this
    /// task's own reading of "unobtrusive." `self.queue.snapshot()` is
    /// the same `O(job count)` call the operation manager itself makes on
    /// every render -- no separate aggregate is cached here, so there is
    /// nothing that could drift out of sync with the queue's own truth.
    pub(crate) fn operations_tray_text(&self, with_speed: bool) -> Option<String> {
        let jobs = self.queue.snapshot();
        crate::operation_manager::tray_summary(&jobs, &self.job_progress, with_speed)
    }

    fn dual_pane(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let tokens = TokenPalette::current(cx);
        let theme = cx.theme();
        // A reasonable initial estimate of the split axis's length; the
        // widget's own canvas-driven `adjust_to_container_size` immediately
        // corrects this to the real measured width (height, when stacked)
        // on first layout and on every subsequent window resize (see
        // `gpui-component-0.5.1/src/resizable/mod.rs`), so this only
        // affects the very first frame before layout has happened.
        let total = match self.orientation {
            PanelOrientation::SideBySide => px(900.),
            PanelOrientation::Stacked => px(600.),
        };
        let ratio = self.effective_ratio();
        let left_w = total * ratio;
        let right_w = total * (1.0 - ratio);

        // FR-NAV-02's "active panel indicated by cursor rendering and
        // header treatment": one rule, [`Self::active_side`], for the
        // header, the border and the cursor (`sync_panel_cursors`), so
        // they always agree. Both panels are real now (T-4.3.2) -- the
        // header/footer text is always the *active tab's* path/stats
        // within whichever panel, since that's the only thing
        // meaningfully "this panel's" state once a panel can hold more
        // than one directory at a time.
        let (left_dir, left_footer) = panel_header_footer(&self.left_panel, cx);
        let (right_dir, right_footer) = panel_header_footer(&self.right_panel, cx);
        let active_side = self.active_side(cx);
        let left_active = active_side == PanelSide::Left;
        let right_active = active_side == PanelSide::Right;
        let left_header = self.panel_header(PanelSide::Left, left_dir, tokens, window, cx);
        let right_header = self.panel_header(PanelSide::Right, right_dir, tokens, window, cx);

        let left_content = match self.quick_view_on(PanelSide::Left) {
            Some(viewer) => {
                quick_view_pane(viewer, window, cx, tokens, theme.border).into_any_element()
            }
            None => panel_view(
                "left",
                &self.left_panel,
                left_header,
                left_footer,
                left_active,
                tokens,
                theme.border,
            )
            .into_any_element(),
        };
        let right_content = match self.quick_view_on(PanelSide::Right) {
            Some(viewer) => {
                quick_view_pane(viewer, window, cx, tokens, theme.border).into_any_element()
            }
            None => panel_view(
                "right",
                &self.right_panel,
                right_header,
                right_footer,
                right_active,
                tokens,
                theme.border,
            )
            .into_any_element(),
        };

        // FR-NAV-01: side by side, or stacked (TC's "Horizontal panels").
        // The left panel is the first one in both: on top when stacked.
        let group = match self.orientation {
            PanelOrientation::SideBySide => h_resizable("workspace-splitter"),
            PanelOrientation::Stacked => v_resizable("workspace-splitter-stacked"),
        };
        group
            .with_state(&self.resizable_state)
            .child(
                resizable_panel()
                    .size(left_w)
                    .size_range(px(160.)..Pixels::MAX)
                    .child(
                        gpui::div()
                            .size_full()
                            .relative()
                            .debug_selector(|| "workspace-left-panel".into())
                            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                                this.focus_side(PanelSide::Left, window, cx);
                            }))
                            .child(left_content)
                            .children(self.drive_menu_anchor(PanelSide::Left, cx)),
                    ),
            )
            .child(
                resizable_panel()
                    .size(right_w)
                    .size_range(px(160.)..Pixels::MAX)
                    .child(
                        gpui::div()
                            .size_full()
                            .relative()
                            .debug_selector(|| "workspace-right-panel".into())
                            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                                this.focus_side(PanelSide::Right, window, cx);
                            }))
                            .child(right_content)
                            .children(self.drive_menu_anchor(PanelSide::Right, cx)),
                    ),
            )
            .on_resize(
                cx.listener(|this, state: &Entity<ResizableState>, _window, cx| {
                    this.sync_ratio_from_drag(state, cx);
                }),
            )
    }

    /// The keyboard to `side`: its files, or the quick view in their place.
    ///
    /// Called for every press in a panel ([`Self::dual_pane`]), before what
    /// is under the pointer hears of it, and so the one rule for what a
    /// click does to the focus: the clicked panel gets it, whichever part
    /// was clicked, unless a field there then takes it. A menu above a
    /// panel is not part of it, and the table's scroll bars and column
    /// edges keep their presses to themselves: the focus stays. A click outside the panels leaves the focus
    /// where it is, which is why the workspace's root element must not be
    /// focusable: it would take the focus from every click that nothing
    /// else wants, and the panels' keys do not work there.
    fn focus_side(&self, side: PanelSide, window: &mut Window, cx: &App) {
        let handle = match self.quick_view_on(side) {
            Some(viewer) => viewer.read(cx).focus_handle(cx),
            None => match side {
                PanelSide::Left => &self.left_panel,
                PanelSide::Right => &self.right_panel,
            }
            .read(cx)
            .active_focus_handle(cx),
        };
        window.focus(&handle);
    }

    /// Nothing on the screen has the focus any more: the active panel gets
    /// it, so that Tab, Esc and the arrows always do something. Not under
    /// a dialog, where they would act on files behind it.
    fn focus_lost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.a_dialog_is_open() && !self.an_overlay_is_open() {
            self.focus_side(self.last_active_side, window, cx);
        }
    }

    /// T-5.3.5: the command line entity.
    fn command_line_row(&self, _cx: &Context<Self>) -> impl IntoElement {
        gpui::div().w_full().child(self.command_line.clone())
    }

    /// Which panel currently holds keyboard focus, if either does.
    fn panel_side_with_focus(&self, window: &Window, cx: &App) -> Option<PanelSide> {
        if self
            .left_panel
            .read(cx)
            .active_focus_handle(cx)
            .is_focused(window)
        {
            Some(PanelSide::Left)
        } else if self
            .right_panel
            .read(cx)
            .active_focus_handle(cx)
            .is_focused(window)
        {
            Some(PanelSide::Right)
        } else {
            None
        }
    }

    /// `Ctrl+Left`/`Ctrl+Right` from a focused panel: TC's
    /// `cm_TransferLeft`/`cm_TransferRight` (see the actions' comment).
    /// With text in the command line TC moves the command-line cursor
    /// instead; Duet's panel cannot reach the line's cursor, so the key
    /// does nothing then (`known_issues.md`).
    fn transfer_to(&mut self, target: PanelSide, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.panel_side_with_focus(window, cx) else {
            cx.propagate();
            return;
        };
        if !self.command_line.read(cx).value(cx).is_empty() {
            return;
        }
        self.transfer_from(source, target, window, cx);
    }

    /// Opens `source`'s transfer directory (`FileTable::transfer_dir`) in
    /// `target`'s visible tab. Focus stays where it is, as in TC.
    fn transfer_from(
        &mut self,
        source: PanelSide,
        target: PanelSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = |side: PanelSide| match side {
            PanelSide::Left => self.left_panel.read(cx).active_table().clone(),
            PanelSide::Right => self.right_panel.read(cx).active_table().clone(),
        };
        let (source_table, target_table) = (panel(source), panel(target));
        if source_table.read(cx).transfers_by_name(cx)
            && source_table.update(cx, |t, cx| t.tell_lossy_names(true, window, cx))
        {
            return;
        }
        let dir = source_table.read(cx).transfer_dir(cx);
        // A running quick search or filter ends, as on any navigation.
        source_table.update(cx, |table, cx| table.exit_quick_search(cx));
        if *target_table.read(cx).location() == dir {
            return;
        }
        target_table.update(cx, |table, cx| table.navigate_to_path(dir, window, cx));
    }

    /// FR-NAV-02: the active panel, as both its chrome (header, border,
    /// background) and its cursor show it. T-4.3.4: while a panel's path
    /// bar is being edited the focus is in the bar, and that panel is the
    /// active one; otherwise it is the panel that last held focus, which
    /// stays active while a dialog, the palette or the command line has
    /// the focus (TC keeps the source panel's cursor and header while its
    /// command line is typed into), so the source of an F5 stays visible
    /// behind the dialog. Called after `render` updates
    /// `last_active_side`.
    fn active_side(&self, cx: &App) -> PanelSide {
        self.path_bar
            .as_ref()
            .map(|bar| bar.read(cx).side())
            .unwrap_or(self.last_active_side)
    }

    /// FR-NAV-02: tells each panel's visible table whether it is the
    /// active panel, which decides whether its cursor row is filled or
    /// framed ([`Self::active_side`]). Only each panel's visible tab is
    /// told; a hidden tab keeps the value it had when it was last shown,
    /// and is corrected on the first frame it is visible again, before
    /// its rows are drawn (this runs in the workspace's `render`, ahead
    /// of the panels').
    fn sync_panel_cursors(&self, cx: &mut Context<Self>) {
        let active_side = self.active_side(cx);
        for (side, panel) in [
            (PanelSide::Left, &self.left_panel),
            (PanelSide::Right, &self.right_panel),
        ] {
            let table = panel.read(cx).active_table().clone();
            table.update(cx, |table, cx| {
                table.set_panel_active(side == active_side, cx)
            });
        }
    }

    /// T-5.3.5: what the command line runs in and inserts from -- the last
    /// active panel's side, location and cursor entry name.
    pub(crate) fn command_line_context(
        &self,
        cx: &App,
    ) -> (PanelSide, PanelLocation, Option<String>) {
        let panel = match self.last_active_side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let table = panel.read(cx).active_table().read(cx);
        (
            self.last_active_side,
            table.location().clone(),
            table.cursor_entry_name(cx),
        )
    }

    /// The reread after a finished job (T-5.2.1): both panels, on the next
    /// frame, keeping the selection only if
    /// `selection.restore_selection_after_operation` says so (FR-SEL-04).
    fn request_panel_refresh_after_job(&mut self) {
        self.pending_panel_refresh = true;
        self.pending_refresh_keeps_selection |= self.restore_selection_after_operation;
    }

    /// Both panels reread on the next frame (a command, like a finished
    /// job, may have changed either directory), keeping their selection.
    pub(crate) fn request_panel_refresh(&mut self, cx: &mut Context<Self>) {
        self.pending_panel_refresh = true;
        self.pending_refresh_keeps_selection = true;
        cx.notify();
    }

    /// Focus back to the last active panel (Esc in an empty command line).
    pub(crate) fn focus_active_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = match self.last_active_side {
            PanelSide::Left => &self.left_panel,
            PanelSide::Right => &self.right_panel,
        };
        let handle = panel.read(cx).active_focus_handle(cx);
        window.focus(&handle);
    }

    /// `cmdline.insert_name` / `cmdline.insert_path` (Ctrl+Enter /
    /// Ctrl+Shift+Enter): the cursor entry's name or full path, shell-
    /// quoted, appended to the command line; always the path while a `cd` is
    /// on its way. Focus stays where it is, as
    /// in TC -- the user is either typing a command or picking files.
    pub(crate) fn insert_cursor_name_into_command_line(
        &mut self,
        full_path: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (side, _, name) = self.command_line_context(cx);
        let table = self.table_on(side, cx);
        let line = self.command_line.read(cx);
        let elsewhere = line.may_run_elsewhere();
        // While a `cd` is on its way the panel's keys do nothing, but into a
        // line being typed a name goes, with its folder (below).
        let typing = elsewhere && line.has_focus(window, cx);
        if !(typing && table.read(cx).is_leaving())
            && table.update(cx, |table, cx| table.tell_still_reading(window, cx))
        {
            return;
        }
        if table.update(cx, |t, cx| t.tell_lossy_names(true, window, cx)) {
            return;
        }
        let Some(name) = name else {
            return;
        };
        let Some(dir) = self.require_local(side, LocalAction::InsertName, window, cx) else {
            return;
        };
        // The name alone would be another file where the line runs.
        let full_path = full_path || elsewhere;
        let text = if full_path {
            let Some(path) = dir.join(&name).to_str().map(str::to_string) else {
                window.push_notification(toast::warning(NOT_UTF8), cx);
                return;
            };
            path
        } else {
            name
        };
        let quoted = crate::command_line::shell_quote(&text);
        self.command_line
            .update(cx, |cl, cx| cl.append_token(&quoted, window, cx));
    }

    /// `Alt+F8` (`cmdline.history`): focus the command line and recall the
    /// newest entry -- TC's way into the command line's history.
    fn focus_command_line(&mut self, recall: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_covered() {
            return;
        }
        self.command_line.update(cx, |cl, cx| {
            cl.focus(window, cx);
            if recall {
                cl.history_prev(window, cx);
            }
        });
    }

    /// `Ctrl+`` (`cmdline.focus` as a toggle, Appendix A.4): into the
    /// command line when a panel has focus, back to the last-active panel
    /// when the command line has it. No recall, no text change -- the
    /// keyboard-only counterpart of clicking the field.
    fn toggle_command_line_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_covered() {
            return;
        }
        let in_command_line = self
            .command_line
            .read(cx)
            .focus_handle(cx)
            .contains_focused(window, cx);
        if in_command_line {
            self.focus_active_panel(window, cx);
        } else {
            self.focus_command_line(false, window, cx);
        }
    }

    fn function_key_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let tokens = TokenPalette::current(cx);
        // Equal shares, but none narrower than its text: the last keys go
        // where there is no room for all.
        let keys =
            whole_items_line(px(26.))
                .w_full()
                .gap_x_px()
                .children(self.function_keys.iter().map(|slot| {
                    let key = slot.key;
                    h_flex()
                        .debug_selector(move || format!("function-key-{key}"))
                        .h_full()
                        .flex_1()
                        .px_1()
                        .whitespace_nowrap()
                        .justify_center()
                        .items_center()
                        .gap_1()
                        .child(
                            gpui::div()
                                .text_size(px(11.))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(tokens.color.accent)
                                .child(slot.key),
                        )
                        .child(
                            gpui::div()
                                .text_size(px(11.))
                                .text_color(tokens.color.statusbar_fg)
                                .child(if slot.label.is_empty() {
                                    SharedString::from("—")
                                } else {
                                    SharedString::from(slot.label.clone())
                                }),
                        )
                }));
        gpui::div()
            .w_full()
            .bg(tokens.color.statusbar_bg)
            .border_t_1()
            .border_color(tokens.color.border_default)
            .child(keys)
    }
}

/// A line of `height` whose children are drawn whole or not at all: those
/// past its end wrap to a second line, which is outside of it.
fn whole_items_line(height: Pixels) -> gpui::Div {
    gpui::div()
        .h(height)
        .line_height(height)
        .overflow_hidden()
        .flex()
        .flex_wrap()
        .content_start()
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let fg = theme.foreground;
        let viewport_height = window.viewport_size().height;
        self.sync_window_title(window, cx);

        // T-5.2.1: the one deferred close path with no live `Window` --
        // see `pending_focus_restore`'s doc comment. Drained before the
        // notice queue below on general principle (restoring focus first
        // reads more naturally than the other order), though the two are
        // otherwise independent.
        // What had opened over the dialog keeps the keyboard until it closes.
        let covered =
            self.focus_restore_waits && (self.a_dialog_is_open() || self.an_overlay_is_open());
        if !covered && let Some(handle) = self.pending_focus_restore.take() {
            self.focus_restore_waits = false;
            window.focus(&handle);
        }

        // T-5.2.3: the conflict dialog's own no-live-`Window`-at-open-time
        // problem -- see `pending_conflict_focus`'s own doc comment. The
        // capture of `conflict_dialog_previous_focus` happens *here*,
        // right before focus actually moves, rather than at the original
        // (`Window`-less) open call -- this is the first point with both
        // a live `Window` and the guarantee that focus hasn't shifted yet.
        // Guarded by `is_none()` so a burst of several queued conflicts
        // (each handled via `Self::close_conflict_dialog`'s own,
        // `Window`-having path, not this one) never overwrites the
        // *original* previous focus with a conflict dialog's own handle.
        if let Some(handle) = self.pending_conflict_focus.take() {
            if self.conflict_dialog_previous_focus.is_none() {
                self.conflict_dialog_previous_focus = window.focused(cx);
            }
            window.focus(&handle);
        }

        self.keep_the_keyboard(window, cx);

        // T-4.3.7 / T-5.2.1: every deferred toast queued since the last
        // render -- see `pending_notice`'s doc comment for why this is a
        // drain-everything loop rather than a single `.take()` (T-4.3.7's
        // original shape): a background job-completion callback can push
        // more than one of these before the next render ever runs.
        for notice in self.pending_notice.drain(..) {
            let toast = match notice.level {
                NoticeLevel::Success => toast::success(notice.message),
                NoticeLevel::Warning => toast::warning(notice.message),
                NoticeLevel::WarningThatStays => toast::warning_that_stays(notice.message),
                NoticeLevel::Error => toast::error(notice.message),
            };
            window.push_notification(toast, cx);
        }
        match self.pending_theme_notice.take() {
            Some(Some(message)) => {
                let note = toast::warning(message).id::<ThemeFileNotice>();
                window.push_notification(note.autohide(false), cx);
            }
            Some(None) => window.remove_notification::<ThemeFileNotice>(cx),
            None => {}
        }
        let manager_open = self.operation_manager.is_some();
        self.space_pause.sync_notice(manager_open, window, cx);

        // T-5.2.1 (post-UAT): a finished copy/move job means either panel
        // may now be showing stale rows -- sources that moved away,
        // destinations that just appeared -- until the user manually
        // re-navigates. See `pending_panel_refresh`'s own doc comment for
        // why this always refreshes both panels rather than trying to
        // track exactly which directories a given job touched.
        // T-5.3.5: remember which panel the user is working in, so the
        // command line knows its cwd once it has taken the focus itself.
        if let Some(side) = self.panel_side_with_focus(window, cx) {
            self.last_active_side = side;
        }
        self.let_path_bar_go(window, cx);
        self.sync_panel_cursors(cx);
        if std::mem::take(&mut self.pending_panel_refresh) {
            let keep_selection = std::mem::take(&mut self.pending_refresh_keeps_selection);
            for panel in [&self.left_panel, &self.right_panel] {
                let table = panel.read(cx).active_table().clone();
                table.update(cx, |table, cx| table.reread_current_dir(keep_selection, cx));
            }
        }

        v_flex()
            .id("workspace-root")
            .key_context(self.key_context())
            .relative()
            .size_full()
            .bg(bg)
            .text_color(fg)
            .capture_action(
                cx.listener(|this, _: &file_table::EnterDirectory, window, cx| {
                    if this.enter_is_early(window, cx) {
                        cx.stop_propagation();
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &TransferLeft, window, cx| {
                this.transfer_to(PanelSide::Left, window, cx);
            }))
            .on_action(cx.listener(|this, _: &TransferRight, window, cx| {
                this.transfer_to(PanelSide::Right, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ResizeSplitterUp, _window, cx| {
                if this.orientation == PanelOrientation::Stacked {
                    this.resize_splitter_by(-SPLITTER_KEYBOARD_STEP, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &ResizeSplitterDown, _window, cx| {
                if this.orientation == PanelOrientation::Stacked {
                    this.resize_splitter_by(SPLITTER_KEYBOARD_STEP, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &ResizeSplitterLeft, _window, cx| {
                this.resize_splitter_by(-SPLITTER_KEYBOARD_STEP, cx);
            }))
            .on_action(cx.listener(|this, _: &ResizeSplitterRight, _window, cx| {
                this.resize_splitter_by(SPLITTER_KEYBOARD_STEP, cx);
            }))
            .on_action(cx.listener(|this, _: &NextField, window, cx| {
                this.tab_within_the_layer(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PreviousField, window, cx| {
                this.tab_within_the_layer(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusOtherPanel, window, cx| {
                this.focus_other_panel(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                this.open_command_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CmdlineInsertName, window, cx| {
                if !this.is_covered() {
                    this.insert_cursor_name_into_command_line(false, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CmdlineInsertPath, window, cx| {
                if !this.is_covered() {
                    this.insert_cursor_name_into_command_line(true, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CmdlineFocusHistory, window, cx| {
                this.focus_command_line(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CmdlineToggleFocus, window, cx| {
                this.toggle_command_line_focus(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CopyFiles, window, cx| {
                let side = this.focused_panel_side(window, cx);
                this.copy_files_to_clipboard(side, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CutFiles, window, cx| {
                let side = this.focused_panel_side(window, cx);
                this.copy_files_to_clipboard(side, true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PasteFiles, window, cx| {
                let side = this.focused_panel_side(window, cx);
                this.paste_files_from_clipboard(side, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CopyPaths, window, cx| {
                let side = this.focused_panel_side(window, cx);
                this.copy_text_to_clipboard(side, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CopyNames, window, cx| {
                let side = this.focused_panel_side(window, cx);
                this.copy_text_to_clipboard(side, true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenDefault, window, cx| {
                this.open_cursor_default(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenWith, window, cx| {
                this.open_open_with(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenHotlist, window, cx| {
                this.open_hotlist(window, cx);
            }))
            .on_action(cx.listener(|this, _: &AddCurrentDirToHotlist, window, cx| {
                this.add_current_dir_to_hotlist(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CopyDialog, window, cx| {
                this.open_copy_move_dialog(JobKind::Copy, window, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveDialog, window, cx| {
                this.open_copy_move_dialog(JobKind::Move, window, cx);
            }))
            .on_action(cx.listener(|this, _: &DeleteDialog, window, cx| {
                this.open_delete_dialog(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &DeletePermanentDialog, window, cx| {
                this.open_delete_dialog(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &MkdirDialog, window, cx| {
                this.open_mkdir_dialog(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &file_table::SelectGroup, window, cx| {
                    this.open_mask_dialog(MaskMode::Select, false, window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &file_table::TopRowPlus, window, cx| {
                this.open_mask_dialog(MaskMode::Select, false, window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &file_table::SelectGroupFlipped, window, cx| {
                    this.open_mask_dialog(MaskMode::Select, true, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &file_table::UnselectGroup, window, cx| {
                    this.open_mask_dialog(MaskMode::Unselect, false, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &file_table::TopRowMinus, window, cx| {
                    this.open_mask_dialog(MaskMode::Unselect, false, window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &RenameDialog, window, cx| {
                this.open_rename_dialog(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ViewFile, window, cx| {
                this.open_viewer(window, cx);
            }))
            .on_action(cx.listener(|this, _: &QuickViewToggle, window, cx| {
                this.quick_view_key(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SymlinkDialog, window, cx| {
                this.open_link_dialog(LinkKind::Symlink, window, cx);
            }))
            .on_action(cx.listener(|this, _: &HardlinkDialog, window, cx| {
                this.open_link_dialog(LinkKind::Hardlink, window, cx);
            }))
            .on_action(cx.listener(|this, _: &AttributesDialog, window, cx| {
                this.open_attributes_dialog(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenOperationManager, window, cx| {
                this.open_operation_manager(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenTrashDialog, window, cx| {
                this.open_trash_dialog(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSearchDialog, window, cx| {
                this.open_search_dialog(window, cx);
            }))
            .on_action(cx.listener(|this, _: &DriveChangeLeft, window, cx| {
                this.toggle_drive_menu(PanelSide::Left, window, cx);
            }))
            .on_action(cx.listener(|this, _: &DriveChangeRight, window, cx| {
                this.toggle_drive_menu(PanelSide::Right, window, cx);
            }))
            // Before the panel's own Esc: one press gives up one thing.
            .capture_action(
                cx.listener(|this, _: &file_table::QuickSearchCancel, _window, cx| {
                    if this.give_up_preparing(cx) {
                        cx.stop_propagation();
                    }
                }),
            )
            // Where the panel's Esc has nothing else to do.
            .on_action(
                cx.listener(|this, _: &file_table::QuickSearchCancel, window, cx| {
                    if !this.give_up_pastes(window, cx) {
                        window.clear_notifications(cx);
                    }
                }),
            )
            // The command line has an Esc of its own.
            .capture_action(
                cx.listener(|this, _: &duet_widgets::input::Escape, window, cx| {
                    if this.command_line.read(cx).has_focus(window, cx)
                        && this.give_up_preparing(cx)
                    {
                        cx.stop_propagation();
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &GotoPath, window, cx| {
                let side = this.focused_panel_side(window, cx);
                this.open_path_bar(side, window, cx);
            }))
            // Duet's own title bar, drawn only on a client-decorated
            // window (GNOME's Mutter, which offers no server-side
            // decorations) -- see `draws_own_title_bar`. Without it such
            // a window has no drag-to-move, minimise or maximise at all;
            // resizing comes from `Root`'s own decoration-aware
            // `window_border()` edges (`duet_widgets::layout`'s doc
            // comment has the full story).
            .when(self.draws_own_title_bar(window), |this| {
                this.child(
                    TitleBar::new()
                        // Its button asks nobody whether the window may close,
                        // where the session is saved otherwise.
                        .on_close_window(cx.listener(|this, _, window, cx| {
                            this.persist_session(cx);
                            window.remove_window();
                        }))
                        .child(
                            // A long path is cut at the end with "…",
                            // never pushing the window buttons off the
                            // bar. `flex_1().w_0()` gives the text the
                            // bar's free width instead of its own
                            // (TitleBar's inner row cannot shrink below
                            // its content); `line_clamp(1)` is what
                            // truncates. Not `whitespace_nowrap`: GPUI
                            // then keeps the first, unconstrained
                            // measurement and never applies the
                            // ellipsis.
                            gpui::div()
                                .debug_selector(|| "own-title".into())
                                .px_2()
                                .flex_1()
                                .w_0()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .line_clamp(1)
                                .child(self.window_title_text.clone()),
                        ),
                )
            })
            .child(
                gpui::div()
                    .flex_1()
                    .p_2()
                    .relative()
                    .child(self.dual_pane(window, cx))
                    // Drawn over everything, dialogs and viewer included,
                    // but placed by the panels: above the command line and
                    // the panels' footers, never over a field to type in.
                    .children(duet_widgets::toast::layer(window, cx)),
            )
            .child(self.command_line_row(cx))
            .child(self.function_key_bar(cx))
            // Under the viewer, which F3 on a result opens.
            .when_some(self.search_dialog.clone(), |this, state| {
                this.child(Layer::Search.over_all(search_dialog_overlay(
                    &state,
                    viewport_height,
                    cx,
                )))
            })
            .when_some(self.viewer.clone(), |this, state| {
                this.child(Layer::Viewer.over_all(viewer_overlay(&state, cx)))
            })
            .when_some(self.command_palette.clone(), |this, state| {
                this.child(Layer::CommandPalette.over_all(command_palette_overlay(&state, cx)))
            })
            .when_some(self.hotlist.clone(), |this, state| {
                this.child(Layer::Hotlist.over_all(hotlist_overlay(&state, cx)))
            })
            .when_some(self.open_with.clone(), |this, state| {
                this.child(Layer::OpenWith.over_all(open_with_overlay(&state, cx)))
            })
            .when_some(self.copy_move_dialog.clone(), |this, state| {
                this.child(Layer::CopyMove.over_all(copy_move_dialog_overlay(&state, cx)))
            })
            .when_some(self.delete_dialog.clone(), |this, state| {
                this.child(Layer::Delete.over_all(delete_dialog_overlay(&state, cx)))
            })
            .when_some(self.mkdir_dialog.clone(), |this, state| {
                this.child(Layer::Mkdir.over_all(mkdir_dialog_overlay(&state, cx)))
            })
            .when_some(self.mask_dialog.clone(), |this, state| {
                this.child(Layer::Mask.over_all(mask_dialog_overlay(&state, cx)))
            })
            .when_some(self.rename_dialog.clone(), |this, state| {
                this.child(Layer::Rename.over_all(rename_dialog_overlay(&state, cx)))
            })
            .when_some(self.link_dialog.clone(), |this, state| {
                this.child(Layer::Link.over_all(link_dialog_overlay(&state, cx)))
            })
            .when_some(self.attributes_dialog.clone(), |this, state| {
                this.child(Layer::Attributes.over_all(attributes_dialog_overlay(&state, cx)))
            })
            .when_some(self.operation_manager.clone(), |this, state| {
                this.child(Layer::OperationManager.over_all(operation_manager_overlay(&state, cx)))
            })
            .when_some(self.job_report_dialog.clone(), |this, state| {
                this.child(Layer::JobReport.over_all(job_report_dialog_overlay(&state, cx)))
            })
            .when_some(self.recovery_dialog.clone(), |this, state| {
                this.child(Layer::Recovery.over_all(recovery_dialog_overlay(&state, cx)))
            })
            .when_some(self.trash_dialog.clone(), |this, state| {
                this.child(Layer::Trash.over_all(trash_dialog_overlay(&state, cx)))
            })
            // On top: it comes by itself, over whatever is open.
            .when_some(self.conflict_dialog.clone(), |this, state| {
                this.child(Layer::Conflict.over_all(conflict_dialog_overlay(&state, cx)))
            })
    }
}

/// The window title for a panel showing `dir`.
fn window_title(dir: &Path) -> String {
    window_title_for(&dir.display().to_string())
}

/// The window title for a panel whose location reads `place`.
fn window_title_for(place: &str) -> String {
    format!("Duet \u{2014} {place}")
}

/// The Find Files card's height when the window has room for it: the form
/// plus about fourteen result rows.
const SEARCH_CARD_HEIGHT: f32 = 700.;

/// T-5.3.7's Find Files overlay -- the same `.occlude()`-backdrop/card
/// chrome as [`trash_dialog_overlay`] (see `command_palette_overlay`'s own
/// doc comment for why), wider and nearer the top: the dialog carries a
/// form and a result list. A click on the backdrop closes it like Escape.
///
/// The card gets a definite height -- [`SEARCH_CARD_HEIGHT`], or less in a
/// shorter window -- and the dialog's result list takes what the form
/// leaves of it, so the hint line under the list stays on screen. A
/// `max_h` alone would leave the list's height indefinite, and the
/// virtualised list needs a definite one.
fn search_dialog_overlay(
    state: &Entity<SearchDialogState>,
    viewport_height: Pixels,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    const TOP: f32 = 48.;
    const BOTTOM: f32 = 16.;
    let tokens = TokenPalette::current(cx);
    let height = (viewport_height - px(TOP + BOTTOM)).min(px(SEARCH_CARD_HEIGHT));
    gpui::div()
        .id("search-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(TOP))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("search-dialog-card")
                .debug_selector(|| "search-dialog-card".into())
                .occlude()
                .overflow_hidden()
                .w(px(820.))
                .max_w(gpui::relative(0.95))
                .h(height)
                .flex()
                .flex_col()
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_search_dialog_from_outside(window, cx);
                })),
        )
}

/// T-4.3.6: the palette's overlay chrome -- a full-window backdrop behind
/// a centered card wrapping the real `duet_widgets::list::List` widget,
/// which already owns the query input, the virtualised results list, and
/// all of Up/Down/Enter/Escape's keyboard handling (`CommandPaletteDelegate`
/// supplies the data and the `confirm`/`cancel` callbacks). `.absolute()`
/// positions this against the nearest positioned ancestor, which is why
/// `Workspace::render`'s root carries `.relative()`.
///
/// `max_h` goes on `List::new(state)` itself, not the wrapping card --
/// matching `gpui-component`'s own established usage
/// (`select.rs`'s dropdown: `List::new(&self.list)...max_h(rems(20.))`
/// on the `List` directly, wrapped in a plain, sizing-unconstrained
/// `v_flex()`). `List::render` explicitly pulls `max_size.height` out of
/// its *own* style into `options.max_height`, which is what actually
/// bounds the internal virtualized results view -- setting it on an
/// ancestor div instead (an earlier bug here: UAT reported the palette
/// opening but search always returning nothing, and typing feeling
/// stuttery) leaves that bound unset, so the virtualized list has no
/// definite height to lay out into at all.
///
/// `.occlude()` on both the backdrop and the card, plus `.on_mouse_down_out`
/// on the card, mirror `select.rs`'s own popup exactly -- without the
/// backdrop's `.occlude()`, a click anywhere on it falls straight through
/// to whatever panel is underneath (UAT: "click on a panel while the
/// palette is open activates that panel, the palette doesn't close, and
/// controls freeze" -- clicking moved real GPUI focus onto the panel
/// while `command_palette` stayed `Some`, leaving the still-rendered
/// overlay visually on top but no longer the thing anything was actually
/// talking to). `on_mouse_down_out` listens window-wide regardless of the
/// card's own size (it's a capture-phase, `window.mouse_position()`-based
/// check, not scoped to the backdrop's bounds), so a click on the
/// backdrop -- now that it can't reach the panel underneath either --
/// closes the palette the same way Escape does.
fn command_palette_overlay(
    state: &Entity<ListState<CommandPaletteDelegate>>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("command-palette-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("command-palette-card")
                .occlude()
                .w(px(560.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(List::new(state).max_h(px(420.)))
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_command_palette(window, cx);
                })),
        )
}

/// T-4.3.5's hotlist overlay -- same `.occlude()`-backdrop/card shape as
/// `command_palette_overlay` (see that function's own doc comment for the
/// full reasoning), plus a `"HotlistOverlay"` key context and three extra
/// `.on_action` handlers the palette never needed: this overlay is
/// editable (`Delete`/`Ctrl+Up`/`Ctrl+Down`), not read-only.
/// T-5.3.4's "Open With" chooser, the hotlist overlay's twin.
fn open_with_overlay(
    state: &Entity<ListState<OpenWithDelegate>>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    let title: SharedString = {
        let paths = &state.read(cx).delegate().paths;
        match paths.as_slice() {
            [single] => single
                .file_name()
                .map(|n| format!("Open {} with", n.to_string_lossy()))
                .unwrap_or_else(|| "Open with".to_string()),
            many => format!("Open {} files with", many.len()),
        }
        .into()
    };
    gpui::div()
        .id("open-with-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("open-with-card")
                .occlude()
                .w(px(480.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(
                    gpui::div()
                        .px_2()
                        .py_1()
                        .text_color(tokens.color.header_fg)
                        .bg(tokens.color.header_bg)
                        .child(title),
                )
                .child(List::new(state).max_h(px(360.)))
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_open_with(window, cx);
                })),
        )
}

fn hotlist_overlay(
    state: &Entity<ListState<HotlistDelegate>>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("hotlist-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("hotlist-card")
                .key_context("HotlistOverlay")
                .occlude()
                .w(px(480.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(List::new(state).max_h(px(360.)))
                .on_action(cx.listener(|this, _: &HotlistRemoveEntry, window, cx| {
                    this.remove_selected_hotlist_entry(window, cx);
                }))
                .on_action(cx.listener(|this, _: &HotlistMoveUp, window, cx| {
                    this.move_selected_hotlist_entry(-1, window, cx);
                }))
                .on_action(cx.listener(|this, _: &HotlistMoveDown, window, cx| {
                    this.move_selected_hotlist_entry(1, window, cx);
                }))
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_hotlist(window, cx);
                })),
        )
}

/// T-5.2.1's copy/move dialog overlay -- same `.occlude()`-backdrop/card
/// shape as `hotlist_overlay`/`command_palette_overlay` (see
/// `command_palette_overlay`'s own doc comment for the full reasoning,
/// including the real regression this pattern exists to avoid). Unlike
/// those two, the card's body is `state.clone()` directly rather than a
/// `duet_widgets::list::List` -- `CopyMoveDialogState` is its own
/// `Render`-implementing view (see `crate::copy_move_dialog`'s module doc
/// comment), and an `Entity<V: Render>` is `IntoElement` on its own, the
/// same way `panel_view` already embeds `Entity<Panel>` directly. The
/// card sets no `key_context` of its own here -- `CopyMoveDialogState::
/// render` already sets `"CopyMoveDialog"` on its own root, which is an
/// equally valid ancestor for key-context resolution purposes.
fn copy_move_dialog_overlay(
    state: &Entity<CopyMoveDialogState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("copy-move-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("copy-move-dialog-card")
                .occlude()
                .w(px(480.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_copy_move_dialog(window, cx);
                })),
        )
}

/// A dialog that is closed gives up the job it is preparing, before anything
/// else happens. It may be the dialog itself that is closing it.
fn give_up_planning<D: Plans>(dialog: Option<Entity<D>>, cx: &mut Context<Workspace>) {
    if let Some(dialog) = dialog {
        cx.defer(move |cx| dialog.update(cx, |dialog, _| dialog.planning().end()));
    }
}

/// T-5.2.6's delete confirmation overlay -- same `.occlude()`-backdrop/card
/// shape as `copy_move_dialog_overlay` (see `command_palette_overlay`'s own
/// doc comment for the full reasoning, including the real regression this
/// pattern exists to avoid), including its `.on_mouse_down_out` close: an
/// outside click is a safe "never mind" here, since nothing has been
/// enqueued yet (unlike `conflict_dialog_overlay`, which deliberately omits
/// it because a blocked executor thread is waiting on an answer).
/// Narrower than the copy/move dialog's own card (`420px` vs `480px`):
/// there's no destination path field to fit, only a title, a mode line, and
/// at most one warning. The card sets no `key_context` of its own, same
/// reasoning as every sibling overlay function: `DeleteDialogState::render`
/// already sets `"DeleteDialog"` on its own root.
fn delete_dialog_overlay(
    state: &Entity<DeleteDialogState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("delete-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("delete-dialog-card")
                .occlude()
                .w(px(420.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_delete_dialog(window, cx);
                })),
        )
}

/// T-5.2.7's F7 create-directory overlay -- same `.occlude()`-backdrop/card
/// shape and same `.on_mouse_down_out` close as `copy_move_dialog_overlay`
/// (see `command_palette_overlay`'s own doc comment for the full reasoning,
/// including the real regression this pattern exists to avoid). Nothing is
/// enqueued until Enter, so an outside click is always a safe "never mind"
/// here -- unlike `conflict_dialog_overlay`, which deliberately omits it.
/// Same `480px` width as the copy/move dialog: both are "one path field
/// plus a hint line". The card sets no `key_context` of its own, same
/// reasoning as every sibling overlay function.
fn mkdir_dialog_overlay(
    state: &Entity<MkdirDialogState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("mkdir-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("mkdir-dialog-card")
                .occlude()
                .w(px(480.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_mkdir_dialog(window, cx);
                })),
        )
}

/// T-5.2.7's Shift+F6 rename overlay -- identical chrome to
/// [`mkdir_dialog_overlay`]; see that function's doc comment.
/// T-5.3.8: the quick view in place of a panel -- the same frame
/// `panel_view` draws, the viewer entity (its own title and status bars)
/// as the body.
fn quick_view_pane(
    viewer: &Entity<ViewerState>,
    window: &Window,
    cx: &App,
    tokens: &TokenPalette,
    border: gpui::Hsla,
) -> impl IntoElement {
    let active = viewer.read(cx).focus_handle(cx).is_focused(window);
    gpui::div()
        .size_full()
        .bg(tokens.color.panel_bg_inactive)
        .border_1()
        .border_color(if active {
            tokens.color.border_focus
        } else {
            border
        })
        .rounded_md()
        .overflow_hidden()
        .child(viewer.clone())
}

/// T-5.3.6: the viewer fills the window. Total Commander's Lister is a
/// window of its own; a full-size overlay gives the same "the panels are
/// exactly where you left them" on Esc without a second window.
fn viewer_overlay(state: &Entity<ViewerState>, _cx: &mut Context<Workspace>) -> impl IntoElement {
    gpui::div()
        .id("viewer-overlay")
        .absolute()
        .size_full()
        .occlude()
        .child(state.clone())
}

fn rename_dialog_overlay(
    state: &Entity<RenameDialogState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("rename-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("rename-dialog-card")
                .occlude()
                .w(px(480.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_rename_dialog(window, cx);
                })),
        )
}

/// T-5.2.7's symlink/hardlink overlay (one function for both, same as the
/// one `LinkDialogState` type behind it) -- identical chrome to
/// [`mkdir_dialog_overlay`]; see that function's doc comment.
fn link_dialog_overlay(
    state: &Entity<LinkDialogState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("link-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("link-dialog-card")
                .occlude()
                .w(px(480.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_link_dialog(window, cx);
                })),
        )
}

/// T-5.2.8's Ctrl+A attributes overlay -- same chrome as
/// [`mkdir_dialog_overlay`] (see that function's doc comment), just a wider
/// card: this dialog has four labelled fields where every sibling has one
/// unlabelled one, and a `140px` label column plus a usable input needs
/// more than `480px` to avoid squeezing `YYYY-MM-DD HH:MM` down to nothing.
fn attributes_dialog_overlay(
    state: &Entity<AttributesDialogState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("attributes-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("attributes-dialog-card")
                .occlude()
                .w(px(560.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_attributes_dialog(window, cx);
                })),
        )
}

/// T-5.2.5's startup recovery overlay -- same `.occlude()`-backdrop/card
/// chrome as [`attributes_dialog_overlay`] (see `command_palette_overlay`'s
/// own doc comment for the full reasoning). A click on the backdrop closes
/// the dialog exactly like Escape does -- see `crate::recovery_dialog`'s
/// module doc comment for why that is a deliberate, disclosed "resolve
/// nothing, it reappears next launch" choice rather than a gap.
fn recovery_dialog_overlay(
    state: &Entity<RecoveryDialogState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("recovery-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("recovery-dialog-card")
                .occlude()
                .w(px(560.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_recovery_dialog(window, cx);
                })),
        )
}

/// T-5.3.2 phase 2's trash browser overlay -- same `.occlude()`-backdrop/
/// card chrome as [`recovery_dialog_overlay`] (see `command_palette_overlay`'s
/// own doc comment for the full reasoning). A click on the backdrop closes
/// the dialog exactly like Escape does; unlike escaping the recovery
/// dialog, there is nothing this ever "resolves nothing" about -- see
/// `crate::trash_dialog`'s module doc comment.
fn trash_dialog_overlay(
    state: &Entity<TrashDialogState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("trash-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("trash-dialog-card")
                .occlude()
                .w(px(560.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_trash_dialog(window, cx);
                })),
        )
}

/// T-5.2.2's operation manager overlay -- same `.occlude()`-backdrop/card
/// shape as `copy_move_dialog_overlay` (see `command_palette_overlay`'s
/// own doc comment for the full reasoning, including the real regression
/// this pattern exists to avoid). Wider than the copy/move dialog's own
/// card (`560px` vs `480px`): a job row's kind/state/progress line is
/// naturally wider than a destination path plus three option toggles.
/// The card sets no `key_context` of its own here, same reasoning as
/// `copy_move_dialog_overlay`'s: `OperationManagerState::render` already
/// sets `"OperationManager"` on its own root.
fn operation_manager_overlay(
    state: &Entity<OperationManagerState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("operation-manager-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("operation-manager-card")
                .occlude()
                .w(px(560.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_operation_manager(window, cx);
                })),
        )
}

/// Updates `entity` once every update now in progress has ended (and, for
/// a palette command, the palette has closed and given its focus back), so
/// that `f` may update the workspace.
fn update_after<T: 'static>(
    entity: &Entity<T>,
    window: &Window,
    cx: &mut App,
    f: impl FnOnce(&mut T, &mut Window, &mut Context<T>) + 'static,
) {
    let entity = entity.clone();
    window.defer(cx, move |window, cx| {
        entity.update(cx, |this, cx| f(this, window, cx));
    });
}

/// The entries acted on cannot be named to the file operations.
const NOT_UTF8: &str = "Duet can\u{2019}t use this name: it, or its folder\u{2019}s path, \
                        isn\u{2019}t valid UTF-8. Rename it in a terminal first.";

/// Says that the palette's `title` has no implementation yet.
fn notify_unwired(title: &str, window: &mut Window, cx: &mut App) {
    window.push_notification(
        toast::info(format!(
            "\u{201c}{title}\u{201d} isn\u{2019}t available yet."
        )),
        cx,
    );
}

/// T-5.2.4's error/skip report overlay -- same `.occlude()`-backdrop/card
/// shape and same `.on_mouse_down_out` close as `operation_manager_overlay`
/// (see `command_palette_overlay`'s own doc comment for the full
/// reasoning, including the real regression this pattern exists to
/// avoid): an outside click is a safe "never mind" here, since nothing is
/// enqueued until R/Enter. Same `560px` width as the operation manager it
/// drills in from -- a path plus a classified error message is at least as
/// wide as a job row, and the two views read as one flow when they don't
/// jump size. The card sets no `key_context` of its own, same reasoning as
/// every sibling overlay function: `JobReportDialogState::render` already
/// sets `"JobReport"` on its own root.
fn job_report_dialog_overlay(
    state: &Entity<JobReportDialogState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("job-report-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("job-report-dialog-card")
                .occlude()
                .w(px(560.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone())
                .on_click_outside(cx.listener(|this, _event, window, cx| {
                    this.close_job_report_dialog(window, cx);
                })),
        )
}

/// T-5.2.3's conflict dialog overlay -- same `.occlude()`-backdrop/card
/// shape as every other overlay in this crate (see
/// `command_palette_overlay`'s own doc comment for the real regression
/// this pattern exists to avoid), with one deliberate difference: **no
/// `.on_mouse_down_out` close handler.** Every other overlay treats an
/// outside click as "never mind, dismiss this" -- but a conflict dialog
/// has no "never mind": the executor thread behind it is genuinely
/// blocked (`InteractiveConflictResolver::resolve`'s `block_in_place`)
/// waiting for an answer, and there is no non-answer that unblocks it.
/// Closing without picking a policy isn't a safe no-op the way it is for
/// every other overlay, so the option isn't offered -- the backdrop's own
/// `.occlude()` still stops a stray click from falling through to the
/// panel underneath (`command_palette_overlay`'s own doc comment explains
/// why that alone matters), it just doesn't also close anything. Wider
/// than the copy/move dialog's own card (`600px` vs `480px`): a
/// side-by-side source/destination metadata block needs more horizontal
/// room than a single destination path. The card sets no `key_context` of
/// its own here, same reasoning as every sibling overlay function:
/// `ConflictDialogState::render` already sets `"ConflictDialog"` on its
/// own root.
fn conflict_dialog_overlay(
    state: &Entity<ConflictDialogState>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let tokens = TokenPalette::current(cx);
    gpui::div()
        .id("conflict-dialog-backdrop")
        .absolute()
        .size_full()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .bg(gpui::hsla(0., 0., 0., 0.5))
        .child(
            gpui::div()
                .id("conflict-dialog-card")
                .occlude()
                .w(px(600.))
                .bg(tokens.color.panel_bg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .child(state.clone()),
        )
}

/// How much a panel's footer says: as much as there is room for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FooterForm {
    Long,
    Short,
    /// [`FooterForm::Short`] without the sizes: the free space matters more,
    /// before a copy.
    Shortest,
    /// The name under the cursor, which its row has no room for, in the place
    /// of the counts.
    Named,
}

/// [`selection_footer_text`] where there is little room: "0/2 files, 0/1 dir
/// · 0 B/1.4 KB".
fn short_selection_text(
    stats: duet_index::SelectionStats,
    files: u64,
    dirs: u64,
    bytes_in_view: u64,
    with_sizes: bool,
) -> String {
    let selected = stats.files();
    let files_noun = match plural_category(files) {
        PluralCategory::One => "file",
        PluralCategory::Other => "files",
    };
    let mut text = format!("{selected}/{files} {files_noun}");
    if dirs > 0 {
        let selected_dirs = stats.dirs;
        let dirs_noun = match plural_category(dirs) {
            PluralCategory::One => "dir",
            PluralCategory::Other => "dirs",
        };
        text = format!("{text}, {selected_dirs}/{dirs} {dirs_noun}");
    }
    if with_sizes {
        text.push_str(" \u{b7} ");
        write_byte_count(&mut text, stats.total_bytes);
        text.push('/');
        write_byte_count(&mut text, bytes_in_view);
    }
    text
}

/// FR-SEL-05's footer statistics. Files and directories are counted
/// apart, as TC's footer does; neither byte figure includes a directory's
/// own inode size (`SelectionStats::total_bytes`, `total_bytes_in_view`),
/// so x never exceeds y. A directory whose size Space has computed
/// (FR-SEL-02, T-3.2.8) counts with that size in both, as in TC.
///
/// Shaped for Fluent (T-9.1.14): one whole message per variant, every
/// number an argument, the noun chosen by a plural selector on the count
/// it follows -- no sentence is assembled from pieces. The two messages,
/// in Fluent syntax, are
///
/// ```text
/// panel-footer-files = { $selected } of { $files } { $files ->
///         [one] file
///        *[other] files
///     } selected, { $selected-size } of { $total-size }
/// panel-footer-files-dirs = { $selected } of { $files } { $files ->
///         [one] file
///        *[other] files
///     } and { $selected-dirs } of { $dirs } { $dirs ->
///         [one] directory
///        *[other] directories
///     } selected, { $selected-size } of { $total-size }
/// ```
///
/// and the second is used only when the listing has directories.
fn selection_footer_text(
    stats: duet_index::SelectionStats,
    files_in_view: u64,
    dirs_in_view: u64,
    bytes_in_view: u64,
) -> String {
    let mut selected_size = String::new();
    write_byte_count(&mut selected_size, stats.total_bytes);
    let mut total_size = String::new();
    write_byte_count(&mut total_size, bytes_in_view);
    let selected = stats.files();
    let files_noun = match plural_category(files_in_view) {
        PluralCategory::One => "file",
        PluralCategory::Other => "files",
    };
    if dirs_in_view == 0 {
        format!(
            "{selected} of {files_in_view} {files_noun} selected, {selected_size} of {total_size}"
        )
    } else {
        let selected_dirs = stats.dirs;
        let dirs_noun = match plural_category(dirs_in_view) {
            PluralCategory::One => "directory",
            PluralCategory::Other => "directories",
        };
        format!(
            "{selected} of {files_in_view} {files_noun} and {selected_dirs} of \
             {dirs_in_view} {dirs_noun} selected, {selected_size} of {total_size}"
        )
    }
}

/// CLDR plural categories English uses; the Fluent bundle (T-9.1.14)
/// replaces this with the locale's own rules.
enum PluralCategory {
    One,
    Other,
}

fn plural_category(n: u64) -> PluralCategory {
    if n == 1 {
        PluralCategory::One
    } else {
        PluralCategory::Other
    }
}

/// Why a typed `path` leads nowhere a panel can show, if `err` says so.
pub(crate) fn not_a_folder(err: &OpenError, path: &Path) -> Option<String> {
    // The name alone: the path is what was just typed, and a long one hides
    // the rest.
    let name = path.file_name().unwrap_or(path.as_os_str());
    let name = name.to_string_lossy();
    match err {
        OpenError::Missing => Some(format!(
            "No such folder or archive: {}",
            crate::location::escape_for_display(&name)
        )),
        OpenError::NotAnArchive => Some(format!(
            "Not a folder or an archive: {}",
            crate::location::escape_for_display(&name)
        )),
        err => err.message(&name),
    }
}

/// Marks "nothing to act on" notices, so that a repeated key replaces the
/// notice rather than stacking another.
struct NothingToActOnNotice;

/// Marks the notice of [`Workspace::set_theme_notice`].
struct ThemeFileNotice;

/// T-4.2.7's per-panel footer text: `FR-SEL-05`'s "n of m files selected,
/// x of y bytes" (T-4.2.3's stats, relocated here from a one-off slot in
/// a *global* status bar -- TC's own footer is per-panel, not
/// window-wide, and now that there's real per-panel chrome to put it in
/// this is where it belongs) plus, once the first `volume_stats` query
/// lands, the free-space figure the AC asks for. Reads `table`'s live
/// state directly rather than caching a copy -- `selection_stats()`/
/// `total_bytes_in_view()` are already `O(1)`/cached, so there's nothing
/// to gain by duplicating either here. Liveness needs no explicit
/// `cx.observe`: GPUI's own per-view accessed-entity tracking (confirmed
/// by reading `gpui-0.2.2/src/view.rs`) means `Workspace` reading
/// `table`'s entity during render is enough for `table`'s `cx.notify()`
/// (after a selection command, or once the volume-stats query completes)
/// to re-render this text.
fn panel_footer_text(table: &FileTable, cx: &App) -> SharedString {
    panel_footer_text_as(FooterForm::Long, table, cx)
}

fn panel_footer_text_as(form: FooterForm, table: &FileTable, cx: &App) -> SharedString {
    let state = table.state().read(cx);
    let delegate = state.delegate();
    let (files, dirs) = delegate.entries_in_view();
    let gap = match form {
        FooterForm::Long => " \u{2014} ",
        _ => " \u{b7} ",
    };
    let named = match form {
        FooterForm::Named => delegate.cut_name_at_cursor(),
        _ => None,
    };
    let mut text = match table
        .no_rows_text(cx)
        .or(named.as_ref().map(|n| n.as_ref()))
    {
        Some(text) => text.to_string(),
        None => {
            let stats = delegate.model().selection_stats();
            let bytes = delegate.total_bytes_in_view();
            match form {
                FooterForm::Long => selection_footer_text(stats, files, dirs, bytes),
                FooterForm::Short => short_selection_text(stats, files, dirs, bytes, true),
                FooterForm::Shortest | FooterForm::Named => {
                    short_selection_text(stats, files, dirs, bytes, false)
                }
            }
        }
    };
    // An archive being opened, or that this is the inside of one. First,
    // since a narrow panel cuts the end off.
    if let Some(status) = table.archive_status_text() {
        text = match table.is_opening() && table.no_rows_text(cx).is_some() {
            // A new tab: nothing is read yet but the archive itself.
            true => status,
            false => format!("{status}{gap}{text}"),
        };
    }

    if let Some(vol) = table.volume_stats() {
        let mut available = String::new();
        write_byte_count(&mut available, vol.available_bytes);
        if form == FooterForm::Long {
            let mut total = String::new();
            write_byte_count(&mut total, vol.total_bytes);
            text.push_str(&format!("{gap}{available} free of {total}"));
        } else {
            text.push_str(&format!("{gap}{available} free"));
        }
    }

    // T-4.3.3 (FR-NAV-07/FR-NAV-13): the quick-search/quick-filter
    // indicator, appended here rather than as a separate overlay --
    // `panel_footer_text` already reads `table`'s live state on every
    // render with no explicit `cx.observe` needed (see this function's
    // own doc comment), and design.md itself leaves the indicator's
    // placement open ("anchored to the panel's footer or near the
    // cursor row").
    if let Some(indicator) = table.quick_search_indicator_text(cx) {
        text.push_str(&format!("{gap}{indicator}"));
    }

    if let Some(order) = table.unseen_order_text(cx) {
        text.push_str(gap);
        text.push_str(order);
    }

    // T-6.1.13: the branch view's progress while it streams in, and the
    // folders it could not read.
    if let Some(status) = table.branch_status_text() {
        text.push_str(gap);
        text.push_str(&status);
    }

    // T-3.2.5: say when this panel does not follow outside changes at
    // once -- polled (a network or FUSE mount, or out of inotify watches)
    // or live refresh switched off.
    if let Some(marker) = table.live_refresh_marker() {
        text.push_str(gap);
        text.push_str(marker);
    }

    text.into()
}

/// The path/free-space chrome common to every panel (T-4.2.7) -- a header
/// (the current path) above the panel's real content and a footer
/// (selection stats + free space) below it, both switching color with
/// `active` the same way the panel's own body background already does
/// ([`panel_view`]), plus a colored bottom-border "underline" on the
/// header specifically: with only a
/// background-brightness difference between active/inactive, a panel
/// showing few or muted colors (some themes, most content) could still
/// leave "which one is active" genuinely ambiguous at a glance -- the
/// AC's actual bar. The underline is a second, independent signal that
/// doesn't depend on the theme's brightness contrast being strong enough
/// on its own.
fn panel_chrome(
    side_tag: &'static str,
    header: gpui::AnyElement,
    footer: impl IntoElement,
    active: bool,
    tokens: &TokenPalette,
    body: impl IntoElement,
) -> impl IntoElement {
    let underline = if active {
        tokens.color.border_focus
    } else {
        tokens.color.border_default
    };
    v_flex()
        .size_full()
        .child(
            gpui::div()
                .w_full()
                .px_2()
                .py_1()
                .text_size(px(crate::path_bar::HEADER_TEXT_SIZE))
                .text_color(tokens.color.header_fg)
                .bg(tokens.color.header_bg)
                .border_b_1()
                .border_color(underline)
                .truncate()
                .child(header),
        )
        .child(gpui::div().flex_1().min_h(px(0.)).child(body))
        .child(
            gpui::div()
                .w_full()
                .px_2()
                .py_1()
                .text_size(px(11.))
                .text_color(tokens.color.statusbar_fg)
                .bg(tokens.color.statusbar_bg)
                .border_t_1()
                .border_color(tokens.color.border_default)
                .debug_selector(|| format!("panel-footer-{side_tag}"))
                .child(footer),
        )
}

#[cfg(test)]
thread_local! {
    /// What the footer of each table said when it was last drawn.
    static DRAWN_FOOTER: std::cell::RefCell<std::collections::HashMap<gpui::EntityId, SharedString>> =
        std::cell::RefCell::default();
}

/// A panel's footer, which is `long` where there is room: see
/// [`footer_text`].
///
/// `truncate()` alone cuts it off without an ellipsis here: gpui measures the
/// text first with no limit to its width, for the panels' own sizes, and
/// keeps that. So the line is made when it is painted, and its place is known
/// -- and the rows above it are drawn.
fn footer_line(long: SharedString, panel: Entity<Panel>) -> impl IntoElement {
    gpui::div()
        .relative()
        .w_full()
        // As high as a line.
        .child("\u{a0}")
        .child(
            gpui::canvas(
                move |bounds, window, cx| {
                    let width = bounds.size.width;
                    let table = panel.read(cx).active_table().read(cx);
                    let (text, fits) = footer_text(long, table, width, window, cx);
                    let (text, runs) = match fits {
                        true => {
                            let run = window.text_style().to_run(text.len());
                            (text, vec![run])
                        }
                        false => shortened(text, width, window, cx),
                    };
                    #[cfg(test)]
                    DRAWN_FOOTER.with_borrow_mut(|drawn| {
                        let table = panel.read(cx).active_table().entity_id();
                        drawn.insert(table, text.clone())
                    });
                    let size = window.text_style().font_size.to_pixels(window.rem_size());
                    window.text_system().shape_line(text, size, &runs, None)
                },
                |bounds, line, window, cx| {
                    let _ = line.paint(bounds.origin, bounds.size.height, window, cx);
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
}

/// What the footer of `table` says in `width`, and whether it fits: `long`,
/// or the longest of the shorter forms there is room for. With nothing
/// selected, a name its row has no room for comes before the counts: names
/// that differ in the middle can be cut to the same.
fn footer_text(
    long: SharedString,
    table: &FileTable,
    width: Pixels,
    window: &Window,
    cx: &App,
) -> (SharedString, bool) {
    if let Some(name) = name_for_footer(table, cx) {
        let named = panel_footer_text_as(FooterForm::Named, table, cx);
        if line_width(&named, window) <= width {
            return (named, true);
        }
        let style = window.text_style();
        let size = style.font_size.to_pixels(window.rem_size());
        let keep = duet_widgets::cut::Keep::Ends;
        let cut = duet_widgets::cut::fit(&name, keep, width, style.font(), size, window);
        return (cut.map_or(name, |cut| cut.text), true);
    }
    let shorter = |form| panel_footer_text_as(form, table, cx);
    let (text, fits) = footer_that_fits(width, long, shorter, window);
    // What is typed comes before all the rest.
    if !fits && let Some(typed) = table.quick_search_indicator_text(cx) {
        let typed = SharedString::from(typed);
        let fits = line_width(&typed, window) <= width;
        return (typed, fits);
    }
    (text, fits)
}

/// The name under the cursor, if the footer of `table` is to show it.
fn name_for_footer(table: &FileTable, cx: &App) -> Option<SharedString> {
    let delegate = table.state().read(cx).delegate();
    let name = delegate.cut_name_at_cursor()?;
    let busy = delegate.model().selection_stats().count > 0
        || table.no_rows_text(cx).is_some()
        || table.is_opening()
        || table.quick_search_indicator_text(cx).is_some();
    (!busy).then_some(name)
}

/// `long`, or the first of the two shorter forms that fits, and whether it
/// does.
fn footer_that_fits(
    width: Pixels,
    long: SharedString,
    shorter: impl Fn(FooterForm) -> SharedString,
    window: &Window,
) -> (SharedString, bool) {
    let fits = |text: &SharedString| line_width(text, window) <= width;
    if fits(&long) {
        return (long, true);
    }
    let short = shorter(FooterForm::Short);
    if fits(&short) {
        return (short, true);
    }
    let shortest = shorter(FooterForm::Shortest);
    let whole = fits(&shortest);
    (shortest, whole)
}

/// How wide `text` is in the window's text style of the moment.
fn line_width(text: &SharedString, window: &Window) -> Pixels {
    let style = window.text_style();
    let size = style.font_size.to_pixels(window.rem_size());
    duet_widgets::cut::width(text, &style.font(), size, window)
}

/// `text` with an ellipsis for what is too much for `width`.
fn shortened(
    text: SharedString,
    width: Pixels,
    window: &Window,
    cx: &App,
) -> (SharedString, Vec<gpui::TextRun>) {
    let style = window.text_style();
    let size = style.font_size.to_pixels(window.rem_size());
    let mut runs = vec![style.to_run(text.len())];
    let mut wrapper = cx.text_system().line_wrapper(style.font(), size);
    let text = wrapper.truncate_line(text, width, "\u{2026}", &mut runs);
    (text, runs)
}

/// Reads whichever `FileTable` is currently `panel`'s active tab and
/// derives the three things [`Workspace::dual_pane`] needs from it: the
/// header text (its path), the footer text ([`panel_footer_text`]), and
/// whether it holds real keyboard focus. A standalone function (not a
/// `Panel` method) because it needs `Window` for the focus check, which
/// `Panel`'s own read-only accessors deliberately don't take (nothing
/// inside `panel.rs` itself needs to know about focus).
fn panel_header_footer(panel: &Entity<Panel>, cx: &App) -> (PanelHeader, SharedString) {
    let panel = panel.read(cx);
    let table = panel.active_table().read(cx);
    let header = PanelHeader {
        location: table.location().clone(),
        fed: table.fed_listing().map(|fed| match fed.kind {
            file_table::FedKind::Search => {
                SharedString::from(format!("Search results: {}", fed.label))
            }
            file_table::FedKind::Branch => SharedString::from(table.branch_header_text()),
        }),
        width: table.responsive_seed(cx),
    };
    let footer = panel_footer_text(table, cx);
    (header, footer)
}

type KeptCrumbs = Option<Rc<crate::path_bar::Crumbs>>;

/// What a panel header shows: the location, plus -- for a tab showing
/// fed search results (T-5.3.7) -- a label saying so.
struct PanelHeader {
    location: PanelLocation,
    fed: Option<SharedString>,
    /// The panel's width, once it is measured.
    width: Option<f32>,
}

/// Wraps a real [`Panel`] (T-4.3.2 -- both sides, now that the right panel
/// is no longer a placeholder) in [`panel_chrome`]. One function for both
/// sides: nothing here is left/right-specific, only which `Entity<Panel>`
/// and pre-computed header/footer/active values the caller passes in.
fn panel_view(
    side_tag: &'static str,
    panel: &Entity<Panel>,
    header: gpui::AnyElement,
    footer_text: SharedString,
    active: bool,
    tokens: &TokenPalette,
    border: gpui::Hsla,
) -> impl IntoElement {
    let (bg, _fg) = if active {
        (tokens.color.panel_bg_active, tokens.color.panel_fg_active)
    } else {
        (
            tokens.color.panel_bg_inactive,
            tokens.color.panel_fg_inactive,
        )
    };
    let footer = footer_line(footer_text, panel.clone());
    gpui::div()
        .size_full()
        .bg(bg)
        .border_1()
        .border_color(if active {
            tokens.color.border_focus
        } else {
            border
        })
        .rounded_md()
        .child(panel_chrome(
            side_tag,
            header,
            footer,
            active,
            tokens,
            panel.clone(),
        ))
}

/// Loads `session.json` at `path`, distinguishing "no file yet" (the
/// ordinary first-launch case, gets only a log line) from "a file exists
/// but failed to load" (corrupt JSON, a schema version this build
/// predates, permission denied, ... -- a real "we lost your session"
/// event, T-4.3.7's "degrades to defaults with a notice" AC). Returns
/// `(session, notice)`: `session` is `None` in both failure cases either
/// way (there's nothing to restore from), `notice` is `Some` only for the
/// second one, meant for `Workspace::pending_notice`. A pure wrapper
/// around `duet_config::session::load` (aside from the two `tracing`
/// calls) specifically so this branching is unit-testable without a real
/// `Window`/`Workspace`, same reasoning as [`resolve_panel_session`].
fn load_session_with_notice(path: &Path) -> (Option<duet_config::Session>, Option<String>) {
    match duet_config::session::load(path) {
        Ok(session) => (Some(session), None),
        Err(duet_config::ConfigError::Read { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            tracing::info!(
                target: "duet_ui::workspace",
                "no existing session at {path:?}; starting fresh"
            );
            (None, None)
        }
        Err(err) => {
            tracing::warn!(
                target: "duet_ui::workspace",
                "session.json failed to load ({path:?}): {err}; starting fresh"
            );
            let notice = format!("Couldn't restore your last session ({err}) -- starting fresh.");
            (None, Some(notice))
        }
    }
}

/// T-5.2.5's startup recovery scan (FR-OPS-07): every [`RecoveryReport`]
/// `JournalReader::scan` finds under `dir` that still "needs attention" --
/// [`RecoveryReport::needs_attention`]: work left to finish (a dangling
/// intent, or -- for a job that never reached `JobFinished` -- a step it
/// had not got to) or an orphaned partial to clean up. Deliberately
/// **not** a plain filter on `last_outcome`. A journal whose last
/// record is `JobFinished { outcome: Completed, .. }` can still carry a
/// real orphaned partial (`JournalReader::scan`'s own doc comment: a crash
/// landing between that `Completion`/`JobFinished` pair and the last
/// partial's rename is exactly this case) -- filtering on `last_outcome`
/// instead would silently hide that leak, which is precisely the gap
/// `JournalReader::scan`'s own module doc comment says this method exists
/// to rule out.
///
/// A `state_dir` with no `jobs/` directory (nothing has ever run) is the
/// ordinary case: an empty list, no notice. A journal that cannot be read hides
/// none of the others, and is named in the notice, meant for
/// `Workspace::pending_notice`: nobody can say whether its operation was
/// finished. Nothing is done to it. That it is not known which drives failed is
/// said there as well, and first.
fn scan_startup_recovery_reports(dir: &Path) -> (Vec<RecoveryReport>, Option<String>) {
    let scanned = match JournalReader::scan_each(dir) {
        Ok(scanned) => scanned,
        Err(err) => {
            tracing::warn!(
                target: "duet_ui::workspace",
                err = ?err.to_string(),
                "startup recovery scan failed ({dir:?})"
            );
            let notice = format!("Couldn't check for interrupted operations: {err}");
            return (Vec::new(), Some(notice));
        }
    };
    for (path, err) in &scanned.unreadable {
        tracing::warn!(target: "duet_ui::workspace", "unreadable journal {path:?}: {err}");
    }
    let drives = scanned.unreadable_drives.map(|(path, err)| {
        tracing::warn!(target: "duet_ui::workspace", "unreadable: {path:?}: {err}");
        "Duet can't read which drives failed since the computer was started. Restart the computer \
         before you move files to a drive that had errors."
            .to_string()
    });
    let journals = scanned.unreadable.first().map(|(path, _)| {
        let more = match scanned.unreadable.len() - 1 {
            0 => String::new(),
            more => format!(" (and {more} more in that folder)"),
        };
        format!(
            "Couldn't read the record of an earlier operation, so it isn't known whether it was \
             finished: {}{more}. A newer version of Duet can read it if it wrote it. Move the \
             file away to stop this message.",
            path.display()
        )
    });
    let notices: Vec<String> = drives.into_iter().chain(journals).collect();
    let notice = (!notices.is_empty()).then(|| notices.join(" "));
    let mut reports = scanned.reports;
    reports.retain(RecoveryReport::needs_attention);
    (reports, notice)
}

/// Resolves one panel's initial tab list at startup: `session`'s saved
/// tabs (T-4.3.2), filtered down to the ones whose directory still exists
/// (a saved tab pointing at a since-deleted directory is silently dropped,
/// not surfaced as an error -- opening to a broken tab would be worse than
/// just not restoring it), or a single fresh tab at `fallback_dir` if
/// `session` is `None` (first launch, missing/corrupt `session.json`) or
/// every saved tab got filtered out. `session.active_tab` is clamped into
/// the *filtered* list, which can point at a different tab than originally
/// saved if entries before it were dropped -- an accepted imprecision for
/// a rare edge case (a tab's directory vanishing between runs), not worth
/// re-deriving which original tab the saved index meant.
fn resolve_panel_session(
    session: Option<&duet_config::SessionPanel>,
    fallback_dir: &Path,
) -> (Vec<SessionTab>, usize) {
    if let Some(session) = session {
        let tabs: Vec<SessionTab> = session
            .tabs
            .iter()
            .filter(|t| t.dir.is_dir())
            .cloned()
            .collect();
        if !tabs.is_empty() {
            let active = session.active_tab.min(tabs.len() - 1);
            return (tabs, active);
        }
    }
    (
        vec![SessionTab {
            dir: fallback_dir.to_path_buf(),
            locked: false,
            lock_dir_change: false,
            cursor_name: None,
            cursor_moved_from: None,
            sort_column: duet_config::SessionSortColumn::Name,
            sort_ascending: true,
            unsorted: false,
            view: "full".to_string(),
        }],
        0,
    )
}

/// Reads `settings.toml` at `path`, once, for [`StartupConfig::load`].
/// Any failure (missing file on first run, malformed TOML, a schema this
/// build predates, ...) falls back to `Settings::default()`'s documented
/// values and is logged once. Blocking I/O: it runs before the window
/// opens, never on the UI thread (`duet_config::guard`); a change made
/// while Duet runs arrives through `duet_config::watch` instead.
fn read_settings(path: &Path) -> duet_config::Settings {
    duet_config::settings::load(path)
        .and_then(|file| file.typed())
        .unwrap_or_else(|err| {
            tracing::info!(
                target: "duet_ui::workspace",
                "using default settings (settings.toml not loaded: {err})"
            );
            duet_config::Settings::default()
        })
}

/// `panels.orientation` (FR-NAV-01); anything unknown is side by side.
fn panel_orientation(settings: &duet_config::Settings) -> PanelOrientation {
    PanelOrientation::from_settings_str(&settings.panels.orientation)
}

/// `[panels.layouts.full]` (T-4.2.4); a section that is absent or
/// unusable (see `ColumnLayout::from_config`) yields the built-in default
/// layout.
fn column_layout(settings: &duet_config::Settings) -> ColumnLayout {
    settings
        .panels
        .layouts
        .get(crate::columns::FULL_VIEW)
        .and_then(ColumnLayout::from_config)
        .unwrap_or_default()
}

/// `appearance.icon_theme` (`None` for `"system"`) and
/// `appearance.show_icons` (T-4.2.6).
fn icon_settings(settings: &duet_config::Settings) -> (Option<String>, bool) {
    let theme = settings.appearance.icon_theme.trim().to_string();
    (
        (!theme.is_empty() && theme != "system").then_some(theme),
        settings.appearance.show_icons,
    )
}

/// The per-tab table settings (FR-SEL-06, FR-NAV-07, FR-NAV-13,
/// T-4.2.5). The quick-search idle timeout is clamped to
/// `docs/config-schema.md`'s documented `200..=5000` ms so a hand-edited
/// out-of-range value can't produce a timer that fires instantly or never.
fn file_table_settings(settings: &duet_config::Settings) -> FileTableSettings {
    FileTableSettings {
        mouse_mode: MouseMode::from_settings_str(&settings.selection.mouse_mode),
        quick_search_default_mode: QuickSearchMode::from_settings_str(
            &settings.navigation.quick_search_mode,
        ),
        quick_search_idle_timeout: Duration::from_millis(
            settings
                .navigation
                .quick_search_idle_timeout_ms
                .clamp(200, 5000) as u64,
        ),
        default_view: ViewMode::from_settings_str(&settings.panels.default_view),
        remember_view_per_tab: settings.panels.remember_view_per_tab,
        auto_refresh: settings.panels.auto_refresh,
        branch_show_hidden: settings.navigation.branch_view_show_hidden,
        branch_cross_filesystems: settings.navigation.branch_view_cross_filesystems,
        branch_max_entries: settings.navigation.branch_view_max_entries,
    }
}

/// `operations.delete_default` (T-5.2.6, FR-OPS-01/FR-CFG-07) with
/// `trash.enabled` folded in. `docs/config-schema.md` documents that
/// "when `trash.enabled == false`, `delete_default` cannot be `trash`" --
/// honored defensively here (that combination degrades to permanent)
/// rather than treated as a config error: a delete must still work when
/// someone hand-edits the two keys into disagreement.
fn delete_default_permanent(settings: &duet_config::Settings) -> bool {
    settings.operations.delete_default == "permanent" || !settings.trash.enabled
}

/// Reads `hotlist.toml`'s `entries` from `path` (T-4.3.5, FR-NAV-08), for
/// [`StartupConfig::load`]. A missing file (no bookmarks saved yet, the
/// ordinary case on first launch) or a malformed one both degrade to an
/// empty hotlist rather than failing startup.
fn load_hotlist_entries(path: &std::path::Path) -> Vec<HotlistEntry> {
    duet_config::hotlist::load(path)
        .and_then(|file| file.typed())
        .map(|hotlist| hotlist.entries)
        .unwrap_or_else(|err| {
            tracing::info!(
                target: "duet_ui::workspace",
                "using an empty hotlist (hotlist.toml not loaded yet: {err})"
            );
            Vec::new()
        })
}

/// Writes `entries` to `hotlist.toml` at `path`, creating the file (with
/// `schema_version` at the documented current version) if this is the
/// first write. Round-trip preserving for every other key, per
/// `duet-config`'s `ConfigFile::set` contract -- same pattern
/// the settings writer (`duet_config::writer`) also follows: only a
/// missing file starts from an empty document.
fn save_hotlist_entries(
    path: &std::path::Path,
    entries: &[HotlistEntry],
) -> duet_config::Result<()> {
    // Only a missing file starts from an empty list: a hotlist.toml that
    // does not parse (a hand-edit typo) is left alone, not replaced.
    let mut file = match duet_config::hotlist::load(path) {
        Ok(file) => file,
        Err(duet_config::ConfigError::Read { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            duet_config::HotlistFile::from_str(
                path,
                "schema_version = 1\nentries = []\n",
                &duet_config::MigrationRegistry::generic_v0_to_v1(),
                duet_config::hotlist::HOTLIST_SCHEMA_VERSION,
            )?
        }
        Err(err) => return Err(err),
    };
    file.set(
        &["entries"],
        duet_config::Hotlist::entries_to_toml_array(entries),
    );
    file.save()
}

/// `panels.splitter_ratio = ratio`, for the settings writer.
/// Rounded to 4 decimals, so the file reads `0.52`, not
/// `0.5199999809265137`.
fn splitter_ratio_patch(ratio: f32) -> duet_config::SettingsPatch {
    let rounded = (f64::from(ratio) * 10_000.0).round() / 10_000.0;
    duet_config::SettingsPatch::new(&["panels", "splitter_ratio"], rounded)
}

/// `panels.orientation`, for the settings writer.
fn orientation_patch(orientation: PanelOrientation) -> duet_config::SettingsPatch {
    duet_config::SettingsPatch::new(&["panels", "orientation"], orientation.as_settings_str())
}

/// `[panels.layouts.<view>].columns`, for the settings writer.
fn column_layout_patch(
    view: &str,
    layout: &duet_config::ColumnLayout,
) -> duet_config::SettingsPatch {
    duet_config::SettingsPatch::new(
        &["panels", "layouts", view, "columns"],
        duet_config::settings::column_layout_value(layout),
    )
}

/// The toast of a job that skipped something. Whole sentences per case (one
/// message id each once Fluent lands, T-9.1.14). A delete, and a job that
/// skipped everything, completes no files: nothing is said of them then.
fn finished_with_skips(files: u64, skipped: usize) -> String {
    match (files, skipped) {
        (0, 1) => "Finished, but 1 item was skipped.".to_string(),
        (0, n) => format!("Finished, but {n} items were skipped."),
        (1, 1) => "Finished: 1 file completed, 1 item skipped.".to_string(),
        (1, n) => format!("Finished: 1 file completed, {n} items skipped."),
        (files, 1) => format!("Finished: {files} files completed, 1 item skipped."),
        (files, n) => format!("Finished: {files} files completed, {n} items skipped."),
    }
}

/// Turns a finished T-5.2.1 copy/move job's outcome/report into one
/// human-readable toast, for `Workspace::new`'s `QueueManager` event-
/// consumer loop. A job that did everything asked gets none: the panels show
/// the result, and the operation manager keeps the record. Neither does
/// `Cancelled` -- the user asked for it. Every other `JobEvent` variant is ignored by
/// that loop entirely; a live progress UI (T-5.2.2) is a separate, later
/// task this one deliberately doesn't attempt.
fn summarize_job_finished(
    outcome: JobOutcome,
    report: &JobReport,
) -> Option<(NoticeLevel, String)> {
    match outcome {
        JobOutcome::Completed | JobOutcome::Cancelled => None,
        JobOutcome::CompletedWithSkips => Some((
            NoticeLevel::Warning,
            finished_with_skips(report.files_completed, report.skipped.len()),
        )),
        JobOutcome::Failed => {
            let first = report
                .errors
                .first()
                .map(|e| e.message.as_str())
                .unwrap_or("unknown error");
            let suffix = if report.errors.len() > 1 {
                format!(" ({} errors total)", report.errors.len())
            } else {
                String::new()
            };
            Some((NoticeLevel::Error, format!("Failed: {first}{suffix}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use duet_commands::CommandId;
    use duet_types::UnixPathBuf;
    use duet_vfs::ListOpts;
    // T-5.2.2: `JobState` itself is only ever inspected by this test
    // module's own assertions (`workspace.rs`'s non-test code only ever
    // reads a job's `JobState` indirectly, through `crate::
    // operation_manager`) -- imported here, not at the top of the file,
    // so a plain `cargo build` (no `cfg(test)`) doesn't warn about an
    // otherwise-unused import.
    use duet_ops::JobState;
    use duet_widgets::layout::Root;
    // T-5.2.2's own overlay-internal actions -- declared in
    // `crate::operation_manager`, not `workspace.rs`, so (unlike
    // `OpenOperationManager`, defined right in this file and already
    // reachable via `use super::*;` below) they need naming explicitly.
    use crate::operation_manager::{
        OperationManagerCancelSelected, OperationManagerCursorDown, OperationManagerCursorUp,
        OperationManagerMoveEarlier, OperationManagerMoveLater, OperationManagerOpenReport,
        OperationManagerPauseSelected, OperationManagerResumeQueue, OperationManagerResumeSelected,
    };
    // T-5.2.4's own overlay-internal actions -- same reasoning as the
    // `operation_manager` import right above: declared in
    // `crate::job_report_dialog`, not here.
    use crate::job_report_dialog::{CloseJobReport, RerunFailedItems};
    use duet_widgets::list::ListDelegate as _;
    use duet_widgets::table::TableDelegate as _;
    use gpui::{TestAppContext, VisualTestContext};

    // T-5.2.3's own overlay-internal actions -- same reasoning as the
    // `operation_manager` import right above: declared in
    // `crate::conflict_dialog`, not `workspace.rs`, so they need naming
    // explicitly (unlike `OpenOperationManager`-style actions declared
    // right in this file).
    use crate::conflict_dialog::{
        ConflictAbortAll, ConflictAbortThis, ConflictAutoRenameAll, ConflictAutoRenameThis,
        ConflictFocusNext, ConflictFocusPrev, ConflictHashDest, ConflictHashSource,
        ConflictOverwriteAll, ConflictOverwriteIfDifferentSizeAll,
        ConflictOverwriteIfDifferentSizeThis, ConflictOverwriteIfOlderAll,
        ConflictOverwriteIfOlderThis, ConflictOverwriteThis, ConflictRename, ConflictSkipAll,
        ConflictSkipThis,
    };
    // T-5.2.6's own overlay-internal actions -- same reasoning as the two
    // imports above: declared in `crate::delete_dialog`, not here.
    use crate::delete_dialog::{CancelDelete, ConfirmDelete, ToggleTrashPermanent};
    // T-5.2.8's own overlay-internal action -- same reasoning as the three
    // imports above: declared in `crate::attributes_dialog`, not here.
    use crate::attributes_dialog::ToggleRecursiveApply;
    // T-5.2.5's own overlay-internal actions -- same reasoning as the four
    // imports above: declared in `crate::recovery_dialog`, not here.
    use crate::recovery_dialog::{
        CloseRecoveryDialog, RecoveryDialogCursorDown, RecoveryDialogCursorUp,
        RecoveryDialogDiscard, RecoveryDialogResume, RecoveryDialogToggleInspect,
    };
    // T-5.3.2 phase 2's own overlay-internal actions -- same reasoning as
    // the imports above: declared in `crate::trash_dialog`, not here.
    use crate::trash_dialog::{
        TrashDialogCursorDown, TrashDialogDeleteSelected, TrashDialogEmpty, TrashDialogRestore,
        TrashDialogToggleMark,
    };
    use duet_ops::{
        ConflictPolicy, ConflictPrompt, ConflictResolution, ConflictScope, Journal, JournalRecord,
        StepOutcome,
    };
    use duet_types::{EntryId, EntryKind, Metadata, Timestamp};
    use duet_widgets::input::IndentInline;

    use super::*;

    mod command_lines;
    mod cursor_nobody_placed;
    mod delete_question;
    mod exactly_what_was_chosen;
    mod fast_keys;
    mod filter_and_cursor;
    mod focus_after_clicks;
    mod gone_destination;
    mod keyboard_stays;
    mod line_breaks;
    mod look_alikes;
    mod path_bar_leaves;
    mod prefilled_fields;
    mod stale_rows;
    mod the_same_file;
    mod while_planning;

    /// Marks the calling thread as the UI thread for both guards
    /// (`duet_vfs::local` and `duet_config::guard`) until dropped.
    struct UiThreadGuards;

    impl UiThreadGuards {
        fn arm() -> Self {
            duet_vfs::local::mark_ui_thread();
            duet_config::guard::mark_ui_thread();
            Self
        }
    }

    impl Drop for UiThreadGuards {
        fn drop(&mut self) {
            duet_vfs::local::unmark_ui_thread();
            duet_config::guard::unmark_ui_thread();
        }
    }

    /// `panels.splitter_ratio` as `settings.toml` at `path` has it now.
    fn load_splitter_ratio(path: &Path) -> f32 {
        read_settings(path).panels.splitter_ratio
    }

    /// `panels.orientation` as `settings.toml` at `path` has it now.
    fn load_panel_orientation(path: &Path) -> PanelOrientation {
        panel_orientation(&read_settings(path))
    }

    /// `[panels.layouts.full]` as `settings.toml` at `path` has it now.
    fn load_column_layout(path: &Path) -> ColumnLayout {
        column_layout(&read_settings(path))
    }

    /// `operations.confirm_delete` as `settings.toml` at `path` has it now.
    fn load_confirm_delete_policy(path: &Path) -> String {
        read_settings(path).operations.confirm_delete
    }

    /// The delete target as `settings.toml` at `path` has it now.
    fn load_delete_default_permanent(path: &Path) -> bool {
        delete_default_permanent(&read_settings(path))
    }

    /// Serializes every test that touches `$XDG_CONFIG_HOME`/
    /// `$XDG_STATE_HOME` (env vars are process-global state, and `cargo
    /// test` runs tests concurrently across threads by default) --
    /// mirrors `duet-config`'s own `paths::tests::temp_env` helper, which
    /// this crate doesn't have direct access to (different crate).
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Builds a real `Workspace` (both panels, the palette index, the
    /// works) inside a real test window, with `$XDG_CONFIG_HOME`/
    /// `$XDG_STATE_HOME` pointed at a fresh tempdir for the duration of
    /// `f` -- without this, `StartupConfig::load`'s `settings_path()`/
    /// `session_path()` calls would read whatever the *real* machine
    /// running the test happens to have at `~/.config/duet`/
    /// `~/.local/state/duet`, making the test's behavior depend on the
    /// environment it happens to run in. Same real-multi-thread-Tokio-
    /// runtime rationale as `panel.rs`'s `with_panel`: both panels'
    /// `FileTable`s spawn real background listing loads.
    fn with_workspace(
        cx: &mut TestAppContext,
        f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext),
    ) {
        with_configured_workspace(cx, None, |workspace, vcx, _data_dir| f(workspace, vcx));
    }

    /// [`with_workspace`] plus two things only T-5.2.6's own tests need:
    /// a `settings.toml` written into the temporary `$XDG_CONFIG_HOME`
    /// *before* `StartupConfig::load` reads it (the delete policy/default
    /// are loaded exactly once, before construction), and the temporary
    /// `$XDG_DATA_HOME` handed to the closure so a trash-mode test can
    /// assert against `duet_config::paths::trash_files_dir()`'s real
    /// result without ever touching the machine's own
    /// `~/.local/share/Trash`. `$XDG_DATA_HOME` is redirected for *every*
    /// test through this helper, not just the trash ones, for the same
    /// reason `$XDG_CONFIG_HOME`/`$XDG_STATE_HOME` already are: a test
    /// must not be able to write into the real user's data directory even
    /// by accident.
    fn with_configured_workspace(
        cx: &mut TestAppContext,
        settings_toml: Option<&str>,
        f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext, &Path),
    ) {
        with_configured_workspace_inner(cx, settings_toml, |_duet_state_dir| {}, f);
    }

    /// [`with_configured_workspace`] plus one thing only T-5.2.5's own
    /// recovery tests need: a `pre_construct` hook that runs after
    /// `$XDG_STATE_HOME` is redirected but *before* `StartupConfig::load`'s
    /// startup `JournalReader::scan` runs against it -- the one thing no
    /// existing helper offers, since every other test only ever needs to
    /// touch the redirected directories *after* construction (`with_
    /// configured_workspace`'s own `&Path` parameter to `f`). `pre_construct`
    /// receives `duet_config::paths::duet_state_dir()`'s own real result
    /// (not the bare `$XDG_STATE_HOME` tempdir root -- i.e. exactly the
    /// path `Journal::open`/`JournalReader::scan` themselves use), so a
    /// test can write real journal files with `duet_ops::Journal` directly
    /// and have the startup scan see exactly what it wrote.
    ///
    /// A sibling function rather than a new parameter threaded through
    /// [`with_configured_workspace`] itself: every one of that function's
    /// thirteen existing call sites would otherwise need touching just to
    /// pass a no-op closure, for a hook only this one task's tests need.
    fn with_configured_workspace_and_recovery_seed(
        cx: &mut TestAppContext,
        pre_construct: impl FnOnce(&Path),
        f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext, &Path),
    ) {
        with_configured_workspace_inner(cx, None, pre_construct, f);
    }

    /// The test's Tokio runtime, shut down with a bounded wait when dropped
    /// -- including while a failed assertion unwinds. A plain `Runtime`
    /// drop waits for every worker, and a job whose executor is parked in
    /// `InteractiveConflictResolver::resolve` (waiting for a conflict
    /// dialog nobody will answer now) never finishes: a failing test then
    /// hung until nextest's timeout instead of failing at once.
    struct TestRuntime(Option<tokio::runtime::Runtime>);

    impl TestRuntime {
        fn handle(&self) -> tokio::runtime::Handle {
            self.0
                .as_ref()
                .expect("present until dropped")
                .handle()
                .clone()
        }
    }

    impl Drop for TestRuntime {
        fn drop(&mut self) {
            if let Some(runtime) = self.0.take() {
                runtime.shutdown_timeout(Duration::from_secs(1));
            }
        }
    }

    fn with_configured_workspace_inner(
        cx: &mut TestAppContext,
        settings_toml: Option<&str>,
        pre_construct: impl FnOnce(&Path),
        f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext, &Path),
    ) {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let config_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let prev_config = std::env::var_os("XDG_CONFIG_HOME");
        let prev_state = std::env::var_os("XDG_STATE_HOME");
        let prev_data = std::env::var_os("XDG_DATA_HOME");
        // SAFETY: serialized by ENV_LOCK above; no other thread in this
        // test binary reads these specific vars concurrently.
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", config_dir.path());
            std::env::set_var("XDG_STATE_HOME", state_dir.path());
            std::env::set_var("XDG_DATA_HOME", data_dir.path());
        }
        if let Some(body) = settings_toml {
            let dir = config_dir.path().join("duet");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("settings.toml"), body).unwrap();
        }
        // Runs after the redirect above but before `StartupConfig::load`'s
        // startup recovery scan -- see this function's own doc comment.
        // `duet_state_dir()` cannot fail here: `$XDG_STATE_HOME` was just
        // set, unconditionally, two lines above.
        pre_construct(&duet_config::paths::duet_state_dir().unwrap());

        let tokio_rt = TestRuntime(Some(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("failed to start a test Tokio runtime"),
        ));
        let tokio_handle = tokio_rt.handle();

        cx.update(|cx| {
            duet_widgets::init(cx);
            duet_widgets::theme::TokenPalette::built_in(duet_widgets::theme::ThemeMode::Dark)
                .install(cx);
            bind_all_keys(cx);
        });

        // Read on this thread before it is marked, as `run` does.
        let startup = StartupConfig::load();
        let mut workspace_cell: Option<Entity<Workspace>> = None;
        // Construction runs with both UI-thread guards armed, as in `run`:
        // a file read creeping back into `Workspace::new` panics here.
        let armed = UiThreadGuards::arm();
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| Workspace::new(window, cx, tokio_handle.clone(), startup));
            workspace_cell = Some(workspace.clone());
            Root::new(workspace, window, cx)
        });
        drop(armed);
        let workspace = workspace_cell.expect("the window-build closure always constructs one");
        // The per-mount half of the trash browser's scan reads the real
        // mount table, which no `$XDG_*` redirect above can touch -- so
        // it's switched off explicitly, the same way and for the same
        // reason the home-trash half is pointed at `data_dir`. Without
        // this, every trash-browser test picks up whatever the developer
        // actually has in a second drive's `.Trash-<uid>`.
        workspace.update(vcx, |ws, _cx| {
            ws.trash_mount_scan = MountScan::Explicit(Vec::new());
        });

        f(workspace, vcx, data_dir.path());

        // SAFETY: still serialized by ENV_LOCK.
        unsafe {
            match prev_config {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            match prev_state {
                Some(v) => std::env::set_var("XDG_STATE_HOME", v),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
            match prev_data {
                Some(v) => std::env::set_var("XDG_DATA_HOME", v),
                None => std::env::remove_var("XDG_DATA_HOME"),
            }
        }
    }

    #[gpui::test]
    fn open_command_palette_captures_the_focused_panel_and_focuses_the_palette(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.update_in(vcx, |ws, window, cx| ws.open_command_palette(window, cx));

            workspace.read_with(vcx, |ws, _| {
                assert_eq!(ws.palette_target_panel, PanelSide::Left);
                assert!(ws.command_palette.is_some());
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            vcx.update(|window, _cx| {
                assert!(
                    !left_handle.is_focused(window),
                    "focus must move onto the palette's own query input, not stay on the panel"
                );
            });
        });
    }

    #[gpui::test]
    fn close_command_palette_restores_previous_focus(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.update_in(vcx, |ws, window, cx| ws.open_command_palette(window, cx));
            workspace.update_in(vcx, |ws, window, cx| ws.close_command_palette(window, cx));

            workspace.read_with(vcx, |ws, _| assert!(ws.command_palette.is_none()));
            vcx.update(|window, _cx| {
                assert!(
                    left_handle.is_focused(window),
                    "closing the palette must restore focus to whatever had it before"
                );
            });
        });
    }

    /// UAT regression: a real mouse click on the backdrop (well outside
    /// the centered card -- the palette's own top padding is 96px, so a
    /// click near the window's top-left corner is always on the backdrop
    /// regardless of window size) must close the palette, not fall
    /// through and activate whatever panel is underneath. Drives this
    /// through a real simulated click (`VisualTestContext::simulate_click`),
    /// not a direct method call -- this is specifically what the
    /// `.occlude()`/`on_mouse_down_out` wiring exists to guarantee.
    #[gpui::test]
    fn clicking_the_backdrop_closes_the_palette_instead_of_reaching_the_panel_underneath(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.update_in(vcx, |ws, window, cx| ws.open_command_palette(window, cx));
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.simulate_click(gpui::point(px(5.), px(5.)), gpui::Modifiers::default());
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.command_palette.is_none(),
                    "a click on the backdrop must close the palette"
                );
            });
            vcx.update(|window, _cx| {
                assert!(
                    left_handle.is_focused(window),
                    "the click must not have reached the panel underneath -- closing the \
                     palette should simply restore focus to what had it before, not leave \
                     the panel independently focused via a click that fell through"
                );
            });
        });
    }

    /// UAT regression (window chrome): a click on the titlebar's drag
    /// region -- what starts a window move, and what a double-click
    /// maximizes through on Linux -- must not move keyboard focus off the
    /// active panel. `Workspace`'s root `.track_focus(..)` makes GPUI
    /// register an automatic "focus me on mouse-down" listener for the
    /// whole root, and the titlebar is a child of that root with no focus
    /// story of its own, so without an explicit opt-out every titlebar
    /// click bubbled up and handed focus to the workspace root instead.
    #[gpui::test]
    fn clicking_the_titlebar_drag_region_keeps_panel_focus(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            workspace.update(vcx, |ws, cx| {
                ws.force_client_decorations = Some(true);
                cx.notify();
            });
            focus_left_panel(&workspace, vcx);
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));

            // Well inside the bar (34px tall), far from the control icons
            // at its right edge.
            vcx.simulate_click(gpui::point(px(300.), px(17.)), gpui::Modifiers::default());
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.update(|window, _cx| {
                assert!(
                    left_handle.is_focused(window),
                    "a titlebar click must leave keyboard focus on the panel that had it"
                );
            });
        });
    }

    /// Which drives failed is not a record that can be moved away, and is not
    /// told as one.
    #[test]
    fn unreadable_failed_drives_are_told_apart_from_unreadable_operations() {
        let state = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(state.path().join("jobs")).unwrap();
        let notice = || super::scan_startup_recovery_reports(state.path()).1;
        assert_eq!(notice(), None);
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        let name = format!("failed-drives.{}", boot.trim());
        std::os::unix::fs::symlink("elsewhere", state.path().join(name)).unwrap();
        let drives = notice().unwrap();
        assert!(drives.contains("Restart the computer"), "{drives}");
        assert!(!drives.contains("Move the file away"), "{drives}");
        std::fs::write(state.path().join("jobs/1.journal"), b"{}\n{}\n").unwrap();
        std::fs::write(state.path().join("jobs/2.journal"), b"{\"New\":{}}\n").unwrap();
        let both = notice().unwrap();
        assert!(both.starts_with(&drives), "{both}");
        assert!(both.contains("Move the file away"), "{both}");
    }

    #[test]
    fn the_window_title_names_the_folder() {
        assert_eq!(
            window_title(Path::new("/home/u/src")),
            "Duet \u{2014} /home/u/src"
        );
    }

    /// The title follows the active panel's folder.
    #[gpui::test]
    fn the_window_title_follows_the_active_panels_folder(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &left_table, dir.path().to_path_buf());
            focus_left_panel(&workspace, vcx);
            let _ = vcx.update(|window, cx| window.draw(cx));
            let shown = workspace.read_with(vcx, |ws, _| ws.window_title_dir.clone());
            assert_eq!(shown.as_deref(), Some(dir.path()));
            // Duet's own bar (GNOME) shows the same text as the window title.
            let text = workspace.read_with(vcx, |ws, _| ws.window_title_text.clone());
            assert_eq!(text.as_ref(), window_title(dir.path()));
        });
    }

    /// GNOME (client-decorated): Duet's own bar shows the folder, and a
    /// path far wider than the window is cut short instead of pushing the
    /// three window buttons (34 px each) off the bar.
    #[gpui::test]
    fn a_long_folder_in_the_own_title_bar_leaves_the_window_buttons(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            workspace.update(vcx, |ws, cx| {
                ws.force_client_decorations = Some(true);
                cx.notify();
            });
            let root = tempfile::tempdir().unwrap();
            let mut deep = root.path().to_path_buf();
            for _ in 0..6 {
                deep.push("a-rather-long-directory-name-for-the-title-bar");
            }
            std::fs::create_dir_all(&deep).unwrap();
            focus_left_panel_at(&workspace, vcx, &deep);
            let width = px(400.);
            vcx.simulate_resize(gpui::size(width, px(300.)));
            vcx.run_until_parked();
            let _ = vcx.update(|window, cx| window.draw(cx));
            let title = vcx
                .debug_bounds("own-title")
                .expect("the own title bar is drawn");
            assert!(
                title.right() <= width - px(3. * 34.),
                "the title ends at {:?}, over the window buttons",
                title.right()
            );
        });
    }

    /// The cursor row's fill is a layer of its own over the whole row, so the
    /// row's hover background never ends up behind the cursor's text.
    #[gpui::test]
    fn the_cursor_fill_covers_a_hovered_row(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.txt"), "a").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let fill = |vcx: &mut VisualTestContext| {
                let _ = vcx.update(|window, cx| window.draw(cx));
                vcx.debug_bounds("file-table-cursor-fill")
                    .expect("the active panel's cursor is filled")
            };
            let before = fill(vcx);
            vcx.simulate_mouse_move(before.center(), None, gpui::Modifiers::none());
            assert_eq!(fill(vcx), before);
            let panel = vcx.debug_bounds("workspace-left-panel").unwrap();
            assert!(before.size.width >= panel.size.width - px(4.), "{before:?}");
        });
    }

    /// So does a marked row's tint.
    #[gpui::test]
    fn a_marked_row_keeps_its_tint_under_the_mouse(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            for name in ["a.txt", "b.txt"] {
                std::fs::write(dir.path().join(name), "a").unwrap();
            }
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            table.update(vcx, |t, cx| t.select_file_by_name("a.txt", cx));
            // Marks it and moves the cursor to the next.
            vcx.simulate_keystrokes("insert");
            let fill = |vcx: &mut VisualTestContext| {
                let _ = vcx.update(|window, cx| window.draw(cx));
                let marked = vcx.debug_bounds("file-table-marked-fill");
                marked.expect("a marked row is tinted")
            };
            let before = fill(vcx);
            assert_ne!(Some(before), vcx.debug_bounds("file-table-cursor-fill"));
            vcx.simulate_mouse_move(before.center(), None, gpui::Modifiers::none());
            assert_eq!(fill(vcx), before);
        });
    }

    /// A line break in a folder's name, with text of both directions around
    /// it, is escaped in the path bar and the tab, has a sign in the path
    /// bar's field, and Enter there leads to that folder.
    #[gpui::test]
    fn a_folder_with_a_line_break_in_its_name_is_drawn(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let broken = dir.path().join("two\n\u{5d0}\u{5d1}\u{5d2}");
            let inner = broken.join("inner");
            std::fs::create_dir_all(&inner).unwrap();
            let escaped = "two[U+000A]\u{5d0}\u{5d1}\u{5d2}";

            for place in [&inner, &broken] {
                focus_left_panel_at(&workspace, vcx, place);
                let _ = vcx.update(|window, cx| window.draw(cx));
            }
            let labels =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).tab_labels_for_test(cx));
            assert_eq!(labels, [escaped]);
            let last = crate::path_bar::breadcrumb_segments(broken.as_path())
                .pop()
                .unwrap();
            assert_eq!(last.label, escaped);

            let bar = open_path_bar_state(&workspace, vcx);
            bar.read_with(vcx, |bar, cx| {
                assert_eq!(bar.value(cx), broken.to_string_lossy());
            });
            vcx.simulate_keystrokes("/ i tab");
            wait_until(vcx, |vcx| {
                bar.read_with(vcx, |bar, cx| {
                    bar.value(cx) == format!("{}/", inner.display())
                })
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            // Not the key: a simulated Enter also types a line break.
            vcx.update(|window, cx| bar.update(cx, |bar, cx| bar.confirm(window, cx)));
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.path_bar.is_none())
            });
            workspace.read_with(vcx, |ws, cx| {
                let table = ws.left_panel.read(cx).active_table().read(cx);
                assert_eq!(*table.location(), *inner.as_path());
            });
        });
    }

    /// The current folder and the pencil stay inside the panel, however long
    /// the path or the folder's own name.
    #[gpui::test]
    fn the_path_bar_shows_the_current_folder_in_a_narrow_window(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let root = tempfile::tempdir().unwrap();
            let deep = root
                .path()
                .join("one-folder/another-folder/a-third-folder/last");
            let long = root.path().join("a-very-long-folder-name-".repeat(6));
            for dir in [&deep, &long] {
                std::fs::create_dir_all(dir).unwrap();
                focus_left_panel_at(&workspace, vcx, dir);
                for width in [640., 1200.] {
                    vcx.simulate_resize(gpui::size(px(width), px(420.)));
                    for _ in 0..3 {
                        vcx.run_until_parked();
                        let _ = vcx.update(|window, cx| window.draw(cx));
                    }
                    let panel = vcx.debug_bounds("workspace-left-panel").unwrap();
                    let last = vcx.debug_bounds("crumb-left-last").unwrap();
                    let pencil = vcx.debug_bounds("path-bar-edit-left").unwrap();
                    assert!(last.size.width > px(20.), "{last:?}");
                    assert!(last.left() >= panel.left() && last.right() <= pencil.left());
                    assert!(pencil.right() <= panel.right(), "{pencil:?} {panel:?}");
                }
            }
        });
    }

    /// The window is made smaller, once: no other event and no draw of the
    /// test's own is needed for the columns and the path to fit it. And it
    /// comes to rest.
    #[gpui::test]
    fn a_resize_alone_fits_the_columns_and_the_path(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let root = tempfile::tempdir().unwrap();
            let deep = root.path().join("one-folder/another-folder/a-third/last");
            std::fs::create_dir_all(&deep).unwrap();
            std::fs::write(deep.join(LONG_NAME), "x").unwrap();
            focus_left_panel_at(&workspace, vcx, &deep);
            let table = left_active_table(&workspace, vcx);
            for (width, columns) in [(1200., 3), (640., 2), (900., 3), (700., 2)] {
                vcx.simulate_resize(gpui::size(px(width), px(420.)));
                // Read without `run_until_parked`, which would draw again
                // for anything that waits.
                let drawn = table.read_with(vcx, |t, cx| t.drawn_columns(cx));
                assert_eq!(drawn.len(), columns, "{width}: {drawn:?}");
                let panel = vcx.debug_bounds("workspace-left-panel").unwrap();
                let state = table.read_with(vcx, |t, _| t.state().entity_id());
                let last = format!("file-table-header-{state}-{}", columns - 1);
                let size = vcx.debug_bounds(last.leak()).unwrap();
                assert!(size.right() <= panel.right(), "{width}: {size:?} {panel:?}");
                let last = vcx.debug_bounds("crumb-left-last").unwrap();
                let pencil = vcx.debug_bounds("path-bar-edit-left").unwrap();
                assert!(last.right() <= pencil.left(), "{width}: {last:?}");
                assert!(pencil.right() <= panel.right(), "{pencil:?} {panel:?}");
            }
        });
    }

    /// Attr has no key, and its header can be left out for want of room.
    #[gpui::test]
    fn the_palette_sorts_by_attributes(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            focus_left_panel(&workspace, vcx);
            run_palette_entry(&workspace, vcx, "sort.by_attributes");
            assert_eq!(
                table.read_with(vcx, |t, cx| t.sort_state(cx)),
                (duet_index::SortColumn::Attributes, true)
            );
        });
    }

    const LONG_NAME: &str = "IMG_20251224_a_long_day_out.jpeg";

    /// How [`LONG_NAME`] is drawn, if it is cut in the middle.
    fn drawn_name(vcx: &mut VisualTestContext) -> Option<String> {
        let len = LONG_NAME.len();
        (1..len)
            .flat_map(|head| (head + 1..len).map(move |tail| (head, tail)))
            .map(|(head, tail)| format!("{}\u{2026}{}", &LONG_NAME[..head], &LONG_NAME[tail..]))
            .find(|name| {
                let selector = format!("file-text-{name}").leak();
                vcx.debug_bounds(selector).is_some()
            })
    }

    /// The smallest window (640 px) and a wide one: Name has its room, and
    /// nothing in the two bottom lines is drawn in part or runs together.
    #[gpui::test]
    fn a_narrow_window_keeps_the_names_and_whole_items_in_the_bottom_lines(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            let layout = table.read_with(vcx, |t, cx| t.column_layout(cx));
            let resize = |vcx: &mut VisualTestContext, width: f32| {
                vcx.simulate_resize(gpui::size(px(width), px(420.)));
                for _ in 0..3 {
                    vcx.run_until_parked();
                    let _ = vcx.update(|window, cx| window.draw(cx));
                }
                table.read_with(vcx, |t, cx| t.drawn_columns(cx))
            };
            let keys: Vec<&'static str> = (1..=12)
                .map(|n| &*Box::leak(format!("function-key-F{n}").into_boxed_str()))
                .collect();
            // The keys on the first line, which end within the window and do
            // not touch.
            let whole_keys = |vcx: &mut VisualTestContext, width: f32| {
                let all: Vec<_> = keys
                    .iter()
                    .map(|key| vcx.debug_bounds(key).expect("laid out"))
                    .collect();
                let line = all[0].top();
                let shown: Vec<_> = all.iter().take_while(|b| b.top() == line).collect();
                assert!(shown.iter().all(|b| b.right() <= px(width)));
                assert!(shown.windows(2).all(|b| b[0].right() < b[1].left()));
                for dropped in &all[shown.len()..] {
                    assert!(dropped.top() >= all[0].bottom(), "drawn in part");
                }
                shown.len()
            };

            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(LONG_NAME), "x").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            let wide = resize(vcx, 1200.);
            let names: Vec<&str> = wide.iter().map(|(key, _)| *key).collect();
            assert_eq!(names, ["name", "size", "modified"]);
            assert_eq!(whole_keys(vcx, 1200.), 12);
            assert_eq!(drawn_name(vcx), None, "whole, or not here");

            let narrow = resize(vcx, 640.);
            let names: Vec<&str> = narrow.iter().map(|(key, _)| *key).collect();
            assert_eq!(names, ["name", "size"]);
            assert!(narrow[0].1 >= crate::columns::NAME_ROOM, "{narrow:?}");
            let name = drawn_name(vcx).expect("cut, with an ellipsis");
            assert!(name.ends_with("t.jpeg"), "{name}");
            let shown = whole_keys(vcx, 640.);
            assert!((6..12).contains(&shown), "{shown}");

            assert_eq!(
                table.read_with(vcx, |t, cx| t.column_layout(cx)),
                layout,
                "the layout is as the user set it"
            );
            // By the date, whose column there is no room for.
            vcx.simulate_keystrokes("ctrl-f5");
            let order = |vcx: &mut VisualTestContext| {
                table.read_with(vcx, |t, cx| t.unseen_order_text(cx).is_some())
            };
            assert!(order(vcx));
            assert_eq!(resize(vcx, 1200.), wide, "and all is back");
            assert!(!order(vcx), "the header has the arrow");
        });
    }

    /// G3 UAT round 2 (COSMIC): a server-decorated window shows only the
    /// compositor's title bar; a client-decorated one (GNOME) keeps Duet's.
    /// The panels move up into the space the bar took.
    #[gpui::test]
    fn the_own_title_bar_is_drawn_only_for_client_decorations(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            let panel_top = |vcx: &mut VisualTestContext| {
                let _ = vcx.update(|window, cx| window.draw(cx));
                left_table.read_with(vcx, |t, _| t.viewport_origin_y())
            };

            let draws = vcx.update(|window, cx| workspace.read(cx).draws_own_title_bar(window));
            assert!(!draws, "the test window is server-decorated: no own bar");
            let server_top = panel_top(vcx);

            workspace.update(vcx, |ws, cx| {
                ws.force_client_decorations = Some(true);
                cx.notify();
            });
            let draws = vcx.update(|window, cx| workspace.read(cx).draws_own_title_bar(window));
            assert!(draws);
            let client_top = panel_top(vcx);
            assert!(
                client_top > server_top,
                "the bar takes room above the panels only when drawn \
                 ({client_top} vs {server_top})"
            );
        });
    }

    // -- T-4.3.4 path bar --------------------------------------------------

    fn open_path_bar_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<crate::path_bar::PathBarState> {
        vcx.dispatch_action(GotoPath);
        let _ = vcx.update(|window, cx| window.draw(cx));
        workspace
            .read_with(vcx, |ws, _| ws.path_bar.clone())
            .expect("Ctrl+L must open the path bar")
    }

    /// `Ctrl+L` opens the focused panel's path bar, pre-filled with its
    /// directory, with keyboard focus in the field, and the panel's chrome
    /// still reads as active while the bar has focus.
    #[gpui::test]
    fn ctrl_l_opens_the_path_bar_prefilled_and_focused(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            let bar = open_path_bar_state(&workspace, vcx);
            bar.read_with(vcx, |bar, cx| {
                assert_eq!(bar.side(), PanelSide::Left);
                assert_eq!(bar.value(cx), dir.path().to_string_lossy());
            });
            vcx.update(|window, cx| {
                assert!(
                    bar.read(cx).is_focused(window, cx),
                    "the bar's input must take keyboard focus on open"
                );
            });
            // Opening it again on the same side is a no-op, not a second bar.
            vcx.dispatch_action(GotoPath);
            let _ = vcx.update(|window, cx| window.draw(cx));
            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.path_bar
                        .as_ref()
                        .is_some_and(|b| b.entity_id() == bar.entity_id())
                );
            });
        });
    }

    /// `Enter` on a real directory navigates the panel there, closes the
    /// bar, and returns focus to the panel's table.
    #[gpui::test]
    fn enter_in_the_path_bar_navigates_closes_and_restores_focus(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let sub = dir.path().join("sub");
            std::fs::create_dir(&sub).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));

            let bar = open_path_bar_state(&workspace, vcx);
            bar.update_in(vcx, |bar, window, cx| {
                bar.set_value_for_test(&sub.to_string_lossy(), window, cx);
            });
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });

            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            wait_until(vcx, |vcx| {
                left_table.read_with(vcx, |t, _| t.current_dir() == sub)
            });
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.path_bar.is_none())
            });
            vcx.update(|window, _cx| {
                assert!(
                    left_handle.is_focused(window),
                    "after navigating, focus must be back on the panel's table"
                );
            });
        });
    }

    /// A relative entry resolves against the panel's directory and `~`
    /// against `$HOME` -- exercised end to end through the same `Enter`.
    #[gpui::test]
    fn a_relative_path_in_the_bar_resolves_against_the_panel_directory(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let nested = dir.path().join("a").join("b");
            std::fs::create_dir_all(&nested).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            let bar = open_path_bar_state(&workspace, vcx);
            bar.update_in(vcx, |bar, window, cx| {
                bar.set_value_for_test("a/./b/", window, cx)
            });
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });

            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            wait_until(vcx, |vcx| {
                left_table.read_with(vcx, |t, _| t.current_dir() == nested)
            });
        });
    }

    /// `Esc` closes the bar without navigating and restores focus.
    #[gpui::test]
    fn escape_in_the_path_bar_cancels_and_restores_focus(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));

            let bar = open_path_bar_state(&workspace, vcx);
            bar.update_in(vcx, |bar, window, cx| {
                bar.set_value_for_test("/nowhere", window, cx)
            });
            vcx.dispatch_action(duet_widgets::input::Escape);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, cx| {
                assert!(ws.path_bar.is_none(), "Esc must close the bar");
                assert_eq!(
                    ws.left_panel.read(cx).active_table().read(cx).current_dir(),
                    dir.path(),
                    "Esc must not navigate"
                );
            });
            vcx.update(|window, _cx| assert!(left_handle.is_focused(window)));
        });
    }

    /// `Enter` on something that is not a directory keeps the bar open and
    /// says why, inline; the next edit clears the message.
    #[gpui::test]
    fn a_non_directory_entry_keeps_the_path_bar_open_with_an_inline_error(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("plain.txt");
            std::fs::write(&file, b"x").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            let bar = open_path_bar_state(&workspace, vcx);
            bar.update_in(vcx, |bar, window, cx| {
                bar.set_value_for_test(&file.to_string_lossy(), window, cx);
            });
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            wait_until(vcx, |vcx| {
                bar.read_with(vcx, |bar, _| bar.error().is_some())
            });
            workspace.read_with(vcx, |ws, _| assert!(ws.path_bar.is_some()));
            bar.read_with(vcx, |bar, _| {
                assert!(
                    bar.error()
                        .unwrap()
                        .starts_with("Not a folder or an archive: ")
                );
            });

            vcx.simulate_input("x");
            let _ = vcx.update(|window, cx| window.draw(cx));
            bar.read_with(vcx, |bar, _| {
                assert!(bar.error().is_none(), "an edit clears it")
            });
        });
    }

    /// `Tab` completes a unique directory (with a trailing `/`), and for an
    /// ambiguous prefix extends to the common prefix and lists the
    /// candidates -- against the real filesystem, off the UI thread.
    #[gpui::test]
    fn tab_in_the_path_bar_completes_directories(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            for name in ["alpha", "alphabet", "beta"] {
                std::fs::create_dir(dir.path().join(name)).unwrap();
            }
            std::fs::write(dir.path().join("betamax.txt"), b"not a dir").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let bar = open_path_bar_state(&workspace, vcx);
            let root = dir.path().to_string_lossy().into_owned();

            bar.update_in(vcx, |bar, window, cx| {
                bar.set_value_for_test(&format!("{root}/b"), window, cx);
            });
            vcx.dispatch_action(IndentInline);
            wait_until(vcx, |vcx| {
                bar.read_with(vcx, |bar, cx| bar.value(cx) == format!("{root}/beta/"))
            });
            bar.read_with(vcx, |bar, _| assert!(bar.candidates().is_empty()));

            bar.update_in(vcx, |bar, window, cx| {
                bar.set_value_for_test(&format!("{root}/al"), window, cx);
            });
            vcx.dispatch_action(IndentInline);
            wait_until(vcx, |vcx| {
                bar.read_with(vcx, |bar, cx| bar.value(cx) == format!("{root}/alpha"))
            });
            bar.read_with(vcx, |bar, _| {
                assert_eq!(
                    bar.candidates(),
                    ["alpha".to_string(), "alphabet".to_string()]
                );
                assert_eq!(bar.selected(), None, "listed, nothing picked yet");
            });

            // Further Tabs cycle through the candidates like a shell's
            // menu completion, wrapping; Shift+Tab goes back.
            vcx.dispatch_action(IndentInline);
            bar.read_with(vcx, |bar, cx| {
                assert_eq!(bar.value(cx), format!("{root}/alpha/"));
                assert_eq!(bar.selected(), Some(0));
                assert_eq!(bar.candidates().len(), 2, "the hint stays up");
            });
            vcx.dispatch_action(IndentInline);
            bar.read_with(vcx, |bar, cx| {
                assert_eq!(bar.value(cx), format!("{root}/alphabet/"));
                assert_eq!(bar.selected(), Some(1));
            });
            vcx.dispatch_action(IndentInline);
            bar.read_with(vcx, |bar, cx| {
                assert_eq!(bar.value(cx), format!("{root}/alpha/"), "wraps");
            });
            vcx.dispatch_action(duet_widgets::input::OutdentInline);
            bar.read_with(vcx, |bar, cx| {
                assert_eq!(bar.value(cx), format!("{root}/alphabet/"), "backwards");
            });

            // A real edit ends the cycle; the next Tab completes afresh
            // from the new text (inside the chosen directory).
            bar.update_in(vcx, |bar, window, cx| {
                bar.set_value_for_test(&format!("{root}/alphabet/x"), window, cx);
            });
            bar.read_with(vcx, |bar, _| {
                assert!(bar.candidates().is_empty());
                assert_eq!(bar.selected(), None);
            });
        });
    }

    /// The candidate hint shows a window of names; cycling past its end
    /// slides the window by one (the leftmost name gives way, `+N`
    /// shrinks by one), and wrapping around brings it back to the start.
    #[gpui::test]
    fn cycling_past_the_visible_hint_slides_the_window(cx: &mut TestAppContext) {
        use crate::path_bar::HINT_VISIBLE;
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let total = HINT_VISIBLE + 3;
            for i in 0..total {
                std::fs::create_dir(dir.path().join(format!("d{i:02}"))).unwrap();
            }
            focus_left_panel_at(&workspace, vcx, dir.path());
            let bar = open_path_bar_state(&workspace, vcx);
            let root = dir.path().to_string_lossy().into_owned();

            bar.update_in(vcx, |bar, window, cx| {
                bar.set_value_for_test(&format!("{root}/d"), window, cx);
            });
            vcx.dispatch_action(IndentInline);
            wait_until(vcx, |vcx| {
                bar.read_with(vcx, |bar, _| bar.candidates().len() == total)
            });
            bar.read_with(vcx, |bar, _| assert_eq!(bar.hint_window_start(), 0));

            // Tab up to the last visible candidate: the window holds.
            for _ in 0..HINT_VISIBLE {
                vcx.dispatch_action(IndentInline);
            }
            bar.read_with(vcx, |bar, cx| {
                assert_eq!(bar.selected(), Some(HINT_VISIBLE - 1));
                assert_eq!(bar.hint_window_start(), 0);
                assert_eq!(bar.value(cx), format!("{root}/d{:02}/", HINT_VISIBLE - 1));
            });
            // One more: the next candidate scrolls in, the first scrolls out.
            vcx.dispatch_action(IndentInline);
            bar.read_with(vcx, |bar, _| {
                assert_eq!(bar.selected(), Some(HINT_VISIBLE));
                assert_eq!(bar.hint_window_start(), 1);
            });
            // Through the end and around: back to the first, window reset.
            for _ in 0..3 {
                vcx.dispatch_action(IndentInline);
            }
            bar.read_with(vcx, |bar, cx| {
                assert_eq!(bar.selected(), Some(0));
                assert_eq!(bar.hint_window_start(), 0);
                assert_eq!(bar.value(cx), format!("{root}/d00/"));
            });
        });
    }

    // The maximize/minimize control icons themselves are deliberately not
    // clicked here: GPUI's test platform leaves `TestWindow::zoom` and
    // `::minimize` as `unimplemented!()`, so a simulated click on either
    // panics inside gpui rather than exercising anything of ours. Their
    // focus story is covered by reading, not by test: `gpui-component`'s
    // `ControlIcon` calls `window.prevent_default()` from its own
    // mouse-down listener (the same opt-out the wrapper in
    // `Workspace::render` uses for the drag region), so those clicks never
    // reached the root's focus-transfer listener even before this fix.

    // Notices drawn over the window.
    mod notices;
    mod pastes;

    #[gpui::test]
    fn dispatch_palette_command_for_a_wired_id_runs_the_real_panel_method(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let tabs_before =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).snapshot(cx).tabs.len());

            workspace.update_in(vcx, |ws, window, cx| {
                ws.palette_target_panel = PanelSide::Left;
                ws.dispatch_palette_command(
                    &CommandId::new("tab.new").unwrap(),
                    "Open a new tab",
                    window,
                    cx,
                );
            });

            workspace.read_with(vcx, |ws, cx| {
                assert_eq!(
                    ws.left_panel.read(cx).snapshot(cx).tabs.len(),
                    tabs_before + 1,
                    "tab.new must actually open a new tab on the target panel"
                );
                assert!(
                    ws.command_palette.is_none(),
                    "dispatching a command must close the palette"
                );
            });
        });
    }

    /// Regression test for a UAT-reported bug: `hotlist.open`/`hotlist.add`
    /// were missing from `dispatch_palette_command`'s match entirely (so
    /// selecting either from the palette just showed the "isn't wired up
    /// yet" notice), and once wired naively (calling `open_hotlist`/
    /// `add_current_dir_to_hotlist`, which both re-derive the target panel
    /// from *live window focus*) they'd silently target the wrong panel:
    /// at the moment `dispatch_palette_command` runs, focus is still on
    /// the palette's own list (the palette only closes *after* dispatch
    /// returns), so `focused_panel_side` saw neither panel focused and
    /// fell back to `PanelSide::Left` regardless of which panel the user
    /// actually meant (it now falls back to `palette_target_panel`). This drives the real `CommandPaletteDelegate::
    /// confirm` path (not `dispatch_palette_command` called directly, so
    /// focus is genuinely on the palette when it runs) with the *right*
    /// panel focused beforehand, and confirms `hotlist.open` still targets
    /// the right panel.
    #[gpui::test]
    fn dispatch_palette_command_for_hotlist_open_targets_the_captured_palette_panel(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let right_handle = workspace.read_with(vcx, |ws, cx| {
                ws.right_panel.read(cx).active_focus_handle(cx)
            });
            vcx.update(|window, _cx| window.focus(&right_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.update_in(vcx, |ws, window, cx| ws.open_command_palette(window, cx));
            let state = workspace
                .read_with(vcx, |ws, _| ws.command_palette.clone())
                .expect("just opened");

            state.update_in(vcx, |state, window, cx| {
                state
                    .delegate_mut()
                    .perform_search("hotlist.open", window, cx)
                    .detach();
            });
            vcx.run_until_parked();
            state.update_in(vcx, |state, window, cx| {
                state.delegate_mut().set_selected_index(
                    Some(duet_widgets::list::IndexPath::new(0)),
                    window,
                    cx,
                );
                state.delegate_mut().confirm(false, window, cx);
            });

            workspace.read_with(vcx, |ws, _| {
                assert_eq!(
                    ws.hotlist_target_panel,
                    PanelSide::Right,
                    "hotlist.open dispatched from the palette must target the panel that \
                     was focused when the palette *opened*, not whatever has focus at \
                     dispatch time (the palette itself)"
                );
                assert!(ws.hotlist.is_some());
                assert!(ws.command_palette.is_none());
            });
        });
    }

    /// Same regression as the test above, for `hotlist.add`: bookmarks
    /// whichever panel was focused *before* the palette opened, not
    /// wherever `focused_panel_side` lands when called from inside
    /// dispatch (with focus still on the palette).
    #[gpui::test]
    fn dispatch_palette_command_for_hotlist_add_bookmarks_the_captured_palette_panel(
        cx: &mut TestAppContext,
    ) {
        let right_dir = tempfile::tempdir().unwrap();
        with_workspace(cx, |workspace, vcx| {
            let left_dir = workspace.read_with(vcx, |ws, cx| {
                ws.left_panel
                    .read(cx)
                    .active_table()
                    .read(cx)
                    .current_dir()
                    .to_path_buf()
            });
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            right_table.update_in(vcx, |table, window, cx| {
                table.navigate_to_path(right_dir.path().to_path_buf(), window, cx);
            });
            vcx.run_until_parked();

            let right_handle = workspace.read_with(vcx, |ws, cx| {
                ws.right_panel.read(cx).active_focus_handle(cx)
            });
            vcx.update(|window, _cx| window.focus(&right_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.update_in(vcx, |ws, window, cx| ws.open_command_palette(window, cx));
            let state = workspace
                .read_with(vcx, |ws, _| ws.command_palette.clone())
                .expect("just opened");

            state.update_in(vcx, |state, window, cx| {
                state
                    .delegate_mut()
                    .perform_search("hotlist.add", window, cx)
                    .detach();
            });
            vcx.run_until_parked();
            state.update_in(vcx, |state, window, cx| {
                state.delegate_mut().set_selected_index(
                    Some(duet_widgets::list::IndexPath::new(0)),
                    window,
                    cx,
                );
                state.delegate_mut().confirm(false, window, cx);
            });

            workspace.read_with(vcx, |ws, _| {
                assert_eq!(
                    ws.hotlist_entries.len(),
                    1,
                    "hotlist.add dispatched from the palette must actually bookmark \
                     something, not just show the \"isn't wired up yet\" notice"
                );
                assert_eq!(
                    ws.hotlist_entries[0].path,
                    right_dir.path().to_string_lossy(),
                    "must bookmark the panel that was focused when the palette opened \
                     ({:?}), not the left panel's directory ({left_dir:?})",
                    right_dir.path()
                );
            });
        });
    }

    #[gpui::test]
    fn dispatch_palette_command_for_an_unwired_id_shows_a_notice_and_still_closes(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            workspace.update_in(vcx, |ws, window, cx| ws.open_command_palette(window, cx));

            let notifications_before = vcx.update(|window, cx| window.notifications(cx).len());

            workspace.update_in(vcx, |ws, window, cx| {
                // `ops.copy` is a real, registered catalogue command with
                // no real implementation to dispatch to yet.
                ws.dispatch_palette_command(
                    &CommandId::new("ops.copy").unwrap(),
                    "Copy selection to the target panel",
                    window,
                    cx,
                );
            });

            let notifications_after = vcx.update(|window, cx| window.notifications(cx).len());
            assert!(
                notifications_after > notifications_before,
                "an unwired command must surface a notice, not silently no-op"
            );
            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.command_palette.is_none(),
                    "the palette still closes even for an unwired command"
                );
            });
        });
    }

    #[gpui::test]
    fn palette_index_covers_the_full_catalogue(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let len = workspace.read_with(vcx, |ws, _| ws.palette_index.len());
            assert!(
                len >= 200,
                "T-4.3.6's AC names \"200+ commands\" explicitly; got {len}"
            );
        });
    }

    /// Exercises the palette's `ListDelegate` impl directly (bypassing
    /// real keystroke simulation, the same "drive the same logic the
    /// trait methods call" approach `file_table.rs`'s own delegate tests
    /// already use) -- confirms `perform_search`, `confirm`, and `cancel`
    /// all reach `Workspace` correctly through the whole real wiring, not
    /// just `dispatch_palette_command` called directly as the tests
    /// above do.
    #[gpui::test]
    fn confirming_a_selected_row_through_the_list_delegate_dispatches_it(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let tabs_before =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).snapshot(cx).tabs.len());

            workspace.update_in(vcx, |ws, window, cx| {
                ws.palette_target_panel = PanelSide::Left;
                ws.open_command_palette(window, cx);
            });
            let state = workspace
                .read_with(vcx, |ws, _| ws.command_palette.clone())
                .expect("just opened");

            state.update_in(vcx, |state, window, cx| {
                state
                    .delegate_mut()
                    .perform_search("tab.new", window, cx)
                    .detach();
            });
            vcx.run_until_parked();
            state.update_in(vcx, |state, window, cx| {
                state.delegate_mut().set_selected_index(
                    Some(duet_widgets::list::IndexPath::new(0)),
                    window,
                    cx,
                );
                state.delegate_mut().confirm(false, window, cx);
            });

            workspace.read_with(vcx, |ws, cx| {
                assert_eq!(
                    ws.left_panel.read(cx).snapshot(cx).tabs.len(),
                    tabs_before + 1,
                    "confirming the top \"tab.new\" search result must dispatch it for real"
                );
                assert!(ws.command_palette.is_none());
            });
        });
    }

    // -- palette commands that come back to the workspace ----------------

    /// Runs `id` as a click or Enter in the open palette does: from inside
    /// an update of the palette's list.
    #[track_caller]
    fn run_from_palette(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, id: &str) {
        workspace.update_in(vcx, |ws, window, cx| ws.open_command_palette(window, cx));
        confirm_in_palette(workspace, vcx, id);
    }

    /// The second half of [`run_from_palette`], with the palette open.
    #[track_caller]
    fn confirm_in_palette(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, id: &str) {
        let state = workspace
            .read_with(vcx, |ws, _| ws.command_palette.clone())
            .expect("just opened");
        state.update_in(vcx, |state, window, cx| {
            let delegate = state.delegate_mut();
            let row = delegate.match_index_of(id).expect("listed unfiltered");
            delegate.set_selected_index(Some(duet_widgets::list::IndexPath::new(row)), window, cx);
            delegate.confirm(false, window, cx);
        });
        workspace.read_with(vcx, |ws, _| assert!(ws.command_palette.is_none(), "{id}"));
    }

    /// No application is installed, so nothing is ever launched.
    fn install_no_applications(vcx: &mut VisualTestContext) {
        let tables = launcher::LaunchTables::from_parts(
            duet_meta::MimeDb::default(),
            duet_meta::AssociationDb::load(&[], vec![], &[]),
        );
        vcx.update(|_, cx| cx.set_global(launcher::TestLaunchTables(Arc::new(tables))));
    }

    /// What is open when the palette is.
    #[derive(Clone, Copy, PartialEq)]
    enum Behind {
        Panels,
        Viewer,
        QuickView,
    }

    /// Every command of the catalogue runs from the palette without a
    /// panic, with `line` in the command line and `behind` open.
    fn every_command_runs_from_the_palette(cx: &mut TestAppContext, line: &str, behind: Behind) {
        with_workspace(cx, |workspace, vcx| {
            install_fake_drives(&workspace, vcx, vec![]);
            install_no_applications(vcx);
            let dir = tempfile::tempdir().unwrap();
            for name in ["a.txt", "b.txt", "c.txt"] {
                std::fs::write(dir.path().join(name), name).unwrap();
            }
            focus_left_panel_at(&workspace, vcx, dir.path());
            let ids: Vec<CommandId> = workspace.read_with(vcx, |ws, _| {
                ws.palette_index.iter().map(|e| e.id.clone()).collect()
            });
            assert!(ids.len() > 50);
            for id in &ids {
                // Back to the starting point, whatever the last one did. One
                // update up to the open palette: each costs a frame.
                let ready = workspace.update_in(vcx, |ws, window, cx| {
                    window.clear_notifications(cx);
                    ws.trash_dialog = None;
                    ws.drive_menu = None;
                    ws.hotlist = None;
                    ws.search_dialog = None;
                    ws.open_with = None;
                    ws.operation_manager = None;
                    ws.last_active_side = PanelSide::Left;
                    // Nothing runs in a folder that is not the test's own.
                    let table = ws.left_panel.read(cx).active_table().clone();
                    if table.read(cx).local_dir() != Some(dir.path()) {
                        ws.navigate_panel_to_path(
                            PanelSide::Left,
                            dir.path().to_path_buf(),
                            window,
                            cx,
                        );
                    }
                    ws.command_line.update(cx, |cl, cx| {
                        cl.replace_text(line.to_string(), window, cx);
                    });
                    let ready = match behind {
                        Behind::Panels => {
                            ws.viewer = None;
                            ws.quick_view = None;
                            true
                        }
                        Behind::Viewer => {
                            ws.quick_view = None;
                            ws.viewer.is_some()
                        }
                        Behind::QuickView => {
                            ws.viewer = None;
                            ws.quick_view.is_some()
                        }
                    };
                    if ready {
                        ws.open_command_palette(window, cx);
                    }
                    ready
                });
                if !ready {
                    focus_left_panel_at(&workspace, vcx, dir.path());
                    let table = active_table_on(&workspace, vcx, PanelSide::Left);
                    wait_until(vcx, |vcx| {
                        table.update(vcx, |table, cx| {
                            table.select_file_by_name("b.txt", cx);
                            table.cursor_file_name(cx).as_deref() == Some("b.txt")
                        })
                    });
                    workspace.update_in(vcx, |ws, window, cx| {
                        if behind == Behind::Viewer {
                            ws.open_viewer(window, cx);
                            assert!(ws.viewer.is_some(), "before {id}");
                        } else {
                            if ws.quick_view.is_none() {
                                ws.toggle_quick_view(window, cx);
                            }
                            assert!(ws.quick_view.is_some(), "before {id}");
                        }
                        ws.open_command_palette(window, cx);
                    });
                }
                workspace.read_with(vcx, |ws, cx| {
                    let cl = ws.command_line.read(cx);
                    assert_eq!(cl.value(cx), line, "before {id}");
                    assert!(cl.answer_entity().is_none(), "before {id}");
                });
                confirm_in_palette(&workspace, vcx, id.as_str());
                vcx.run_until_parked();
            }
        });
    }

    #[gpui::test]
    fn every_command_runs_from_the_palette_with_an_empty_command_line(cx: &mut TestAppContext) {
        every_command_runs_from_the_palette(cx, "", Behind::Panels);
    }

    /// `cd .` goes back to the workspace as every command line does, and
    /// starts no process.
    #[gpui::test]
    fn every_command_runs_from_the_palette_with_text_in_the_command_line(cx: &mut TestAppContext) {
        every_command_runs_from_the_palette(cx, "cd .", Behind::QuickView);
    }

    #[gpui::test]
    fn every_command_runs_from_the_palette_over_the_viewer(cx: &mut TestAppContext) {
        every_command_runs_from_the_palette(cx, "cd .", Behind::Viewer);
    }

    #[gpui::test]
    fn the_palette_completes_and_executes_the_command_line(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (dir, dir_str) = canonical_tempdir();
            std::fs::create_dir(dir.path().join("photos")).unwrap();
            focus_left_panel_at(&workspace, vcx, Path::new(&dir_str));
            let cl = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
            cl.update_in(vcx, |cl, window, cx| {
                cl.replace_text("cd pho".into(), window, cx);
            });
            run_from_palette(&workspace, vcx, "cmdline.complete");
            wait_until(vcx, |vcx| {
                cl.read_with(vcx, |cl, cx| cl.value(cx) == "cd photos/")
            });
            run_from_palette(&workspace, vcx, "cmdline.execute");
            let table = active_table_on(&workspace, vcx, PanelSide::Left);
            let photos = Path::new(&dir_str).join("photos");
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, _| t.local_dir() == Some(photos.as_path()))
            });
            cl.read_with(vcx, |cl, cx| assert_eq!(cl.value(cx), ""));
        });
    }

    #[gpui::test]
    fn the_palette_moves_searches_and_closes_the_viewer(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            for name in ["a.txt", "b.txt"] {
                std::fs::write(dir.path().join(name), name).unwrap();
            }
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table = active_table_on(&workspace, vcx, PanelSide::Left);
            table.update(vcx, |t, cx| t.select_file_by_name("a.txt", cx));
            workspace.update_in(vcx, |ws, window, cx| ws.open_viewer(window, cx));
            let viewer = workspace
                .read_with(vcx, |ws, _| ws.viewer.clone())
                .expect("the viewer is open");
            draw(vcx);

            for (id, name) in [("view.next_file", "b.txt"), ("view.prev_file", "a.txt")] {
                run_from_palette(&workspace, vcx, id);
                table.read_with(vcx, |t, cx| {
                    assert_eq!(t.cursor_file_name(cx).as_deref(), Some(name), "{id}");
                });
            }

            run_from_palette(&workspace, vcx, "view.search");
            draw(vcx);
            let handle = viewer.read_with(vcx, |v, cx| v.focus_handle(cx));
            vcx.update(|window, _| {
                assert!(!handle.is_focused(window), "the find field has the focus");
            });

            run_from_palette(&workspace, vcx, "view.close");
            workspace.read_with(vcx, |ws, _| assert!(ws.viewer.is_none()));
            let panel =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _| {
                assert!(panel.is_focused(window), "back in the panel");
            });
        });
    }

    // -- T-4.3.5 directory hotlist --------------------------------------

    #[gpui::test]
    fn add_current_dir_to_hotlist_bookmarks_the_focused_panels_directory(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            let dir = workspace.read_with(vcx, |ws, cx| {
                ws.left_panel
                    .read(cx)
                    .active_table()
                    .read(cx)
                    .current_dir()
                    .to_string_lossy()
                    .into_owned()
            });

            workspace.update_in(vcx, |ws, window, cx| {
                ws.add_current_dir_to_hotlist(window, cx);
            });

            workspace.read_with(vcx, |ws, _| {
                assert_eq!(ws.hotlist_entries.len(), 1);
                assert_eq!(ws.hotlist_entries[0].path, dir);
                assert_eq!(ws.hotlist_entries[0].label, None);
            });
        });
    }

    #[gpui::test]
    fn add_current_dir_to_hotlist_is_a_noop_for_an_already_bookmarked_directory(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.add_current_dir_to_hotlist(window, cx);
                ws.add_current_dir_to_hotlist(window, cx);
            });
            workspace.read_with(vcx, |ws, _| {
                assert_eq!(
                    ws.hotlist_entries.len(),
                    1,
                    "adding the same directory twice must not create a duplicate entry"
                );
            });
        });
    }

    #[gpui::test]
    fn open_hotlist_captures_the_focused_panel_and_focuses_the_overlay(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.update_in(vcx, |ws, window, cx| ws.open_hotlist(window, cx));

            workspace.read_with(vcx, |ws, _| {
                assert_eq!(ws.hotlist_target_panel, PanelSide::Left);
                assert!(ws.hotlist.is_some());
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            vcx.update(|window, _cx| {
                assert!(
                    !left_handle.is_focused(window),
                    "focus must move onto the hotlist overlay, not stay on the panel"
                );
            });
        });
    }

    #[gpui::test]
    fn close_hotlist_restores_previous_focus(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.update_in(vcx, |ws, window, cx| ws.open_hotlist(window, cx));
            workspace.update_in(vcx, |ws, window, cx| ws.close_hotlist(window, cx));

            workspace.read_with(vcx, |ws, _| assert!(ws.hotlist.is_none()));
            vcx.update(|window, _cx| {
                assert!(
                    left_handle.is_focused(window),
                    "closing the hotlist must restore focus to whatever had it before"
                );
            });
        });
    }

    /// Exercises `HotlistDelegate::confirm` directly (same "drive the
    /// same logic the trait methods call" approach the palette's own
    /// `confirming_a_selected_row...` test uses) -- confirms Enter on a
    /// bookmarked entry actually navigates the captured target panel, not
    /// just that `navigate_to_hotlist_entry` works when called directly.
    #[gpui::test]
    fn confirming_a_hotlist_entry_navigates_the_target_panel_and_closes(cx: &mut TestAppContext) {
        let target = tempfile::tempdir().unwrap();
        with_workspace(cx, |workspace, vcx| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.hotlist_entries.push(HotlistEntry {
                    path: target.path().to_string_lossy().into_owned(),
                    label: None,
                });
                ws.hotlist_target_panel = PanelSide::Left;
                ws.open_hotlist(window, cx);
            });
            let state = workspace
                .read_with(vcx, |ws, _| ws.hotlist.clone())
                .expect("just opened");

            state.update_in(vcx, |state, window, cx| {
                state.delegate_mut().set_selected_index(
                    Some(duet_widgets::list::IndexPath::new(0)),
                    window,
                    cx,
                );
                state.delegate_mut().confirm(false, window, cx);
            });
            vcx.run_until_parked();

            workspace.read_with(vcx, |ws, cx| {
                assert_eq!(
                    ws.left_panel.read(cx).active_table().read(cx).current_dir(),
                    target.path(),
                    "confirming the entry must navigate the target panel there"
                );
                assert!(
                    ws.hotlist.is_none(),
                    "confirming must also close the overlay"
                );
            });
        });
    }

    #[gpui::test]
    fn remove_selected_hotlist_entry_removes_it_and_persists(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.hotlist_entries = vec![
                    HotlistEntry {
                        path: "/a".into(),
                        label: None,
                    },
                    HotlistEntry {
                        path: "/b".into(),
                        label: None,
                    },
                ];
                ws.open_hotlist(window, cx);
            });

            workspace.update_in(vcx, |ws, window, cx| {
                ws.remove_selected_hotlist_entry(window, cx);
            });
            vcx.run_until_parked();

            let (entries, path) = workspace.read_with(vcx, |ws, _| {
                (ws.hotlist_entries.clone(), ws.hotlist_path.clone())
            });
            assert_eq!(
                entries,
                vec![HotlistEntry {
                    path: "/b".into(),
                    label: None
                }]
            );

            flush_state_writer(&workspace, vcx);
            let on_disk = duet_config::hotlist::load(&path.unwrap())
                .unwrap()
                .typed()
                .unwrap()
                .entries;
            assert_eq!(
                on_disk, entries,
                "the removal must be persisted to hotlist.toml, not just in memory"
            );
        });
    }

    #[gpui::test]
    fn move_selected_hotlist_entry_swaps_with_its_neighbor_and_persists(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.hotlist_entries = vec![
                    HotlistEntry {
                        path: "/a".into(),
                        label: None,
                    },
                    HotlistEntry {
                        path: "/b".into(),
                        label: None,
                    },
                    HotlistEntry {
                        path: "/c".into(),
                        label: None,
                    },
                ];
                ws.open_hotlist(window, cx);
            });
            // The overlay's `HotlistDelegate` starts selected on index 0
            // ("/a") -- move it down once.
            workspace.update_in(vcx, |ws, window, cx| {
                ws.move_selected_hotlist_entry(1, window, cx);
            });
            vcx.run_until_parked();

            let (entries, path) = workspace.read_with(vcx, |ws, _| {
                (ws.hotlist_entries.clone(), ws.hotlist_path.clone())
            });
            assert_eq!(
                entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
                vec!["/b", "/a", "/c"]
            );

            flush_state_writer(&workspace, vcx);
            let on_disk = duet_config::hotlist::load(&path.unwrap())
                .unwrap()
                .typed()
                .unwrap()
                .entries;
            assert_eq!(on_disk, entries, "reorder must persist to hotlist.toml too");
        });
    }

    #[gpui::test]
    fn move_selected_hotlist_entry_up_from_the_top_is_a_noop(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.hotlist_entries = vec![
                    HotlistEntry {
                        path: "/a".into(),
                        label: None,
                    },
                    HotlistEntry {
                        path: "/b".into(),
                        label: None,
                    },
                ];
                ws.open_hotlist(window, cx);
            });
            // Selected starts at index 0 -- moving *up* must be a no-op.
            workspace.update_in(vcx, |ws, window, cx| {
                ws.move_selected_hotlist_entry(-1, window, cx);
            });
            vcx.run_until_parked();

            workspace.read_with(vcx, |ws, _| {
                assert_eq!(
                    ws.hotlist_entries
                        .iter()
                        .map(|e| e.path.as_str())
                        .collect::<Vec<_>>(),
                    vec!["/a", "/b"]
                );
            });
        });
    }

    /// FR-NAV-08's "entries persist" AC, exercised end to end against a
    /// real file: `add_current_dir_to_hotlist` writes to `hotlist.toml`
    /// off the UI thread, and a fresh read of that same file sees exactly
    /// what was added -- not just an in-memory assertion.
    #[gpui::test]
    fn hotlist_entries_persist_to_a_real_hotlist_toml_file(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            workspace.update_in(vcx, |ws, window, cx| {
                ws.add_current_dir_to_hotlist(window, cx);
            });
            vcx.run_until_parked();

            let (entries, path) = workspace.read_with(vcx, |ws, _| {
                (ws.hotlist_entries.clone(), ws.hotlist_path.clone())
            });
            assert_eq!(entries.len(), 1);

            flush_state_writer(&workspace, vcx);
            let on_disk = duet_config::hotlist::load(&path.unwrap())
                .unwrap()
                .typed()
                .unwrap()
                .entries;
            assert_eq!(on_disk, entries);
        });
    }

    /// Waits for the workspace's hotlist/session saves to land: they run
    /// on the state writer's own thread, which the gpui test executor
    /// does not drive.
    fn flush_state_writer(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
        let writer = workspace
            .read_with(vcx, |ws, _| ws.state_writer.clone())
            .expect("the state writer runs in tests");
        assert!(writer.flush_timeout(Duration::from_secs(5)));
    }

    /// Writes `patch` to `path` through a settings writer of its own and
    /// waits for it; panics if the writer reports an error.
    fn save_now(path: &Path, patch: duet_config::SettingsPatch) {
        let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = failed.clone();
        let writer = duet_config::SettingsWriter::spawn(path.to_path_buf(), move |err| {
            tracing::error!("settings writer failed: {err}");
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .unwrap();
        writer.send(patch);
        writer.flush();
        assert!(
            !failed.load(std::sync::atomic::Ordering::SeqCst),
            "save failed"
        );
    }

    /// FR-NAV-01's "ratio persists per session", exercised end to end
    /// against real files: no `settings.toml` exists yet (fresh install,
    /// matching a real first launch), a ratio is saved, and a fresh load
    /// sees exactly that value -- not the manual, log-based verification
    /// this task's report otherwise relies on for the interactive
    /// (drag/keyboard) half of resizing, since this sandbox has no input
    /// -injection tool to drive that live.
    #[test]
    fn splitter_ratio_round_trips_through_settings_toml_from_a_fresh_install() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        assert!(!path.exists(), "starting from a fresh install, no file yet");

        assert_eq!(load_splitter_ratio(&path), 0.5, "documented default");

        save_now(&path, splitter_ratio_patch(0.27));
        assert_eq!(load_splitter_ratio(&path), 0.27);

        // A second save (the "user dragged again" case) must not lose the
        // first write or any other section's defaults.
        save_now(&path, splitter_ratio_patch(0.63));
        assert_eq!(load_splitter_ratio(&path), 0.63);

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("splitter_ratio"), "{on_disk}");
    }

    /// Saving a ratio must not disturb the rest of an existing, hand
    /// -edited `settings.toml` -- the same round-trip-preservation
    /// contract `duet-config::document::ConfigFile` guarantees generally,
    /// exercised here through this module's actual save path.
    #[test]
    fn saving_ratio_preserves_other_existing_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(
            &path,
            "schema_version = 1\n\n[panels]\nshow_hidden = true\nsplitter_ratio = 0.5\n",
        )
        .unwrap();

        save_now(&path, splitter_ratio_patch(0.8));

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("show_hidden = true"), "{on_disk}");
        assert!(on_disk.contains("splitter_ratio = 0.8"), "{on_disk}");
    }

    // -- FR-NAV-01: stacked panels, keyboard splitter resize -------------

    #[test]
    fn panel_orientation_round_trips_through_settings_toml_from_a_fresh_install() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        assert_eq!(
            load_panel_orientation(&path),
            PanelOrientation::SideBySide,
            "documented default"
        );

        save_now(&path, splitter_ratio_patch(0.3));
        save_now(&path, orientation_patch(PanelOrientation::Stacked));
        assert_eq!(load_panel_orientation(&path), PanelOrientation::Stacked);
        assert_eq!(load_splitter_ratio(&path), 0.3, "the ratio is left alone");

        save_now(&path, orientation_patch(PanelOrientation::SideBySide));
        assert_eq!(load_panel_orientation(&path), PanelOrientation::SideBySide);
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            on_disk.contains("orientation = \"side_by_side\""),
            "{on_disk}"
        );
    }

    #[test]
    fn an_unknown_panel_orientation_reads_as_side_by_side() {
        assert_eq!(
            PanelOrientation::from_settings_str("diagonal"),
            PanelOrientation::SideBySide
        );
        assert_eq!(
            PanelOrientation::from_settings_str("stacked"),
            PanelOrientation::Stacked
        );
    }

    /// The two panels' on-screen bounds, from the last draw.
    fn panel_bounds(vcx: &mut VisualTestContext) -> (gpui::Bounds<Pixels>, gpui::Bounds<Pixels>) {
        let _ = vcx.update(|window, cx| window.draw(cx));
        (
            vcx.debug_bounds("workspace-left-panel")
                .expect("the left panel is drawn"),
            vcx.debug_bounds("workspace-right-panel")
                .expect("the right panel is drawn"),
        )
    }

    fn assert_side_by_side(vcx: &mut VisualTestContext) {
        let (left, right) = panel_bounds(vcx);
        assert!(left.right() <= right.left(), "{left:?} / {right:?}");
        assert_eq!(left.top(), right.top(), "{left:?} / {right:?}");
    }

    fn assert_stacked(vcx: &mut VisualTestContext) {
        let (left, right) = panel_bounds(vcx);
        assert!(left.bottom() <= right.top(), "{left:?} / {right:?}");
        assert_eq!(left.left(), right.left(), "{left:?} / {right:?}");
    }

    fn toggle_horizontal_split(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
        workspace.update_in(vcx, |ws, window, cx| {
            ws.dispatch_palette_command(
                &CommandId::new("panel.toggle_horizontal_split").unwrap(),
                "Toggle side-by-side vs. stacked panel layout",
                window,
                cx,
            );
        });
    }

    /// FR-NAV-01 "side-by-side or stacked": the palette command stacks
    /// the panels (left on top), the choice is written to
    /// `settings.toml`, and a fresh workspace started on that file opens
    /// stacked.
    #[gpui::test]
    fn toggle_horizontal_split_stacks_the_panels_and_survives_a_restart(cx: &mut TestAppContext) {
        let mut saved_settings = String::new();
        with_workspace(cx, |workspace, vcx| {
            assert_side_by_side(vcx);

            toggle_horizontal_split(&workspace, vcx);
            assert_eq!(
                workspace.read_with(vcx, |ws, _| ws.orientation),
                PanelOrientation::Stacked
            );
            assert_stacked(vcx);

            let path = workspace
                .read_with(vcx, |_, _| duet_config::paths::settings_path().ok())
                .expect("the test redirects $XDG_CONFIG_HOME");
            wait_until(vcx, |_| {
                load_panel_orientation(&path) == PanelOrientation::Stacked
            });
            saved_settings = std::fs::read_to_string(&path).unwrap();
        });

        with_configured_workspace(cx, Some(&saved_settings), |workspace, vcx, _| {
            assert_eq!(
                workspace.read_with(vcx, |ws, _| ws.orientation),
                PanelOrientation::Stacked,
                "the restarted workspace reads panels.orientation"
            );
            assert_stacked(vcx);

            toggle_horizontal_split(&workspace, vcx);
            assert_side_by_side(vcx);
        });
    }

    /// FR-NAV-01 "keyboard-adjustable splitter", as real keystrokes from
    /// a focused panel, in both arrangements: Ctrl+Shift+Right grows the
    /// first panel and Ctrl+Shift+Left shrinks it (wider side by side,
    /// taller stacked); when stacked Ctrl+Shift+Down/Up do the same, and
    /// the stacked ratio stops at its narrower range. The ratio is saved.
    #[gpui::test]
    fn keyboard_splitter_resize_works_side_by_side_and_stacked(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let ratio =
                |vcx: &mut VisualTestContext| workspace.read_with(vcx, |ws, _| ws.splitter_ratio);
            focus_left_panel(&workspace, vcx);
            let start = ratio(vcx);
            let (before, _) = panel_bounds(vcx);

            vcx.simulate_keystrokes("ctrl-shift-right");
            assert!((ratio(vcx) - (start + SPLITTER_KEYBOARD_STEP)).abs() < 1e-4);
            let (grown, _) = panel_bounds(vcx);
            assert!(
                grown.size.width > before.size.width,
                "{before:?} -> {grown:?}"
            );

            vcx.simulate_keystrokes("ctrl-shift-left ctrl-shift-left");
            assert!((ratio(vcx) - (start - SPLITTER_KEYBOARD_STEP)).abs() < 1e-4);
            let (shrunk, _) = panel_bounds(vcx);
            assert!(
                shrunk.size.width < before.size.width,
                "{before:?} -> {shrunk:?}"
            );

            // Up/Down only move a stacked splitter.
            let side_by_side = ratio(vcx);
            vcx.simulate_keystrokes("ctrl-shift-down");
            assert_eq!(ratio(vcx), side_by_side);

            toggle_horizontal_split(&workspace, vcx);
            focus_left_panel(&workspace, vcx);
            assert_stacked(vcx);
            let (top_before, _) = panel_bounds(vcx);
            let stacked_start = ratio(vcx);

            vcx.simulate_keystrokes("ctrl-shift-down ctrl-shift-right");
            assert!((ratio(vcx) - (stacked_start + 2.0 * SPLITTER_KEYBOARD_STEP)).abs() < 1e-4);
            let (top_grown, _) = panel_bounds(vcx);
            assert!(
                top_grown.size.height > top_before.size.height,
                "{top_before:?} -> {top_grown:?}"
            );
            assert_stacked(vcx);

            vcx.simulate_keystrokes("ctrl-shift-up ctrl-shift-up ctrl-shift-left ctrl-shift-left");
            let (top_shrunk, _) = panel_bounds(vcx);
            assert!(
                top_shrunk.size.height < top_before.size.height,
                "{top_before:?} -> {top_shrunk:?}"
            );

            for _ in 0..30 {
                vcx.simulate_keystrokes("ctrl-shift-up");
            }
            assert_eq!(
                ratio(vcx),
                STACKED_MIN_RATIO,
                "a stacked panel keeps a quarter"
            );
            assert_stacked(vcx);

            let path = workspace
                .read_with(vcx, |_, _| duet_config::paths::settings_path().ok())
                .expect("the test redirects $XDG_CONFIG_HOME");
            let expected = ratio(vcx);
            wait_until(vcx, |_| {
                (load_splitter_ratio(&path) - expected).abs() < 1e-4
            });
        });
    }

    /// Toggling with a side-by-side ratio outside the stacked range draws
    /// it narrowed, so neither stacked panel starts as a sliver, without
    /// rewriting the stored side-by-side ratio.
    #[gpui::test]
    fn stacking_draws_an_extreme_ratio_narrowed(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            focus_left_panel(&workspace, vcx);
            for _ in 0..30 {
                vcx.simulate_keystrokes("ctrl-shift-left");
            }
            assert_eq!(
                workspace.read_with(vcx, |ws, _| ws.splitter_ratio),
                SPLITTER_MIN_RATIO
            );
            toggle_horizontal_split(&workspace, vcx);
            assert_eq!(
                workspace.read_with(vcx, |ws, _| (ws.splitter_ratio, ws.effective_ratio())),
                (SPLITTER_MIN_RATIO, STACKED_MIN_RATIO),
                "drawn narrowed, stored as it was"
            );
            let (top, bottom) = panel_bounds(vcx);
            assert!(
                top.size.height > bottom.size.height / 4.0,
                "{top:?} / {bottom:?}"
            );

            // Back side by side, the user's own split returns.
            toggle_horizontal_split(&workspace, vcx);
            assert_eq!(
                workspace.read_with(vcx, |ws, _| ws.effective_ratio()),
                SPLITTER_MIN_RATIO
            );
        });
    }

    /// A Brief-view panel lays out again for the new arrangement: after
    /// stacking, its measured body spans the full window width and fits
    /// in the (now shorter) panel.
    #[gpui::test]
    fn a_brief_view_lays_out_again_after_stacking(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            table.update(vcx, |table, cx| table.set_view_mode(ViewMode::Brief, cx));
            let (side_panel, _) = panel_bounds(vcx);
            let side_viewport = table.read_with(vcx, |table, _| table.viewport());
            assert!(side_viewport.width <= side_panel.size.width);

            toggle_horizontal_split(&workspace, vcx);
            let _ = panel_bounds(vcx);
            let (top, _) = panel_bounds(vcx);
            let (mode, viewport) =
                table.read_with(vcx, |table, _| (table.view_mode(), table.viewport()));
            assert_eq!(mode, ViewMode::Brief);
            assert!(
                viewport.width > side_viewport.width,
                "{side_viewport:?} -> {viewport:?}"
            );
            assert!(viewport.height > px(0.) && viewport.height < top.size.height);
        });
    }

    // -- TC's cm_TransferLeft / cm_TransferRight ---------------------------

    /// `root` holding a directory `a` and a file `f.txt`, listed in the
    /// left panel with the focus there and the cursor on `name`.
    fn transfer_fixture(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        name: &str,
    ) -> (tempfile::TempDir, Entity<FileTable>, Entity<FileTable>) {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("a")).unwrap();
        std::fs::write(root.path().join("f.txt"), b"f").unwrap();
        focus_left_panel_at(workspace, vcx, root.path());
        let (left, right) = workspace.read_with(vcx, |ws, cx| {
            (
                ws.left_panel.read(cx).active_table().clone(),
                ws.right_panel.read(cx).active_table().clone(),
            )
        });
        left.update(vcx, |table, cx| {
            table.state_entity().update(cx, |state, _| {
                assert!(state.delegate_mut().select_row_by_name_row(name).is_some());
            });
        });
        (root, left, right)
    }

    fn current_dir_of(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> PathBuf {
        table.read_with(vcx, |table, _| table.current_dir().to_path_buf())
    }

    /// Ctrl+Right opens the directory under the cursor in the right
    /// panel and leaves the focus and the left panel where they were;
    /// on a file it opens the left panel's own directory there.
    #[gpui::test]
    fn ctrl_right_opens_the_cursor_directory_in_the_right_panel(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (root, left, right) = transfer_fixture(&workspace, vcx, "a");
            vcx.simulate_keystrokes("ctrl-right");
            let a = root.path().join("a");
            wait_until(vcx, |vcx| current_dir_of(vcx, &right) == a);
            assert_eq!(current_dir_of(vcx, &left), root.path());
            assert_eq!(
                workspace.update_in(vcx, |ws, window, cx| ws.panel_side_with_focus(window, cx)),
                Some(PanelSide::Left),
                "the focus stays in the source panel, as in TC"
            );

            left.update(vcx, |table, cx| {
                table.state_entity().update(cx, |state, _| {
                    assert!(
                        state
                            .delegate_mut()
                            .select_row_by_name_row("f.txt")
                            .is_some()
                    );
                });
            });
            vcx.simulate_keystrokes("ctrl-right");
            wait_until(vcx, |vcx| current_dir_of(vcx, &right) == root.path());
        });
    }

    /// The direction is absolute: Ctrl+Left from the left panel opens
    /// the directory under the cursor in the left panel itself.
    #[gpui::test]
    fn ctrl_left_opens_the_cursor_directory_in_the_left_panel(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (root, left, right) = transfer_fixture(&workspace, vcx, "a");
            let right_before = current_dir_of(vcx, &right);
            vcx.simulate_keystrokes("ctrl-left");
            let a = root.path().join("a");
            wait_until(vcx, |vcx| current_dir_of(vcx, &left) == a);
            assert_eq!(current_dir_of(vcx, &right), right_before);
        });
    }

    /// FR-NAV-03 with Ctrl+Right: into a locked target tab the directory
    /// opens in a new tab of the target panel and the locked tab stays;
    /// into a tab locked with directory changes allowed it opens in that
    /// tab itself.
    #[gpui::test]
    fn ctrl_right_into_a_locked_target_tab_follows_its_lock_kind(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (root, left, right) = transfer_fixture(&workspace, vcx, "a");
            let a = root.path().join("a");
            let right_panel = workspace.read_with(vcx, |ws, _| ws.right_panel.clone());
            let right_before = current_dir_of(vcx, &right);

            right_panel.update(vcx, |panel, cx| panel.toggle_lock(cx));
            vcx.simulate_keystrokes("ctrl-right");
            wait_until(vcx, |vcx| {
                right_panel.read_with(vcx, |panel, cx| {
                    panel.active_table().read(cx).current_dir() == a
                })
            });
            assert_eq!(
                current_dir_of(vcx, &right),
                right_before,
                "the locked tab stays where it is"
            );
            let tab_count = |vcx: &mut VisualTestContext| {
                right_panel.read_with(vcx, |panel, cx| panel.snapshot(cx).tabs.len())
            };
            assert_eq!(tab_count(vcx), 2);

            // The new tab is unlocked; lock it at `a` with directory
            // changes allowed and transfer `root` (cursor on a file).
            right_panel.update(vcx, |panel, cx| panel.toggle_lock_dir_change(cx));
            let new_tab = right_panel.read_with(vcx, |panel, _| panel.active_table().clone());
            left.update(vcx, |table, cx| {
                table.state_entity().update(cx, |state, _| {
                    assert!(
                        state
                            .delegate_mut()
                            .select_row_by_name_row("f.txt")
                            .is_some()
                    );
                });
            });
            focus_left_panel(&workspace, vcx);
            vcx.simulate_keystrokes("ctrl-right");
            wait_until(vcx, |vcx| current_dir_of(vcx, &new_tab) == root.path());
            assert_eq!(tab_count(vcx), 2, "navigated in place, no new tab");
        });
    }

    /// With text in the command line Ctrl+Left/Right do not transfer (TC
    /// moves the command-line cursor then).
    #[gpui::test]
    fn ctrl_right_does_nothing_while_the_command_line_has_text(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (_root, _left, right) = transfer_fixture(&workspace, vcx, "a");
            let right_before = current_dir_of(vcx, &right);
            workspace.update_in(vcx, |ws, window, cx| {
                ws.command_line
                    .update(cx, |cl, cx| cl.replace_text("ls ".into(), window, cx));
            });
            focus_left_panel(&workspace, vcx);
            vcx.simulate_keystrokes("ctrl-right");
            vcx.run_until_parked();
            assert_eq!(current_dir_of(vcx, &right), right_before);
        });
    }

    // -- FR-NAV-02: the active panel's cursor -----------------------------

    /// Only the active panel fills its cursor row; the other draws a
    /// frame, and the header follows the same rule. Tab moves both
    /// across, and the command line taking the focus leaves them on the
    /// panel the user came from.
    #[gpui::test]
    fn only_the_active_panel_fills_its_cursor(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let active = |vcx: &mut VisualTestContext| {
                let _ = vcx.update(|window, cx| window.draw(cx));
                workspace.read_with(vcx, |ws, cx| {
                    let (left, right) = (
                        ws.left_panel
                            .read(cx)
                            .active_table()
                            .read(cx)
                            .panel_active(cx),
                        ws.right_panel
                            .read(cx)
                            .active_table()
                            .read(cx)
                            .panel_active(cx),
                    );
                    let header = ws.active_side(cx);
                    assert_eq!(
                        header == PanelSide::Left,
                        left,
                        "the header and the cursor agree"
                    );
                    (left, right)
                })
            };
            focus_left_panel(&workspace, vcx);
            assert_eq!(active(vcx), (true, false));

            vcx.simulate_keystrokes("tab");
            assert_eq!(active(vcx), (false, true));

            workspace.update_in(vcx, |ws, window, cx| {
                ws.focus_command_line(false, window, cx)
            });
            assert_eq!(
                active(vcx),
                (false, true),
                "the command line keeps the source panel active"
            );
        });
    }

    // -- FR-NAV-08: back/forward history -----------------------------------

    /// Enter, Alt+Left and Alt+Right as real keystrokes across three
    /// directories (`root` -> `root/a` -> `root/a/b`): back twice, then
    /// forward twice, and a further Alt+Right at the newest entry does
    /// nothing. Replaces the manual UAT check the G3 audit found.
    #[gpui::test]
    fn history_back_forward_across_three_dirs(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let root = tempfile::tempdir().unwrap();
            let a = root.path().join("a");
            let b = a.join("b");
            std::fs::create_dir_all(&b).unwrap();
            focus_left_panel_at(&workspace, vcx, root.path());
            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());

            let settle_in = |vcx: &mut VisualTestContext, dir: &Path| {
                wait_until(vcx, |vcx| {
                    table.read_with(vcx, |table, cx| {
                        table.current_dir() == dir && !table.state().read(cx).delegate().loading(cx)
                    })
                });
            };

            // Row 0 is "..", row 1 the only subdirectory.
            vcx.simulate_keystrokes("down enter");
            settle_in(vcx, &a);
            vcx.simulate_keystrokes("down enter");
            settle_in(vcx, &b);

            vcx.simulate_keystrokes("alt-left");
            settle_in(vcx, &a);
            vcx.simulate_keystrokes("alt-left");
            settle_in(vcx, root.path());

            vcx.simulate_keystrokes("alt-right");
            settle_in(vcx, &a);
            vcx.simulate_keystrokes("alt-right");
            settle_in(vcx, &b);

            vcx.simulate_keystrokes("alt-right");
            vcx.run_until_parked();
            assert_eq!(
                table.read_with(vcx, |table, _| table.current_dir().to_path_buf()),
                b,
                "forward at the newest entry stays put"
            );
        });
    }

    #[test]
    fn column_layout_round_trips_through_settings_toml_from_a_fresh_install() {
        use crate::columns::{ColumnKind, FULL_VIEW};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        assert_eq!(load_column_layout(&path), ColumnLayout::default());

        let mut layout = ColumnLayout::default();
        layout.toggle(ColumnKind::Extension);
        layout.set_width(ColumnKind::Extension, 64.0);
        layout.set_width(ColumnKind::Size, 120.0);
        layout.set_width(ColumnKind::Modified, 180.0);
        save_now(&path, column_layout_patch(FULL_VIEW, &layout.to_config()));
        assert_eq!(load_column_layout(&path), layout);

        // A second save (the user dragged again) replaces, never appends.
        layout.toggle(ColumnKind::Extension);
        save_now(&path, column_layout_patch(FULL_VIEW, &layout.to_config()));
        assert_eq!(load_column_layout(&path), layout);
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("\"ext\""), "{on_disk}");
        assert!(on_disk.contains("[panels.layouts.full]"), "{on_disk}");
    }

    #[test]
    fn saving_a_column_layout_preserves_other_existing_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(
            &path,
            "schema_version = 1\n\n[panels]\nshow_hidden = true\nsplitter_ratio = 0.4\n",
        )
        .unwrap();
        save_now(
            &path,
            column_layout_patch(
                crate::columns::FULL_VIEW,
                &ColumnLayout::default().to_config(),
            ),
        );
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("show_hidden = true"), "{on_disk}");
        assert!(on_disk.contains("splitter_ratio = 0.4"), "{on_disk}");
        assert_eq!(load_splitter_ratio(&path), 0.4);
    }

    /// T-4.2.4's fan-out: a column toggled from one table's header shows
    /// up in the other panel's table (they share one layout) and lands in
    /// `settings.toml` (so it survives a restart) without anything else
    /// having to be wired per tab.
    #[gpui::test]
    fn toggling_a_column_updates_every_table_and_persists_it(cx: &mut TestAppContext) {
        use crate::columns::ColumnKind;
        with_workspace(cx, |workspace, vcx| {
            let (left, right) = workspace.read_with(vcx, |ws, cx| {
                (
                    ws.left_panel.read(cx).active_table().clone(),
                    ws.right_panel.read(cx).active_table().clone(),
                )
            });
            let has_attrs = |table: &Entity<FileTable>, vcx: &mut VisualTestContext| {
                table.read_with(vcx, |table, cx| {
                    table
                        .state()
                        .read(cx)
                        .delegate()
                        .layout()
                        .contains(ColumnKind::Attributes)
                })
            };
            assert!(!has_attrs(&left, vcx));
            assert!(!has_attrs(&right, vcx));

            left.update(vcx, |table, cx| {
                let state = table.state().clone();
                state.update(cx, |state, cx| {
                    state
                        .delegate_mut()
                        .toggle_column(ColumnKind::Attributes, cx);
                });
            });
            vcx.run_until_parked();
            assert!(has_attrs(&left, vcx), "the toggling table itself");
            assert!(
                has_attrs(&right, vcx),
                "the other panel follows the shared layout"
            );

            let settings = duet_config::paths::settings_path().unwrap();
            wait_until(vcx, |_| {
                std::fs::read_to_string(&settings)
                    .map(|text| text.contains("attrs"))
                    .unwrap_or(false)
            });
            assert_eq!(
                load_column_layout(&settings),
                left.read_with(vcx, |t, cx| t.state().read(cx).delegate().layout().clone())
            );
        });
    }

    /// T-4.2.6: with a theme that provides icons, listing a directory
    /// rasterises one image per distinct type into the bounded cache,
    /// off the UI thread, and the rows draw from it.
    #[gpui::test]
    fn listing_loads_icons_into_the_bounded_cache(cx: &mut TestAppContext) {
        use crate::icons::{IconCache, IconTables};
        use duet_meta::{IconResolver, MimeDb};
        let theme_dir = tempfile::tempdir().unwrap();
        let root = theme_dir.path().join("Fixture");
        std::fs::create_dir_all(root.join("16x16/places")).unwrap();
        std::fs::create_dir_all(root.join("16x16/mimetypes")).unwrap();
        std::fs::write(
            root.join("index.theme"),
            "[Icon Theme]\nName=Fixture\nDirectories=16x16/places,16x16/mimetypes\n\n\
             [16x16/places]\nSize=16\nType=Fixed\n\n[16x16/mimetypes]\nSize=16\nType=Fixed\n",
        )
        .unwrap();
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="#00f"/></svg>"##;
        std::fs::write(root.join("16x16/places/folder.svg"), svg).unwrap();
        std::fs::write(root.join("16x16/mimetypes/text-plain.svg"), svg).unwrap();
        let mut mime = MimeDb::default();
        mime.parse_globs2("50:text/plain:*.txt\n");
        let tables = IconTables::from_parts(
            mime,
            IconResolver::new("Fixture", vec![theme_dir.path().to_path_buf()]),
        );
        let icon_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        cx.update(|cx| {
            cx.set_global(IconCache::with_tables(
                icon_rt.handle().clone(),
                tables,
                64 * 1024,
            ))
        });

        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.txt"), b"x").unwrap();
            std::fs::write(dir.path().join("b.txt"), b"x").unwrap();
            std::fs::create_dir(dir.path().join("sub")).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            // Each frame schedules the missing icons; Tokio rasterises;
            // the foreground inserts them and refreshes.
            wait_until(vcx, |vcx| {
                let _ = vcx.update(|window, cx| window.draw(cx));
                vcx.update(|_, cx| {
                    let cache = cx.global::<IconCache>();
                    cache.contains("folder|inode-directory")
                        && cache.contains("text-plain|text-x-generic|unknown")
                })
            });
            vcx.update(|_, cx| {
                let cache = cx.global::<IconCache>();
                // The right panel lists the test process's cwd too; its
                // types miss in the fixture theme (cached as misses), so
                // count images, not entries.
                assert_eq!(
                    cache.image_count(),
                    2,
                    "one image per distinct icon, not per row"
                );
                assert!(cache.len() >= 2);
                assert!(cache.used_bytes() <= 64 * 1024);
            });
        });
    }

    /// T-4.2.5: Ctrl+1/2/3 switch the focused tab's view mode, every mode
    /// renders, a new tab inherits the mode, the session snapshot carries
    /// it, and Left/Right mean a cell in Thumbnails.
    #[gpui::test]
    fn view_mode_keys_switch_render_inherit_and_persist(cx: &mut TestAppContext) {
        use crate::file_table::{CursorRight, ViewBrief, ViewFull, ViewThumbnails};
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            for name in ["a.txt", "b.txt", "c.txt"] {
                std::fs::write(dir.path().join(name), b"x").unwrap();
            }
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            let mode = |vcx: &mut VisualTestContext| table.read_with(vcx, |t, _| t.view_mode());
            assert_eq!(mode(vcx), ViewMode::Full);

            vcx.dispatch_action(ViewBrief);
            assert_eq!(mode(vcx), ViewMode::Brief);
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.dispatch_action(ViewThumbnails);
            assert_eq!(mode(vcx), ViewMode::Thumbnails);
            let _ = vcx.update(|window, cx| window.draw(cx));

            // Right moves one cell in the grid.
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| t.cursor_entry_name(cx).is_some())
            });
            let before = table.read_with(vcx, |t, cx| t.cursor_entry_name(cx));
            vcx.dispatch_action(CursorRight);
            let after = table.read_with(vcx, |t, cx| t.cursor_entry_name(cx));
            assert_ne!(before, after, "Right steps to the next cell in Thumbnails");

            // A new tab inherits the active tab's mode; the snapshot
            // records it per tab.
            let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
            panel.update_in(vcx, |panel, window, cx| panel.new_tab(window, cx));
            let new_table = panel.read_with(vcx, |panel, _| panel.active_table().clone());
            assert_eq!(
                new_table.read_with(vcx, |t, _| t.view_mode()),
                ViewMode::Thumbnails
            );
            let snapshot = panel.read_with(vcx, |panel, cx| panel.snapshot(cx));
            assert!(
                snapshot.tabs.iter().all(|tab| tab.view == "thumbnails"),
                "{snapshot:?}"
            );

            vcx.dispatch_action(ViewFull);
            assert_eq!(
                new_table.read_with(vcx, |t, _| t.view_mode()),
                ViewMode::Full
            );
            assert_eq!(
                table.read_with(vcx, |t, _| t.view_mode()),
                ViewMode::Thumbnails,
                "the mode is per tab"
            );
        });
    }

    /// T-4.2.5 Tree: Ctrl+F10 shows the tree expanded down to the tab's
    /// directory with the cursor on it; Left goes to the parent, Right
    /// into the first child; Enter navigates there and returns to the
    /// list mode the tab was in.
    #[gpui::test]
    fn tree_mode_reveals_the_directory_and_enter_navigates_back_to_the_list(
        cx: &mut TestAppContext,
    ) {
        use crate::file_table::{
            CursorLeft, CursorRight, CursorUp, EnterDirectory, ToggleTree, ViewBrief,
        };
        with_workspace(cx, |workspace, vcx| {
            let root = tempfile::tempdir().unwrap();
            let a = root.path().join("a");
            let b = a.join("b");
            std::fs::create_dir_all(&b).unwrap();
            std::fs::create_dir_all(a.join("c")).unwrap();
            focus_left_panel_at(&workspace, vcx, &b);
            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());

            vcx.dispatch_action(ViewBrief);
            vcx.dispatch_action(ToggleTree);
            assert_eq!(table.read_with(vcx, |t, _| t.view_mode()), ViewMode::Tree);
            let tree = table
                .read_with(vcx, |t, _| t.tree_for_test())
                .expect("entering Tree builds the tree");
            let _ = vcx.update(|window, cx| window.draw(cx));

            // The reveal chain lists / and every ancestor down to `b`.
            wait_until(vcx, |vcx| {
                tree.read_with(vcx, |tree, _| tree.visible_paths().contains(&b))
            });
            tree.read_with(vcx, |tree, _| {
                assert!(tree.is_expanded(&a), "ancestors are expanded");
                assert!(!tree.is_expanded(&b), "the target itself is not");
                assert_eq!(
                    tree.visible_paths()[tree.cursor()],
                    b,
                    "cursor on the directory"
                );
            });

            // Left from a collapsed node: to its parent. Right on the
            // (expanded) parent: into its first child.
            vcx.dispatch_action(CursorLeft);
            tree.read_with(vcx, |tree, _| {
                assert_eq!(tree.visible_paths()[tree.cursor()], a)
            });
            vcx.dispatch_action(CursorRight);
            tree.read_with(vcx, |tree, _| {
                assert_eq!(tree.visible_paths()[tree.cursor()], b)
            });
            vcx.dispatch_action(CursorUp);
            tree.read_with(vcx, |tree, _| {
                assert_eq!(tree.visible_paths()[tree.cursor()], a)
            });
            // Left on an expanded node collapses it.
            vcx.dispatch_action(CursorLeft);
            tree.read_with(vcx, |tree, _| {
                assert!(!tree.is_expanded(&a));
                assert!(!tree.visible_paths().contains(&b));
            });

            // Enter: navigate to `a`, back in Brief (the mode before Tree).
            vcx.dispatch_action(EnterDirectory);
            assert_eq!(table.read_with(vcx, |t, _| t.view_mode()), ViewMode::Brief);
            wait_until(vcx, |vcx| table.read_with(vcx, |t, _| t.current_dir() == a));
            let _ = vcx.update(|window, cx| window.draw(cx));
        });
    }

    /// T-5.3.4 end to end: with a fixture MIME database and one desktop
    /// entry in the test's own XDG directories, Enter on a `.txt` runs
    /// that entry's `Exec` with the file's path, and "Open With" lists
    /// it (and launches it when chosen). Real desktop-entry lookup; the
    /// launch is `launcher::fake`'s.
    #[gpui::test]
    fn enter_on_a_file_launches_its_association_and_open_with_lists_it(cx: &mut TestAppContext) {
        use crate::file_table::EnterDirectory;
        with_configured_workspace(cx, None, |workspace, vcx, data_dir| {
            // Fixture: a MIME database and one desktop entry in the
            // test's data dir, injected as the launch tables (the
            // machine's own apps stay out; no environment change).
            let fixture = OpenerFixture::install(data_dir, vcx);

            let dir = tempfile::tempdir().unwrap();
            let note = dir.path().join("note.txt");
            std::fs::write(&note, b"hello").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| {
                    t.cursor_entry_name(cx).as_deref() == Some("note.txt")
                })
            });
            assert_eq!(
                table.read_with(vcx, |t, cx| t.cursor_file_path(cx)),
                Some(note.clone())
            );

            vcx.dispatch_action(EnterDirectory);
            wait_until(vcx, |_| fixture.launches() == 1);
            assert_eq!(fixture.recorded(), std::slice::from_ref(&note));
            assert_eq!(
                table.read_with(vcx, |t, _| t.current_dir().to_path_buf()),
                dir.path().to_path_buf(),
                "Enter on a file never navigates"
            );

            // Open With: the chooser lists the fixture entry; choosing it
            // launches the same way.
            vcx.dispatch_action(OpenWith);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.open_with.is_some())
            });
            let choices = workspace.read_with(vcx, |ws, cx| {
                ws.open_with
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .delegate()
                    .choices
                    .clone()
            });
            assert_eq!(choices.len(), 1);
            assert_eq!(choices[0].name, "Fixture Opener");
            workspace.update_in(vcx, |ws, window, cx| {
                ws.launch_open_with_choice(
                    "opener.desktop".to_string(),
                    vec![note.clone()],
                    window,
                    cx,
                );
            });
            assert!(
                workspace.read_with(vcx, |ws, _| ws.open_with.is_none()),
                "chooser closed"
            );
            wait_until(vcx, |_| fixture.launches() == 2);

            // A selection that includes the cursor: "Open" launches the
            // %F entry once with every selected file.
            let other = dir.path().join("other.txt");
            std::fs::write(&other, b"more").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| {
                    t.state().read(cx).delegate().model().order().len() == 2
                })
            });
            table.update(vcx, |table, cx| {
                table
                    .state()
                    .update(cx, |state, _| state.delegate_mut().select_all());
            });
            let targets = table.read_with(vcx, |t, cx| t.open_targets(cx));
            assert_eq!(targets.len(), 2, "both selected files");
            vcx.dispatch_action(OpenDefault);
            wait_until(vcx, |_| fixture.launches() == 3);
            assert_eq!(
                fixture.recorded(),
                [note, other],
                "one instance, both files"
            );
            assert!(!fixture.marker.exists(), "the real program was started");
        });
    }

    /// A `text/plain` association confined to `data_dir`, injected into
    /// the app as its launch tables (`launcher::TestLaunchTables`), so no
    /// environment variable changes and the process-wide table cache is
    /// never touched: "Fixture Opener", a `%F` script. It is not run
    /// (`launcher::fake`); [`Self::marker`] is there if it was.
    struct OpenerFixture {
        script: PathBuf,
        marker: PathBuf,
    }

    impl OpenerFixture {
        fn install(data_dir: &Path, vcx: &mut VisualTestContext) -> Self {
            let marker = data_dir.join("opened.marker");
            let apps = data_dir.join("applications");
            std::fs::create_dir_all(&apps).unwrap();
            let script = data_dir.join("opener.sh");
            std::fs::write(
                &script,
                format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
            )
            .unwrap();
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            std::fs::write(
                apps.join("opener.desktop"),
                format!(
                    "[Desktop Entry]\nType=Application\nName=Fixture Opener\nExec={} %F\nMimeType=text/plain;\n",
                    script.display()
                ),
            )
            .unwrap();
            std::fs::write(
                apps.join("mimeinfo.cache"),
                "[MIME Cache]\ntext/plain=opener.desktop;\n",
            )
            .unwrap();
            let mut mime = duet_meta::MimeDb::default();
            mime.parse_globs2("50:text/plain:*.txt\n");
            let associations =
                duet_meta::AssociationDb::load(&[], vec![apps], &[data_dir.to_path_buf()]);
            let tables = launcher::LaunchTables::from_parts(mime, associations);
            vcx.update(|_, cx| {
                cx.set_global(launcher::TestLaunchTables(std::sync::Arc::new(tables)));
            });
            Self { script, marker }
        }

        fn plans(&self) -> Vec<duet_meta::LaunchPlan> {
            let mut plans = launcher::fake::started();
            plans.retain(|plan| Path::new(&plan.argv[0]) == self.script);
            plans
        }

        fn launches(&self) -> usize {
            self.plans().len()
        }

        /// The files launched last, sorted; empty while nothing was.
        fn recorded(&self) -> Vec<PathBuf> {
            let last = self.plans().pop();
            let args = last.iter().flat_map(|plan| &plan.argv[1..]);
            let mut paths: Vec<PathBuf> = args.map(PathBuf::from).collect();
            paths.sort();
            paths
        }
    }

    /// The row context menu's setup for the G3 UAT regression below: the
    /// left panel at `left_dir` (one file under its cursor), the right
    /// panel at `right_dir` with every file selected, `focus_right`
    /// deciding which panel holds the focus. Returns the right panel's
    /// selected paths, sorted.
    fn context_menu_fixture(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        left_dir: &Path,
        right_dir: &Path,
        focus_right: bool,
    ) -> Vec<PathBuf> {
        std::fs::write(left_dir.join("left-cursor.txt"), b"left").unwrap();
        let mut expected = Vec::new();
        // Enough rows that the middle of the panel is a file row.
        for i in 0..40 {
            let path = right_dir.join(format!("right-{i:02}.txt"));
            std::fs::write(&path, b"right").unwrap();
            expected.push(path);
        }
        expected.sort();
        let (left_table, right_table) = workspace.read_with(vcx, |ws, cx| {
            (
                ws.left_panel.read(cx).active_table().clone(),
                ws.right_panel.read(cx).active_table().clone(),
            )
        });
        navigate_panel_to(vcx, &left_table, left_dir.to_path_buf());
        navigate_panel_to(vcx, &right_table, right_dir.to_path_buf());
        wait_until(vcx, |vcx| {
            left_table.read_with(vcx, |t, cx| {
                t.cursor_entry_name(cx).as_deref() == Some("left-cursor.txt")
            }) && right_table.read_with(vcx, |t, cx| {
                t.state().read(cx).delegate().model().order().len() == expected.len()
            })
        });
        right_table.update(vcx, |table, cx| {
            table
                .state()
                .update(cx, |state, _| state.delegate_mut().select_all());
        });
        let handle = if focus_right {
            right_table.read_with(vcx, |t, cx| t.focus_handle(cx))
        } else {
            left_table.read_with(vcx, |t, cx| t.focus_handle(cx))
        };
        vcx.update(|window, _cx| window.focus(&handle));
        let _ = vcx.update(|window, cx| window.draw(cx));
        expected
    }

    /// Right-clicks the middle of the right panel (a file row, see
    /// [`context_menu_fixture`]) and picks the menu's `item`-th entry
    /// with the keyboard, as a user would with the mouse.
    fn pick_right_panel_menu_item(vcx: &mut VisualTestContext, item: usize) {
        let size = vcx.update(|window, _| window.viewport_size());
        let at = gpui::point(size.width * 0.75, size.height * 0.5);
        vcx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
        vcx.simulate_mouse_up(at, gpui::MouseButton::Right, gpui::Modifiers::default());
        let _ = vcx.update(|window, cx| window.draw(cx));
        let _ = vcx.update(|window, cx| window.draw(cx));
        for _ in 0..=item {
            vcx.simulate_keystrokes("down");
        }
        vcx.simulate_keystrokes("enter");
    }

    /// G3 UAT regression (T-5.3.4): with the right panel active and a
    /// selection there, the row menu counted the right panel's files but
    /// "Open With…" offered, and launched, the left panel's cursor file:
    /// the menu has the focus when its item runs, so the workspace saw
    /// neither panel focused and fell back to the left one. Driven
    /// through a real right-click and the menu's own keys.
    #[gpui::test]
    fn context_menu_open_with_targets_the_right_panels_selection(cx: &mut TestAppContext) {
        with_configured_workspace(cx, None, |workspace, vcx, data_dir| {
            let fixture = OpenerFixture::install(data_dir, vcx);
            let left_dir = tempfile::tempdir().unwrap();
            let right_dir = tempfile::tempdir().unwrap();
            let expected =
                context_menu_fixture(&workspace, vcx, left_dir.path(), right_dir.path(), true);

            pick_right_panel_menu_item(vcx, 1); // "Open 40 Files With…"
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.open_with.is_some())
            });
            let mut paths = workspace.read_with(vcx, |ws, cx| {
                ws.open_with
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .delegate()
                    .paths
                    .clone()
            });
            paths.sort();
            assert_eq!(
                paths, expected,
                "the chooser targets the right panel's selection"
            );

            // Enter in the chooser launches exactly those files.
            let _ = vcx.update(|window, cx| window.draw(cx));
            vcx.simulate_keystrokes("enter");
            wait_until(vcx, |_| fixture.recorded() == expected);
            let right_focus = workspace.read_with(vcx, |ws, cx| {
                ws.right_panel.read(cx).active_focus_handle(cx)
            });
            vcx.update(|window, _| {
                assert!(
                    right_focus.is_focused(window),
                    "focus returns to the right panel"
                );
            });
        });
    }

    /// The same for "Open" (the default application), and for a
    /// right-click on the right panel while the *left* panel has the
    /// focus: the right-click activates the right panel (as in TC), and
    /// the menu acts on it.
    #[gpui::test]
    fn context_menu_open_targets_the_right_clicked_panel(cx: &mut TestAppContext) {
        with_configured_workspace(cx, None, |workspace, vcx, data_dir| {
            let fixture = OpenerFixture::install(data_dir, vcx);
            let left_dir = tempfile::tempdir().unwrap();
            let right_dir = tempfile::tempdir().unwrap();
            let expected =
                context_menu_fixture(&workspace, vcx, left_dir.path(), right_dir.path(), false);

            pick_right_panel_menu_item(vcx, 0); // "Open 40 Files"
            wait_until(vcx, |_| fixture.recorded() == expected);
            let _ = vcx.update(|window, cx| window.draw(cx));
            workspace.update_in(vcx, |ws, window, cx| {
                assert_eq!(ws.focused_panel_side(window, cx), PanelSide::Right);
                assert_eq!(ws.active_side(cx), PanelSide::Right);
            });
        });
    }

    /// G3 UAT round 2: Shift+F10 opens the same row menu from the
    /// keyboard, on the focused panel's cursor row, below that row (not
    /// at the mouse), and its items act on that panel -- here "Open 40
    /// Files With…" in the right panel.
    #[gpui::test]
    fn shift_f10_opens_the_row_menu_on_the_focused_panel(cx: &mut TestAppContext) {
        with_configured_workspace(cx, None, |workspace, vcx, data_dir| {
            let _fixture = OpenerFixture::install(data_dir, vcx);
            let left_dir = tempfile::tempdir().unwrap();
            let right_dir = tempfile::tempdir().unwrap();
            let expected =
                context_menu_fixture(&workspace, vcx, left_dir.path(), right_dir.path(), true);
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            right_table.update(vcx, |table, cx| table.move_cursor_to(5, cx));
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.simulate_keystrokes("shift-f10");
            let _ = vcx.update(|window, cx| window.draw(cx));
            let menu = right_table
                .read_with(vcx, |t, _| t.keyboard_menu())
                .expect("Shift+F10 opens the row menu");
            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            assert!(left_table.read_with(vcx, |t, _| t.keyboard_menu().is_none()));
            let menu_has_focus = vcx.update(|window, cx| menu.focus_handle(cx).is_focused(window));
            assert!(menu_has_focus, "the menu takes the keyboard");

            // Anchored just below the cursor row, inside the right panel.
            let (row, bounds) = right_table
                .read_with(vcx, |t, cx| t.cursor_row_bounds(cx))
                .expect("the cursor row was painted");
            assert_eq!(row, 5);
            let window_width = vcx.update(|window, _| window.viewport_size().width);
            assert!(
                bounds.origin.x > window_width / 2.,
                "the cursor row probed is the right panel's"
            );
            assert_menu_below_row(vcx, bounds);

            vcx.simulate_keystrokes("down down enter"); // "Open 40 Files With…"
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.open_with.is_some())
            });
            let mut paths = workspace.read_with(vcx, |ws, cx| {
                ws.open_with
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .delegate()
                    .paths
                    .clone()
            });
            paths.sort();
            assert_eq!(paths, expected, "the chooser targets the right panel");
            assert!(right_table.read_with(vcx, |t, _| t.keyboard_menu().is_none()));
        });
    }

    /// The keyboard's Menu (Application) key -- gpui names it `menu` --
    /// opens the same menu; Esc closes it and the keyboard is back on
    /// the table, where the arrow keys move the cursor again.
    #[gpui::test]
    fn the_menu_key_opens_the_row_menu_and_esc_returns_to_the_table(cx: &mut TestAppContext) {
        with_configured_workspace(cx, None, |workspace, vcx, _data_dir| {
            let left_dir = tempfile::tempdir().unwrap();
            let right_dir = tempfile::tempdir().unwrap();
            context_menu_fixture(&workspace, vcx, left_dir.path(), right_dir.path(), true);
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            // Norton mode, where a right-click selects its row: the
            // keyboard menu must not.
            right_table.update(vcx, |table, cx| {
                table.state().update(cx, |state, _| {
                    let delegate = state.delegate_mut();
                    delegate.deselect_all();
                    delegate.set_mouse_mode(file_table::MouseMode::Norton);
                });
                table.move_cursor_to(3, cx);
            });
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.simulate_keystrokes("menu");
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert!(right_table.read_with(vcx, |t, _| t.keyboard_menu().is_some()));
            // A second Menu press inside the menu doesn't stack another.
            vcx.simulate_keystrokes("menu");
            assert!(right_table.read_with(vcx, |t, _| t.keyboard_menu().is_some()));

            vcx.simulate_keystrokes("escape");
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert!(right_table.read_with(vcx, |t, _| t.keyboard_menu().is_none()));
            let table_focus = right_table.read_with(vcx, |t, cx| t.focus_handle(cx));
            let back = vcx.update(|window, _| table_focus.is_focused(window));
            assert!(back, "Esc returns the keyboard to the table");
            let selected = right_table.read_with(vcx, |t, cx| {
                t.state().read(cx).delegate().model().selection().len()
            });
            assert_eq!(
                selected, 0,
                "opening the menu from the keyboard selects nothing"
            );

            let row_before =
                right_table.read_with(vcx, |t, cx| t.state().read(cx).delegate().display_row());
            vcx.simulate_keystrokes("down");
            let row_after =
                right_table.read_with(vcx, |t, cx| t.state().read(cx).delegate().display_row());
            assert_eq!(row_after, row_before.map(|r| r + 1));
        });
    }

    /// The painted keyboard menu sits just below `row`, a little in
    /// from its left edge (the wrapper's own painted origin).
    fn assert_menu_below_row(vcx: &mut VisualTestContext, row: gpui::Bounds<Pixels>) {
        let _ = vcx.update(|window, cx| window.draw(cx));
        let menu = vcx
            .debug_bounds("file-table-keyboard-menu")
            .expect("the keyboard menu was painted");
        // Within a pixel: the anchored element snaps to device pixels.
        let below = row.origin.y + row.size.height;
        assert!(
            (menu.origin.y - below).abs() <= px(1.),
            "{menu:?} vs {row:?}"
        );
        assert!(
            menu.origin.x > row.origin.x && menu.origin.x < row.origin.x + row.size.width,
            "{menu:?} vs {row:?}"
        );
    }

    /// Review: with the cursor row scrolled out of view by the wheel, the
    /// probe forgets its bounds (no stale anchor), and Shift+F10 brings
    /// the row back into view and opens the menu below it.
    #[gpui::test]
    fn shift_f10_after_scrolling_the_cursor_away_anchors_on_the_row(cx: &mut TestAppContext) {
        with_configured_workspace(cx, None, |workspace, vcx, _data_dir| {
            let left_dir = tempfile::tempdir().unwrap();
            let right_dir = tempfile::tempdir().unwrap();
            context_menu_fixture(&workspace, vcx, left_dir.path(), right_dir.path(), true);
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            right_table.update(vcx, |table, cx| table.move_cursor_to(2, cx));
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert!(
                right_table
                    .read_with(vcx, |t, cx| t.cursor_row_bounds(cx))
                    .is_some()
            );

            // What a wheel does: the list scrolls, the cursor stays.
            right_table.update(vcx, |table, cx| {
                table.state().update(cx, |state, cx| {
                    state
                        .vertical_scroll_handle
                        .scroll_to_item_strict(40, gpui::ScrollStrategy::Top);
                    cx.notify();
                });
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert_eq!(
                right_table.read_with(vcx, |t, cx| t.cursor_row_bounds(cx)),
                None,
                "a row scrolled out of view leaves no bounds behind"
            );

            vcx.simulate_keystrokes("shift-f10");
            let _ = vcx.update(|window, cx| window.draw(cx));
            let _ = vcx.update(|window, cx| window.draw(cx));
            let (row, bounds) = right_table
                .read_with(vcx, |t, cx| t.cursor_row_bounds(cx))
                .expect("opening the menu scrolled the cursor row back into view");
            assert_eq!(row, 2);
            assert_menu_below_row(vcx, bounds);
        });
    }

    /// Review: a key the menu does not handle (Alt+T, F7) does nothing
    /// while it is open -- no dialog opens under a leftover menu -- and
    /// the menu closes once the focus leaves it by any other way.
    #[gpui::test]
    fn the_keyboard_menu_keeps_workspace_keys_out_and_closes_on_focus_loss(
        cx: &mut TestAppContext,
    ) {
        with_configured_workspace(cx, None, |workspace, vcx, _data_dir| {
            let left_dir = tempfile::tempdir().unwrap();
            let right_dir = tempfile::tempdir().unwrap();
            context_menu_fixture(&workspace, vcx, left_dir.path(), right_dir.path(), true);
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            right_table.update(vcx, |table, cx| table.move_cursor_to(3, cx));
            vcx.simulate_keystrokes("shift-f10");
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert!(right_table.read_with(vcx, |t, _| t.keyboard_menu().is_some()));

            vcx.simulate_keystrokes("alt-t f7 a");
            let _ = vcx.update(|window, cx| window.draw(cx));
            workspace.read_with(vcx, |ws, _| {
                assert!(ws.trash_dialog.is_none() && ws.mkdir_dialog.is_none());
            });
            assert!(right_table.read_with(vcx, |t, _| t.keyboard_menu().is_some()));
            assert!(
                right_table
                    .read_with(vcx, |t, cx| t
                        .state()
                        .read(cx)
                        .delegate()
                        .quick_search_mode())
                    .is_none(),
                "typing in the menu does not start a quick search"
            );

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert!(
                right_table.read_with(vcx, |t, _| t.keyboard_menu().is_none()),
                "the menu closes when the focus leaves it"
            );
        });
    }

    /// The same keys are kept out of the right-click menu, which would
    /// otherwise take the focus back from the dialog they open.
    #[gpui::test]
    fn the_right_click_menu_keeps_workspace_keys_out(cx: &mut TestAppContext) {
        with_configured_workspace(cx, None, |workspace, vcx, _data_dir| {
            let left_dir = tempfile::tempdir().unwrap();
            let right_dir = tempfile::tempdir().unwrap();
            context_menu_fixture(&workspace, vcx, left_dir.path(), right_dir.path(), true);
            let size = vcx.update(|window, _| window.viewport_size());
            let at = gpui::point(size.width * 0.75, size.height * 0.5);
            vcx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
            vcx.simulate_mouse_up(at, gpui::MouseButton::Right, gpui::Modifiers::default());
            let _ = vcx.update(|window, cx| window.draw(cx));
            let _ = vcx.update(|window, cx| window.draw(cx));
            vcx.simulate_keystrokes("alt-t f7");
            let _ = vcx.update(|window, cx| window.draw(cx));
            workspace.read_with(vcx, |ws, _| {
                assert!(ws.trash_dialog.is_none() && ws.mkdir_dialog.is_none());
            });
        });
    }

    /// UX review: on ".." the keyboard opens the folder's own menu (only
    /// commands that work), acting on the panel it was opened from; a
    /// right-click on ".." opens the same one.
    #[gpui::test]
    fn shift_f10_on_the_parent_row_opens_the_folder_menu(cx: &mut TestAppContext) {
        with_configured_workspace(cx, None, |workspace, vcx, _data_dir| {
            let left_dir = tempfile::tempdir().unwrap();
            let right_dir = tempfile::tempdir().unwrap();
            context_menu_fixture(&workspace, vcx, left_dir.path(), right_dir.path(), true);
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            right_table.update(vcx, |table, cx| table.move_cursor_to(0, cx));
            vcx.simulate_keystrokes("shift-f10");
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert!(right_table.read_with(vcx, |t, _| t.keyboard_menu().is_some()));

            vcx.simulate_keystrokes("down down enter"); // "New Folder…"
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_some())
            });
            let dest = workspace.read_with(vcx, |ws, cx| {
                ws.mkdir_dialog
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .destination_value(cx)
            });
            let right = right_dir.path().to_string_lossy().into_owned();
            assert!(
                dest.starts_with(&right),
                "{dest} is in the right panel's folder"
            );
        });
    }

    /// UX review: in Tree view the key says why nothing opens.
    #[gpui::test]
    fn shift_f10_in_tree_view_says_there_is_no_menu(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            focus_left_panel(&workspace, vcx);
            vcx.simulate_keystrokes("ctrl-f10");
            let _ = vcx.update(|window, cx| window.draw(cx));
            let before = vcx.update(|window, cx| window.notifications(cx).len());
            vcx.simulate_keystrokes("shift-f10");
            let after = vcx.update(|window, cx| window.notifications(cx).len());
            assert_eq!(after, before + 1, "a notice explains the missing menu");
        });
    }

    /// The centre of the element a `debug_selector` named `selector`.
    fn debug_center(vcx: &mut VisualTestContext, selector: String) -> gpui::Point<Pixels> {
        let selector: &'static str = Box::leak(selector.into_boxed_str());
        let _ = vcx.update(|window, cx| window.draw(cx));
        vcx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} was not painted"))
            .center()
    }

    /// Right-clicks at `at`, checks a menu took the focus from `table`,
    /// and picks the menu's first enabled item with the keyboard.
    fn right_click_and_pick_first(
        vcx: &mut VisualTestContext,
        at: gpui::Point<Pixels>,
        table: &gpui::FocusHandle,
    ) {
        vcx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
        vcx.simulate_mouse_up(at, gpui::MouseButton::Right, gpui::Modifiers::default());
        let _ = vcx.update(|window, cx| window.draw(cx));
        let _ = vcx.update(|window, cx| window.draw(cx));
        vcx.update(|window, cx| {
            assert!(
                !table.is_focused(window),
                "the menu holds the focus while open"
            );
            assert!(window.focused(cx).is_some(), "a menu is open");
        });
        vcx.simulate_keystrokes("down enter");
        let _ = vcx.update(|window, cx| window.draw(cx));
    }

    /// G3 UAT follow-up: "Open With" from the palette with the right
    /// panel focused targets the right panel's selection, and Esc in the
    /// chooser hands the focus back to the right panel.
    #[gpui::test]
    fn palette_open_with_targets_the_right_panel_and_esc_returns_to_it(cx: &mut TestAppContext) {
        with_configured_workspace(cx, None, |workspace, vcx, data_dir| {
            let _fixture = OpenerFixture::install(data_dir, vcx);
            let left_dir = tempfile::tempdir().unwrap();
            let right_dir = tempfile::tempdir().unwrap();
            let expected =
                context_menu_fixture(&workspace, vcx, left_dir.path(), right_dir.path(), true);

            run_palette_entry(&workspace, vcx, "file.open_with");
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.open_with.is_some())
            });
            let mut paths = workspace.read_with(vcx, |ws, cx| {
                ws.open_with
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .delegate()
                    .paths
                    .clone()
            });
            paths.sort();
            assert_eq!(paths, expected);

            let _ = vcx.update(|window, cx| window.draw(cx));
            vcx.simulate_keystrokes("escape");
            assert!(workspace.read_with(vcx, |ws, _| ws.open_with.is_none()));
            let right_focus = workspace.read_with(vcx, |ws, cx| {
                ws.right_panel.read(cx).active_focus_handle(cx)
            });
            vcx.update(|window, _| {
                assert!(
                    right_focus.is_focused(window),
                    "Esc returns to the right panel"
                );
            });
        });
    }

    /// The column-header menu and the tab menu give the focus back to
    /// their panel after an item (they used to leave it on the closed
    /// menu), and a right-click on either activates that panel.
    #[gpui::test]
    fn header_and_tab_menus_return_the_focus_to_their_panel(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let left_dir = tempfile::tempdir().unwrap();
            let right_dir = tempfile::tempdir().unwrap();
            context_menu_fixture(&workspace, vcx, left_dir.path(), right_dir.path(), false);
            let (right_panel, right_table) = workspace.read_with(vcx, |ws, cx| {
                (
                    ws.right_panel.clone(),
                    ws.right_panel.read(cx).active_table().clone(),
                )
            });
            let right_focus = right_table.read_with(vcx, |t, cx| t.focus_handle(cx));
            let state_id = right_table.read_with(vcx, |t, _| t.state().entity_id());
            let left_focus =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));

            // Column header: the left panel has the focus to begin with.
            let header = debug_center(vcx, format!("file-table-header-{state_id}-0"));
            right_click_and_pick_first(vcx, header, &right_focus);
            vcx.update(|window, _| {
                assert!(right_focus.is_focused(window), "back on the right table");
            });
            workspace.update_in(vcx, |ws, _, cx| {
                assert_eq!(ws.active_side(cx), PanelSide::Right)
            });

            // Tab strip: the left panel has the focus again.
            vcx.update(|window, _| window.focus(&left_focus));
            let _ = vcx.update(|window, cx| window.draw(cx));
            let panel_id = right_panel.entity_id();
            let tab = debug_center(vcx, format!("panel-tab-{panel_id}-0"));
            right_click_and_pick_first(vcx, tab, &right_focus); // "Lock tab"
            assert!(
                right_panel.read_with(vcx, |p, cx| p.snapshot(cx).tabs[0].locked),
                "the item ran"
            );
            vcx.update(|window, _| {
                assert!(right_focus.is_focused(window), "back on the right table");
            });
            workspace.update_in(vcx, |ws, _, cx| {
                assert_eq!(ws.active_side(cx), PanelSide::Right)
            });
        });
    }

    /// T-5.3.3 end to end: Ctrl+C in one panel, Ctrl+V in the other
    /// copies through the real queue; Ctrl+X marks the entries cut and
    /// Ctrl+V moves them, clearing the marks and the clipboard.
    #[gpui::test]
    fn copy_and_cut_paste_between_panels_through_the_clipboard(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let src = tempfile::tempdir().unwrap();
            let dst = tempfile::tempdir().unwrap();
            std::fs::write(src.path().join("a.txt"), b"alpha").unwrap();
            std::fs::write(src.path().join("b.txt"), b"beta").unwrap();

            // Right panel at the destination, left panel (focused) at the source.
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &right_table, dst.path().to_path_buf());
            focus_left_panel_at(&workspace, vcx, src.path());
            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            wait_until(vcx, |vcx| {
                left_table.read_with(vcx, |t, cx| {
                    t.state().read(cx).delegate().model().order().len() == 2
                })
            });
            left_table.update(vcx, |table, cx| {
                table
                    .state()
                    .update(cx, |state, _| state.delegate_mut().select_all());
            });
            assert_eq!(
                left_table.read_with(vcx, |t, cx| t.clipboard_targets(cx).len()),
                2
            );
            // The owner's UAT steps: Insert selects *and advances*, so the
            // cursor ends up below the selection -- the selection must
            // still be what Ctrl+C takes, not the row under the cursor.
            left_table.update(vcx, |table, cx| {
                table.state().update(cx, |state, _| {
                    state.delegate_mut().deselect_all();
                    state.delegate_mut().move_cursor_to(0);
                });
            });
            std::fs::write(src.path().join("c.txt"), b"gamma").unwrap();
            navigate_panel_to(vcx, &left_table, src.path().to_path_buf());
            wait_until(vcx, |vcx| {
                left_table.read_with(vcx, |t, cx| {
                    t.state().read(cx).delegate().model().order().len() == 3
                })
            });
            use crate::file_table::ToggleSelectionAndAdvance;
            vcx.dispatch_action(ToggleSelectionAndAdvance);
            vcx.dispatch_action(ToggleSelectionAndAdvance);
            left_table.read_with(vcx, |t, cx| {
                assert_eq!(
                    t.cursor_entry_name(cx).as_deref(),
                    Some("c.txt"),
                    "cursor moved on"
                );
                let targets = t.clipboard_targets(cx);
                let names: Vec<String> = targets
                    .iter()
                    .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                    .collect();
                assert_eq!(
                    names,
                    ["a.txt", "b.txt"],
                    "the selection, not the cursor row"
                );
            });
            std::fs::remove_file(src.path().join("c.txt")).unwrap();
            navigate_panel_to(vcx, &left_table, src.path().to_path_buf());
            wait_until(vcx, |vcx| {
                left_table.read_with(vcx, |t, cx| {
                    t.state().read(cx).delegate().model().order().len() == 2
                })
            });
            left_table.update(vcx, |table, cx| {
                table
                    .state()
                    .update(cx, |state, _| state.delegate_mut().select_all());
            });

            // Copy, then paste into the right panel.
            vcx.dispatch_action(CopyFiles);
            let on_clipboard = vcx
                .update(|_, cx| clipboard::read_files(cx))
                .expect("files");
            assert!(!on_clipboard.cut);
            assert_eq!(on_clipboard.paths.len(), 2);
            let focus_right = |workspace: &Entity<Workspace>, vcx: &mut VisualTestContext| {
                workspace.update_in(vcx, |ws, window, cx| {
                    let handle = ws.right_panel.read(cx).active_focus_handle(cx);
                    window.focus(&handle);
                });
            };
            focus_right(&workspace, vcx);
            vcx.dispatch_action(PasteFiles);
            wait_until(vcx, |_| {
                dst.path().join("a.txt").exists() && dst.path().join("b.txt").exists()
            });
            assert!(
                src.path().join("a.txt").exists(),
                "a copy leaves the source"
            );

            // Cut in the left panel: marks appear; paste moves and clears.
            std::fs::remove_file(dst.path().join("a.txt")).unwrap();
            std::fs::remove_file(dst.path().join("b.txt")).unwrap();
            focus_left_panel_at(&workspace, vcx, src.path());
            left_table.update(vcx, |table, cx| {
                table
                    .state()
                    .update(cx, |state, _| state.delegate_mut().select_all());
            });
            vcx.dispatch_action(CutFiles);
            let marks = vcx
                .update(|_, cx| CutMarks::names_for(cx, src.path()))
                .expect("cut marks for the source dir");
            assert!(marks.contains("a.txt") && marks.contains("b.txt"));
            focus_right(&workspace, vcx);
            vcx.update(|window, _| window.activate_window());
            vcx.dispatch_action(PasteFiles);
            wait_until(vcx, |_| {
                dst.path().join("a.txt").exists() && !src.path().join("a.txt").exists()
            });
            // Marks cleared once the move is queued.
            wait_until(vcx, |vcx| {
                vcx.update(|_, cx| CutMarks::names_for(cx, src.path()))
                    .is_none()
            });
            assert!(
                vcx.update(|_, cx| clipboard::read_files(cx)).is_none(),
                "the clipboard is emptied after a cut is pasted"
            );
        });
    }

    /// Runs palette entry `id` through the real `CommandPaletteDelegate::
    /// confirm` path, so focus is on the palette (not a panel) while the
    /// command runs -- exactly what the user does from Ctrl+Shift+P.
    fn run_palette_entry(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, id: &str) {
        workspace.update_in(vcx, |ws, window, cx| ws.open_command_palette(window, cx));
        let state = workspace
            .read_with(vcx, |ws, _| ws.command_palette.clone())
            .expect("just opened");
        state.update_in(vcx, |state, window, cx| {
            state.delegate_mut().perform_search(id, window, cx).detach();
        });
        vcx.run_until_parked();
        state.update_in(vcx, |state, window, cx| {
            let ix = state
                .delegate()
                .match_index_of(id)
                .expect("the palette lists the command");
            state.delegate_mut().set_selected_index(
                Some(duet_widgets::list::IndexPath::new(ix)),
                window,
                cx,
            );
            state.delegate_mut().confirm(false, window, cx);
        });
        assert!(workspace.read_with(vcx, |ws, _| ws.command_palette.is_none()));
    }

    /// G3 UAT regression: "copy names to clipboard" with files selected
    /// in the *right* panel put nothing pasteable on the clipboard. The
    /// commands are palette-only, and while the palette runs a command it
    /// holds focus, so `focused_panel_side` fell back to the left panel
    /// (whose cursor sat on `..`: "Nothing to copy.", clipboard untouched).
    /// The clipboard commands must act on the panel focused when the
    /// palette opened, and replace a previous file copy cleanly.
    #[gpui::test]
    fn palette_copy_names_and_paths_take_the_right_panels_selection(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let left = tempfile::tempdir().unwrap();
            let right = tempfile::tempdir().unwrap();
            std::fs::write(left.path().join("left.txt"), b"l").unwrap();
            std::fs::write(right.path().join("r1.txt"), b"1").unwrap();
            std::fs::write(right.path().join("r 2.txt"), b"2").unwrap();

            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &left_table, left.path().to_path_buf());
            navigate_panel_to(vcx, &right_table, right.path().to_path_buf());
            wait_until(vcx, |vcx| {
                right_table.read_with(vcx, |t, cx| {
                    t.state().read(cx).delegate().model().order().len() == 2
                }) && left_table.read_with(vcx, |t, cx| {
                    t.state().read(cx).delegate().model().order().len() == 1
                })
            });
            right_table.update(vcx, |table, cx| {
                table
                    .state()
                    .update(cx, |state, _| state.delegate_mut().select_all());
            });
            let right_handle = workspace.read_with(vcx, |ws, cx| {
                ws.right_panel.read(cx).active_focus_handle(cx)
            });
            vcx.update(|window, _| window.focus(&right_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            // A file copy first, so the names must replace it.
            vcx.dispatch_action(CopyFiles);
            assert!(vcx.update(|_, cx| clipboard::read_files(cx)).is_some());
            vcx.update(|window, _| window.focus(&right_handle));

            let mut expected_names: Vec<String> = ["r1.txt", "r 2.txt"]
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            expected_names.sort();

            run_palette_entry(&workspace, vcx, "clipboard.copy_name");
            let text = vcx
                .update(|_, cx| cx.read_from_clipboard())
                .and_then(|item| item.text())
                .expect("text on the clipboard");
            let mut names: Vec<String> = text.lines().map(str::to_string).collect();
            names.sort();
            assert_eq!(names, expected_names, "the right panel's selection");
            assert!(
                vcx.update(|_, cx| cx.read_from_clipboard())
                    .is_some_and(|item| item.custom_mime_types().is_empty()),
                "no file payloads linger from the earlier Ctrl+C"
            );
            assert_eq!(
                vcx.update(|_, cx| cx.read_from_primary())
                    .and_then(|item| item.text())
                    .as_deref(),
                Some(text.as_str()),
                "Shift+Insert in a terminal reads PRIMARY"
            );

            // Palette closed, focus back on the right panel; full paths too.
            run_palette_entry(&workspace, vcx, "clipboard.copy_path");
            let text = vcx
                .update(|_, cx| cx.read_from_clipboard())
                .and_then(|item| item.text())
                .expect("text on the clipboard");
            let mut paths: Vec<String> = text.lines().map(str::to_string).collect();
            paths.sort();
            let mut expected_paths: Vec<String> = expected_names
                .iter()
                .map(|n| right.path().join(n).to_string_lossy().into_owned())
                .collect();
            expected_paths.sort();
            assert_eq!(paths, expected_paths);

            // clipboard.copy from the palette also takes the right panel.
            run_palette_entry(&workspace, vcx, "clipboard.copy");
            let files = vcx
                .update(|_, cx| clipboard::read_files(cx))
                .expect("files");
            assert!(files.paths.iter().all(|p| p.parent() == Some(right.path())));
            assert_eq!(files.paths.len(), 2);
        });
    }

    #[test]
    fn copied_text_notice_counts_names_and_paths() {
        assert_eq!(copied_text_notice(1, true), "Copied 1 name");
        assert_eq!(copied_text_notice(6, true), "Copied 6 names");
        assert_eq!(copied_text_notice(1, false), "Copied 1 path");
        assert_eq!(copied_text_notice(2, false), "Copied 2 paths");
    }

    /// G3 UAT, central half: with the focus on something that is neither
    /// table -- here the command line, then nothing at all -- a
    /// panel-targeted command acts on the active panel, not on a fixed
    /// left fallback (which sent the right panel's commands left).
    #[gpui::test]
    fn panel_commands_without_a_focused_table_act_on_the_active_panel(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let left = tempfile::tempdir().unwrap();
            let right = tempfile::tempdir().unwrap();
            std::fs::write(left.path().join("left.txt"), b"l").unwrap();
            std::fs::write(right.path().join("right.txt"), b"r").unwrap();
            let (left_table, right_table) = workspace.read_with(vcx, |ws, cx| {
                (
                    ws.left_panel.read(cx).active_table().clone(),
                    ws.right_panel.read(cx).active_table().clone(),
                )
            });
            navigate_panel_to(vcx, &left_table, left.path().to_path_buf());
            navigate_panel_to(vcx, &right_table, right.path().to_path_buf());
            wait_until(vcx, |vcx| {
                left_table.read_with(vcx, |t, cx| {
                    t.cursor_entry_name(cx).as_deref() == Some("left.txt")
                }) && right_table.read_with(vcx, |t, cx| {
                    t.cursor_entry_name(cx).as_deref() == Some("right.txt")
                })
            });
            let right_handle = workspace.read_with(vcx, |ws, cx| {
                ws.right_panel.read(cx).active_focus_handle(cx)
            });
            vcx.update(|window, _| window.focus(&right_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            // The command line takes the focus; the right panel stays the
            // active one (its header), and commands act on it.
            workspace.update_in(vcx, |ws, window, cx| {
                ws.focus_command_line(false, window, cx)
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            workspace.update_in(vcx, |ws, window, cx| {
                assert!(ws.panel_side_with_focus(window, cx).is_none());
                assert_eq!(ws.active_side(cx), PanelSide::Right);
                assert_eq!(ws.focused_panel_side(window, cx), PanelSide::Right);
            });
            // Routed from the command line up to the workspace.
            vcx.dispatch_action(CopyNames);
            assert_eq!(
                vcx.update(|_, cx| cx.read_from_clipboard())
                    .and_then(|item| item.text())
                    .as_deref(),
                Some("right.txt"),
                "copy names took the right panel's cursor file"
            );

            // No focus at all: still the active panel.
            vcx.update(|window, _| window.blur());
            workspace.update_in(vcx, |ws, window, cx| {
                assert_eq!(ws.focused_panel_side(window, cx), PanelSide::Right);
            });
        });
    }

    /// T-5.3.5: focuses the command line and replaces its text.
    fn type_into_command_line(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        text: &str,
    ) -> Entity<CommandLineState> {
        let cl = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
        let handle = cl.read_with(vcx, |cl, cx| cl.focus_handle(cx));
        vcx.update(|window, _| window.focus(&handle));
        cl.update_in(vcx, |cl, window, cx| {
            cl.replace_text(text.to_string(), window, cx)
        });
        cl
    }

    /// `Ctrl+`` toggles keyboard focus between the active panel and the
    /// command line without touching the line's text (UAT of T-5.3.5:
    /// Alt+F8 recalls, Esc peels layers -- neither is a plain jump).
    #[gpui::test]
    fn ctrl_backtick_toggles_focus_between_panel_and_command_line(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let cl = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
            let cl_focused = |vcx: &mut VisualTestContext| {
                let handle = cl.read_with(vcx, |cl, cx| cl.focus_handle(cx));
                vcx.update(|window, _| handle.is_focused(window))
            };
            let panel_focused = |vcx: &mut VisualTestContext| {
                let handle = workspace
                    .read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
                vcx.update(|window, _| handle.is_focused(window))
            };
            assert!(panel_focused(vcx) && !cl_focused(vcx));

            vcx.dispatch_action(CmdlineToggleFocus);
            assert!(cl_focused(vcx), "first press: into the command line");
            assert_eq!(
                cl.read_with(vcx, |cl, cx| cl.value(cx)),
                "",
                "no recall, no text"
            );

            vcx.dispatch_action(CmdlineToggleFocus);
            assert!(
                panel_focused(vcx) && !cl_focused(vcx),
                "second press: back to the panel"
            );
        });
    }

    /// Enter runs the line in the active panel's directory, the output
    /// pane shows what it printed, the exit status is recorded, the line
    /// is in the history file, and Up recalls it.
    #[gpui::test]
    fn command_line_runs_in_the_active_panel_directory_and_keeps_history(cx: &mut TestAppContext) {
        use crate::command_line::{ExitStatus, HistoryPrev};
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let _ = vcx.update(|window, cx| window.draw(cx));
            let line = "printf 'alpha\\nbeta\\n'; pwd; exit 3";
            let cl = type_into_command_line(&workspace, vcx, line);
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            // The exit status arrives over a channel, not through a draw;
            // wait for the output itself too, not only the exit.
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.run_info().is_some_and(|r| r.status.is_some())
                        && cl.output_lines().any(|l| l == "beta")
                        && cl.output_lines().count() >= 3
                })
            });
            cl.read_with(vcx, |cl, cx| {
                let run = cl.run_info().unwrap();
                assert_eq!(run.line, line);
                assert_eq!(run.cwd, dir.path());
                assert_eq!(run.status.unwrap().0, ExitStatus::Code(3));
                let lines: Vec<&str> = cl.output_lines().collect();
                assert!(
                    lines.contains(&"alpha") && lines.contains(&"beta"),
                    "{lines:?}"
                );
                assert!(
                    lines
                        .iter()
                        .any(|l| l.starts_with(dir.path().to_str().unwrap())),
                    "pwd printed the panel's directory: {lines:?}"
                );
                assert_eq!(cl.value(cx), "", "the field is cleared after Enter");
                assert_eq!(cl.history().get(cl.history().len() - 1), Some(line));
            });
            let history_file = duet_config::paths::cmdline_history_path().unwrap();
            wait_until_no_draw(vcx, |_| history_file.exists());
            assert!(
                std::fs::read_to_string(&history_file)
                    .unwrap()
                    .contains(line)
            );

            vcx.dispatch_action(HistoryPrev);
            assert_eq!(cl.read_with(vcx, |cl, cx| cl.value(cx)), line, "Up recalls");
        });
    }

    /// The history file's text, or empty when there is none yet.
    fn history_file_text() -> String {
        duet_config::paths::cmdline_history_path()
            .ok()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default()
    }

    /// Starts `line` from the command line and waits until its answer
    /// field shows `prompt` (masked when `masked`).
    fn start_prompting(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        line: &str,
        prompt: &str,
        masked: bool,
    ) -> Entity<CommandLineState> {
        let cl = type_into_command_line(workspace, vcx, line);
        vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
        // On a loaded machine a short-lived prompt may already have been
        // finished into a line (the command exited) by the first check.
        wait_until_no_draw(vcx, |vcx| {
            cl.read_with(vcx, |cl, _| {
                (cl.partial_line() == Some(prompt) || cl.output_lines().last() == Some(prompt))
                    && cl.is_masked() == masked
            })
        });
        cl
    }

    /// G3 UAT regression (a): an interactive command used to get
    /// end-of-file at its first prompt (stdin was `/dev/null`). Now the
    /// prompt shows as the pane's last line, a separate answer field says
    /// it is in input mode, Enter answers through the command's stdin,
    /// the answer is echoed after the prompt and never recorded in the
    /// history; a password prompt masks the field and echoes `••••`.
    #[gpui::test]
    fn command_line_answers_an_interactive_prompt(cx: &mut TestAppContext) {
        use crate::command_line::ExitStatus;
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let _ = vcx.update(|window, cx| window.draw(cx));
            let line = "printf 'Name? '; read name; echo \"hello $name\"; \
                        printf 'Password: '; read pw; echo \"got ${#pw}\"";
            let cl = start_prompting(&workspace, vcx, line, "Name? ", false);
            cl.read_with(vcx, |cl, cx| {
                assert!(cl.is_running());
                assert!(
                    cl.placeholder_text().contains("stops “printf"),
                    "{}",
                    cl.placeholder_text()
                );
                assert_eq!(cl.answer_value(cx).as_deref(), Some(""));
            });
            vcx.simulate_input("duet");
            vcx.simulate_keystrokes("enter");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.partial_line() == Some("Password: ") && cl.is_masked()
                })
            });
            vcx.simulate_input("hunter2");
            vcx.simulate_keystrokes("enter");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.run_info().is_some_and(|r| r.status.is_some())
                        && cl.output_lines().any(|l| l == "got 7")
                })
            });
            cl.read_with(vcx, |cl, cx| {
                assert_eq!(
                    cl.run_info().unwrap().status.unwrap().0,
                    ExitStatus::Code(0)
                );
                let lines: Vec<&str> = cl.output_lines().collect();
                assert_eq!(
                    lines,
                    ["Name? duet", "hello duet", "Password: ••••", "got 7"]
                );
                assert!(!cl.is_running());
                assert_eq!(cl.answer_value(cx), None, "the answer field is gone");
                assert_eq!(cl.value(cx), "");
                let history: Vec<&str> = (0..cl.history().len())
                    .filter_map(|i| cl.history().get(i))
                    .collect();
                assert!(history.contains(&line));
                assert!(!history.contains(&"duet"), "a reply is not a command");
                assert!(!history.iter().any(|h| h.contains("hunter2")));
            });
        });
    }

    /// Security review: a typed secret can't be brought back with undo
    /// or redo -- not in the next answer field after it was sent, not in
    /// the command field after the command exited, and not after an
    /// unsent answer was discarded.
    #[gpui::test]
    fn command_line_undo_never_restores_a_secret(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let _ = vcx.update(|window, cx| window.draw(cx));
            let undo_redo = "ctrl-z ctrl-z ctrl-z ctrl-y ctrl-y ctrl-y ctrl-z ctrl-y";

            // Sent: the next answer field has no undo history.
            let cl = start_prompting(
                &workspace,
                vcx,
                "printf 'Password: '; read -r pw; printf 'Again? '; read -r x; echo done",
                "Password: ",
                true,
            );
            let history_before = cl.read_with(vcx, |cl, _| cl.history().len());
            vcx.simulate_input("hunter2");
            vcx.simulate_keystrokes("enter");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| cl.partial_line() == Some("Again? "))
            });
            vcx.simulate_keystrokes(undo_redo);
            assert_eq!(
                cl.read_with(vcx, |cl, cx| cl.answer_value(cx)).as_deref(),
                Some("")
            );
            // The command exits; the command field has no undo of it either.
            vcx.simulate_keystrokes("ctrl-d");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.run_info().is_some_and(|r| r.status.is_some())
                        // On the prompt's line if it came quickly.
                        && cl.output_lines().any(|l| l.ends_with("done"))
                })
            });
            if cl.read_with(vcx, |cl, _| cl.answer_ended()) {
                vcx.dispatch_action(duet_widgets::input::Escape);
            }
            vcx.simulate_keystrokes(undo_redo);
            cl.read_with(vcx, |cl, cx| {
                assert_eq!(cl.answer_value(cx), None);
                assert_eq!(cl.value(cx), "", "nothing restored in the command field");
            });

            // Unsent and discarded (Esc): gone with its field.
            let cl = start_prompting(
                &workspace,
                vcx,
                "printf 'Password: '; cat >/dev/null",
                "Password: ",
                true,
            );
            vcx.simulate_input("hunter2");
            vcx.simulate_keystrokes("ctrl-d");
            wait_until_no_draw(vcx, |vcx| cl.read_with(vcx, |cl, _| cl.answer_ended()));
            vcx.dispatch_action(duet_widgets::input::Escape);
            vcx.simulate_keystrokes(undo_redo);
            vcx.simulate_keystrokes("enter");
            cl.read_with(vcx, |cl, cx| {
                assert_eq!(cl.answer_value(cx), None);
                assert_eq!(cl.value(cx), "");
                assert_eq!(
                    cl.run_info().unwrap().line,
                    "printf 'Password: '; cat >/dev/null",
                    "nothing else ran"
                );
                assert_eq!(cl.history().len(), history_before + 1);
                assert!(!cl.output_lines().any(|l| l.contains("hunter2")));
            });
            assert!(!history_file_text().contains("hunter2"));
        });
    }

    /// Re-audit: a masked prompt that times out before anything was
    /// typed keeps its (masked) field as "not sent", so the password typed
    /// next is discarded by Enter or Esc instead of landing in the command
    /// field, running and being saved. A normal command works afterwards.
    #[gpui::test]
    fn command_line_a_timed_out_masked_prompt_keeps_its_field(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let _ = vcx.update(|window, cx| window.draw(cx));
            let line = "printf 'Password: '; sleep 1";
            for discard in ["enter", "escape"] {
                let cl = start_prompting(&workspace, vcx, line, "Password: ", true);
                let history_before = cl.read_with(vcx, |cl, _| cl.history().len());
                // Nothing typed; the prompt times out.
                wait_until_no_draw(vcx, |vcx| {
                    cl.read_with(vcx, |cl, _| {
                        cl.run_info().is_some_and(|r| r.status.is_some())
                    })
                });
                cl.read_with(vcx, |cl, cx| {
                    assert!(cl.answer_ended(), "kept as not sent");
                    assert!(cl.is_masked());
                    assert_eq!(cl.answer_value(cx).as_deref(), Some(""));
                });
                vcx.simulate_input("hunter2");
                vcx.simulate_keystrokes(discard);
                cl.read_with(vcx, |cl, cx| {
                    assert_eq!(cl.answer_value(cx), None, "{discard} discarded it");
                    assert_eq!(cl.value(cx), "", "nothing reached the command field");
                    assert_eq!(cl.run_info().unwrap().line, line, "nothing else ran");
                    assert_eq!(cl.history().len(), history_before);
                    assert!(!cl.output_lines().any(|l| l.contains("hunter2")));
                });
                assert!(!history_file_text().contains("hunter2"));
            }
            // The command line works as usual afterwards.
            let cl = type_into_command_line(&workspace, vcx, "echo still-works");
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| cl.output_lines().any(|l| l == "still-works"))
            });
        });
    }

    /// Re-audit (memory): a sent answer's field is emptied when it is
    /// replaced -- gpui-component keeps dropped input fields alive, so
    /// what lingers must not hold the answer.
    #[gpui::test]
    fn command_line_a_sent_answer_field_is_emptied(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let _ = vcx.update(|window, cx| window.draw(cx));
            let cl = start_prompting(
                &workspace,
                vcx,
                "printf 'Name? '; read -r n; echo hi",
                "Name? ",
                false,
            );
            let sent = cl.read_with(vcx, |cl, _| cl.answer_entity()).unwrap();
            vcx.simulate_input("secret");
            vcx.simulate_keystrokes("enter");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.run_info().is_some_and(|r| r.status.is_some())
                        && cl.output_lines().any(|l| l == "hi")
                })
            });
            let lingering = vcx.update(|_, cx| {
                sent.upgrade()
                    .map(|input| input.read(cx).value().to_string())
            });
            assert!(
                lingering.as_deref().is_none_or(str::is_empty),
                "the sent field still holds {lingering:?}"
            );
        });
    }

    /// Security review: Shift+Enter at a masked prompt neither runs the
    /// secret in a terminal nor saves it to the history.
    #[gpui::test]
    fn command_line_shift_enter_never_runs_an_answer(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let _ = vcx.update(|window, cx| window.draw(cx));
            let line = "printf 'Password: '; cat >/dev/null";
            let cl = start_prompting(&workspace, vcx, line, "Password: ", true);
            let history_before = cl.read_with(vcx, |cl, _| cl.history().len());
            wait_until_no_draw(vcx, |_| history_file_text().contains("cat >/dev/null"));
            let file_before = history_file_text();
            vcx.simulate_input("hunter2");
            vcx.simulate_keystrokes("shift-enter");
            vcx.dispatch_action(crate::command_line::RunInTerminal);
            std::thread::sleep(std::time::Duration::from_millis(300));
            vcx.run_until_parked();
            cl.read_with(vcx, |cl, _| {
                assert!(cl.is_running(), "the command still runs");
                assert_eq!(cl.run_info().unwrap().line, line);
                assert_eq!(cl.history().len(), history_before);
            });
            assert_eq!(history_file_text(), file_before);
            let in_terminal = |plan: &duet_meta::LaunchPlan| {
                plan.terminal && plan.cwd.as_deref() == Some(dir.path())
            };
            assert!(!launcher::fake::started().iter().any(in_terminal));
        });
    }

    /// Security review: a masked answer can't be copied or cut (keys or
    /// the widget's context-menu actions), and Tab starts no completion.
    #[gpui::test]
    fn command_line_masked_answer_refuses_copy_cut_and_completion(cx: &mut TestAppContext) {
        use duet_widgets::input::{Copy, Cut};
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("hunter2-file"), "x").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let _ = vcx.update(|window, cx| window.draw(cx));
            let cl = start_prompting(
                &workspace,
                vcx,
                "printf 'Password: '; cat >/dev/null",
                "Password: ",
                true,
            );
            vcx.write_to_clipboard(gpui::ClipboardItem::new_string("sentinel".into()));
            vcx.simulate_input("hunter2");
            vcx.simulate_keystrokes("ctrl-a ctrl-x");
            vcx.simulate_keystrokes("ctrl-a ctrl-insert");
            vcx.simulate_keystrokes("ctrl-a");
            vcx.dispatch_action(Copy);
            vcx.dispatch_action(Cut);
            assert_eq!(
                vcx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
                Some("sentinel")
            );
            // End the selection, then Tab: no completion of the secret.
            vcx.simulate_keystrokes("end tab");
            vcx.run_until_parked();
            cl.read_with(vcx, |cl, cx| {
                assert_eq!(cl.answer_value(cx).as_deref(), Some("hunter2"), "not cut");
                assert!(cl.completion_candidates().is_empty(), "no completion");
                assert!(cl.is_running());
            });
        });
    }

    /// Security review: a command that ends while its answer is being
    /// typed (sudo or ssh timing out) keeps the masked answer as "not
    /// sent"; the rest of the keystrokes and Enter discard it, nothing
    /// runs and nothing is saved. Output printed meanwhile keeps the mask.
    #[gpui::test]
    fn command_line_keystrokes_after_a_timeout_exit_are_not_run(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let _ = vcx.update(|window, cx| window.draw(cx));
            // Each step waits for the test: on a busy machine the prompt used
            // to be over before the first look at it, which then waited for
            // it in vain.
            let line = "printf 'Password: '; until [ -e go1 ]; do sleep 0.02; done; \
                        echo noise; until [ -e go2 ]; do sleep 0.02; done";
            let step = |name| std::fs::write(dir.path().join(name), "").unwrap();
            let cl = start_prompting(&workspace, vcx, line, "Password: ", true);
            let history_before = cl.read_with(vcx, |cl, _| cl.history().len());
            vcx.simulate_input("hun");
            step("go1");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| cl.output_lines().any(|l| l.ends_with("noise")))
            });
            assert!(
                cl.read_with(vcx, |cl, _| cl.is_masked()),
                "a line keeps the mask"
            );
            step("go2");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.run_info().is_some_and(|r| r.status.is_some())
                })
            });
            cl.read_with(vcx, |cl, cx| {
                assert!(cl.answer_ended(), "kept as not sent");
                assert!(cl.is_masked(), "still masked");
                assert_eq!(cl.answer_value(cx).as_deref(), Some("hun"));
            });
            vcx.simulate_input("ter2");
            vcx.simulate_keystrokes("enter");
            cl.read_with(vcx, |cl, cx| {
                assert_eq!(cl.answer_value(cx), None, "Enter discarded it");
                assert_eq!(cl.value(cx), "", "nothing reached the command field");
                assert_eq!(cl.run_info().unwrap().line, line, "nothing else ran");
                assert_eq!(cl.history().len(), history_before);
                assert!(!cl.output_lines().any(|l| l.contains("hun")));
            });
            assert!(!history_file_text().contains("hunter2"));
            assert!(!history_file_text().contains("ter2"));
        });
    }

    /// G3 UAT regression: a running command never blocks the command
    /// line. With text selected Ctrl+C copies it, clears the selection
    /// and says the next press stops the command; without, Ctrl+C
    /// interrupts. A command killed by a signal, by Ctrl+C or on its own,
    /// ends the run (no terminal hint after a ^C), the next Enter runs a
    /// new command, Ctrl+D ends input, and Enter re-shows a pane Esc hid.
    #[gpui::test]
    fn command_line_ctrl_c_interrupts_and_a_signal_exit_clears_the_run(cx: &mut TestAppContext) {
        use crate::command_line::ExitStatus;
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let _ = vcx.update(|window, cx| window.draw(cx));
            let cl = type_into_command_line(&workspace, vcx, "echo started; sleep 30");
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| cl.output_lines().any(|l| l == "started"))
            });
            assert_eq!(
                cl.read_with(vcx, |cl, _| cl.footer_text().map(str::to_string)),
                Some("Enter: send input · Ctrl+D: end input · Ctrl+C: stop (twice: kill)".into())
            );

            // Selected text (unmasked answer): Ctrl+C copies, the command
            // keeps running, the footer says what the next press does.
            vcx.simulate_input("copy me");
            vcx.simulate_keystrokes("ctrl-a ctrl-c");
            assert_eq!(
                vcx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
                Some("copy me")
            );
            cl.read_with(vcx, |cl, _| {
                assert!(cl.is_running());
                assert_eq!(
                    cl.footer_text(),
                    Some("Copied. Ctrl+C again stops the command.")
                );
            });
            // The selection is gone: the same key now stops the command.
            vcx.simulate_keystrokes("ctrl-c");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.run_info().is_some_and(|r| r.status.is_some())
                })
            });
            cl.read_with(vcx, |cl, _| {
                let status = cl.run_info().unwrap().status.unwrap().0;
                assert!(
                    matches!(status, ExitStatus::Signal(2) | ExitStatus::Code(130)),
                    "{status:?}"
                );
                assert!(!cl.is_running());
                assert!(cl.output_lines().any(|l| l == "^C"));
            });
            // The answer held "copy me": kept as not sent; Esc discards it.
            if cl.read_with(vcx, |cl, _| cl.answer_ended()) {
                vcx.dispatch_action(duet_widgets::input::Escape);
            }
            assert_eq!(cl.read_with(vcx, |cl, cx| cl.answer_value(cx)), None);
            assert_eq!(
                cl.read_with(vcx, |cl, _| cl.footer_text().map(str::to_string)),
                None,
                "no terminal hint after ^C"
            );

            // Killed by a signal of its own: the run ends all the same.
            type_into_command_line(&workspace, vcx, "kill -TERM $$");
            vcx.simulate_keystrokes("enter");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.run_info()
                        .is_some_and(|r| r.line == "kill -TERM $$" && r.status.is_some())
                })
            });
            cl.read_with(vcx, |cl, _| {
                assert_eq!(
                    cl.run_info().unwrap().status.unwrap().0,
                    ExitStatus::Signal(15)
                );
                assert!(!cl.is_running());
            });

            // A plain failure: the softened terminal hint.
            type_into_command_line(&workspace, vcx, "exit 2");
            vcx.simulate_keystrokes("enter");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.run_info()
                        .is_some_and(|r| r.line == "exit 2" && r.status.is_some())
                })
            });
            assert_eq!(
                cl.read_with(vcx, |cl, _| cl.footer_text().map(str::to_string)),
                Some("Exit 2. Needs a terminal? Up, then Shift+Enter runs it in a window.".into())
            );

            // Ctrl+D ends the input of a command reading it; Esc hides
            // the pane, Enter (input to the command) shows it again.
            type_into_command_line(&workspace, vcx, "cat; echo eof");
            vcx.simulate_keystrokes("enter");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.run_info().is_some_and(|r| r.line == "cat; echo eof")
                })
            });
            vcx.dispatch_action(duet_widgets::input::Escape);
            assert!(!cl.read_with(vcx, |cl, _| cl.output_visible()));
            vcx.simulate_input("typed");
            vcx.simulate_keystrokes("enter");
            assert!(cl.read_with(vcx, |cl, _| cl.output_visible()), "re-shown");
            // `cat` echoes the line back before Ctrl+D ends its input.
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.output_lines().filter(|l| *l == "typed").count() == 2
                })
            });
            vcx.simulate_keystrokes("ctrl-d");
            wait_until_no_draw(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.run_info().is_some_and(|r| r.status.is_some())
                        && cl.output_lines().any(|l| l == "eof")
                })
            });
            cl.read_with(vcx, |cl, _| {
                assert_eq!(
                    cl.run_info().unwrap().status.unwrap().0,
                    ExitStatus::Code(0)
                );
                let lines: Vec<&str> = cl.output_lines().collect();
                assert_eq!(lines, ["typed", "typed", "^D", "eof"], "echo, cat, ^D, eof");
            });
        });
    }

    /// `cd <dir>` never reaches the shell: it navigates the active panel.
    #[gpui::test]
    fn command_line_cd_navigates_the_active_panel(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let sub = dir.path().join("sub dir");
            std::fs::create_dir(&sub).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let _ = vcx.update(|window, cx| window.draw(cx));
            let cl = type_into_command_line(&workspace, vcx, "cd 'sub dir'");
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            let left =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            wait_until(vcx, |vcx| {
                left.read_with(vcx, |t, _| t.current_dir() == sub)
            });
            assert!(
                cl.read_with(vcx, |cl, _| cl.run_info().is_none()),
                "no process was run"
            );
        });
    }

    /// Ctrl+Enter / Ctrl+Shift+Enter from the panel append the cursor
    /// entry, quoted when it needs it; Tab completes a path token.
    #[gpui::test]
    fn command_line_inserts_the_cursor_entry_and_completes_paths(cx: &mut TestAppContext) {
        use duet_widgets::input::IndentInline;
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a b.txt"), b"x").unwrap();
            std::fs::write(dir.path().join("main.rs"), b"x").unwrap();
            std::fs::create_dir(dir.path().join("my_dir")).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let left =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            wait_until(vcx, |vcx| {
                left.read_with(vcx, |t, cx| {
                    t.state().read(cx).delegate().model().order().len() == 3
                })
            });
            // Directories sort first: row 0 is `my_dir`, row 1 is `a b.txt`.
            vcx.dispatch_action(crate::file_table::CursorDown);
            wait_until(vcx, |vcx| {
                left.read_with(vcx, |t, cx| {
                    t.cursor_entry_name(cx).as_deref() == Some("a b.txt")
                })
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            let cl = workspace.read_with(vcx, |ws, _| ws.command_line.clone());

            vcx.dispatch_action(CmdlineInsertName);
            assert_eq!(cl.read_with(vcx, |cl, cx| cl.value(cx)), "'a b.txt' ");
            vcx.dispatch_action(CmdlineInsertPath);
            let expected_path =
                crate::command_line::shell_quote(&dir.path().join("a b.txt").to_string_lossy());
            assert_eq!(
                cl.read_with(vcx, |cl, cx| cl.value(cx)),
                format!("'a b.txt' {expected_path} ")
            );
            // Inserting never moves focus away from the panel (TC: you are
            // either picking files or typing; the keys work from both).
            let panel_handle = left.read_with(vcx, |t, cx| t.focus_handle(cx));
            assert!(vcx.update(|window, _| panel_handle.is_focused(window)));

            // Tab completion of a path token, typed in the command line.
            type_into_command_line(&workspace, vcx, "cat ma");
            vcx.dispatch_action(IndentInline);
            wait_until(vcx, |vcx| {
                cl.read_with(vcx, |cl, cx| cl.value(cx) == "cat main.rs ")
            });
            assert!(cl.read_with(vcx, |cl, _| cl.completion_candidates().is_empty()));

            // Ambiguous: no fill, both candidates listed; Tab cycles, Shift+Tab back.
            type_into_command_line(&workspace, vcx, "cat m");
            vcx.dispatch_action(IndentInline);
            wait_until(vcx, |vcx| {
                cl.read_with(vcx, |cl, _| {
                    cl.completion_candidates() == ["main.rs", "my_dir"]
                })
            });
            assert_eq!(cl.read_with(vcx, |cl, cx| cl.value(cx)), "cat m");
            vcx.dispatch_action(IndentInline);
            assert_eq!(cl.read_with(vcx, |cl, cx| cl.value(cx)), "cat main.rs ");
            vcx.dispatch_action(IndentInline);
            assert_eq!(cl.read_with(vcx, |cl, cx| cl.value(cx)), "cat my_dir/");
            vcx.dispatch_action(duet_widgets::input::OutdentInline);
            assert_eq!(cl.read_with(vcx, |cl, cx| cl.value(cx)), "cat main.rs ");
        });
    }

    fn session_tab(dir: PathBuf, locked: bool) -> SessionTab {
        SessionTab {
            dir,
            locked,
            lock_dir_change: false,
            cursor_name: None,
            cursor_moved_from: None,
            sort_column: duet_config::SessionSortColumn::Name,
            sort_ascending: true,
            unsorted: false,
            view: "full".to_string(),
        }
    }

    /// Startup reads every config document before the window opens:
    /// `Workspace::new`, run with both UI-thread guards armed (the
    /// harness arms them), still picks up an existing `settings.toml`,
    /// `session.json`, `hotlist.toml` and mask history.
    #[gpui::test]
    fn startup_config_reaches_the_workspace_with_the_ui_thread_guard_armed(
        cx: &mut TestAppContext,
    ) {
        let restored = tempfile::tempdir().unwrap();
        let restored_dir = restored.path().to_path_buf();
        let settings = "schema_version = 1\n\
                        [panels]\norientation = \"stacked\"\nsplitter_ratio = 0.3\n\
                        [operations]\nconfirm_delete = \"never\"\n\
                        default_conflict_policy = \"skip\"\n";
        with_configured_workspace_inner(
            cx,
            Some(settings),
            |state_dir| {
                let tab = session_tab(restored_dir.clone(), false);
                let session = duet_config::Session {
                    schema_version: duet_config::session::SESSION_SCHEMA_VERSION,
                    left: duet_config::SessionPanel {
                        tabs: vec![tab.clone()],
                        active_tab: 0,
                    },
                    right: duet_config::SessionPanel {
                        tabs: vec![tab],
                        active_tab: 0,
                    },
                };
                duet_config::session::save(&state_dir.join("session.json"), &session).unwrap();
                let hotlist = duet_config::paths::hotlist_path().unwrap();
                std::fs::write(
                    &hotlist,
                    "schema_version = 1\n[[entries]]\npath = \"/srv/bookmark\"\n",
                )
                .unwrap();
                let history = duet_config::MaskHistory::from_newest_first(["*.rs"]);
                duet_config::mask_history::save(&state_dir.join("mask_history.toml"), &history)
                    .unwrap();
            },
            |workspace, vcx, _| {
                workspace.read_with(vcx, |ws, cx| {
                    assert_eq!(ws.orientation, PanelOrientation::Stacked);
                    assert_eq!(ws.splitter_ratio, 0.3);
                    assert_eq!(ws.confirm_delete, "never");
                    assert_eq!(
                        ws.default_conflict_choice,
                        ConflictChoice::Policy(ConflictPolicy::Skip)
                    );
                    assert_eq!(ws.hotlist_entries.len(), 1);
                    assert_eq!(ws.hotlist_entries[0].path, "/srv/bookmark");
                    let left = ws.left_panel.read(cx).snapshot(cx);
                    assert_eq!(left.tabs[0].dir, restored_dir);
                });
                // The mask history still loads on the core runtime.
                wait_until(vcx, |vcx| {
                    workspace.read_with(vcx, |ws, _| !ws.mask_history.is_empty())
                });
            },
        );
    }

    /// The guard the harness arms does catch a config read: what
    /// `Workspace::new` used to do on the UI thread now panics there.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "config file I/O on the UI thread")]
    fn a_settings_read_with_the_guard_armed_panics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 1\n").unwrap();
        let _armed = UiThreadGuards::arm();
        let _ = read_settings(&path);
    }

    /// T-4.3.7: a missing `session.json` (first launch) is silent -- no
    /// notice, since there's nothing wrong to report.
    #[test]
    fn load_session_with_notice_is_silent_when_the_file_is_simply_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let (session, notice) = load_session_with_notice(&path);
        assert!(session.is_none());
        assert!(notice.is_none(), "a fresh install must not nag the user");
    }

    /// T-4.3.7's AC: "a corrupt session file degrades to defaults with a
    /// notice" -- unlike the missing-file case, a file that exists but
    /// fails to parse must produce a user-facing notice.
    #[test]
    fn load_session_with_notice_surfaces_a_notice_for_a_corrupt_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(&path, "not valid json { [ }").unwrap();
        let (session, notice) = load_session_with_notice(&path);
        assert!(session.is_none());
        assert!(
            notice.is_some(),
            "an existing-but-corrupt file must be reported, not silently swallowed"
        );
    }

    /// A well-formed `session.json` loads with no notice at all.
    #[test]
    fn load_session_with_notice_is_silent_on_a_valid_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let real = tempfile::tempdir().unwrap();
        let written = duet_config::Session {
            schema_version: duet_config::session::SESSION_SCHEMA_VERSION,
            left: duet_config::SessionPanel {
                tabs: vec![session_tab(real.path().to_path_buf(), false)],
                active_tab: 0,
            },
            right: duet_config::SessionPanel {
                tabs: vec![session_tab(real.path().to_path_buf(), false)],
                active_tab: 0,
            },
        };
        duet_config::session::save(&path, &written).unwrap();

        let (session, notice) = load_session_with_notice(&path);
        assert!(notice.is_none());
        assert_eq!(session, Some(written));
    }

    /// T-4.3.2: `resolve_panel_session` is the pure (GPUI-free) half of
    /// startup session-loading -- everything about it that doesn't need a
    /// real `Panel`/`FileTable`/window to exercise, unlike `Panel`'s own
    /// tab-command tests (`panel.rs`, which need `gpui::TestAppContext`).
    #[test]
    fn resolve_panel_session_falls_back_to_a_single_tab_at_fallback_dir_when_session_is_none() {
        let fallback = PathBuf::from("/tmp");
        let (tabs, active) = resolve_panel_session(None, &fallback);
        assert_eq!(tabs, vec![session_tab(fallback, false)]);
        assert_eq!(active, 0);
    }

    #[test]
    fn resolve_panel_session_filters_out_tabs_whose_directory_no_longer_exists() {
        let real = tempfile::tempdir().unwrap();
        let gone = real.path().join("this-directory-was-deleted");
        let session = duet_config::SessionPanel {
            tabs: vec![
                session_tab(gone, false),
                session_tab(real.path().to_path_buf(), true),
            ],
            active_tab: 1,
        };
        let (tabs, active) = resolve_panel_session(Some(&session), Path::new("/tmp"));
        assert_eq!(tabs.len(), 1, "the deleted-directory tab must be dropped");
        assert_eq!(tabs[0].dir, real.path());
        assert!(tabs[0].locked, "surviving tabs keep their lock flags");
        assert_eq!(active, 0, "re-clamped into the filtered list");
    }

    #[test]
    fn resolve_panel_session_falls_back_when_every_saved_tab_dir_is_gone() {
        let real = tempfile::tempdir().unwrap();
        let gone = real.path().join("nope");
        let session = duet_config::SessionPanel {
            tabs: vec![session_tab(gone, false)],
            active_tab: 0,
        };
        let fallback = PathBuf::from("/tmp");
        let (tabs, active) = resolve_panel_session(Some(&session), &fallback);
        assert_eq!(tabs, vec![session_tab(fallback, false)]);
        assert_eq!(active, 0);
    }

    #[test]
    fn resolve_panel_session_clamps_active_tab_into_range() {
        let real = tempfile::tempdir().unwrap();
        let session = duet_config::SessionPanel {
            tabs: vec![session_tab(real.path().to_path_buf(), false)],
            active_tab: 99,
        };
        let (tabs, active) = resolve_panel_session(Some(&session), Path::new("/tmp"));
        assert_eq!(tabs.len(), 1);
        assert_eq!(active, 0);
    }

    // -- T-5.2.1 copy/move dialog -----------------------------------------

    /// Waits for `condition` to become true, alternating `run_until_parked`
    /// with a short real sleep -- identical reasoning and shape to
    /// `panel.rs`'s own private `wait_until` (that module's copy isn't
    /// reachable from here): a single `run_until_parked()` isn't enough
    /// for anything that depends on real background Tokio work (directory
    /// listings, `plan_copy`/`QueueManager::enqueue`/`execute()`), all of
    /// which cross onto the real, if minimal, Tokio runtime `with_workspace`
    /// builds. Panics with a clear message, naming the caller's line,
    /// rather than hanging a test run indefinitely.
    ///
    /// The deadline is generous (60 s) on purpose: on a loaded machine a
    /// debug-build draw plus a real child process or Tokio job can take
    /// well over the 5 s this used to allow (the command-line test failed
    /// that way at a load average of 15, and passed 3 of 3 alone). A real
    /// hang is still caught, by this deadline or nextest's slow-timeout.
    #[track_caller]
    fn wait_until(
        vcx: &mut VisualTestContext,
        condition: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        wait_until_inner(vcx, true, std::panic::Location::caller(), condition);
    }

    /// [`wait_until`] without the draw pass between checks, for a
    /// condition that does not depend on `Render::render` having run (a
    /// file on disk, a child process's exit status delivered by a
    /// channel): it skips a debug-build window draw per check, which is
    /// most of the time each check takes.
    #[track_caller]
    fn wait_until_no_draw(
        vcx: &mut VisualTestContext,
        condition: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        wait_until_inner(vcx, false, std::panic::Location::caller(), condition);
    }

    const WAIT_UNTIL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

    fn wait_until_inner(
        vcx: &mut VisualTestContext,
        draw: bool,
        caller: &'static std::panic::Location<'static>,
        mut condition: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        let deadline = std::time::Instant::now() + WAIT_UNTIL_DEADLINE;
        loop {
            // A *bounded* drain of GPUI's test executor, deliberately not
            // `run_until_parked()`: that keeps ticking for as long as any
            // task is runnable, and while a job is running the queue's
            // event consumer (`Workspace::new`'s `queue_events_rx` loop)
            // is re-woken by a progress sample every 100ms, each of which
            // ends in a full window draw (gpui's test-mode
            // `flush_effects` draws every dirty window). On a machine
            // where a debug-build draw takes longer than that -- a 4-core
            // CI runner, or this workstation pinned to 2 cores -- the
            // executor never parks, `condition` is never re-checked, the
            // conflict dialog is never answered, and the jobs keep
            // sampling forever: `two_concurrent_conflicts_are_both_
            // served_not_dropped` hung this way for the full nextest
            // timeout on 2026-09-04 (thread dump: the test thread mid-
            // draw under `run_until_parked`, both Tokio workers parked
            // in `ConflictResolver::resolve`). The bound is a *time*
            // budget, not a tick count: on a slow machine every tick can
            // be a full draw, and a fixed count of those blew straight
            // through the 5s deadline before `condition` was checked
            // even once (6/6 failures pinned to 4 cores). This way the
            // condition is re-checked at least every ~50ms of executor
            // work regardless of how fast the machine draws.
            let budget = std::time::Instant::now() + std::time::Duration::from_millis(50);
            while std::time::Instant::now() < budget && vcx.background_executor.tick() {}
            // T-5.2.1 (post-UAT): `Workspace::render`-only state (e.g.
            // `pending_panel_refresh`) only actually gets drained by a
            // real draw pass, not merely by `run_until_parked` letting
            // background tasks progress -- without this, a condition
            // that depends on `Render::render` having run at least once
            // since the state it's waiting on was set would hang until
            // the deadline below, not because the app is broken but
            // because nothing here ever asked it to draw.
            if draw {
                let _ = vcx.update(|window, cx| window.draw(cx));
            }
            if condition(vcx) {
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!(
                    "wait_until (called at {caller}): condition did not become true within \
                     {WAIT_UNTIL_DEADLINE:?}"
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Navigates `table` to `dir` and waits for the resulting background
    /// directory listing (`spawn_directory_load`) to finish -- `loading()`
    /// flips back to `false` once it has, real content or not (an empty
    /// destination directory is a real, expected case for the E2E test
    /// below, so this can't just wait for a non-empty `order()`).
    fn navigate_panel_to(vcx: &mut VisualTestContext, table: &Entity<FileTable>, dir: PathBuf) {
        table.update_in(vcx, |table, window, cx| {
            table.navigate_to_path(dir, window, cx);
        });
        wait_until(vcx, |vcx| {
            table.read_with(vcx, |table, cx| {
                !table.state().read(cx).delegate().loading(cx)
            })
        });
    }

    #[gpui::test]
    fn f5_opens_the_copy_dialog_defaulting_destination_to_the_other_panels_directory(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            std::fs::write(source_dir.path().join("hello.txt"), b"hi").unwrap();

            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &left_table, source_dir.path().to_path_buf());
            navigate_panel_to(vcx, &right_table, dest_dir.path().to_path_buf());

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.dispatch_action(CopyDialog);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, cx| {
                let state = ws
                    .copy_move_dialog
                    .clone()
                    .expect("F5 must open the copy/move dialog");
                state.read_with(cx, |state, cx| {
                    assert_eq!(state.kind(), JobKind::Copy);
                    assert_eq!(
                        state.destination_value(cx),
                        dest_dir.path().to_string_lossy(),
                        "destination must default to the *other* (right) panel's directory"
                    );
                    assert_eq!(
                        state.sources(),
                        &[
                            crate::file_table::local_vpath(&source_dir.path().join("hello.txt"))
                                .unwrap()
                        ],
                        "with nothing explicitly selected, the sole cursor-row entry is used"
                    );
                });
            });
        });
    }

    #[gpui::test]
    fn f6_opens_the_move_dialog(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            std::fs::write(source_dir.path().join("a.txt"), b"a").unwrap();
            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &left_table, source_dir.path().to_path_buf());

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.dispatch_action(MoveDialog);

            workspace.read_with(vcx, |ws, cx| {
                let state = ws
                    .copy_move_dialog
                    .clone()
                    .expect("F6 must open the copy/move dialog");
                state.read_with(cx, |state, _cx| assert_eq!(state.kind(), JobKind::Move));
            });
        });
    }

    #[gpui::test]
    fn f5_opens_the_dialog_with_nothing_to_operate_on_shows_a_notice_instead(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            // An empty source directory: nothing selected, no cursor row
            // to fall back to either.
            let empty_dir = tempfile::tempdir().unwrap();
            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &left_table, empty_dir.path().to_path_buf());

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.dispatch_action(CopyDialog);

            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.copy_move_dialog.is_none(),
                    "an empty directory with nothing selected must not open the dialog"
                );
            });
        });
    }

    /// The most valuable test in this module: real tempdirs, the real
    /// `LocalFs`, F5 to open the dialog, a real Enter keystroke inside the
    /// destination field to confirm, and -- via the real off-thread
    /// `plan_copy` -> `QueueManager::enqueue` -> `execute()` path, no
    /// shortcuts -- the file actually landing on real disk at the
    /// destination. This is the first proof the T-5.2.1 wiring works
    /// end to end, not just that individual pieces return plausible
    /// values in isolation.
    #[gpui::test]
    fn f5_copy_end_to_end_copies_a_real_file_to_the_other_panels_directory(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            std::fs::write(source_dir.path().join("hello.txt"), b"hello world").unwrap();

            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &left_table, source_dir.path().to_path_buf());
            navigate_panel_to(vcx, &right_table, dest_dir.path().to_path_buf());

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.dispatch_action(CopyDialog);
            workspace.read_with(vcx, |ws, _| assert!(ws.copy_move_dialog.is_some()));

            // The destination field already has real keyboard focus (see
            // `CopyMoveDialogState::new`). Dispatches the resolved
            // `duet_widgets::input::Enter` action directly rather than
            // `vcx.simulate_keystrokes("enter")` -- the latter drives
            // GPUI's synthetic IME/text-input pipeline, which hits an
            // unrelated upstream panic (`gpui`'s own `shape_line`
            // debug_assert) the moment a real, focused, non-empty
            // `InputState` receives a simulated keystroke; confirmed by
            // isolating it against `dispatch_action(CopyDialog)` (fine)
            // and `dispatch_action(Enter{..})` (also fine) -- only
            // `simulate_keystrokes` trips it. Dispatching the action
            // directly still exercises the real thing this test cares
            // about: `InputState::enter`'s own `cx.emit(PressEnter)` ->
            // this dialog's `cx.subscribe_in` -> `confirm`, with no
            // shortcut through any of this module's own private methods.
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });

            let dest_file = dest_dir.path().join("hello.txt");
            // Waits for both the file landing on disk *and* the dialog
            // closing in the same poll -- these are two independently
            // eventually-consistent outcomes of the same background job
            // (the file can land before the dialog's own close callback
            // gets scheduled, or vice versa), so asserting the dialog is
            // closed as a separate, immediate check right after only the
            // first one is racy.
            wait_until(vcx, |vcx| {
                dest_file.is_file()
                    && workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
            });

            assert_eq!(std::fs::read(&dest_file).unwrap(), b"hello world");
        });
    }

    /// The `/` at the end of the field decides, and only the dialog sees it.
    #[gpui::test]
    fn f5_with_one_file_takes_a_new_name_or_makes_a_folder(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            std::fs::write(from.path().join("hello.txt"), b"hello world").unwrap();
            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &table, from.path().to_path_buf());
            for (typed, at) in [("new.txt", "new.txt"), ("folder/", "folder/hello.txt")] {
                let left = workspace
                    .read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
                vcx.update(|window, _cx| window.focus(&left));
                let _ = vcx.update(|window, cx| window.draw(cx));
                vcx.dispatch_action(CopyDialog);
                let dialog = workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.clone().unwrap());
                let text = format!("{}/{typed}", to.path().display());
                vcx.update(|window, cx| {
                    dialog.update(cx, |dialog, cx| dialog.set_destination(&text, window, cx));
                });
                vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
                wait_until(vcx, |vcx| {
                    to.path().join(at).is_file()
                        && workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
                });
                assert_eq!(std::fs::read(to.path().join(at)).unwrap(), b"hello world");
            }
        });
    }

    fn model_has_name(vcx: &mut VisualTestContext, table: &Entity<FileTable>, name: &str) -> bool {
        table.read_with(vcx, |table, cx| {
            table
                .state()
                .read(cx)
                .delegate()
                .model()
                .ordered_names()
                .any(|(_, n)| n == name)
        })
    }

    /// Post-UAT (T-5.2.1): a real F6 move must leave *both* panels
    /// showing the true, current state of disk without the user manually
    /// re-navigating -- the source no longer listing the moved file, the
    /// destination now listing it. Deliberately never calls
    /// `navigate_panel_to` a second time after the move; the whole point
    /// is that `Workspace`'s own `pending_panel_refresh` drain
    /// (`Render::render`) does this automatically once the job's
    /// `Finished` event lands, not that a manual re-navigation would
    /// paper over a real gap.
    #[gpui::test]
    fn f6_move_end_to_end_refreshes_both_panels_without_manual_renavigation(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            std::fs::write(source_dir.path().join("move_me.txt"), b"move me").unwrap();

            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &left_table, source_dir.path().to_path_buf());
            navigate_panel_to(vcx, &right_table, dest_dir.path().to_path_buf());
            assert!(model_has_name(vcx, &left_table, "move_me.txt"));
            assert!(!model_has_name(vcx, &right_table, "move_me.txt"));

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.dispatch_action(MoveDialog);
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });

            let dest_file = dest_dir.path().join("move_me.txt");
            wait_until(vcx, |_vcx| dest_file.is_file());

            wait_until(vcx, |vcx| {
                !model_has_name(vcx, &left_table, "move_me.txt")
                    && model_has_name(vcx, &right_table, "move_me.txt")
            });
        });
    }

    /// FR-OPS-01, end to end (the Gate G3 finding): F5 on a directory that
    /// holds symlinks and a fifo. Through the real dialog, the real
    /// off-thread `plan_copy` and the real executor, every link arrives as
    /// a link with the text it had -- relative, dangling, or naming a
    /// directory -- and the one entry that cannot be copied is not passed
    /// over in silence: the job ends "completed with skips" and its report
    /// names the fifo and says why.
    #[gpui::test]
    fn f5_copy_end_to_end_recreates_symlinks_and_reports_the_special_file_it_leaves_out(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            let tree = source_dir.path().join("tree");
            std::fs::create_dir(&tree).unwrap();
            std::fs::write(tree.join("real.txt"), b"hello world").unwrap();
            let links = [
                ("link", "real.txt"),
                ("dangling", "no/such/file"),
                ("up", ".."),
            ];
            for (name, target) in links {
                std::os::unix::fs::symlink(target, tree.join(name)).unwrap();
            }
            let made = std::process::Command::new("mkfifo")
                .arg(tree.join("pipe"))
                .status()
                .expect("mkfifo must be runnable");
            assert!(made.success());

            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &left_table, source_dir.path().to_path_buf());
            navigate_panel_to(vcx, &right_table, dest_dir.path().to_path_buf());

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.dispatch_action(CopyDialog);
            workspace.read_with(vcx, |ws, _| assert!(ws.copy_move_dialog.is_some()));
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });

            let (queue, _state_dir, _tokio_handle) = queue_state_dir_and_handle(&workspace, vcx);
            wait_until(vcx, |vcx| {
                !queue.snapshot().is_empty()
                    && workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
            });
            let jobs = queue.snapshot();
            assert_eq!(jobs.len(), 1, "one F5, one job");
            let job_id = jobs[0].id;
            assert_eq!(
                wait_for_terminal(vcx, &queue, job_id),
                JobOutcome::CompletedWithSkips,
                "a copy that left something out must not end plain `Completed`"
            );

            let copied = dest_dir.path().join("tree");
            assert_eq!(
                std::fs::read(copied.join("real.txt")).unwrap(),
                b"hello world"
            );
            for (name, target) in links {
                let link = copied.join(name);
                assert!(
                    std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()),
                    "{name} must be a symlink at the destination"
                );
                assert_eq!(std::fs::read_link(&link).unwrap(), Path::new(target));
            }
            assert!(
                std::fs::symlink_metadata(copied.join("pipe")).is_err(),
                "the fifo is reported, not approximated"
            );

            open_report_via_the_manager(&workspace, vcx, job_id);
            let state = job_report_state(&workspace, vcx);
            state.read_with(vcx, |state, _| {
                assert_eq!(state.title_text(), "Copy \u{2014} 1 skipped");
                assert!(state.error_lines().is_empty());
                let skips = state.skip_lines();
                assert_eq!(skips.len(), 1, "{skips:?}");
                assert!(
                    skips[0].contains("tree/pipe") && skips[0].contains("named pipe (fifo)"),
                    "the report must name the entry left out and what it is: {}",
                    skips[0]
                );
            });
        });
    }

    /// FR-OPS-01: F6 with the cursor on a symlink moves the link -- it used
    /// to do nothing at all and say so to nobody. What the link points at
    /// stays where it is, and both panels show the result.
    #[gpui::test]
    fn f6_move_end_to_end_moves_a_symlink_under_the_cursor_as_the_link_itself(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let pointed_at = elsewhere.path().join("precious.txt");
            std::fs::write(&pointed_at, b"precious").unwrap();
            std::os::unix::fs::symlink(&pointed_at, source_dir.path().join("shortcut")).unwrap();

            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &left_table, source_dir.path().to_path_buf());
            navigate_panel_to(vcx, &right_table, dest_dir.path().to_path_buf());
            assert!(model_has_name(vcx, &left_table, "shortcut"));

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| window.focus(&left_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.dispatch_action(MoveDialog);
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });

            let moved = dest_dir.path().join("shortcut");
            wait_until(vcx, |_vcx| std::fs::symlink_metadata(&moved).is_ok());
            assert!(
                std::fs::symlink_metadata(&moved)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the link itself moved, not a copy of what it points at"
            );
            assert_eq!(std::fs::read_link(&moved).unwrap(), pointed_at);
            assert!(std::fs::symlink_metadata(source_dir.path().join("shortcut")).is_err());
            assert_eq!(std::fs::read(&pointed_at).unwrap(), b"precious");

            wait_until(vcx, |vcx| {
                !model_has_name(vcx, &left_table, "shortcut")
                    && model_has_name(vcx, &right_table, "shortcut")
            });
        });
    }

    // -- T-5.2.2 operation manager -------------------------------------------

    /// A `FileSystem` test double wrapping a real `LocalFs`, delaying
    /// every `open_read` by a fixed duration -- mirrors `duet-ops`'s own
    /// `SlowFs` (`crates/duet-ops/src/queue.rs`'s test module), private to
    /// that crate and so not reachable from here. This module's own E2E
    /// test below needs a job that is still genuinely `Running` by the
    /// time it opens the manager and drives Pause/Resume through it -- a
    /// real (fast, tmpfs-backed) copy of a couple of small files finishes
    /// too quickly for that window to be reliably observable otherwise.
    struct SlowLocalFs {
        inner: LocalFs,
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl FileSystem for SlowLocalFs {
        fn scheme(&self) -> &'static str {
            self.inner.scheme()
        }
        fn caps(&self) -> duet_types::Caps {
            self.inner.caps()
        }
        fn read_dir(
            &self,
            p: &VPath,
            opts: ListOpts,
        ) -> futures_util::stream::BoxStream<'_, duet_types::Result<Vec<duet_vfs::DirEntry>>>
        {
            self.inner.read_dir(p, opts)
        }
        async fn stat(&self, p: &VPath, follow: bool) -> duet_types::Result<duet_types::Metadata> {
            self.inner.stat(p, follow).await
        }
        async fn volume_stats(&self, p: &VPath) -> duet_types::Result<duet_vfs::VolumeStats> {
            self.inner.volume_stats(p).await
        }
        async fn open_read(
            &self,
            p: &VPath,
        ) -> duet_types::Result<Box<dyn duet_vfs::AsyncReadSeek>> {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.inner.open_read(p).await
        }
        async fn open_write(
            &self,
            p: &VPath,
            o: duet_vfs::WriteOpts,
        ) -> duet_types::Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
            self.inner.open_write(p, o).await
        }
        async fn create_dir(
            &self,
            p: &VPath,
            mode: Option<duet_vfs::Mode>,
        ) -> duet_types::Result<()> {
            self.inner.create_dir(p, mode).await
        }
        async fn remove(&self, p: &VPath, kind: duet_vfs::RemoveKind) -> duet_types::Result<()> {
            self.inner.remove(p, kind).await
        }
        async fn rename(
            &self,
            from: &VPath,
            to: &VPath,
            flags: duet_vfs::RenameFlags,
        ) -> duet_types::Result<()> {
            self.inner.rename(from, to, flags).await
        }
        async fn link(&self, source: &VPath, dest: &VPath) -> duet_types::Result<()> {
            self.inner.link(source, dest).await
        }
        async fn symlink(&self, target: &str, link_path: &VPath) -> duet_types::Result<()> {
            self.inner.symlink(target, link_path).await
        }
        async fn set_meta(&self, p: &VPath, m: &duet_types::MetaPatch) -> duet_types::Result<()> {
            self.inner.set_meta(p, m).await
        }
        fn watch(
            &self,
            p: &VPath,
        ) -> duet_types::Result<futures_util::stream::BoxStream<'_, duet_vfs::ChangeEvent>>
        {
            self.inner.watch(p)
        }
        async fn server_side_copy(
            &self,
            _from: &VPath,
            _to: &VPath,
            _on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> duet_types::Result<duet_vfs::CopyOutcome> {
            // Always `Unsupported` -- forces every copy through the
            // naive path, whose first call is `open_read`, so `delay`
            // above is actually reached, same reasoning as `duet-ops`'s
            // own `SlowFs`.
            Ok(duet_vfs::CopyOutcome::Unsupported)
        }
    }

    /// Plans and enqueues a real `JobKind::Copy` job (`src` -> `dst_dir`)
    /// against `fs` directly through `duet_ops::plan_copy`/
    /// `QueueManager::enqueue` -- the same off-UI-thread path
    /// `CopyMoveDialogState::confirm` uses, but driven here without a live
    /// dialog so the test can inject `SlowLocalFs` (`confirm` hardcodes a
    /// plain `LocalFs`, see its own doc comment). Blocks on a
    /// `std::sync::mpsc` channel, not GPUI polling -- `tokio_handle` is a
    /// real multi-threaded runtime already running on its own OS thread
    /// (`with_workspace`'s own setup), so the spawned task makes real
    /// progress independent of anything GPUI does.
    fn enqueue_slow_copy(
        tokio_handle: &tokio::runtime::Handle,
        queue: Arc<QueueManager>,
        fs: Arc<dyn FileSystem>,
        src: VPath,
        dst: VPath,
        state_dir: PathBuf,
    ) -> duet_ops::JobId {
        let (tx, rx) = std::sync::mpsc::channel();
        let fs_for_plan = fs.clone();
        tokio_handle.spawn(async move {
            let cancel = duet_ops::CancelToken::new();
            let plan = duet_ops::plan_copy(
                fs_for_plan.as_ref(),
                &[src],
                &dst,
                duet_ops::PlanOptions::default(),
                &cancel,
            )
            .await
            .expect("plan_copy over a real tempdir must succeed");
            let id = queue.enqueue(JobKind::Copy, plan, 0, fs_for_plan, state_dir, 1, None);
            let _ = tx.send(id);
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("plan_copy + enqueue must complete quickly even with a slowed FileSystem")
    }

    /// A `FileSystem` test double whose `open_read` fails with
    /// `ErrorKind::Space` while `full` is set -- the injected ENOSPC
    /// `duet-ops`'s own queue tests use (`SlowFs::space_failing`), for the
    /// FR-OPS-02 out-of-space tests below. Everything else is `LocalFs`.
    struct SpaceFullFs {
        inner: LocalFs,
        full: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl FileSystem for SpaceFullFs {
        fn scheme(&self) -> &'static str {
            self.inner.scheme()
        }
        fn caps(&self) -> duet_types::Caps {
            self.inner.caps()
        }
        fn read_dir(
            &self,
            p: &VPath,
            opts: ListOpts,
        ) -> futures_util::stream::BoxStream<'_, duet_types::Result<Vec<duet_vfs::DirEntry>>>
        {
            self.inner.read_dir(p, opts)
        }
        async fn stat(&self, p: &VPath, follow: bool) -> duet_types::Result<duet_types::Metadata> {
            self.inner.stat(p, follow).await
        }
        async fn volume_stats(&self, p: &VPath) -> duet_types::Result<duet_vfs::VolumeStats> {
            self.inner.volume_stats(p).await
        }
        async fn open_read(
            &self,
            p: &VPath,
        ) -> duet_types::Result<Box<dyn duet_vfs::AsyncReadSeek>> {
            if self.full.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Box::new(
                    duet_types::VfsError::new(duet_types::ErrorKind::Space, "injected ENOSPC")
                        .with_path(p.clone()),
                ));
            }
            self.inner.open_read(p).await
        }
        async fn open_write(
            &self,
            p: &VPath,
            o: duet_vfs::WriteOpts,
        ) -> duet_types::Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
            self.inner.open_write(p, o).await
        }
        async fn create_dir(
            &self,
            p: &VPath,
            mode: Option<duet_vfs::Mode>,
        ) -> duet_types::Result<()> {
            self.inner.create_dir(p, mode).await
        }
        async fn remove(&self, p: &VPath, kind: duet_vfs::RemoveKind) -> duet_types::Result<()> {
            self.inner.remove(p, kind).await
        }
        async fn rename(
            &self,
            from: &VPath,
            to: &VPath,
            flags: duet_vfs::RenameFlags,
        ) -> duet_types::Result<()> {
            self.inner.rename(from, to, flags).await
        }
        async fn link(&self, source: &VPath, dest: &VPath) -> duet_types::Result<()> {
            self.inner.link(source, dest).await
        }
        async fn symlink(&self, target: &str, link_path: &VPath) -> duet_types::Result<()> {
            self.inner.symlink(target, link_path).await
        }
        async fn set_meta(&self, p: &VPath, m: &duet_types::MetaPatch) -> duet_types::Result<()> {
            self.inner.set_meta(p, m).await
        }
        fn watch(
            &self,
            p: &VPath,
        ) -> duet_types::Result<futures_util::stream::BoxStream<'_, duet_vfs::ChangeEvent>>
        {
            self.inner.watch(p)
        }
        async fn server_side_copy(
            &self,
            _from: &VPath,
            _to: &VPath,
            _on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> duet_types::Result<duet_vfs::CopyOutcome> {
            // Forces the naive copy, whose first call is `open_read`.
            Ok(duet_vfs::CopyOutcome::Unsupported)
        }
    }

    /// FR-OPS-02 / T-5.1.10: a job that runs out of space pauses the
    /// whole queue; the workspace names the full filesystem in its notice
    /// and the manager's banner; a job enqueued meanwhile waits; `Shift+R`
    /// in the manager resumes the queue, and both jobs then complete.
    #[gpui::test]
    fn space_pause_shows_notice_and_resume_queue_restarts_queued_jobs(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let source_a = tempfile::tempdir().unwrap();
            let dest_a = tempfile::tempdir().unwrap();
            let source_b = tempfile::tempdir().unwrap();
            let dest_b = tempfile::tempdir().unwrap();
            std::fs::write(source_a.path().join("a.bin"), vec![1u8; 4096]).unwrap();
            std::fs::write(source_b.path().join("b.bin"), vec![2u8; 4096]).unwrap();

            let (queue, state_dir, tokio_handle) = workspace.read_with(vcx, |ws, _| {
                (
                    ws.queue.clone(),
                    ws.state_dir
                        .clone()
                        .expect("test env always resolves a state dir"),
                    ws.tokio_handle.clone(),
                )
            });
            let full = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let fs_a: Arc<dyn FileSystem> = Arc::new(SpaceFullFs {
                inner: LocalFs,
                full: full.clone(),
            });
            let src_a = crate::file_table::local_vpath(source_a.path()).unwrap();
            let dst_a = crate::file_table::local_vpath(dest_a.path()).unwrap();
            let id_a = enqueue_slow_copy(
                &tokio_handle,
                queue.clone(),
                fs_a,
                src_a,
                dst_a.clone(),
                state_dir.clone(),
            );

            // The notice names the filesystem holding the destination.
            let expected = crate::space_pause::full_drive(&dst_a).name;
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| {
                    ws.space_pause.is_paused() && ws.space_pause.notice_text().contains(&expected)
                })
            });
            // One toast, and it stays: nothing else has finished yet.
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert_eq!(vcx.update(|window, cx| window.notifications(cx).len()), 1);

            // A job enqueued while the queue is paused does not start.
            let src_b = crate::file_table::local_vpath(source_b.path()).unwrap();
            let dst_b = crate::file_table::local_vpath(dest_b.path()).unwrap();
            let id_b = enqueue_slow_copy(
                &tokio_handle,
                queue.clone(),
                Arc::new(LocalFs),
                src_b,
                dst_b,
                state_dir,
            );
            assert_eq!(queue.job(id_b).unwrap().state, JobState::Queued);

            focus_left_panel(&workspace, vcx);
            vcx.dispatch_action(OpenOperationManager);
            let _ = vcx.update(|window, cx| window.draw(cx));
            let state = workspace
                .read_with(vcx, |ws, _| ws.operation_manager.clone())
                .expect("Ctrl+O must open the manager");
            let banner = state.read_with(vcx, |s, cx| s.banner_for_test(cx));
            assert!(
                banner.as_deref().is_some_and(|b| b.contains(&expected)),
                "the manager must say which disk is full, got {banner:?}"
            );
            // The banner says it now: not the toast too.
            vcx.executor().advance_clock(Duration::from_millis(200));
            wait_until(vcx, |vcx| {
                vcx.update(|window, cx| window.notifications(cx).is_empty())
            });

            // "The user freed some space."
            full.store(false, std::sync::atomic::Ordering::SeqCst);
            vcx.dispatch_action(OperationManagerResumeQueue);

            for id in [id_a, id_b] {
                wait_until(vcx, |_vcx| {
                    matches!(
                        queue.job(id).map(|j| j.state),
                        Some(JobState::Terminal {
                            outcome: JobOutcome::Completed,
                            ..
                        })
                    )
                });
            }
            assert_eq!(
                std::fs::read(
                    dest_a
                        .path()
                        .join(source_a.path().file_name().unwrap())
                        .join("a.bin")
                )
                .unwrap()
                .len(),
                4096
            );
            workspace.read_with(vcx, |ws, _| assert!(!ws.space_pause.is_paused()));
            assert_eq!(state.read_with(vcx, |s, cx| s.banner_for_test(cx)), None);

            // Nothing is left to say: both jobs did what was asked.
            vcx.run_until_parked();
            vcx.executor().advance_clock(Duration::from_millis(200));
            vcx.run_until_parked();
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert_eq!(
                vcx.update(|window, cx| window.notifications(cx).len()),
                0,
                "no toast may remain"
            );
        });
    }

    /// FR-OPS-02 / T-5.2.2: `Ctrl+Up` moves a waiting job one place
    /// earlier in the real queue, the manager lists waiting jobs in the
    /// order they will start, and a move on a job that has started is
    /// refused with a hint. The queue is held by an out-of-space pause so
    /// the waiting jobs stay waiting for as long as the test needs.
    #[gpui::test]
    fn operation_manager_reorders_waiting_jobs_and_refuses_a_started_one(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dirs: Vec<_> = (0..4)
                .map(|i| {
                    let source = tempfile::tempdir().unwrap();
                    std::fs::write(source.path().join(format!("f{i}.bin")), vec![0u8; 64]).unwrap();
                    (source, tempfile::tempdir().unwrap())
                })
                .collect();
            let (queue, state_dir, tokio_handle) = workspace.read_with(vcx, |ws, _| {
                (
                    ws.queue.clone(),
                    ws.state_dir
                        .clone()
                        .expect("test env always resolves a state dir"),
                    ws.tokio_handle.clone(),
                )
            });
            let full = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let fs: Arc<dyn FileSystem> = Arc::new(SpaceFullFs {
                inner: LocalFs,
                full: full.clone(),
            });
            let enqueue = |ix: usize| {
                let (source, dest) = &dirs[ix];
                enqueue_slow_copy(
                    &tokio_handle,
                    queue.clone(),
                    fs.clone(),
                    crate::file_table::local_vpath(source.path()).unwrap(),
                    crate::file_table::local_vpath(dest.path()).unwrap(),
                    state_dir.clone(),
                )
            };
            let started = enqueue(0);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.space_pause.is_paused())
            });
            let first = enqueue(1);
            let second = enqueue(2);
            let extra = enqueue(3);

            focus_left_panel(&workspace, vcx);
            vcx.dispatch_action(OpenOperationManager);
            let _ = vcx.update(|window, cx| window.draw(cx));
            let state = workspace
                .read_with(vcx, |ws, _| ws.operation_manager.clone())
                .expect("Ctrl+O must open the manager");
            let order = |vcx: &mut VisualTestContext| {
                state.read_with(vcx, |s, _| {
                    s.jobs_for_test().iter().map(|j| j.id).collect::<Vec<_>>()
                })
            };
            assert_eq!(order(vcx), vec![started, first, second, extra]);

            // `C` on a waiting job cancels it without it ever starting
            // (and, with the scheduler on its own runtime, without the UI
            // thread needing one).
            for _ in 0..3 {
                vcx.dispatch_action(OperationManagerCursorDown);
            }
            vcx.dispatch_action(OperationManagerCancelSelected);
            assert!(matches!(
                queue.job(extra).unwrap().state,
                JobState::Terminal {
                    outcome: JobOutcome::Cancelled,
                    ..
                }
            ));
            assert_eq!(order(vcx), vec![started, first, second, extra]);

            // Cursor to the last waiting job, then move it earlier.
            vcx.dispatch_action(OperationManagerCursorUp);
            vcx.dispatch_action(OperationManagerMoveEarlier);
            assert_eq!(order(vcx), vec![started, second, first, extra]);
            assert_eq!(state.read_with(vcx, |s, _| s.cursor_for_test()), 1);
            assert_eq!(state.read_with(vcx, |s, _| s.hint_for_test()), None);

            // The started job is refused, with a hint, and nothing moves.
            vcx.dispatch_action(OperationManagerCursorUp);
            vcx.dispatch_action(OperationManagerMoveLater);
            assert_eq!(order(vcx), vec![started, second, first, extra]);
            assert!(state.read_with(vcx, |s, _| s.hint_for_test()).is_some());

            // Release the queue. Two slots: the resumed job holds one, so
            // the job moved to the front takes the other and the one moved
            // back starts only after a slot frees -- the order shown is
            // the order they start.
            full.store(false, std::sync::atomic::Ordering::SeqCst);
            vcx.dispatch_action(OperationManagerResumeQueue);
            for id in [started, first, second] {
                wait_until(vcx, |_vcx| {
                    matches!(
                        queue.job(id).map(|j| j.state),
                        Some(JobState::Terminal { .. })
                    )
                });
            }
            let started_at = |id| match queue.job(id).unwrap().state {
                JobState::Terminal { report, .. } => report.started_at.unwrap(),
                other => panic!("job {id:?} not finished: {other:?}"),
            };
            assert!(
                started_at(second) < started_at(first),
                "the job moved earlier must start first"
            );
        });
    }

    /// (a) The tray's own "hidden when idle, shown when active" logic,
    /// exercised against a real `Workspace`/`QueueManager`, not just
    /// `operation_manager::tray_summary`'s own pure-logic unit tests: idle
    /// at start, `Some` while a real slowed job is genuinely `Running`,
    /// back to `None` once it finishes.
    #[gpui::test]
    fn operations_tray_text_is_hidden_when_idle_and_shown_while_a_job_is_active(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            workspace.read_with(vcx, |ws, _| {
                assert_eq!(
                    ws.operations_tray_text(true),
                    None,
                    "an idle queue must render nothing in the tray"
                );
            });

            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            std::fs::write(source_dir.path().join("a.bin"), vec![0u8; 256]).unwrap();

            let (queue, state_dir, tokio_handle) = workspace.read_with(vcx, |ws, _| {
                (
                    ws.queue.clone(),
                    ws.state_dir
                        .clone()
                        .expect("test env always resolves a state dir"),
                    ws.tokio_handle.clone(),
                )
            });
            let fs: Arc<dyn FileSystem> = Arc::new(SlowLocalFs {
                inner: LocalFs,
                delay: Duration::from_millis(200),
            });
            let src = crate::file_table::local_vpath(source_dir.path()).unwrap();
            let dst = crate::file_table::local_vpath(dest_dir.path()).unwrap();
            let job_id = enqueue_slow_copy(&tokio_handle, queue.clone(), fs, src, dst, state_dir);

            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.operations_tray_text(true).is_some())
            });

            wait_until(vcx, |_vcx| {
                matches!(
                    queue.job(job_id).map(|j| j.state),
                    Some(JobState::Terminal { .. })
                )
            });
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.operations_tray_text(true).is_none())
            });
        });
    }

    /// A theme file that can't be used is told at the start, and once: the
    /// desktop says which mode it is in then, too.
    #[gpui::test]
    fn a_theme_file_that_cannot_be_used_is_told_once(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let mode = vcx.update(|_, cx| duet_widgets::theme::Theme::global(cx).mode);
            for name in ["duet-dark", "duet-light"] {
                let path = duet_config::paths::theme_path(name).unwrap();
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "schema_version = 1\n[color\n").unwrap();
            }
            let files = ThemeFiles::load();
            assert!(files.get(mode).is_none());
            let first_why = files.unusable(mode).unwrap().to_string();
            let tokio_handle = workspace.read_with(vcx, |ws, _| ws.tokio_handle.clone());
            vcx.update(|window, cx| {
                let (ws, handle) = (workspace.clone(), tokio_handle.clone());
                let theme = ThemeController::install(window, cx, ws, files, handle);
                workspace.update(cx, |ws, _| ws.theme = Some(theme));
                crate::theme_controller::spawn_reread(
                    mode,
                    None,
                    workspace.clone(),
                    &tokio_handle,
                    cx,
                );
            });
            let told = |vcx: &mut VisualTestContext| {
                vcx.run_until_parked();
                vcx.update(|window, cx| window.notifications(cx).len())
            };
            let since = Instant::now();
            while since.elapsed() < Duration::from_millis(300) {
                assert!(told(vcx) <= 1);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(told(vcx), 1);
            // It stays: line and column are to be used.
            vcx.executor().advance_clock(Duration::from_secs(60));
            assert_eq!(told(vcx), 1);
            // Dismissed, it is told again when a save leaves the mistake in,
            // but not because the desktop says its mode again.
            let why = first_why.clone();
            vcx.update(|window, cx| {
                window.remove_notification::<ThemeFileNotice>(cx);
                let ws = workspace.clone();
                crate::theme_controller::spawn_reread(mode, None, ws, &tokio_handle, cx);
            });
            let since = Instant::now();
            while since.elapsed() < Duration::from_millis(300) {
                vcx.executor().advance_clock(Duration::from_secs(1));
                told(vcx);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(told(vcx), 0);
            workspace.update(vcx, |ws, cx| {
                crate::theme_controller::tell_saved(ws, mode, Some(why), cx);
            });
            assert_eq!(told(vcx), 1);
            // Mended, it is no longer told.
            for name in ["duet-dark", "duet-light"] {
                let path = duet_config::paths::theme_path(name).unwrap();
                std::fs::write(path, "schema_version = 1\n").unwrap();
            }
            vcx.update(|_, cx| {
                let ws = workspace.clone();
                crate::theme_controller::spawn_reread(mode, None, ws, &tokio_handle, cx);
            });
            wait_until(vcx, |vcx| {
                vcx.executor().advance_clock(Duration::from_secs(1));
                told(vcx) == 0
            });
            // Broken again in the same way, it is.
            for name in ["duet-dark", "duet-light"] {
                let path = duet_config::paths::theme_path(name).unwrap();
                std::fs::write(path, "schema_version = 1\n[color\n").unwrap();
            }
            vcx.update(|_, cx| {
                let ws = workspace.clone();
                crate::theme_controller::spawn_reread(mode, None, ws, &tokio_handle, cx);
            });
            wait_until(vcx, |vcx| told(vcx) == 1);
        });
    }

    /// The tray is at the end of the command line's row, whole in the
    /// smallest window, and nothing moves when it comes: not the field's
    /// beginning, nor the rows. What waits is in a row of its own.
    #[gpui::test]
    fn the_tray_leaves_the_command_line_its_place(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            vcx.simulate_resize(gpui::size(px(640.), px(480.)));
            let bounds = |vcx: &mut VisualTestContext, what: &'static str| {
                vcx.run_until_parked();
                let _ = vcx.update(|window, cx| window.draw(cx));
                vcx.debug_bounds(what)
            };
            let field = bounds(vcx, "cmdline-field").unwrap();
            let keys = bounds(vcx, "function-key-F1").unwrap();
            assert!(field.bottom() <= keys.top());
            assert!(keys.top() - field.bottom() < px(10.), "no row between");
            assert!(bounds(vcx, "operations-tray").is_none());

            let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
            std::fs::write(dirs[0].path().join("a.bin"), vec![0u8; 256]).unwrap();
            let (queue, state_dir, tokio_handle) = workspace.read_with(vcx, |ws, _| {
                let state_dir = ws.state_dir.clone().expect("a test has one");
                (ws.queue.clone(), state_dir, ws.tokio_handle.clone())
            });
            let fs: Arc<dyn FileSystem> = Arc::new(SlowLocalFs {
                inner: LocalFs,
                delay: Duration::from_millis(1500),
            });
            let [src, dst] =
                [0, 1].map(|n| crate::file_table::local_vpath(dirs[n].path()).unwrap());
            enqueue_slow_copy(&tokio_handle, queue, fs, src, dst, state_dir);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.operations_tray_text(true).is_some())
            });
            let tray = bounds(vcx, "operations-tray").expect("drawn");
            let beside = bounds(vcx, "cmdline-field").unwrap();
            assert_eq!(beside.origin, field.origin);
            assert_eq!(beside.size.height, field.size.height);
            assert_eq!(bounds(vcx, "function-key-F1").unwrap(), keys);
            assert!(beside.right() < tray.left(), "{beside:?} {tray:?}");
            assert!(tray.right() <= px(640.) && tray.right() > px(620.));
            assert!(beside.size.width > px(200.), "{beside:?}");

            vcx.simulate_click(tray.center(), gpui::Modifiers::none());
            vcx.run_until_parked();
            assert!(workspace.read_with(vcx, |ws, _| ws.operation_manager.is_some()));
        });
    }

    /// `dispatch_action` routes an action by walking up from whatever
    /// element currently holds keyboard focus -- with nothing focused at
    /// all (the state a freshly built `with_workspace` window starts in),
    /// there is no dispatch path for it to walk, so `OpenOperationManager`
    /// (bound on the workspace root, same as every other `Open*` action)
    /// never reaches its handler. Every existing F5/F6 test already
    /// established this same "focus the left panel first" step for
    /// exactly this reason; factored out here since three T-5.2.2 tests
    /// need it too.
    fn focus_left_panel(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
        let left_handle =
            workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
        vcx.update(|window, _cx| window.focus(&left_handle));
        let _ = vcx.update(|window, cx| window.draw(cx));
    }

    /// (b) `Ctrl+O` opens the manager, and it lists a real job from
    /// `queue.snapshot()` -- kind, id, and state all coming from the real
    /// queue, not a stub.
    #[gpui::test]
    fn operation_manager_opens_via_its_keybinding_and_lists_real_queue_jobs(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            std::fs::write(source_dir.path().join("b.bin"), vec![0u8; 256]).unwrap();

            let (queue, state_dir, tokio_handle) = workspace.read_with(vcx, |ws, _| {
                (
                    ws.queue.clone(),
                    ws.state_dir
                        .clone()
                        .expect("test env always resolves a state dir"),
                    ws.tokio_handle.clone(),
                )
            });
            let fs: Arc<dyn FileSystem> = Arc::new(SlowLocalFs {
                inner: LocalFs,
                delay: Duration::from_millis(200),
            });
            let src = crate::file_table::local_vpath(source_dir.path()).unwrap();
            let dst = crate::file_table::local_vpath(dest_dir.path()).unwrap();
            let job_id = enqueue_slow_copy(&tokio_handle, queue, fs, src, dst, state_dir);

            focus_left_panel(&workspace, vcx);
            vcx.dispatch_action(OpenOperationManager);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.operation_manager.is_some(),
                    "Ctrl+O must open the operation manager"
                );
            });

            let state = workspace
                .read_with(vcx, |ws, _| ws.operation_manager.clone())
                .unwrap();
            wait_until(vcx, |vcx| {
                state.read_with(vcx, |s, _| {
                    s.jobs_for_test()
                        .iter()
                        .any(|j| j.id == job_id && j.kind == JobKind::Copy)
                })
            });
        });
    }

    /// Real keyboard-only row navigation (Up/Down) between two rows --
    /// see `crate::operation_manager`'s module doc comment for the
    /// cursor-index design this exercises. Two independent slow jobs
    /// (separate source subdirectories) so `sorted_jobs`'s own
    /// most-recently-enqueued-first order is deterministic: the second
    /// job enqueued must be row 0, the first row 1.
    #[gpui::test]
    fn operation_manager_cursor_navigates_rows_with_up_and_down(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (queue, state_dir, tokio_handle) = workspace.read_with(vcx, |ws, _| {
                (
                    ws.queue.clone(),
                    ws.state_dir
                        .clone()
                        .expect("test env always resolves a state dir"),
                    ws.tokio_handle.clone(),
                )
            });

            // Two independent source/dest tempdir pairs, kept alive for
            // this whole test body (not just a loop iteration) -- each
            // still-`Running` slowed copy needs its own source directory
            // to keep reading from until this test explicitly cancels it
            // below.
            let source_dir_a = tempfile::tempdir().unwrap();
            let dest_dir_a = tempfile::tempdir().unwrap();
            let source_dir_b = tempfile::tempdir().unwrap();
            let dest_dir_b = tempfile::tempdir().unwrap();
            std::fs::write(source_dir_a.path().join("c.bin"), vec![0u8; 256]).unwrap();
            std::fs::write(source_dir_b.path().join("c.bin"), vec![0u8; 256]).unwrap();

            let mut job_ids = Vec::new();
            for (source_dir, dest_dir) in
                [(&source_dir_a, &dest_dir_a), (&source_dir_b, &dest_dir_b)]
            {
                let fs: Arc<dyn FileSystem> = Arc::new(SlowLocalFs {
                    inner: LocalFs,
                    delay: Duration::from_millis(300),
                });
                let src = crate::file_table::local_vpath(source_dir.path()).unwrap();
                let dst = crate::file_table::local_vpath(dest_dir.path()).unwrap();
                let id = enqueue_slow_copy(
                    &tokio_handle,
                    queue.clone(),
                    fs,
                    src,
                    dst,
                    state_dir.clone(),
                );
                job_ids.push(id);
            }

            focus_left_panel(&workspace, vcx);
            vcx.dispatch_action(OpenOperationManager);
            let _ = vcx.update(|window, cx| window.draw(cx));
            let state = workspace
                .read_with(vcx, |ws, _| ws.operation_manager.clone())
                .expect("Ctrl+O must open the manager");

            wait_until(vcx, |vcx| {
                state.read_with(vcx, |s, _| s.jobs_for_test().len() == 2)
            });

            state.read_with(vcx, |s, _| {
                assert_eq!(s.cursor_for_test(), 0, "the cursor must start on row 0");
            });

            vcx.dispatch_action(OperationManagerCursorDown);
            let _ = vcx.update(|window, cx| window.draw(cx));
            state.read_with(vcx, |s, _| {
                assert_eq!(s.cursor_for_test(), 1, "Down must move the cursor to row 1");
            });

            // Down again, past the last row, must clamp rather than go
            // out of bounds.
            vcx.dispatch_action(OperationManagerCursorDown);
            let _ = vcx.update(|window, cx| window.draw(cx));
            state.read_with(vcx, |s, _| {
                assert_eq!(s.cursor_for_test(), 1, "Down past the last row must clamp");
            });

            vcx.dispatch_action(OperationManagerCursorUp);
            let _ = vcx.update(|window, cx| window.draw(cx));
            state.read_with(vcx, |s, _| {
                assert_eq!(
                    s.cursor_for_test(),
                    0,
                    "Up must move the cursor back to row 0"
                );
            });

            // Up again, past the first row, must clamp too.
            vcx.dispatch_action(OperationManagerCursorUp);
            let _ = vcx.update(|window, cx| window.draw(cx));
            state.read_with(vcx, |s, _| {
                assert_eq!(s.cursor_for_test(), 0, "Up past the first row must clamp");
            });

            // Drain both jobs so the test doesn't leave background work
            // running past its own scope.
            for id in job_ids {
                let _ = queue.cancel(id);
            }
        });
    }

    /// (c) The real end-to-end path: enqueue a genuinely slow job, open
    /// the manager, confirm it shows live progress, Pause it via the
    /// manager's own keyboard control and confirm `queue.job(id)`'s state
    /// actually becomes `Paused`, then Resume and let it finish,
    /// confirming the manager reflects `Terminal` -- and that
    /// `Workspace::job_progress` evicted the finished job's entry (see
    /// that field's own doc comment).
    #[gpui::test]
    fn operation_manager_end_to_end_pause_resume_via_keyboard(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            for i in 0..3 {
                std::fs::write(source_dir.path().join(format!("f{i}.bin")), vec![0u8; 4096])
                    .unwrap();
            }

            let (queue, state_dir, tokio_handle) = workspace.read_with(vcx, |ws, _| {
                (
                    ws.queue.clone(),
                    ws.state_dir
                        .clone()
                        .expect("test env always resolves a state dir"),
                    ws.tokio_handle.clone(),
                )
            });
            let fs: Arc<dyn FileSystem> = Arc::new(SlowLocalFs {
                inner: LocalFs,
                // Wide enough that a draw or two on a slow machine cannot
                // eat the whole first file's delay before the manager gets
                // to observe `Running`; small enough that the Pause/Resume
                // round trip (resume restarts the interrupted file) still
                // finishes well inside the 5s `wait_until` deadlines.
                delay: Duration::from_millis(700),
            });
            let src = crate::file_table::local_vpath(source_dir.path()).unwrap();
            let dst = crate::file_table::local_vpath(dest_dir.path()).unwrap();

            focus_left_panel(&workspace, vcx);
            vcx.dispatch_action(OpenOperationManager);
            let _ = vcx.update(|window, cx| window.draw(cx));
            let state = workspace
                .read_with(vcx, |ws, _| ws.operation_manager.clone())
                .expect("Ctrl+O must open the manager");
            // Enqueue only now, with the manager already open: everything
            // above draws at least twice, and on a slow machine (a 4-core
            // CI runner; this workstation pinned to 4 cores) those draws
            // alone take longer than the fixture's whole artificial
            // delay, so a job enqueued first was already `Terminal` by the
            // first check below (instrumented 2026-09-04: `Completed, 3
            // files` at t=75ms). The manager reads the live queue snapshot
            // on every render, so a job that appears after it opened is
            // observed exactly the same way.
            let job_id = enqueue_slow_copy(&tokio_handle, queue.clone(), fs, src, dst, state_dir);

            // The manager must observe the job actually `Running` ...
            wait_until(vcx, |vcx| {
                state.read_with(vcx, |s, _| {
                    s.jobs_for_test()
                        .iter()
                        .any(|j| j.id == job_id && matches!(j.state, JobState::Running { .. }))
                })
            });
            // ... and, separately, that live progress has actually landed
            // (there is a real window between `Started` and the first
            // 100ms sample -- see `job_progress`'s own doc comment).
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.job_progress_snapshot(job_id).is_some())
            });

            // Pause via the manager's own keyboard control -- the cursor
            // defaults to row 0, and this is the only job in the queue.
            vcx.dispatch_action(OperationManagerPauseSelected);
            wait_until(vcx, |_vcx| {
                matches!(
                    queue.job(job_id).map(|j| j.state),
                    Some(JobState::Paused { .. })
                )
            });

            // Resume, and let it run to completion.
            vcx.dispatch_action(OperationManagerResumeSelected);
            wait_until(vcx, |_vcx| {
                matches!(
                    queue.job(job_id).map(|j| j.state),
                    Some(JobState::Terminal { .. })
                )
            });

            // The manager's own next render must reflect the terminal
            // state too, not just `QueueManager`'s internal one.
            wait_until(vcx, |vcx| {
                state.read_with(vcx, |s, _| {
                    s.jobs_for_test()
                        .iter()
                        .any(|j| j.id == job_id && j.state.is_terminal())
                })
            });

            // And `job_progress` must have evicted this job's entry once
            // it finished -- see that field's own doc comment. Waited for,
            // not asserted outright: the two waits above observe the
            // *queue* (updated synchronously on the Tokio side), while the
            // eviction happens when the workspace's own event consumer
            // gets to the `Finished` event -- one event per executor tick,
            // behind whatever `Progress` samples are still queued ahead of
            // it. Once the UI has caught up, the entry must be gone and
            // must stay gone (the executor now awaits its aborted sampler
            // before sending `Finished`, so no trailing sample can
            // resurrect it).
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.job_progress_snapshot(job_id).is_none())
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.job_progress_snapshot(job_id).is_none(),
                    "a finished job's progress sample must be evicted, not linger forever"
                );
            });

            // `plan_copy` copies a directory *source* as a subdirectory of
            // `dest_dir` (named after the source's own basename), not by
            // flattening its contents directly into `dest_dir` -- see
            // `planner::plan_copy`'s own `dest_dir.join(name)` where `name`
            // is `source`'s file name.
            let copied_subdir = dest_dir.path().join(source_dir.path().file_name().unwrap());
            let dest_files_copied = (0..3)
                .filter(|i| copied_subdir.join(format!("f{i}.bin")).is_file())
                .count();
            assert_eq!(
                dest_files_copied, 3,
                "pausing and resuming must not have dropped any of the three files"
            );
        });
    }

    // ======================================================================
    // T-5.2.3: the live conflict dialog
    // ======================================================================

    fn sample_conflict_prompt(
        source: VPath,
        dest: VPath,
        source_size: u64,
        dest_size: u64,
    ) -> ConflictPrompt {
        let mut source_meta = Metadata::minimal(EntryKind::File);
        source_meta.size = source_size;
        source_meta.modified = Some(Timestamp::new(1_700_000_000, 0));
        let mut dest_meta = Metadata::minimal(EntryKind::File);
        dest_meta.size = dest_size;
        dest_meta.modified = Some(Timestamp::new(1_600_000_000, 0));
        ConflictPrompt {
            step_index: 0,
            source,
            dest,
            source_meta,
            dest_meta,
        }
    }

    /// Opens a [`ConflictDialogState`] directly against `prompt`, bypassing
    /// the real executor/`InteractiveConflictResolver` round trip --
    /// exactly the shape [`Workspace::spawn_conflict_dialog_entity`]
    /// itself builds, just called from a test with a plain
    /// `std::sync::mpsc` pair standing in for the blocked executor thread
    /// on the other end. Used by the narrow, per-keybinding tests below,
    /// which only care "does this key produce this `ConflictResolution`,"
    /// not the full plan/queue/executor path a real conflict would need
    /// (that's what the end-to-end test further down is for).
    fn open_conflict_dialog_directly(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        prompt: ConflictPrompt,
    ) -> (
        Entity<ConflictDialogState>,
        std::sync::mpsc::Receiver<ConflictResolution>,
    ) {
        let (response_tx, response_rx) = std::sync::mpsc::channel();
        let state = workspace.update_in(vcx, |ws, window, cx| {
            let request = ConflictRequest {
                prompt,
                response_tx,
            };
            let state = ws.spawn_conflict_dialog_entity(request, cx);
            let handle = state.read(cx).focus_handle(cx);
            window.focus(&handle);
            state
        });
        let _ = vcx.update(|window, cx| window.draw(cx));
        (state, response_rx)
    }

    /// Plans and enqueues a real `JobKind::Copy` job through the
    /// workspace's own, real `conflict_resolver` (not `None`, unlike
    /// `enqueue_slow_copy` above) -- `src`'s destination is expected to
    /// already exist at `dst_dir`, producing a genuine conflict the
    /// executor must live-resolve. `fs` is caller-supplied so the
    /// concurrent-conflicts test below can inject `SlowLocalFs` the same
    /// way `enqueue_slow_copy` does, without duplicating this whole
    /// function just to swap the `FileSystem` impl.
    fn enqueue_conflicting_copy(
        tokio_handle: &tokio::runtime::Handle,
        queue: Arc<QueueManager>,
        resolver: Arc<dyn ConflictResolver>,
        fs: Arc<dyn FileSystem>,
        src: VPath,
        dst_dir: VPath,
        state_dir: PathBuf,
    ) -> duet_ops::JobId {
        let (tx, rx) = std::sync::mpsc::channel();
        let fs_for_plan = fs.clone();
        tokio_handle.spawn(async move {
            let cancel = duet_ops::CancelToken::new();
            let plan = duet_ops::plan_copy(
                fs_for_plan.as_ref(),
                &[src],
                &dst_dir,
                duet_ops::PlanOptions::default(),
                &cancel,
            )
            .await
            .expect("plan_copy over a real tempdir must succeed");
            let id = queue.enqueue(
                JobKind::Copy,
                plan,
                0,
                fs_for_plan,
                state_dir,
                1,
                Some(resolver),
            );
            let _ = tx.send(id);
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("plan_copy + enqueue must complete quickly")
    }

    /// End-to-end: a real conflicting copy job, live-resolved through the
    /// dialog this task built, start to finish -- enqueue -> the dialog
    /// opens with the right prompt data -> answering `Overwrite`/`ThisOnly`
    /// unblocks the executor thread -> the job completes with the
    /// destination actually overwritten. This is the one test in this
    /// module that exercises `InteractiveConflictResolver::resolve`'s real
    /// `block_in_place` wait from inside a real executor task, not just
    /// `conflict_dialog.rs`'s own narrower, resolver-only tests.
    #[gpui::test]
    fn f5_copy_with_a_real_conflict_opens_the_dialog_and_completes_via_overwrite(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            focus_left_panel(&workspace, vcx);

            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            let source_content = b"NEW CONTENT FROM SOURCE".to_vec();
            let dest_content = b"stale, different, older content".to_vec();
            std::fs::write(source_dir.path().join("a.bin"), &source_content).unwrap();
            std::fs::write(dest_dir.path().join("a.bin"), &dest_content).unwrap();

            let (queue, state_dir, tokio_handle, resolver) = workspace.read_with(vcx, |ws, _| {
                (
                    ws.queue.clone(),
                    ws.state_dir
                        .clone()
                        .expect("test env always resolves a state dir"),
                    ws.tokio_handle.clone(),
                    Arc::clone(&ws.conflict_resolver) as Arc<dyn ConflictResolver>,
                )
            });
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            let src = crate::file_table::local_vpath(&source_dir.path().join("a.bin")).unwrap();
            let dst_dir = crate::file_table::local_vpath(dest_dir.path()).unwrap();
            let job_id = enqueue_conflicting_copy(
                &tokio_handle,
                queue.clone(),
                resolver,
                fs,
                src.clone(),
                dst_dir,
                state_dir,
            );

            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some())
            });

            let dst = crate::file_table::local_vpath(&dest_dir.path().join("a.bin")).unwrap();
            workspace.read_with(vcx, |ws, cx| {
                let dialog = ws.conflict_dialog.as_ref().unwrap().read(cx);
                let prompt = dialog.prompt();
                assert_eq!(
                    prompt.source, src,
                    "the dialog must show the real source path"
                );
                assert_eq!(prompt.dest, dst, "the dialog must show the real dest path");
                assert_eq!(
                    prompt.source_meta.size,
                    source_content.len() as u64,
                    "the dialog must show the real source size"
                );
                assert_eq!(
                    prompt.dest_meta.size,
                    dest_content.len() as u64,
                    "the dialog must show the real dest size"
                );
            });

            vcx.dispatch_action(ConflictOverwriteThis);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.conflict_dialog.is_none(),
                    "answering must close the dialog"
                );
            });

            wait_until(vcx, |_vcx| {
                matches!(
                    queue.job(job_id).map(|j| j.state),
                    Some(JobState::Terminal { .. })
                )
            });
            let final_state = queue.job(job_id).map(|j| j.state.clone());
            assert!(
                matches!(
                    final_state,
                    Some(JobState::Terminal {
                        outcome: JobOutcome::Completed,
                        ..
                    })
                ),
                "the job must complete cleanly once the conflict is answered: {final_state:?}"
            );
            assert_eq!(
                std::fs::read(dest_dir.path().join("a.bin")).unwrap(),
                source_content,
                "Overwrite must have replaced the stale destination with the source's content"
            );

            // Focus must return to whatever had it before the dialog took
            // over -- the left panel, per `focus_left_panel` above.
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| {
                assert!(
                    left_handle.is_focused(window),
                    "closing the conflict dialog must restore the previously-focused panel"
                );
            });
        });
    }

    // ======================================================================
    // G3 fold-in: the F5 dialog's conflict choice reaches the engine
    // ======================================================================

    /// Sets up a real conflict for F5: `a.bin` in a fresh source directory
    /// (left panel, focused) and a different `a.bin` already in a fresh
    /// destination directory (right panel). Returns both tempdirs (kept
    /// alive by the caller) and the source's content.
    fn f5_conflict_fixture(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> (tempfile::TempDir, tempfile::TempDir, Vec<u8>) {
        let source_dir = tempfile::tempdir().unwrap();
        let dest_dir = tempfile::tempdir().unwrap();
        let source_content = b"NEW CONTENT FROM SOURCE".to_vec();
        std::fs::write(source_dir.path().join("a.bin"), &source_content).unwrap();
        std::fs::write(dest_dir.path().join("a.bin"), b"what was already there").unwrap();

        let right_table =
            workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
        navigate_panel_to(vcx, &right_table, dest_dir.path().to_path_buf());
        focus_left_panel_at(workspace, vcx, source_dir.path());
        (source_dir, dest_dir, source_content)
    }

    fn f5_dialog_conflict_choice(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> crate::copy_move_dialog::ConflictChoice {
        workspace.read_with(vcx, |ws, cx| {
            ws.copy_move_dialog
                .as_ref()
                .expect("the F5 dialog must be open")
                .read(cx)
                .conflict_choice()
        })
    }

    /// The G3 report's "not blocking" finding: choosing Overwrite in the
    /// F5 dialog must overwrite, not open the per-conflict prompt anyway.
    #[gpui::test]
    fn f5_with_overwrite_chosen_overwrites_without_a_prompt(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (_source_dir, dest_dir, source_content) = f5_conflict_fixture(&workspace, vcx);
            let dest_file = dest_dir.path().join("a.bin");

            vcx.dispatch_action(CopyDialog);
            workspace.read_with(vcx, |ws, _| assert!(ws.copy_move_dialog.is_some()));
            vcx.dispatch_action(crate::copy_move_dialog::SetConflictOverwrite);
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });

            // Stops on whichever comes first, so a regression fails on the
            // assertion below instead of timing out.
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some())
                    || std::fs::read(&dest_file).unwrap() == source_content
            });
            assert!(
                !answer_any_open_conflict_prompt(&workspace, vcx),
                "Overwrite was chosen in the F5 dialog; no per-conflict prompt may open"
            );
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
                    && ws_queue_is_idle(&workspace, vcx)
            });
            assert_eq!(std::fs::read(&dest_file).unwrap(), source_content);
        });
    }

    /// With Ask (the default) the conflict reaches the live prompt, and the
    /// destination is untouched until the user answers.
    #[gpui::test]
    fn f5_with_ask_still_prompts(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (_source_dir, dest_dir, source_content) = f5_conflict_fixture(&workspace, vcx);
            let dest_file = dest_dir.path().join("a.bin");

            vcx.dispatch_action(CopyDialog);
            assert_eq!(
                f5_dialog_conflict_choice(&workspace, vcx),
                crate::copy_move_dialog::ConflictChoice::Ask,
                "with no settings file the dialog must start on Ask"
            );
            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });

            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some())
            });
            assert_eq!(
                std::fs::read(&dest_file).unwrap(),
                b"what was already there",
                "nothing may be overwritten before the prompt is answered"
            );

            vcx.dispatch_action(ConflictOverwriteThis);
            let _ = vcx.update(|window, cx| window.draw(cx));
            wait_until(vcx, |_vcx| {
                std::fs::read(&dest_file).unwrap() == source_content
            });
        });
    }

    /// Ctrl+0 brings Ask back after another choice was made.
    #[gpui::test]
    fn f5_ask_can_be_chosen_again_after_another_choice(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (_source_dir, _dest_dir, _) = f5_conflict_fixture(&workspace, vcx);
            vcx.dispatch_action(CopyDialog);
            vcx.dispatch_action(crate::copy_move_dialog::SetConflictOverwrite);
            assert_eq!(
                f5_dialog_conflict_choice(&workspace, vcx),
                crate::copy_move_dialog::ConflictChoice::Policy(ConflictPolicy::Overwrite)
            );
            vcx.dispatch_action(crate::copy_move_dialog::SetConflictAsk);
            assert_eq!(
                f5_dialog_conflict_choice(&workspace, vcx),
                crate::copy_move_dialog::ConflictChoice::Ask
            );
        });
    }

    /// The real chords, typed while the destination field has focus:
    /// Ctrl+2 picks Overwrite and Ctrl+0 Ask, and neither digit lands in
    /// the destination text.
    #[gpui::test]
    fn f5_conflict_chords_work_from_the_destination_field(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (_source_dir, _dest_dir, _) = f5_conflict_fixture(&workspace, vcx);
            vcx.dispatch_action(CopyDialog);
            let _ = vcx.update(|window, cx| window.draw(cx));
            let (destination_before, destination_focused) =
                workspace.update_in(vcx, |ws, window, cx| {
                    let dialog = ws.copy_move_dialog.as_ref().unwrap().read(cx);
                    (
                        dialog.destination_value(cx),
                        dialog.destination_is_focused(window, cx),
                    )
                });
            assert!(destination_focused, "F5 must focus the destination field");

            vcx.simulate_keystrokes("ctrl-2");
            assert_eq!(
                f5_dialog_conflict_choice(&workspace, vcx),
                crate::copy_move_dialog::ConflictChoice::Policy(ConflictPolicy::Overwrite)
            );
            vcx.simulate_keystrokes("ctrl-0");
            assert_eq!(
                f5_dialog_conflict_choice(&workspace, vcx),
                crate::copy_move_dialog::ConflictChoice::Ask
            );
            let destination_after = workspace.read_with(vcx, |ws, cx| {
                ws.copy_move_dialog
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .destination_value(cx)
            });
            assert_eq!(destination_after, destination_before);
        });
    }

    /// `operations.default_conflict_policy` seeds the dialog's choice, and
    /// a seeded Skip is applied without a prompt.
    #[gpui::test]
    fn f5_dialog_starts_on_the_configured_default_conflict_policy(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some("[operations]\ndefault_conflict_policy = \"skip\"\n"),
            |workspace, vcx, _data_dir| {
                let (_source_dir, dest_dir, _) = f5_conflict_fixture(&workspace, vcx);
                vcx.dispatch_action(CopyDialog);
                assert_eq!(
                    f5_dialog_conflict_choice(&workspace, vcx),
                    crate::copy_move_dialog::ConflictChoice::Policy(ConflictPolicy::Skip)
                );
                vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
                // Stops on whichever comes first, so a regression fails on
                // the assertion below instead of timing out.
                wait_until(vcx, |vcx| {
                    workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some())
                        || ws_queue_is_idle(&workspace, vcx)
                });
                assert!(
                    !answer_any_open_conflict_prompt(&workspace, vcx),
                    "a configured Skip must apply without a prompt"
                );
                assert_eq!(
                    std::fs::read(dest_dir.path().join("a.bin")).unwrap(),
                    b"what was already there",
                    "Skip must leave the destination untouched"
                );
            },
        );
    }

    /// If a conflict prompt is open, answers it "skip all" -- so the job's
    /// executor is not left parked in the resolver when the caller's
    /// assertion then fails -- and returns whether one was open.
    fn answer_any_open_conflict_prompt(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> bool {
        let open = workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some());
        if open {
            vcx.dispatch_action(ConflictSkipAll);
            let _ = vcx.update(|window, cx| window.draw(cx));
        }
        open
    }

    /// True once the queue holds at least one job and every job in it has
    /// reached a terminal state.
    fn ws_queue_is_idle(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
        let jobs = workspace.read_with(vcx, |ws, _| ws.queue.snapshot());
        !jobs.is_empty()
            && jobs
                .iter()
                .all(|job| matches!(job.state, JobState::Terminal { .. }))
    }

    /// Two real, concurrently-running conflicting copy jobs
    /// (`COPY_MOVE_QUEUE_MAX_CONCURRENT` allows both to run at once):
    /// proves `pending_conflict_requests` genuinely holds the second
    /// conflict while the first dialog is still open, and that answering
    /// the first immediately opens and focuses the second (via
    /// `Self::close_conflict_dialog`'s own reopen path) rather than
    /// dropping it -- the concrete mechanism T-5.2.3's "10k-conflict run
    /// is survivable using apply-to-all" AC depends on not being
    /// undermined by.
    #[gpui::test]
    fn two_concurrent_conflicts_are_both_served_not_dropped(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            focus_left_panel(&workspace, vcx);

            let mut sources = Vec::new();
            let mut dest_dirs = Vec::new();
            let mut expected_content = Vec::new();
            for i in 0..2 {
                let source_dir = tempfile::tempdir().unwrap();
                let dest_dir = tempfile::tempdir().unwrap();
                let content = format!("source content {i}").into_bytes();
                std::fs::write(source_dir.path().join("a.bin"), &content).unwrap();
                std::fs::write(
                    dest_dir.path().join("a.bin"),
                    format!("stale dest content {i}"),
                )
                .unwrap();
                sources.push((source_dir, dest_dir.path().join("a.bin")));
                dest_dirs.push(dest_dir);
                expected_content.push(content);
            }

            let (queue, state_dir, tokio_handle, resolver) = workspace.read_with(vcx, |ws, _| {
                (
                    ws.queue.clone(),
                    ws.state_dir
                        .clone()
                        .expect("test env always resolves a state dir"),
                    ws.tokio_handle.clone(),
                    Arc::clone(&ws.conflict_resolver) as Arc<dyn ConflictResolver>,
                )
            });

            // A generous, fixed delay on every `open_read` -- staggers
            // both jobs' publish-time conflict detection widely enough
            // apart from "instant" that the test can reliably observe
            // both dialogs (open, then queued) rather than racing a
            // conflict that resolves before the test ever gets to look.
            let mut job_ids = Vec::new();
            for (i, (source_dir, dest_path)) in sources.iter().enumerate() {
                let fs: Arc<dyn FileSystem> = Arc::new(SlowLocalFs {
                    inner: LocalFs,
                    delay: Duration::from_millis(400),
                });
                let src = crate::file_table::local_vpath(&source_dir.path().join("a.bin")).unwrap();
                let dst_dir = crate::file_table::local_vpath(dest_dirs[i].path()).unwrap();
                let _ = dest_path;
                job_ids.push(enqueue_conflicting_copy(
                    &tokio_handle,
                    queue.clone(),
                    resolver.clone(),
                    fs,
                    src,
                    dst_dir,
                    state_dir.clone(),
                ));
            }

            // The first dialog opens...
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some())
            });
            // ...and the second conflict lands in the pending queue while
            // it's still open, rather than being dropped or silently
            // stalling its own job forever.
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| !ws.pending_conflict_requests.is_empty())
            });

            // Answer whichever conflict is currently showing.
            vcx.dispatch_action(ConflictOverwriteThis);
            let _ = vcx.update(|window, cx| window.draw(cx));

            // The queued one must now be open (and focused) too -- not
            // still sitting unopened.
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.conflict_dialog.is_some())
            });
            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.pending_conflict_requests.is_empty(),
                    "the second conflict must have been dequeued into `conflict_dialog`"
                );
            });
            vcx.dispatch_action(ConflictOverwriteThis);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.conflict_dialog.is_none(),
                    "both conflicts must be answered by now"
                );
            });

            for id in &job_ids {
                wait_until(vcx, |_vcx| {
                    matches!(
                        queue.job(*id).map(|j| j.state),
                        Some(JobState::Terminal { .. })
                    )
                });
            }
            for (i, dest_dir) in dest_dirs.iter().enumerate() {
                assert_eq!(
                    std::fs::read(dest_dir.path().join("a.bin")).unwrap(),
                    expected_content[i],
                    "job {i}'s destination must have been overwritten with its own source"
                );
            }
        });
    }

    // -- Keyboard-completeness: every policy, both scopes -------------------

    #[gpui::test]
    fn overwrite_key_resolves_this_only_and_all_remaining(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let prompt = sample_conflict_prompt(
                VPath::local(UnixPathBuf::new("/tmp/src/a.txt").unwrap()),
                VPath::local(UnixPathBuf::new("/tmp/dst/a.txt").unwrap()),
                10,
                20,
            );
            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt.clone());
            vcx.dispatch_action(ConflictOverwriteThis);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::Overwrite);
            assert_eq!(resolution.scope, ConflictScope::ThisOnly);

            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);
            vcx.dispatch_action(ConflictOverwriteAll);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::Overwrite);
            assert_eq!(resolution.scope, ConflictScope::AllRemaining);
        });
    }

    #[gpui::test]
    fn skip_key_resolves_this_only_and_all_remaining(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let prompt = sample_conflict_prompt(
                VPath::local(UnixPathBuf::new("/tmp/src/a.txt").unwrap()),
                VPath::local(UnixPathBuf::new("/tmp/dst/a.txt").unwrap()),
                10,
                20,
            );
            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt.clone());
            vcx.dispatch_action(ConflictSkipThis);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::Skip);
            assert_eq!(resolution.scope, ConflictScope::ThisOnly);

            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);
            vcx.dispatch_action(ConflictSkipAll);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::Skip);
            assert_eq!(resolution.scope, ConflictScope::AllRemaining);
        });
    }

    /// Escape's *bubbled* path: while the rename field has focus,
    /// `InputState`'s own "escape" binding fires its internal `Escape`
    /// action first (its `clean_on_escape` default is `false`, so it
    /// propagates rather than clearing the field -- see the module doc
    /// comment's "Keybindings" section), which this dialog's root then
    /// catches via `.on_action::<Escape>()`. Distinct code path from the
    /// root-focused case (`KeyBinding::new("escape", ConflictSkipThis,
    /// ...)`, already covered by `skip_key_resolves_this_only_and_all_
    /// remaining` above) -- deserves its own test since `dispatch_action`
    /// bypasses keystroke-to-action resolution entirely (delivering the
    /// given action instance straight to `on_action` handlers, the same
    /// way every other keybinding test in this module already works), so
    /// only dispatching the actual bubbled action type exercises this
    /// handler.
    #[gpui::test]
    fn escape_while_the_rename_field_has_focus_still_resolves_skip_this_only(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let prompt = sample_conflict_prompt(
                VPath::local(UnixPathBuf::new("/tmp/src/a.txt").unwrap()),
                VPath::local(UnixPathBuf::new("/tmp/dst/a.txt").unwrap()),
                10,
                20,
            );
            let (state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);
            vcx.dispatch_action(ConflictRename);
            let _ = vcx.update(|window, cx| window.draw(cx));
            state.read_with(vcx, |s, _| assert!(s.renaming()));

            vcx.dispatch_action(duet_widgets::input::Escape);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::Skip);
            assert_eq!(resolution.scope, ConflictScope::ThisOnly);
            workspace.read_with(vcx, |ws, _| assert!(ws.conflict_dialog.is_none()));
        });
    }

    #[gpui::test]
    fn overwrite_if_older_key_resolves_this_only_and_all_remaining(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let prompt = sample_conflict_prompt(
                VPath::local(UnixPathBuf::new("/tmp/src/a.txt").unwrap()),
                VPath::local(UnixPathBuf::new("/tmp/dst/a.txt").unwrap()),
                10,
                20,
            );
            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt.clone());
            vcx.dispatch_action(ConflictOverwriteIfOlderThis);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::OverwriteIfOlder);
            assert_eq!(resolution.scope, ConflictScope::ThisOnly);

            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);
            vcx.dispatch_action(ConflictOverwriteIfOlderAll);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::OverwriteIfOlder);
            assert_eq!(resolution.scope, ConflictScope::AllRemaining);
        });
    }

    #[gpui::test]
    fn overwrite_if_different_size_key_resolves_this_only_and_all_remaining(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let prompt = sample_conflict_prompt(
                VPath::local(UnixPathBuf::new("/tmp/src/a.txt").unwrap()),
                VPath::local(UnixPathBuf::new("/tmp/dst/a.txt").unwrap()),
                10,
                20,
            );
            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt.clone());
            vcx.dispatch_action(ConflictOverwriteIfDifferentSizeThis);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::OverwriteIfDifferentSize);
            assert_eq!(resolution.scope, ConflictScope::ThisOnly);

            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);
            vcx.dispatch_action(ConflictOverwriteIfDifferentSizeAll);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::OverwriteIfDifferentSize);
            assert_eq!(resolution.scope, ConflictScope::AllRemaining);
        });
    }

    #[gpui::test]
    fn auto_rename_key_resolves_this_only_and_all_remaining(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let prompt = sample_conflict_prompt(
                VPath::local(UnixPathBuf::new("/tmp/src/a.txt").unwrap()),
                VPath::local(UnixPathBuf::new("/tmp/dst/a.txt").unwrap()),
                10,
                20,
            );
            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt.clone());
            vcx.dispatch_action(ConflictAutoRenameThis);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::AutoRename);
            assert_eq!(resolution.scope, ConflictScope::ThisOnly);

            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);
            vcx.dispatch_action(ConflictAutoRenameAll);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::AutoRename);
            assert_eq!(resolution.scope, ConflictScope::AllRemaining);
        });
    }

    #[gpui::test]
    fn abort_key_resolves_this_only_and_all_remaining(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let prompt = sample_conflict_prompt(
                VPath::local(UnixPathBuf::new("/tmp/src/a.txt").unwrap()),
                VPath::local(UnixPathBuf::new("/tmp/dst/a.txt").unwrap()),
                10,
                20,
            );
            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt.clone());
            vcx.dispatch_action(ConflictAbortThis);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::Abort);
            assert_eq!(resolution.scope, ConflictScope::ThisOnly);

            let (_state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);
            vcx.dispatch_action(ConflictAbortAll);
            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::Abort);
            assert_eq!(resolution.scope, ConflictScope::AllRemaining);
        });
    }

    // -- RenameTarget + Tab/Shift+Tab focus cycling --------------------------

    #[gpui::test]
    fn alt_r_shows_and_focuses_the_rename_field_defaulted_to_the_dest_name(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let prompt = sample_conflict_prompt(
                VPath::local(UnixPathBuf::new("/tmp/src/a.txt").unwrap()),
                VPath::local(UnixPathBuf::new("/tmp/dst/a.txt").unwrap()),
                10,
                20,
            );
            let (state, _rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);

            state.read_with(vcx, |s, _| assert!(!s.renaming()));
            vcx.dispatch_action(ConflictRename);
            let _ = vcx.update(|window, cx| window.draw(cx));

            state.read_with(vcx, |s, _| assert!(s.renaming()));
            let input = state.read_with(vcx, |s, _| s.rename_input().cloned().unwrap());
            let default_value = input.read_with(vcx, |s, _| s.value().to_string());
            assert_eq!(default_value, "a.txt");

            let input_handle = input.read_with(vcx, |s, cx| s.focus_handle(cx));
            vcx.update(|window, _cx| {
                assert!(
                    input_handle.is_focused(window),
                    "Alt+R must focus the rename field, not just show it"
                );
            });
        });
    }

    #[gpui::test]
    fn tab_and_shift_tab_toggle_focus_between_the_root_and_the_rename_field(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let prompt = sample_conflict_prompt(
                VPath::local(UnixPathBuf::new("/tmp/src/a.txt").unwrap()),
                VPath::local(UnixPathBuf::new("/tmp/dst/a.txt").unwrap()),
                10,
                20,
            );
            let (state, _rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);
            vcx.dispatch_action(ConflictRename);
            let _ = vcx.update(|window, cx| window.draw(cx));

            let root_handle = state.read_with(vcx, |s, cx| s.focus_handle(cx));
            let input = state.read_with(vcx, |s, _| s.rename_input().cloned().unwrap());
            let input_handle = input.read_with(vcx, |s, cx| s.focus_handle(cx));

            vcx.update(|window, _cx| assert!(input_handle.is_focused(window)));

            // Tab, while the rename field has focus, bubbles as
            // `IndentInline` (see the module doc comment's "Keybindings"
            // section) -- dispatch that action directly rather than the
            // dialog's own `ConflictFocusNext`, matching what a real
            // keypress with the field focused would actually produce.
            vcx.dispatch_action(IndentInline);
            let _ = vcx.update(|window, cx| window.draw(cx));
            vcx.update(|window, _cx| {
                assert!(
                    root_handle.is_focused(window),
                    "Tab must move focus back to the dialog root"
                );
            });

            // From the root, `ConflictFocusNext`/`ConflictFocusPrev` (the
            // direct bindings) move focus back onto the rename field.
            vcx.dispatch_action(ConflictFocusPrev);
            let _ = vcx.update(|window, cx| window.draw(cx));
            vcx.update(|window, _cx| {
                assert!(input_handle.is_focused(window));
            });

            vcx.dispatch_action(ConflictFocusNext);
            let _ = vcx.update(|window, cx| window.draw(cx));
            vcx.update(|window, _cx| {
                assert!(root_handle.is_focused(window));
            });
        });
    }

    #[gpui::test]
    fn enter_in_the_rename_field_confirms_rename_target_with_the_typed_name(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let dest = VPath::local(UnixPathBuf::new("/tmp/dst/a.txt").unwrap());
            let prompt = sample_conflict_prompt(
                VPath::local(UnixPathBuf::new("/tmp/src/a.txt").unwrap()),
                dest.clone(),
                10,
                20,
            );
            let (state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);
            vcx.dispatch_action(ConflictRename);
            let _ = vcx.update(|window, cx| window.draw(cx));

            let input = state.read_with(vcx, |s, _| s.rename_input().cloned().unwrap());
            input.update_in(vcx, |input_state, window, cx| {
                input_state.set_value("renamed.txt", window, cx);
            });
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            let _ = vcx.update(|window, cx| window.draw(cx));

            let resolution = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(resolution.policy, ConflictPolicy::RenameTarget);
            assert_eq!(resolution.scope, ConflictScope::ThisOnly);
            assert_eq!(
                resolution.alternate,
                Some(VPath::local(
                    UnixPathBuf::new("/tmp/dst/renamed.txt").unwrap()
                ))
            );
            workspace.read_with(vcx, |ws, _| assert!(ws.conflict_dialog.is_none()));
        });
    }

    #[gpui::test]
    fn enter_in_the_rename_field_with_an_invalid_name_shows_an_error_and_stays_open(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let prompt = sample_conflict_prompt(
                VPath::local(UnixPathBuf::new("/tmp/src/a.txt").unwrap()),
                VPath::local(UnixPathBuf::new("/tmp/dst/a.txt").unwrap()),
                10,
                20,
            );
            let (state, rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);
            vcx.dispatch_action(ConflictRename);
            let _ = vcx.update(|window, cx| window.draw(cx));

            let input = state.read_with(vcx, |s, _| s.rename_input().cloned().unwrap());
            input.update_in(vcx, |input_state, window, cx| {
                input_state.set_value("", window, cx);
            });
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
            let _ = vcx.update(|window, cx| window.draw(cx));

            assert!(
                rx.try_recv().is_err(),
                "an invalid name must not send any resolution"
            );
            state.read_with(vcx, |s, _| assert!(s.rename_error().is_some()));
            workspace.read_with(vcx, |ws, _| assert!(ws.conflict_dialog.is_some()));
        });
    }

    // -- On-demand hashing ----------------------------------------------------

    #[gpui::test]
    fn hashing_each_side_shows_a_spinner_then_the_correct_blake3_digest(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            let source_content = b"source side content for hashing".repeat(100);
            let dest_content = b"destination side content, different".repeat(100);
            let source_path = source_dir.path().join("a.bin");
            let dest_path = dest_dir.path().join("a.bin");
            std::fs::write(&source_path, &source_content).unwrap();
            std::fs::write(&dest_path, &dest_content).unwrap();

            let source_vpath = crate::file_table::local_vpath(&source_path).unwrap();
            let dest_vpath = crate::file_table::local_vpath(&dest_path).unwrap();
            let prompt = sample_conflict_prompt(
                source_vpath,
                dest_vpath,
                source_content.len() as u64,
                dest_content.len() as u64,
            );
            let (state, _rx) = open_conflict_dialog_directly(&workspace, vcx, prompt);

            state.read_with(vcx, |s, _| {
                assert!(s.source_hash_digest().is_none());
            });

            // `TestAppContext::dispatch_action` (what `vcx.dispatch_action`
            // calls) runs a `background_executor.run_until_parked()` of
            // its own right after dispatching -- for a file this small,
            // that's enough to let the whole hash round trip finish before
            // this call even returns, so checking for "still pending"
            // afterward would be asserting on a race that's already lost.
            // `window.dispatch_action` directly (the raw, `Window`-level
            // call `vcx.dispatch_action` itself wraps) queues the action
            // as a deferred effect that flushes when *this* `vcx.update`
            // call returns -- `start_hash`'s synchronous `HashState::
            // Hashing` write happens then, but nothing has forced the
            // background executor to make progress yet, so the spinner
            // state is genuinely observable right here.
            vcx.update(|window, cx| {
                window.dispatch_action(Box::new(ConflictHashSource), cx);
            });
            state.read_with(vcx, |s, _| assert!(s.source_hash_is_pending()));

            wait_until(vcx, |vcx| {
                state.read_with(vcx, |s, _| s.source_hash_digest().is_some())
            });
            state.read_with(vcx, |s, _| {
                assert_eq!(s.source_hash_digest(), Some(blake3::hash(&source_content)));
            });

            vcx.dispatch_action(ConflictHashDest);
            wait_until(vcx, |vcx| {
                state.read_with(vcx, |s, _| s.dest_hash_digest().is_some())
            });
            state.read_with(vcx, |s, _| {
                assert_eq!(s.dest_hash_digest(), Some(blake3::hash(&dest_content)));
            });
        });
    }

    // -- T-5.2.6 delete confirmation ---------------------------------------

    /// A `settings.toml` body pinning exactly the three keys T-5.2.6 reads
    /// (`operations.delete_default`, `operations.confirm_delete`,
    /// `trash.enabled`). Every other key stays absent and therefore at its
    /// documented default -- `duet_config::Settings`'s own
    /// `#[serde(default)]` shape, so a partial file is a real, supported
    /// input, not a test-only shortcut.
    fn delete_settings(delete_default: &str, confirm_delete: &str, trash_enabled: bool) -> String {
        format!(
            "schema_version = 1\n\n[operations]\ndelete_default = \"{delete_default}\"\n\
             confirm_delete = \"{confirm_delete}\"\n\n[trash]\nenabled = {trash_enabled}\n"
        )
    }

    /// Points the left panel at `dir`, focuses it, and draws -- the shared
    /// preamble of every delete test below (each of which then dispatches
    /// `DeleteDialog`/`DeletePermanentDialog` with the cursor on `dir`'s
    /// sole entry, exercising `file_targets`' cursor fallback).
    fn focus_left_panel_at(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext, dir: &Path) {
        let left_table =
            workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
        navigate_panel_to(vcx, &left_table, dir.to_path_buf());
        focus_left_panel(workspace, vcx);
    }

    fn open_delete_dialog_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<DeleteDialogState> {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_some())
        });
        workspace
            .read_with(vcx, |ws, _| ws.delete_dialog.clone())
            .expect("the delete dialog must be open by now")
    }

    #[gpui::test]
    fn f8_opens_the_delete_dialog_in_trash_mode_by_default(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("doomed.txt"), b"bye").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);

                state.read_with(vcx, |state, _| {
                    assert!(
                        !state.permanent(),
                        "delete_default = trash with the trash enabled must start in trash mode"
                    );
                    assert_eq!(
                        state.title_text(),
                        "Move \u{201c}doomed.txt\u{201d} to trash?"
                    );
                    assert_eq!(
                        state.targets(),
                        &[crate::file_table::local_vpath(&dir.path().join("doomed.txt")).unwrap()],
                        "with nothing explicitly selected, the sole cursor-row entry is the target"
                    );
                    assert!(
                        state.non_empty_dir_names().is_empty(),
                        "a plain file target has no directory to warn about"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn f8_opens_the_delete_dialog_in_permanent_mode_when_configured(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("doomed.txt"), b"bye").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);

                state.read_with(vcx, |state, _| {
                    assert!(state.permanent());
                    assert_eq!(
                        state.title_text(),
                        "Delete \u{201c}doomed.txt\u{201d} permanently?"
                    );
                });
            },
        );
    }

    /// The most valuable delete test: real tempdirs, the real `LocalFs`,
    /// F8 to confirm, and -- through the real off-thread `plan_delete` ->
    /// `QueueManager::enqueue` -> `execute()` path, no shortcuts -- the
    /// file genuinely gone from disk.
    #[gpui::test]
    fn confirming_a_permanent_delete_actually_removes_the_file(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let victim = dir.path().join("doomed.txt");
                std::fs::write(&victim, b"bye").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let _state = open_delete_dialog_state(&workspace, vcx);

                vcx.dispatch_action(ConfirmDelete);
                wait_until(vcx, |vcx| {
                    !victim.exists() && workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none())
                });
            },
        );
    }

    // -- T-5.1.8: write-protected files ask before a permanent delete ----

    /// A directory holding a writable `free.txt` and a mode-0444
    /// `guarded.txt`, both selected in the left panel. Fails, saying so,
    /// when permission bits do not bind this process (root), where the
    /// prompt would never show.
    fn select_a_free_and_a_write_protected_file(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        dir: &Path,
    ) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let free = dir.join("free.txt");
        let guarded = dir.join("guarded.txt");
        std::fs::write(&free, b"free").unwrap();
        std::fs::write(&guarded, b"guarded").unwrap();
        std::fs::set_permissions(&guarded, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(
            std::fs::OpenOptions::new()
                .write(true)
                .open(&guarded)
                .is_err(),
            "this process can write a mode-0444 file (root?): run the tests as an ordinary user"
        );
        focus_left_panel_at(workspace, vcx, dir);
        vcx.dispatch_action(crate::file_table::SelectAll);
        let _ = vcx.update(|window, cx| window.draw(cx));
        (free, guarded)
    }

    fn wait_for_write_protected_prompt(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<DeleteDialogState> {
        let state = open_delete_dialog_state(workspace, vcx);
        wait_until(vcx, |vcx| {
            state.read_with(vcx, |s, _| s.write_protected_paths().is_some())
        });
        // No Enter that came with it is the answer.
        state.update_in(vcx, |s, window, cx| {
            assert!(s.confirm_for_test(window, cx).is_none(), "taken at once");
        });
        vcx.executor().advance_clock(Duration::from_millis(310));
        state
    }

    /// The prompt names only the write-protected file, focuses "Skip" by
    /// default, and Enter on it deletes the writable file and keeps the
    /// write-protected one; the job ends "completed with skips".
    #[gpui::test]
    fn a_write_protected_file_prompts_and_enter_skips_it(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let (free, guarded) =
                    select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let _ = open_delete_dialog_state(&workspace, vcx);
                vcx.dispatch_action(ConfirmDelete);
                let state = wait_for_write_protected_prompt(&workspace, vcx);
                state.read_with(vcx, |s, _| {
                    assert_eq!(
                        s.write_protected_paths().unwrap(),
                        &[crate::file_table::local_vpath(&guarded).unwrap()]
                    );
                    assert_eq!(
                        s.focused_write_protected_choice(),
                        Some(crate::delete_dialog::WriteProtectedChoice::Skip),
                        "the safe answer is the default"
                    );
                });
                assert!(free.exists(), "nothing is deleted while the prompt is open");

                vcx.dispatch_action(ConfirmDelete);
                wait_until(vcx, |vcx| {
                    !free.exists() && workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none())
                });
                let (queue, _, _) = queue_state_dir_and_handle(&workspace, vcx);
                let job_id = queue.snapshot()[0].id;
                assert_eq!(
                    wait_for_terminal(vcx, &queue, job_id),
                    JobOutcome::CompletedWithSkips
                );
                assert_eq!(std::fs::read(&guarded).unwrap(), b"guarded");
            },
        );
    }

    /// Alt+D, "delete them too": both files go.
    #[gpui::test]
    fn delete_too_removes_the_write_protected_file(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let (free, guarded) =
                    select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let _ = open_delete_dialog_state(&workspace, vcx);
                vcx.dispatch_action(ConfirmDelete);
                let _ = wait_for_write_protected_prompt(&workspace, vcx);

                vcx.dispatch_action(crate::delete_dialog::DeleteWriteProtectedToo);
                wait_until(vcx, |vcx| {
                    !free.exists()
                        && !guarded.exists()
                        && workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none())
                });
            },
        );
    }

    /// Tab moves from "Skip" to "Cancel"; Enter there closes the dialog
    /// and deletes nothing at all.
    #[gpui::test]
    fn cancelling_the_write_protected_prompt_deletes_nothing(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let (free, guarded) =
                    select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let _ = open_delete_dialog_state(&workspace, vcx);
                vcx.dispatch_action(ConfirmDelete);
                let state = wait_for_write_protected_prompt(&workspace, vcx);

                vcx.dispatch_action(crate::delete_dialog::DeleteDialogFocusNext);
                let _ = vcx.update(|window, cx| window.draw(cx));
                state.read_with(vcx, |s, _| {
                    assert_eq!(
                        s.focused_write_protected_choice(),
                        Some(crate::delete_dialog::WriteProtectedChoice::Cancel)
                    );
                });
                vcx.dispatch_action(ConfirmDelete);
                wait_until(vcx, |vcx| {
                    workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none())
                });
                let (queue, _, _) = queue_state_dir_and_handle(&workspace, vcx);
                assert!(queue.snapshot().is_empty(), "no job was enqueued");
                assert!(free.exists() && guarded.exists());
            },
        );
    }

    /// `confirm_delete = "never"` skips the confirmation, not this
    /// question: the dialog opens straight onto the prompt.
    #[gpui::test]
    fn confirm_delete_never_still_asks_about_write_protected_files(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "never", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let (free, guarded) =
                    select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let _ = wait_for_write_protected_prompt(&workspace, vcx);
                assert!(free.exists() && guarded.exists());

                vcx.dispatch_action(crate::delete_dialog::SkipWriteProtected);
                wait_until(vcx, |vcx| {
                    !free.exists() && workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none())
                });
                assert!(guarded.exists());
            },
        );
    }

    /// Ctrl+T after Enter changes nothing: the request was planned as a
    /// permanent delete, and the job that comes out of the prompt is one.
    #[gpui::test]
    fn ctrl_t_after_enter_cannot_turn_a_permanent_plan_into_a_trash_job(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let (free, guarded) =
                    select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);
                vcx.dispatch_action(ConfirmDelete);
                vcx.dispatch_action(ToggleTrashPermanent);
                state.read_with(vcx, |s, _| assert!(s.permanent()));
                let _ = wait_for_write_protected_prompt(&workspace, vcx);
                vcx.dispatch_action(ToggleTrashPermanent);
                state.read_with(vcx, |s, _| assert!(s.permanent()));

                vcx.dispatch_action(crate::delete_dialog::SkipWriteProtected);
                wait_until(vcx, |vcx| {
                    !free.exists() && workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none())
                });
                let (queue, _, _) = queue_state_dir_and_handle(&workspace, vcx);
                assert_eq!(
                    queue.snapshot()[0].kind,
                    JobKind::Delete { permanent: true }
                );
                assert!(guarded.exists());
            },
        );
    }

    /// Esc while the request is still running cancels it (the request then
    /// enqueues nothing: `delete_dialog::tests::a_cancelled_request_enqueues_nothing`),
    /// and so does closing the dialog any other way, by dropping it. Only
    /// the token is asserted: a one-file request may finish before Esc
    /// arrives, which is not a cancellation.
    #[gpui::test]
    fn closing_the_dialog_while_planning_cancels_the_request(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("doomed.txt"), b"bye").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                // Esc.
                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);
                let token = vcx
                    .update(|window, cx| state.update(cx, |s, cx| s.confirm_for_test(window, cx)))
                    .expect("Enter starts a request");
                vcx.dispatch_action(CancelDelete);
                assert!(token.is_cancelled());
                assert!(workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none()));
                drop(state);

                // A click outside the dialog: the workspace drops it. (A
                // fresh directory: the first request may have finished
                // before Esc, and then its file is gone.)
                let dir2 = tempfile::tempdir().unwrap();
                std::fs::write(dir2.path().join("doomed.txt"), b"bye").unwrap();
                focus_left_panel_at(&workspace, vcx, dir2.path());
                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);
                let token = vcx
                    .update(|window, cx| state.update(cx, |s, cx| s.confirm_for_test(window, cx)))
                    .expect("Enter starts a request");
                drop(state);
                vcx.update(|window, cx| {
                    workspace.update(cx, |ws, cx| ws.close_delete_dialog(window, cx))
                });
                vcx.run_until_parked();
                assert!(token.is_cancelled());
            },
        );
    }

    /// Shift+Del with the trash as the default: the prompt still asks, and
    /// the job is permanent.
    #[gpui::test]
    fn shift_delete_goes_through_the_write_protected_prompt(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let (free, guarded) =
                    select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeletePermanentDialog);
                let _ = open_delete_dialog_state(&workspace, vcx);
                vcx.dispatch_action(ConfirmDelete);
                let _ = wait_for_write_protected_prompt(&workspace, vcx);
                vcx.dispatch_action(ConfirmDelete);
                wait_until(vcx, |vcx| {
                    !free.exists() && workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none())
                });
                let (queue, _, _) = queue_state_dir_and_handle(&workspace, vcx);
                assert_eq!(
                    queue.snapshot()[0].kind,
                    JobKind::Delete { permanent: true }
                );
                assert!(guarded.exists());
            },
        );
    }

    /// Trashing is a rename: a write-protected file goes to the trash with
    /// the rest, and nothing asks.
    #[gpui::test]
    fn trashing_never_asks_about_write_protected_files(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let (free, guarded) =
                    select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);
                vcx.dispatch_action(ConfirmDelete);
                wait_until(vcx, |vcx| {
                    assert!(
                        state.read_with(vcx, |s, _| s.write_protected_paths().is_none()),
                        "trash mode must not ask"
                    );
                    !free.exists()
                        && !guarded.exists()
                        && workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none())
                });
            },
        );
    }

    /// `confirm_delete = "never"`, two delete requests in a row, both with
    /// a write-protected file: one prompt opens, the other request is
    /// dropped with a warning, and nothing is enqueued until answered.
    #[gpui::test]
    fn a_second_never_request_does_not_replace_an_open_prompt(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "never", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let (free, guarded) =
                    select_a_free_and_a_write_protected_file(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                vcx.dispatch_action(DeleteDialog);
                let state = wait_for_write_protected_prompt(&workspace, vcx);
                vcx.run_until_parked();
                let (queue, _, _) = queue_state_dir_and_handle(&workspace, vcx);
                assert!(queue.snapshot().is_empty());
                assert!(
                    workspace
                        .read_with(vcx, |ws, _| ws.delete_dialog.clone())
                        .is_some_and(|open| open == state),
                    "the first prompt stays"
                );
                assert!(free.exists() && guarded.exists());
            },
        );
    }

    /// The trash half of the same end-to-end path: the file must be gone
    /// from where it was *and* really present under
    /// `duet_config::paths::trash_files_dir()` -- resolved against the
    /// temporary `$XDG_DATA_HOME` `with_configured_workspace` installs, so
    /// this never touches the machine's own `~/.local/share/Trash`.
    #[gpui::test]
    fn confirming_a_trash_delete_moves_the_file_into_the_trash_directory(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let victim = dir.path().join("doomed.txt");
                std::fs::write(&victim, b"trash me").unwrap();
                let trashed = data_dir.join("Trash").join("files").join("doomed.txt");
                assert_eq!(
                    duet_config::paths::trash_files_dir().unwrap(),
                    data_dir.join("Trash").join("files"),
                    "the test's own expectation must match what the app resolves"
                );
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let _state = open_delete_dialog_state(&workspace, vcx);

                vcx.dispatch_action(ConfirmDelete);
                wait_until(vcx, |_vcx| trashed.is_file());
                assert!(!victim.exists(), "the original must be gone, not copied");
                assert_eq!(std::fs::read(&trashed).unwrap(), b"trash me");
            },
        );
    }

    #[gpui::test]
    fn escaping_the_delete_dialog_leaves_the_file_alone_and_restores_focus(
        cx: &mut TestAppContext,
    ) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let survivor = dir.path().join("keep.txt");
                std::fs::write(&survivor, b"still here").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let _state = open_delete_dialog_state(&workspace, vcx);

                vcx.dispatch_action(CancelDelete);
                let _ = vcx.update(|window, cx| window.draw(cx));

                workspace.read_with(vcx, |ws, _| assert!(ws.delete_dialog.is_none()));
                assert_eq!(std::fs::read(&survivor).unwrap(), b"still here");

                let left_handle = workspace
                    .read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
                vcx.update(|window, _cx| {
                    assert!(
                        left_handle.is_focused(window),
                        "cancelling must restore focus to the panel the delete started from"
                    );
                });
            },
        );
    }

    /// This task's own AC clause: "Shift+Del bypasses trash with an
    /// explicit confirmation" -- forced permanent even though
    /// `delete_default = "trash"`, and with no way back to trash from
    /// inside the dialog.
    #[gpui::test]
    fn shift_f8_forces_permanent_and_ctrl_t_cannot_undo_it(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("doomed.txt"), b"bye").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeletePermanentDialog);
                let state = open_delete_dialog_state(&workspace, vcx);
                state.read_with(vcx, |state, _| {
                    assert!(
                        state.permanent(),
                        "Shift+F8 must force permanent regardless of delete_default"
                    );
                });

                vcx.dispatch_action(ToggleTrashPermanent);
                let _ = vcx.update(|window, cx| window.draw(cx));
                state.read_with(vcx, |state, _| {
                    assert!(
                        state.permanent(),
                        "Ctrl+T must be a no-op once permanent was explicitly forced"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn ctrl_t_toggles_trash_and_permanent_in_the_ordinary_case(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("doomed.txt"), b"bye").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);
                state.read_with(vcx, |s, _| assert!(!s.permanent()));

                vcx.dispatch_action(ToggleTrashPermanent);
                let _ = vcx.update(|window, cx| window.draw(cx));
                state.read_with(vcx, |s, _| {
                    assert!(s.permanent());
                    assert_eq!(
                        s.title_text(),
                        "Delete \u{201c}doomed.txt\u{201d} permanently?"
                    );
                });

                vcx.dispatch_action(ToggleTrashPermanent);
                let _ = vcx.update(|window, cx| window.draw(cx));
                state.read_with(vcx, |s, _| {
                    assert!(!s.permanent());
                    assert_eq!(s.title_text(), "Move \u{201c}doomed.txt\u{201d} to trash?");
                });
            },
        );
    }

    #[gpui::test]
    fn confirm_delete_never_deletes_immediately_without_any_dialog(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "never", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let victim = dir.path().join("doomed.txt");
                std::fs::write(&victim, b"bye").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                wait_until(vcx, |vcx| {
                    assert!(
                        workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none()),
                        "confirm_delete = never must never construct a dialog"
                    );
                    !victim.exists()
                });
            },
        );
    }

    #[gpui::test]
    fn non_empty_dirs_policy_deletes_a_plain_file_without_confirming(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "non_empty_dirs", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let victim = dir.path().join("doomed.txt");
                std::fs::write(&victim, b"bye").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                wait_until(vcx, |vcx| {
                    assert!(
                        workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none()),
                        "a plain file needs no confirmation under the non_empty_dirs policy"
                    );
                    !victim.exists()
                });
            },
        );
    }

    /// The edge case that makes the `non_empty_dirs` policy meaningful at
    /// all: a genuinely *empty* directory must read as empty (no false
    /// positive) and go straight through with no dialog.
    #[gpui::test]
    fn non_empty_dirs_policy_deletes_an_empty_directory_without_confirming(
        cx: &mut TestAppContext,
    ) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "non_empty_dirs", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let victim = dir.path().join("hollow");
                std::fs::create_dir(&victim).unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                wait_until(vcx, |vcx| {
                    assert!(
                        workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none()),
                        "an empty directory needs no confirmation under the non_empty_dirs policy"
                    );
                    !victim.exists()
                });
            },
        );
    }

    /// The other half of the same policy, and this task's own
    /// "non-empty directory warning" AC clause: a directory with something
    /// in it *does* confirm, and the warning names it.
    #[gpui::test]
    fn non_empty_dirs_policy_confirms_and_names_a_non_empty_directory(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "non_empty_dirs", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let victim = dir.path().join("photos");
                std::fs::create_dir(&victim).unwrap();
                std::fs::write(victim.join("holiday.jpg"), b"jpeg").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);

                state.read_with(vcx, |state, _| {
                    assert_eq!(state.non_empty_dir_names(), &["photos".to_string()]);
                    let warning = state
                        .warning_text()
                        .expect("a non-empty directory target must render a warning");
                    assert!(warning.contains("photos"), "{warning}");
                });
                assert!(
                    victim.exists(),
                    "nothing may be deleted while the confirmation is still open"
                );
            },
        );
    }

    /// The `"always"` policy's own disclosed behaviour (see
    /// `Workspace::open_delete_dialog`'s doc comment): it doesn't need the
    /// non-empty answer to decide whether to confirm, but it still
    /// computes it so the warning isn't dead code under the shipped
    /// default configuration.
    #[gpui::test]
    fn the_always_policy_still_warns_about_a_non_empty_directory(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let victim = dir.path().join("photos");
                std::fs::create_dir(&victim).unwrap();
                std::fs::write(victim.join("holiday.jpg"), b"jpeg").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);
                state.read_with(vcx, |state, _| {
                    assert_eq!(state.non_empty_dir_names(), &["photos".to_string()]);
                });
            },
        );
    }

    /// The one delete test driven by real keystrokes rather than
    /// `dispatch_action`: proves `bind_workspace_keys`' own `"f8"`/
    /// `"shift-f8"` bindings actually resolve from a focused panel (the
    /// `"Workspace"` key context really is in the dispatch path), which a
    /// direct action dispatch would bypass entirely. Safe to simulate here
    /// -- the panel, not an `InputState`, holds focus, so this doesn't hit
    /// the upstream `shape_line` debug-assert `f5_copy_end_to_end`'s own
    /// comment documents.
    #[gpui::test]
    fn the_f8_and_shift_f8_keystrokes_really_open_the_dialog(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("doomed.txt"), b"bye").unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());

                vcx.simulate_keystrokes("f8");
                let state = open_delete_dialog_state(&workspace, vcx);
                state.read_with(vcx, |s, _| assert!(!s.permanent()));

                vcx.dispatch_action(CancelDelete);
                let _ = vcx.update(|window, cx| window.draw(cx));
                workspace.read_with(vcx, |ws, _| assert!(ws.delete_dialog.is_none()));

                vcx.simulate_keystrokes("shift-f8");
                let state = open_delete_dialog_state(&workspace, vcx);
                state.read_with(vcx, |s, _| {
                    assert!(
                        s.permanent(),
                        "Shift+F8 must reach the forced-permanent action, not plain F8's"
                    );
                });
            },
        );
    }

    // -- the two T-5.2.6 settings loaders ----------------------------------

    fn write_settings(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("settings.toml");
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn load_delete_default_permanent_reads_the_configured_target() {
        let dir = tempfile::tempdir().unwrap();
        let trash = write_settings(dir.path(), &delete_settings("trash", "always", true));
        assert!(!load_delete_default_permanent(&trash));

        let dir2 = tempfile::tempdir().unwrap();
        let permanent = write_settings(dir2.path(), &delete_settings("permanent", "always", true));
        assert!(load_delete_default_permanent(&permanent));
    }

    /// `docs/config-schema.md`: "when `trash.enabled == false`,
    /// `delete_default` cannot be `trash`" -- honored as a fallback to
    /// permanent, not as a hard error that would break deleting entirely.
    #[test]
    fn load_delete_default_permanent_falls_back_when_the_trash_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_settings(dir.path(), &delete_settings("trash", "always", false));
        assert!(load_delete_default_permanent(&path));
    }

    #[test]
    fn load_delete_default_permanent_defaults_to_trash_with_no_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!load_delete_default_permanent(
            &dir.path().join("absent.toml")
        ));
    }

    #[test]
    fn load_confirm_delete_policy_reads_the_configured_policy() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_settings(
            dir.path(),
            &delete_settings("trash", "non_empty_dirs", true),
        );
        assert_eq!(load_confirm_delete_policy(&path), "non_empty_dirs");
    }

    #[test]
    fn load_confirm_delete_policy_defaults_to_always_with_no_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            load_confirm_delete_policy(&dir.path().join("absent.toml")),
            "always"
        );
    }

    // -- T-5.2.7 mkdir / rename / symlink / hardlink -------------------------

    fn open_mkdir_dialog_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<MkdirDialogState> {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_some())
        });
        workspace
            .read_with(vcx, |ws, _| ws.mkdir_dialog.clone())
            .expect("the mkdir dialog must be open by now")
    }

    fn open_rename_dialog_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<RenameDialogState> {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.rename_dialog.is_some())
        });
        workspace
            .read_with(vcx, |ws, _| ws.rename_dialog.clone())
            .expect("the rename dialog must be open by now")
    }

    fn open_link_dialog_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<LinkDialogState> {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.link_dialog.is_some())
        });
        workspace
            .read_with(vcx, |ws, _| ws.link_dialog.clone())
            .expect("the link dialog must be open by now")
    }

    /// Confirms whichever of the three T-5.2.7 dialogs currently holds
    /// focus. Dispatches the resolved `duet_widgets::input::Enter` action
    /// rather than `simulate_keystrokes("enter")`, for exactly the reason
    /// `f5_copy_end_to_end_copies_a_real_file_to_the_other_panels_directory`
    /// documents at length: the latter drives GPUI's synthetic IME pipeline
    /// into an unrelated upstream panic against a focused, non-empty
    /// `InputState`. This still exercises the real `InputState::enter` ->
    /// `cx.emit(PressEnter)` -> `cx.subscribe_in` -> `confirm` path, with no
    /// shortcut through any dialog's own private methods.
    fn press_enter(vcx: &mut VisualTestContext) {
        vcx.dispatch_action(duet_widgets::input::Enter { secondary: false });
    }

    /// Escape, likewise dispatched as the already-bound
    /// `duet_widgets::input::Escape` action `InputState` lets bubble out of
    /// its own `"Input"` key context -- see `copy_move_dialog.rs`'s module
    /// doc comment for why no dialog here binds Escape itself.
    fn press_escape(vcx: &mut VisualTestContext) {
        vcx.dispatch_action(duet_widgets::input::Escape);
    }

    // -- F7 mkdir -------------------------------------------------------------

    #[gpui::test]
    fn f7_opens_the_mkdir_dialog_prefilled_with_the_current_directory(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("anything.txt"), b"x").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(MkdirDialog);
            let state = open_mkdir_dialog_state(&workspace, vcx);

            state.read_with(vcx, |state, cx| {
                assert_eq!(
                    state.destination_value(cx),
                    format!("{}/", dir.path().to_string_lossy()),
                    "F7 pre-fills the focused panel's own directory plus a trailing slash, so \
                     the user types only the new segment(s)"
                );
                assert!(
                    state.destination_cursor_at_end(cx),
                    "UAT: the cursor must start at the end of the pre-filled path, ready to \
                     type the new folder name, not at the very beginning"
                );
            });
        });
    }

    /// This task's own AC clause: "F7 supports creating nested paths in one
    /// go, as TC does." Real tempdir, real `LocalFs`, the real off-thread
    /// `plan_mkdir` -> `QueueManager::enqueue` -> `execute()` path; all
    /// three levels must exist on disk afterwards.
    #[gpui::test]
    fn confirming_f7_creates_a_whole_nested_path_in_one_go(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("anything.txt"), b"x").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(MkdirDialog);
            let state = open_mkdir_dialog_state(&workspace, vcx);

            let nested = dir.path().join("a/b/c");
            state.update_in(vcx, |state, window, cx| {
                state.set_destination_value(&nested.to_string_lossy(), window, cx);
            });
            press_enter(vcx);

            wait_until(vcx, |vcx| {
                nested.is_dir() && workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_none())
            });
            assert!(dir.path().join("a").is_dir());
            assert!(dir.path().join("a/b").is_dir());
        });
    }

    /// Confirming without typing anything past the pre-filled directory is
    /// a harmless no-op, not an error: `UnixPathBuf::new` strips the
    /// trailing slash, leaving the panel's already-existing directory, and
    /// `plan_mkdir`'s documented "already there is success" convention
    /// makes that a valid, zero-step plan. See `crate::mkdir_dialog`'s
    /// module doc comment.
    #[gpui::test]
    fn confirming_f7_with_nothing_typed_is_a_harmless_no_op(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("anything.txt"), b"x").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(MkdirDialog);
            let _state = open_mkdir_dialog_state(&workspace, vcx);

            press_enter(vcx);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.mkdir_dialog.is_none())
            });

            assert!(dir.path().is_dir(), "the directory itself must survive");
            assert!(
                dir.path().join("anything.txt").is_file(),
                "and so must everything in it"
            );
        });
    }

    #[gpui::test]
    fn escaping_the_mkdir_dialog_creates_nothing_and_restores_focus(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("anything.txt"), b"x").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(MkdirDialog);
            let state = open_mkdir_dialog_state(&workspace, vcx);
            let nested = dir.path().join("never-created");
            state.update_in(vcx, |state, window, cx| {
                state.set_destination_value(&nested.to_string_lossy(), window, cx);
            });

            press_escape(vcx);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| assert!(ws.mkdir_dialog.is_none()));
            assert!(!nested.exists(), "Escape must enqueue nothing at all");

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| {
                assert!(
                    left_handle.is_focused(window),
                    "cancelling must restore focus to the panel F7 was pressed in"
                );
            });
        });
    }

    // -- Shift+F6 rename in place ---------------------------------------------

    /// The whole name is there, and typing replaces what it is without its
    /// ending: not all endings of `a.tar.gz`, and all of a folder's name and
    /// of a dot file's. Marks are for other commands: this one is about the
    /// file under the cursor.
    #[gpui::test]
    fn shift_f6_selects_the_name_without_its_ending(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            for name in [
                "photo.jpg",
                "a.tar.gz",
                ".bashrc",
                "README",
                ".x.toml",
                "end.",
            ] {
                std::fs::write(dir.path().join(name), b"").unwrap();
            }
            std::fs::create_dir(dir.path().join("folder.d")).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table = left_active_table(&workspace, vcx);
            for marked in [false, true] {
                if marked {
                    vcx.simulate_keystrokes("home down insert insert");
                }
                for (name, typed) in [
                    ("photo.jpg", "~.jpg"),
                    ("a.tar.gz", "~.gz"),
                    (".bashrc", "~"),
                    ("README", "~"),
                    (".x.toml", "~.toml"),
                    ("end.", "~."),
                    ("folder.d", "~"),
                ] {
                    table.update(vcx, |t, cx| t.select_file_by_name(name, cx));
                    vcx.dispatch_action(RenameDialog);
                    let state = open_rename_dialog_state(&workspace, vcx);
                    state.read_with(vcx, |state, cx| {
                        assert_eq!(state.name_value(cx), name);
                        let path = dir.path().join(name);
                        assert_eq!(
                            state.source(),
                            &crate::file_table::local_vpath(&path).unwrap()
                        );
                    });
                    let _ = vcx.update(|window, cx| window.draw(cx));
                    vcx.simulate_input("~");
                    assert_eq!(state.read_with(vcx, |s, cx| s.name_value(cx)), typed);
                    press_escape(vcx);
                }
            }
        });
    }

    /// The ending can be edited like the rest, also to none.
    #[gpui::test]
    fn shift_f6_changes_an_ending(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("photo.jpeg"), b"jpeg").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            for (keys, now) in [
                ("end backspace backspace backspace backspace", "photo.png"),
                ("end backspace backspace backspace backspace", "photo"),
            ] {
                vcx.dispatch_action(RenameDialog);
                open_rename_dialog_state(&workspace, vcx);
                let _ = vcx.update(|window, cx| window.draw(cx));
                vcx.simulate_keystrokes(keys);
                if now == "photo.png" {
                    vcx.simulate_input("png");
                }
                press_enter(vcx);
                wait_until(vcx, |vcx| {
                    dir.path().join(now).is_file()
                        && workspace.read_with(vcx, |ws, _| ws.rename_dialog.is_none())
                });
                let table = left_active_table(&workspace, vcx);
                wait_until(vcx, |vcx| table_names(vcx, &table) == [now]);
            }
        });
    }

    /// The end-to-end half: a real rename on real disk, through the real
    /// off-thread `plan_rename_in_place` -> `QueueManager::enqueue` ->
    /// `execute()` path.
    #[gpui::test]
    fn confirming_a_rename_renames_the_file(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let before = dir.path().join("photo.jpg");
            let after = dir.path().join("holiday.jpg");
            std::fs::write(&before, b"jpeg bytes").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(RenameDialog);
            let state = open_rename_dialog_state(&workspace, vcx);
            state.update_in(vcx, |state, window, cx| {
                state.set_name_value("holiday.jpg", window, cx);
            });
            press_enter(vcx);

            wait_until(vcx, |vcx| {
                after.is_file() && workspace.read_with(vcx, |ws, _| ws.rename_dialog.is_none())
            });
            assert!(!before.exists(), "the original name must be gone");
            assert_eq!(std::fs::read(&after).unwrap(), b"jpeg bytes");
        });
    }

    #[gpui::test]
    fn escaping_the_rename_dialog_keeps_the_original_name_and_restores_focus(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join("keep.txt");
            std::fs::write(&original, b"unchanged").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(RenameDialog);
            let state = open_rename_dialog_state(&workspace, vcx);
            state.update_in(vcx, |state, window, cx| {
                state.set_name_value("renamed.txt", window, cx);
            });

            press_escape(vcx);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| assert!(ws.rename_dialog.is_none()));
            assert_eq!(std::fs::read(&original).unwrap(), b"unchanged");
            assert!(!dir.path().join("renamed.txt").exists());

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| {
                assert!(
                    left_handle.is_focused(window),
                    "cancelling must restore focus to the panel Shift+F6 was pressed in"
                );
            });
        });
    }

    /// An empty listing has no cursor entry, so there is nothing to rename
    /// -- a no-op with an explanatory toast, not a dialog on nothing.
    #[gpui::test]
    fn shift_f6_in_an_empty_directory_opens_nothing(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(RenameDialog);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| assert!(ws.rename_dialog.is_none()));
        });
    }

    // -- Ctrl+Shift+S symlink / Ctrl+Shift+H hardlink -------------------------

    /// Points the right panel at `dest_dir` and the left at `source_dir`,
    /// focusing the left -- the preamble both link commands need, since the
    /// new link's path defaults to the *other* panel's directory.
    fn focus_left_with_right_panel_at(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        source_dir: &Path,
        dest_dir: &Path,
    ) {
        let right_table =
            workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
        navigate_panel_to(vcx, &right_table, dest_dir.to_path_buf());
        focus_left_panel_at(workspace, vcx, source_dir);
    }

    #[gpui::test]
    fn ctrl_shift_s_defaults_the_link_path_to_the_other_panels_directory(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            std::fs::write(source_dir.path().join("target.txt"), b"real file").unwrap();
            focus_left_with_right_panel_at(&workspace, vcx, source_dir.path(), dest_dir.path());

            vcx.dispatch_action(SymlinkDialog);
            let state = open_link_dialog_state(&workspace, vcx);

            state.read_with(vcx, |state, cx| {
                assert_eq!(state.kind(), LinkKind::Symlink);
                assert_eq!(
                    state.source(),
                    &crate::file_table::local_vpath(&source_dir.path().join("target.txt")).unwrap()
                );
                assert_eq!(
                    state.link_path_value(cx),
                    dest_dir
                        .path()
                        .join("target.txt")
                        .to_string_lossy()
                        .into_owned(),
                    "the new link defaults into the other panel's directory under the same name, \
                     matching F5/F6's own destination convention"
                );
                assert!(
                    state.link_path_cursor_at_end(cx),
                    "UAT: the cursor must start at the end of the pre-filled link path, not at \
                     the very beginning"
                );
            });
        });
    }

    /// The end-to-end symlink: a real link on real disk whose
    /// `std::fs::read_link` is exactly the source's own absolute path (a
    /// plain path, not `VPath`'s `file://` URI `Display` form -- see
    /// `crate::link_dialog`'s module doc comment).
    #[gpui::test]
    fn confirming_a_symlink_creates_a_real_link_pointing_at_the_source(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            let source = source_dir.path().join("target.txt");
            std::fs::write(&source, b"real file").unwrap();
            focus_left_with_right_panel_at(&workspace, vcx, source_dir.path(), dest_dir.path());

            vcx.dispatch_action(SymlinkDialog);
            let _state = open_link_dialog_state(&workspace, vcx);
            press_enter(vcx);

            let link = dest_dir.path().join("target.txt");
            wait_until(vcx, |vcx| {
                std::fs::symlink_metadata(&link).is_ok()
                    && workspace.read_with(vcx, |ws, _| ws.link_dialog.is_none())
            });

            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "lstat must report a symlink -- metadata() would follow it"
            );
            assert_eq!(
                std::fs::read_link(&link).unwrap(),
                source,
                "the target stored in the link is the source's plain absolute path"
            );
            assert_eq!(
                std::fs::read(&link).unwrap(),
                b"real file",
                "and following it must reach the real content"
            );
        });
    }

    #[gpui::test]
    fn escaping_the_symlink_dialog_creates_nothing(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            std::fs::write(source_dir.path().join("target.txt"), b"real file").unwrap();
            focus_left_with_right_panel_at(&workspace, vcx, source_dir.path(), dest_dir.path());

            vcx.dispatch_action(SymlinkDialog);
            let _state = open_link_dialog_state(&workspace, vcx);

            press_escape(vcx);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| assert!(ws.link_dialog.is_none()));
            assert!(
                std::fs::symlink_metadata(dest_dir.path().join("target.txt")).is_err(),
                "Escape must enqueue nothing at all"
            );

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| assert!(left_handle.is_focused(window)));
        });
    }

    #[gpui::test]
    fn ctrl_shift_h_opens_the_hardlink_dialog_on_the_cursor_entry(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            std::fs::write(source_dir.path().join("target.txt"), b"real file").unwrap();
            focus_left_with_right_panel_at(&workspace, vcx, source_dir.path(), dest_dir.path());

            vcx.dispatch_action(HardlinkDialog);
            let state = open_link_dialog_state(&workspace, vcx);

            state.read_with(vcx, |state, cx| {
                assert_eq!(state.kind(), LinkKind::Hardlink);
                assert_eq!(
                    state.link_path_value(cx),
                    dest_dir
                        .path()
                        .join("target.txt")
                        .to_string_lossy()
                        .into_owned()
                );
            });
        });
    }

    /// The end-to-end hardlink: both names resolving to the same inode with
    /// `nlink == 2`, the same assertions `duet-ops`' own
    /// `hardlink_creates_a_second_name_for_the_same_inode` makes about the
    /// planner, now made about the whole UI path. The link is deliberately
    /// created *inside the source directory* rather than the other panel's:
    /// a hardlink cannot cross filesystems, and two independent `TempDir`s
    /// are not guaranteed to share one.
    #[gpui::test]
    fn confirming_a_hardlink_creates_a_second_name_for_the_same_inode(cx: &mut TestAppContext) {
        use std::os::unix::fs::MetadataExt as _;

        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            let source = source_dir.path().join("target.txt");
            std::fs::write(&source, b"shared content").unwrap();
            focus_left_with_right_panel_at(&workspace, vcx, source_dir.path(), dest_dir.path());

            vcx.dispatch_action(HardlinkDialog);
            let state = open_link_dialog_state(&workspace, vcx);
            let link = source_dir.path().join("alias.txt");
            state.update_in(vcx, |state, window, cx| {
                state.set_link_path_value(&link.to_string_lossy(), window, cx);
            });
            press_enter(vcx);

            wait_until(vcx, |vcx| {
                link.is_file() && workspace.read_with(vcx, |ws, _| ws.link_dialog.is_none())
            });

            let source_meta = std::fs::metadata(&source).unwrap();
            let link_meta = std::fs::metadata(&link).unwrap();
            assert_eq!(
                source_meta.ino(),
                link_meta.ino(),
                "both names must resolve to the same inode"
            );
            assert_eq!(source_meta.nlink(), 2);

            std::fs::write(&source, b"changed").unwrap();
            assert_eq!(
                std::fs::read(&link).unwrap(),
                b"changed",
                "a write through either name must be visible through the other"
            );
        });
    }

    #[gpui::test]
    fn escaping_the_hardlink_dialog_creates_nothing(cx: &mut TestAppContext) {
        use std::os::unix::fs::MetadataExt as _;

        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            std::fs::write(source_dir.path().join("target.txt"), b"real file").unwrap();
            focus_left_with_right_panel_at(&workspace, vcx, source_dir.path(), dest_dir.path());

            vcx.dispatch_action(HardlinkDialog);
            let state = open_link_dialog_state(&workspace, vcx);
            let link = source_dir.path().join("alias.txt");
            state.update_in(vcx, |state, window, cx| {
                state.set_link_path_value(&link.to_string_lossy(), window, cx);
            });

            press_escape(vcx);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| assert!(ws.link_dialog.is_none()));
            assert!(!link.exists(), "Escape must enqueue nothing at all");
            assert_eq!(
                std::fs::metadata(source_dir.path().join("target.txt"))
                    .unwrap()
                    .nlink(),
                1,
                "the source must still have exactly one name"
            );
        });
    }

    // -- T-5.2.8 Ctrl+A attributes / permissions -------------------------------

    fn open_attributes_dialog_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<AttributesDialogState> {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.attributes_dialog.is_some())
        });
        workspace
            .read_with(vcx, |ws, _| ws.attributes_dialog.clone())
            .expect("the attributes dialog must be open by now")
    }

    fn mode_of(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
    }

    fn chmod(p: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// `Ctrl+A` opens Change Attributes -- **not** select-all
    /// (`docs/keymap-tc.csv` row 16's own "single most-cited keybinding
    /// 'gotcha' in TC" note). Driven by a real keystroke rather than
    /// `dispatch_action`, so this actually proves `bind_workspace_keys`'
    /// `"ctrl-a"` binding resolves from a focused panel; safe to simulate
    /// here for the same reason `the_f8_and_shift_f8_keystrokes_really_open
    /// _the_dialog` is (a panel, not an `InputState`, holds focus at the
    /// moment the keystroke lands).
    #[gpui::test]
    fn ctrl_a_opens_the_attributes_dialog_prefilled_with_the_entrys_real_mode(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("subject.txt");
            std::fs::write(&file, b"x").unwrap();
            chmod(&file, 0o640);
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.simulate_keystrokes("ctrl-a");
            let state = open_attributes_dialog_state(&workspace, vcx);

            state.read_with(vcx, |state, cx| {
                assert_eq!(
                    state.targets(),
                    &[crate::file_table::local_vpath(&file).unwrap()],
                    "with nothing selected, Ctrl+A falls back to the cursor entry"
                );
                assert_eq!(
                    state.mode_octal_value(cx),
                    "640",
                    "the octal field opens showing the file's real current mode"
                );
                assert_eq!(
                    state.mode_symbolic_value(cx),
                    "rw-r-----",
                    "and the symbolic field shows exactly the same bits"
                );
                assert!(
                    !state.recursive(),
                    "recursive apply starts off -- it is the more destructive choice"
                );
            });
        });
    }

    /// This task's AC, verbatim: "octal and symbolic entry agree." Driven
    /// through the real `InputState::set_value` -> `InputEvent::Change` ->
    /// `cx.subscribe_in` path, not by calling the sync method directly.
    #[gpui::test]
    fn typing_in_either_mode_field_live_updates_the_other(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("subject.txt");
            std::fs::write(&file, b"x").unwrap();
            chmod(&file, 0o600);
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(AttributesDialog);
            let state = open_attributes_dialog_state(&workspace, vcx);

            // Octal -> symbolic.
            state.update_in(vcx, |state, window, cx| {
                state.set_mode_octal_value("644", window, cx);
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            state.read_with(vcx, |state, cx| {
                assert_eq!(state.mode_symbolic_value(cx), "rw-r--r--");
                assert_eq!(state.mode_octal_value(cx), "644", "and stays put itself");
            });

            // Symbolic -> octal, including a special bit, which must come
            // back as the four-digit rendering.
            state.update_in(vcx, |state, window, cx| {
                state.set_mode_symbolic_value("rwsr-xr-x", window, cx);
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            state.read_with(vcx, |state, cx| {
                assert_eq!(state.mode_octal_value(cx), "4755");
                assert_eq!(state.mode_symbolic_value(cx), "rwsr-xr-x");
            });

            // Garbage in one field must leave the other alone rather than
            // propagating nonsense.
            state.update_in(vcx, |state, window, cx| {
                state.set_mode_octal_value("99z", window, cx);
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            state.read_with(vcx, |state, cx| {
                assert_eq!(
                    state.mode_symbolic_value(cx),
                    "rwsr-xr-x",
                    "an unparseable octal value must not blank or corrupt the symbolic field"
                );
            });

            // Clearing one field *does* propagate -- both must agree that
            // the mode is being left unchanged.
            state.update_in(vcx, |state, window, cx| {
                state.set_mode_octal_value("", window, cx);
            });
            let _ = vcx.update(|window, cx| window.draw(cx));
            state.read_with(vcx, |state, cx| {
                assert_eq!(state.mode_symbolic_value(cx), "");
            });
        });
    }

    /// End-to-end, non-recursive: a real mode change on real disk through
    /// the real off-thread `plan_attributes` -> `QueueManager::enqueue` ->
    /// `execute()` path, asserted with a real `stat`.
    #[gpui::test]
    fn confirming_a_mode_change_changes_exactly_that_file_on_disk(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let subject = dir.path().join("a-subject.txt");
            let bystander = dir.path().join("z-bystander.txt");
            std::fs::write(&subject, b"x").unwrap();
            std::fs::write(&bystander, b"y").unwrap();
            chmod(&subject, 0o600);
            chmod(&bystander, 0o600);
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(AttributesDialog);
            let state = open_attributes_dialog_state(&workspace, vcx);
            state.update_in(vcx, |state, window, cx| {
                state.set_mode_octal_value("754", window, cx);
            });
            press_enter(vcx);

            wait_until(vcx, |vcx| {
                mode_of(&subject) == 0o754
                    && workspace.read_with(vcx, |ws, _| ws.attributes_dialog.is_none())
            });
            assert_eq!(
                mode_of(&bystander),
                0o600,
                "only the cursor entry was targeted -- the other file must be untouched"
            );
        });
    }

    /// The AC's other half: "recursive apply runs through the operation
    /// queue, not synchronously." The toggle is dispatched as its real
    /// `ToggleRecursiveApply` action (`Ctrl+R` inside the dialog's own key
    /// context); everything beneath the directory must end up changed, at
    /// every depth.
    #[gpui::test]
    fn confirming_a_recursive_mode_change_reaches_every_entry_beneath_the_directory(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("tree");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("top.txt"), b"x").unwrap();
            std::fs::create_dir(root.join("sub")).unwrap();
            std::fs::write(root.join("sub/deep.txt"), b"x").unwrap();
            let everything = [
                root.clone(),
                root.join("top.txt"),
                root.join("sub"),
                root.join("sub/deep.txt"),
            ];
            for p in &everything {
                chmod(p, 0o700);
            }
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(AttributesDialog);
            let state = open_attributes_dialog_state(&workspace, vcx);
            vcx.dispatch_action(ToggleRecursiveApply);
            state.read_with(vcx, |state, _| {
                assert!(state.recursive(), "Ctrl+R must have flipped the toggle on");
            });
            state.update_in(vcx, |state, window, cx| {
                state.set_mode_octal_value("755", window, cx);
            });
            press_enter(vcx);

            wait_until(vcx, |vcx| {
                everything.iter().all(|p| mode_of(p) == 0o755)
                    && workspace.read_with(vcx, |ws, _| ws.attributes_dialog.is_none())
            });
        });
    }

    /// Without the toggle, the very same directory target must leave its
    /// contents alone -- the other side of the recursive test above.
    #[gpui::test]
    fn confirming_without_the_recursive_toggle_leaves_the_contents_alone(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("tree");
            std::fs::create_dir(&root).unwrap();
            let inside = root.join("inside.txt");
            std::fs::write(&inside, b"x").unwrap();
            chmod(&root, 0o700);
            chmod(&inside, 0o600);
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(AttributesDialog);
            let state = open_attributes_dialog_state(&workspace, vcx);
            state.update_in(vcx, |state, window, cx| {
                state.set_mode_octal_value("755", window, cx);
            });
            press_enter(vcx);

            wait_until(vcx, |vcx| {
                mode_of(&root) == 0o755
                    && workspace.read_with(vcx, |ws, _| ws.attributes_dialog.is_none())
            });
            assert_eq!(
                mode_of(&inside),
                0o600,
                "recursive apply is off by default -- the contents must be untouched"
            );
        });
    }

    /// The timestamp-editing half of the AC, read back through a real
    /// `stat` on real disk.
    #[gpui::test]
    fn confirming_a_timestamp_change_is_readable_back_from_disk(cx: &mut TestAppContext) {
        use std::os::unix::fs::MetadataExt as _;

        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("dated.txt");
            std::fs::write(&file, b"x").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(AttributesDialog);
            let state = open_attributes_dialog_state(&workspace, vcx);

            // The dialog opens pre-filled with the file's real mtime, in
            // exactly the format the panel's own Date column uses.
            let current_mtime = std::fs::metadata(&file).unwrap().mtime();
            state.read_with(vcx, |state, cx| {
                let mut expected = String::new();
                crate::file_table::write_date(&mut expected, current_mtime);
                assert_eq!(state.modified_value(cx), expected);
            });

            state.update_in(vcx, |state, window, cx| {
                state.set_modified_value("2001-02-03 04:05", window, cx);
            });
            press_enter(vcx);

            // 2001-02-03 04:05:00 UTC.
            let expected_secs = 981_173_100i64;
            wait_until(vcx, |vcx| {
                std::fs::metadata(&file).unwrap().mtime() == expected_secs
                    && workspace.read_with(vcx, |ws, _| ws.attributes_dialog.is_none())
            });
        });
    }

    /// With more than one target there is no single "current value" to
    /// show, so both mode fields (and both timestamp fields) open blank --
    /// and a blank field means "leave unchanged", so confirming without
    /// typing anything must enqueue nothing at all.
    #[gpui::test]
    fn a_multi_selection_opens_blank_and_confirming_it_untouched_enqueues_nothing(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let a = dir.path().join("a.txt");
            let b = dir.path().join("b.txt");
            std::fs::write(&a, b"x").unwrap();
            std::fs::write(&b, b"y").unwrap();
            chmod(&a, 0o600);
            chmod(&b, 0o640);
            focus_left_panel_at(&workspace, vcx, dir.path());

            // Ctrl++ in this app, not Ctrl+A -- which is the whole point of
            // the TC binding this dialog is behind.
            vcx.dispatch_action(crate::file_table::SelectAll);
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.dispatch_action(AttributesDialog);
            let state = open_attributes_dialog_state(&workspace, vcx);
            state.read_with(vcx, |state, cx| {
                assert_eq!(state.targets().len(), 2, "both selected entries");
                assert_eq!(
                    state.mode_octal_value(cx),
                    "",
                    "two entries with different modes have no single value to pre-fill"
                );
                assert_eq!(state.mode_symbolic_value(cx), "");
                assert_eq!(state.modified_value(cx), "");
            });

            press_enter(vcx);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.attributes_dialog.is_none())
            });

            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.queue.snapshot().is_empty(),
                    "an entirely blank form is a no-op close, not an enqueued job"
                );
            });
            assert_eq!(mode_of(&a), 0o600, "and nothing on disk changed");
            assert_eq!(mode_of(&b), 0o640);
        });
    }

    #[gpui::test]
    fn escaping_the_attributes_dialog_changes_nothing_and_restores_focus(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("subject.txt");
            std::fs::write(&file, b"x").unwrap();
            chmod(&file, 0o600);
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(AttributesDialog);
            let state = open_attributes_dialog_state(&workspace, vcx);
            state.update_in(vcx, |state, window, cx| {
                state.set_mode_octal_value("777", window, cx);
            });

            press_escape(vcx);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| {
                assert!(ws.attributes_dialog.is_none());
                assert!(
                    ws.queue.snapshot().is_empty(),
                    "Escape must enqueue nothing at all"
                );
            });
            assert_eq!(mode_of(&file), 0o600, "the mode on disk must be unchanged");

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| {
                assert!(
                    left_handle.is_focused(window),
                    "cancelling must restore focus to the panel Ctrl+A was pressed in"
                );
            });
        });
    }

    /// An empty listing has no selection and no cursor entry, so there is
    /// nothing to change attributes on -- a no-op with a toast, not a
    /// dialog on nothing.
    #[gpui::test]
    fn ctrl_a_in_an_empty_directory_opens_nothing(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(AttributesDialog);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| assert!(ws.attributes_dialog.is_none()));
        });
    }

    // -- T-5.2.4 error/skip report + re-run failed ----------------------------

    /// Plans and enqueues a real permanent-delete job against the real
    /// `LocalFs`, exactly the way `Workspace::start_delete_job` does, and
    /// returns its `JobId`. Same shape as [`enqueue_slow_copy`] right
    /// above -- the plan runs on the ops runtime, and the caller gets the
    /// id back synchronously so it has something to wait on.
    ///
    /// Deliberately enqueued with no `ConflictResolver` (matching
    /// `delete_dialog::spawn_delete_job`'s own `None`), so any conflict
    /// falls through to `PlanOptions::default_conflict` rather than
    /// blocking an executor thread on a dialog no test is driving.
    fn enqueue_permanent_delete(
        tokio_handle: &tokio::runtime::Handle,
        queue: Arc<QueueManager>,
        targets: Vec<VPath>,
        state_dir: PathBuf,
    ) -> duet_ops::JobId {
        let (tx, rx) = std::sync::mpsc::channel();
        tokio_handle.spawn(async move {
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            let cancel = duet_ops::CancelToken::new();
            let plan = duet_ops::plan_delete(
                fs.as_ref(),
                &targets,
                duet_ops::DeleteMode::Permanent,
                duet_ops::PlanOptions::default(),
                &cancel,
            )
            .await
            .expect("plan_delete over real tempdirs must succeed");
            let id = queue.enqueue(
                JobKind::Delete { permanent: true },
                plan,
                0,
                fs,
                state_dir,
                1,
                None,
            );
            let _ = tx.send(id);
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("plan_delete + enqueue must complete quickly")
    }

    /// The copy counterpart of [`enqueue_permanent_delete`]: a real
    /// `plan_copy` of `sources` into `dst` against the real, un-slowed
    /// `LocalFs`. With no resolver and `PlanOptions::default()`
    /// (`ConflictPolicy::Skip`), a destination that already exists makes
    /// the job end `CompletedWithSkips` with a real `SkipEntry` -- which
    /// is exactly the second half of what T-5.2.4's report has to show.
    fn enqueue_copy(
        tokio_handle: &tokio::runtime::Handle,
        queue: Arc<QueueManager>,
        sources: Vec<VPath>,
        dst: VPath,
        state_dir: PathBuf,
    ) -> duet_ops::JobId {
        let (tx, rx) = std::sync::mpsc::channel();
        tokio_handle.spawn(async move {
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            let cancel = duet_ops::CancelToken::new();
            let plan = duet_ops::plan_copy(
                fs.as_ref(),
                &sources,
                &dst,
                duet_ops::PlanOptions::default(),
                &cancel,
            )
            .await
            .expect("plan_copy over real tempdirs must succeed");
            let id = queue.enqueue(JobKind::Copy, plan, 0, fs, state_dir, 1, None);
            let _ = tx.send(id);
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("plan_copy + enqueue must complete quickly")
    }

    fn queue_state_dir_and_handle(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> (Arc<QueueManager>, PathBuf, tokio::runtime::Handle) {
        workspace.read_with(vcx, |ws, _| {
            (
                ws.queue.clone(),
                ws.state_dir
                    .clone()
                    .expect("test env always resolves a state dir"),
                ws.tokio_handle.clone(),
            )
        })
    }

    /// A directory whose write bit is off, holding `count` files: removing
    /// anything inside it fails with `EACCES` regardless of the files' own
    /// modes, which is `duet_ops::deleter`'s own
    /// `a_permission_denied_removal_surfaces_as_a_real_failure` setup and
    /// the most direct way to get a genuinely `Failed` job with real
    /// `StepFailure`s out of the real executor.
    ///
    /// Returns the locked directory and the paths inside it. **Every
    /// caller must `unlock_dir` before its `TempDir` drops**, or the
    /// cleanup itself fails for the same reason the job did.
    fn locked_dir_with_files(root: &Path, count: usize) -> (PathBuf, Vec<PathBuf>) {
        use std::os::unix::fs::PermissionsExt as _;
        let locked = root.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let files: Vec<PathBuf> = (0..count)
            .map(|i| {
                let path = locked.join(format!("doomed{i}.txt"));
                std::fs::write(&path, b"bye").unwrap();
                path
            })
            .collect();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        (locked, files)
    }

    fn unlock_dir(dir: &Path) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn wait_for_terminal(
        vcx: &mut VisualTestContext,
        queue: &QueueManager,
        job_id: duet_ops::JobId,
    ) -> JobOutcome {
        wait_until(vcx, |_vcx| {
            matches!(
                queue.job(job_id).map(|j| j.state),
                Some(JobState::Terminal { .. })
            )
        });
        match queue
            .job(job_id)
            .expect("the job must still be listed")
            .state
        {
            JobState::Terminal { outcome, .. } => outcome,
            other => panic!("expected a terminal job, got {other:?}"),
        }
    }

    /// Opens the operation manager on a queue holding exactly one job (so
    /// the cursor's default row 0 is unambiguously that job) and drills
    /// into its report with the real `OperationManagerOpenReport` action.
    fn open_report_via_the_manager(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        job_id: duet_ops::JobId,
    ) {
        focus_left_panel(workspace, vcx);
        vcx.dispatch_action(OpenOperationManager);
        let _ = vcx.update(|window, cx| window.draw(cx));
        let manager = workspace
            .read_with(vcx, |ws, _| ws.operation_manager.clone())
            .expect("Ctrl+O must open the manager");
        wait_until(vcx, |vcx| {
            manager.read_with(vcx, |m, _| {
                m.jobs_for_test().first().map(|j| j.id) == Some(job_id)
            })
        });
        vcx.dispatch_action(OperationManagerOpenReport);
        let _ = vcx.update(|window, cx| window.draw(cx));
    }

    fn job_report_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<JobReportDialogState> {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.job_report_dialog.is_some())
        });
        workspace
            .read_with(vcx, |ws, _| ws.job_report_dialog.clone())
            .expect("the report dialog must be open by now")
    }

    /// This task's own AC, as literally as a test can state it: a job that
    /// fails on *every* one of its targets ends with **one** list holding
    /// every failure, not one dialog each. Real tempdirs, the real
    /// `LocalFs`, the real `plan_delete` -> `QueueManager::enqueue` ->
    /// `execute()` path, and the report read straight off the real job.
    #[gpui::test]
    fn a_job_that_fails_on_every_target_ends_with_one_actionable_list(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let (locked, files) = locked_dir_with_files(dir.path(), 5);
            let (queue, state_dir, tokio_handle) = queue_state_dir_and_handle(&workspace, vcx);

            let targets: Vec<VPath> = files
                .iter()
                .map(|p| crate::file_table::local_vpath(p).unwrap())
                .collect();
            let job_id = enqueue_permanent_delete(&tokio_handle, queue.clone(), targets, state_dir);

            let outcome = wait_for_terminal(vcx, &queue, job_id);
            assert_eq!(
                outcome,
                JobOutcome::Failed,
                "a delete denied on every target must end Failed"
            );

            open_report_via_the_manager(&workspace, vcx, job_id);
            let state = job_report_state(&workspace, vcx);

            state.read_with(vcx, |state, _| {
                assert_eq!(
                    state.title_text(),
                    "Delete (permanent) \u{2014} 5 errors",
                    "one headline for the whole job, not one per failure"
                );
                let lines = state.error_lines();
                assert_eq!(lines.len(), 5, "every failure gets its own row: {lines:?}");
                for (file, line) in files.iter().zip(&lines) {
                    assert!(
                        line.contains(&file.to_string_lossy().to_string()),
                        "each row must name its own path: {line}"
                    );
                    assert!(
                        line.contains("permission denied"),
                        "and classify it: {line}"
                    );
                }
                assert!(state.skip_lines().is_empty());
                assert_eq!(state.kind(), JobKind::Delete { permanent: true });
            });

            // Opening the report replaces the manager -- the disclosed
            // judgment call in `job_report_dialog`'s module doc comment.
            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.operation_manager.is_none(),
                    "drilling into the report closes the manager it came from"
                );
            });

            unlock_dir(&locked);
        });
    }

    /// The skip half of the same view: a copy whose destination already
    /// exists ends `CompletedWithSkips` under `PlanOptions::default()`'s
    /// `ConflictPolicy::Skip`, and the report lists the skipped path and
    /// the executor's own reason -- not an error row.
    #[gpui::test]
    fn a_job_that_skipped_work_reports_the_skips_not_errors(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let source_dir = tempfile::tempdir().unwrap();
            let dest_dir = tempfile::tempdir().unwrap();
            let source = source_dir.path().join("a.txt");
            std::fs::write(&source, b"new").unwrap();
            std::fs::write(dest_dir.path().join("a.txt"), b"already here").unwrap();
            let (queue, state_dir, tokio_handle) = queue_state_dir_and_handle(&workspace, vcx);

            let job_id = enqueue_copy(
                &tokio_handle,
                queue.clone(),
                vec![crate::file_table::local_vpath(&source).unwrap()],
                crate::file_table::local_vpath(dest_dir.path()).unwrap(),
                state_dir,
            );

            assert_eq!(
                wait_for_terminal(vcx, &queue, job_id),
                JobOutcome::CompletedWithSkips
            );

            open_report_via_the_manager(&workspace, vcx, job_id);
            let state = job_report_state(&workspace, vcx);

            state.read_with(vcx, |state, _| {
                assert_eq!(state.title_text(), "Copy \u{2014} 1 skipped");
                assert!(state.error_lines().is_empty());
                let skips = state.skip_lines();
                assert_eq!(skips.len(), 1, "{skips:?}");
                assert!(
                    skips[0].contains("a.txt"),
                    "the skipped row must name the path: {}",
                    skips[0]
                );
            });

            assert_eq!(
                std::fs::read(dest_dir.path().join("a.txt")).unwrap(),
                b"already here",
                "a skip really did leave the destination alone"
            );
        });
    }

    /// The gate: a job that finished cleanly has nothing to report, so
    /// Enter on its row is a silent no-op and the manager stays put --
    /// `docs/commands.md`'s own `job.has_errors` predicate, enforced.
    #[gpui::test]
    fn a_cleanly_completed_job_has_no_report_to_open(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let victim = dir.path().join("doomed.txt");
            std::fs::write(&victim, b"bye").unwrap();
            let (queue, state_dir, tokio_handle) = queue_state_dir_and_handle(&workspace, vcx);

            let job_id = enqueue_permanent_delete(
                &tokio_handle,
                queue.clone(),
                vec![crate::file_table::local_vpath(&victim).unwrap()],
                state_dir,
            );
            assert_eq!(
                wait_for_terminal(vcx, &queue, job_id),
                JobOutcome::Completed
            );

            open_report_via_the_manager(&workspace, vcx, job_id);

            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.job_report_dialog.is_none(),
                    "there is nothing to show, so Enter must do nothing at all"
                );
                assert!(
                    ws.operation_manager.is_some(),
                    "and the manager the keystroke was aimed at must stay open"
                );
            });
        });
    }

    /// The other half of the AC's "actionable": re-running from the report
    /// genuinely re-attempts the failed work, and -- with the permission
    /// that caused the failure restored first -- genuinely succeeds this
    /// time. Asserted against real disk state, not merely against a second
    /// job having been enqueued.
    #[gpui::test]
    fn re_running_a_failed_delete_succeeds_once_the_permission_is_restored(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let (locked, files) = locked_dir_with_files(dir.path(), 2);
            let (queue, state_dir, tokio_handle) = queue_state_dir_and_handle(&workspace, vcx);

            let targets: Vec<VPath> = files
                .iter()
                .map(|p| crate::file_table::local_vpath(p).unwrap())
                .collect();
            let job_id = enqueue_permanent_delete(&tokio_handle, queue.clone(), targets, state_dir);
            assert_eq!(wait_for_terminal(vcx, &queue, job_id), JobOutcome::Failed);
            assert!(
                files.iter().all(|f| f.exists()),
                "nothing may have been deleted by the denied job"
            );

            open_report_via_the_manager(&workspace, vcx, job_id);
            let _state = job_report_state(&workspace, vcx);

            // The user's real fix, between reading the report and hitting
            // R: make the directory writable again.
            unlock_dir(&locked);

            vcx.dispatch_action(RerunFailedItems);
            wait_until(vcx, |vcx| {
                files.iter().all(|f| !f.exists())
                    && workspace.read_with(vcx, |ws, _| ws.job_report_dialog.is_none())
            });

            let ids: Vec<duet_ops::JobId> = queue.snapshot().into_iter().map(|j| j.id).collect();
            assert_eq!(
                ids.len(),
                2,
                "the retry is a real, separate job, not a mutation of the original"
            );
            let retry_id = *ids.iter().find(|id| **id != job_id).unwrap();
            assert_eq!(
                wait_for_terminal(vcx, &queue, retry_id),
                JobOutcome::Completed,
                "and it must genuinely succeed this time, not fail the same way"
            );
            let retry = queue.job(retry_id).unwrap();
            assert_eq!(
                retry.plan.steps.len(),
                2,
                "the retry plan holds exactly the two steps that failed"
            );
            assert_eq!(retry.kind, JobKind::Delete { permanent: true });
        });
    }

    #[gpui::test]
    fn escaping_the_job_report_re_runs_nothing_and_restores_focus(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let (locked, files) = locked_dir_with_files(dir.path(), 1);
            let (queue, state_dir, tokio_handle) = queue_state_dir_and_handle(&workspace, vcx);

            let job_id = enqueue_permanent_delete(
                &tokio_handle,
                queue.clone(),
                vec![crate::file_table::local_vpath(&files[0]).unwrap()],
                state_dir,
            );
            assert_eq!(wait_for_terminal(vcx, &queue, job_id), JobOutcome::Failed);

            open_report_via_the_manager(&workspace, vcx, job_id);
            let _state = job_report_state(&workspace, vcx);

            // Unlocked *before* Escape, so that "the file is still there"
            // afterwards can only mean "nothing was re-run" -- not "a
            // retry ran and was denied again".
            unlock_dir(&locked);

            vcx.dispatch_action(CloseJobReport);
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| assert!(ws.job_report_dialog.is_none()));
            assert!(files[0].exists(), "Escape must enqueue nothing at all");
            assert_eq!(
                queue.snapshot().len(),
                1,
                "and no second job may have appeared"
            );

            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| {
                assert!(
                    left_handle.is_focused(window),
                    "closing the report must restore focus to the panel Ctrl+O was pressed in"
                );
            });
        });
    }

    // -- T-5.2.5 startup interrupted-operation recovery -----------------------

    /// Writes a real, still-dangling journal for `job_id` -- `JobStarted`
    /// plus one `Intent` for `plan.steps[step_index]`, deliberately no
    /// `Completion` and no `JobFinished` -- the exact "crashed mid-step"
    /// shape `duet_ops::journal`'s own tests already establish. Shared by
    /// every test below that needs a real, on-disk crashed job to recover
    /// from.
    fn write_dangling_journal(
        state_dir: &Path,
        job_id: JobId,
        kind: JobKind,
        plan: &duet_ops::Plan,
        step_index: u32,
        partial_name: Option<&str>,
    ) {
        let mut journal = Journal::open(job_id, state_dir).unwrap();
        journal
            .append(&JournalRecord::JobStarted {
                job_id,
                started_at: Timestamp::EPOCH,
                plan: plan.clone(),
                kind,
            })
            .unwrap();
        journal
            .append(&JournalRecord::Intent {
                step_index,
                step: plan.steps[step_index as usize].clone(),
                partial_name: partial_name.map(str::to_string),
            })
            .unwrap();
    }

    fn recovery_dialog_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<RecoveryDialogState> {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_some())
        });
        workspace
            .read_with(vcx, |ws, _| ws.recovery_dialog.clone())
            .expect("the recovery dialog must be open by now")
    }

    /// A pre-seeded crashed journal (`JobStarted` + a dangling `Intent`, no
    /// `Completion`, no `JobFinished`) makes `Workspace::new` auto-open the
    /// recovery dialog with exactly that report.
    #[gpui::test]
    fn a_crashed_journal_makes_workspace_new_auto_open_the_recovery_dialog(
        cx: &mut TestAppContext,
    ) {
        let job_id = JobId(101);
        with_configured_workspace_and_recovery_seed(
            cx,
            move |state_dir| {
                let plan = duet_ops::Plan::new(
                    vec![duet_ops::Step::CreateDir {
                        dest: crate::file_table::local_vpath(Path::new(
                            "/tmp/duet-recovery-test-auto-open",
                        ))
                        .unwrap(),
                        mode: None,
                    }],
                    duet_ops::PlanOptions::default(),
                );
                write_dangling_journal(state_dir, job_id, JobKind::CreateDir, &plan, 0, None);
            },
            |workspace, vcx, _data_dir| {
                let state = recovery_dialog_state(&workspace, vcx);
                state.read_with(vcx, |state, _cx| {
                    let reports = state.reports();
                    assert_eq!(reports.len(), 1);
                    assert_eq!(reports[0].job_id, job_id);
                    assert_eq!(reports[0].kind, JobKind::CreateDir);
                    assert_eq!(reports[0].incomplete_steps, vec![0]);
                });
            },
        );
    }

    /// Up/Down move the cursor by one row, clamping at both ends rather
    /// than wrapping -- same convention `crate::file_table::
    /// move_cursor_by`/`crate::operation_manager::cursor_up`/`cursor_down`
    /// already establish for a plain row cursor.
    #[gpui::test]
    fn cursor_up_and_down_clamp_at_both_ends_of_the_report_list(cx: &mut TestAppContext) {
        with_configured_workspace_and_recovery_seed(
            cx,
            |state_dir| {
                for (job_id, target) in [
                    (JobId(11), "/tmp/duet-recovery-test-cursor-a"),
                    (JobId(12), "/tmp/duet-recovery-test-cursor-b"),
                ] {
                    let plan = duet_ops::Plan::new(
                        vec![duet_ops::Step::CreateDir {
                            dest: crate::file_table::local_vpath(Path::new(target)).unwrap(),
                            mode: None,
                        }],
                        duet_ops::PlanOptions::default(),
                    );
                    write_dangling_journal(state_dir, job_id, JobKind::CreateDir, &plan, 0, None);
                }
            },
            |workspace, vcx, _data_dir| {
                let state = recovery_dialog_state(&workspace, vcx);
                state.read_with(vcx, |state, _cx| {
                    assert_eq!(state.reports().len(), 2);
                    assert_eq!(state.cursor(), 0);
                });

                // Doesn't wrap past the top.
                vcx.dispatch_action(RecoveryDialogCursorUp);
                state.read_with(vcx, |state, _cx| assert_eq!(state.cursor(), 0));

                vcx.dispatch_action(RecoveryDialogCursorDown);
                state.read_with(vcx, |state, _cx| assert_eq!(state.cursor(), 1));

                // Doesn't run past the bottom either.
                vcx.dispatch_action(RecoveryDialogCursorDown);
                state.read_with(vcx, |state, _cx| assert_eq!(state.cursor(), 1));

                vcx.dispatch_action(RecoveryDialogCursorUp);
                state.read_with(vcx, |state, _cx| assert_eq!(state.cursor(), 0));
            },
        );
    }

    /// `Space` toggles the cursor row's inline "inspect" expansion --
    /// no third overlay layer, just a field flip. See `crate::
    /// recovery_dialog`'s module doc comment for why this is inline rather
    /// than a second dialog.
    #[gpui::test]
    fn space_toggles_the_cursor_rows_inline_inspect_detail(cx: &mut TestAppContext) {
        let job_id = JobId(13);
        with_configured_workspace_and_recovery_seed(
            cx,
            move |state_dir| {
                let plan = duet_ops::Plan::new(
                    vec![duet_ops::Step::CreateDir {
                        dest: crate::file_table::local_vpath(Path::new(
                            "/tmp/duet-recovery-test-inspect",
                        ))
                        .unwrap(),
                        mode: None,
                    }],
                    duet_ops::PlanOptions::default(),
                );
                write_dangling_journal(state_dir, job_id, JobKind::CreateDir, &plan, 0, None);
            },
            |workspace, vcx, _data_dir| {
                let state = recovery_dialog_state(&workspace, vcx);
                state.read_with(vcx, |state, _cx| assert!(!state.inspecting()));

                vcx.dispatch_action(RecoveryDialogToggleInspect);
                state.read_with(vcx, |state, _cx| assert!(state.inspecting()));

                vcx.dispatch_action(RecoveryDialogToggleInspect);
                state.read_with(vcx, |state, _cx| assert!(!state.inspecting()));
            },
        );
    }

    /// Enter (`RecoveryDialogResume`) on a crashed `CreateDir` actually
    /// creates the directory on disk, removes that report from the dialog
    /// (closing it, since it was the only one), and a *fresh*
    /// `JournalReader::scan` of the same `state_dir` shows the original
    /// job's report fully accounted for -- `incomplete_steps` empty,
    /// `last_outcome == Some(JobOutcome::Cancelled)` -- proving `Journal::
    /// resolve` actually ran, not just that the UI forgot about it.
    #[gpui::test]
    fn resuming_a_crashed_create_dir_creates_it_and_resolves_the_original_journal(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let new_dir_path = dir.path().join("resumed-dir");
        let job_id = JobId(202);

        with_configured_workspace_and_recovery_seed(
            cx,
            {
                let new_dir_path = new_dir_path.clone();
                move |state_dir| {
                    let plan = duet_ops::Plan::new(
                        vec![duet_ops::Step::CreateDir {
                            dest: crate::file_table::local_vpath(&new_dir_path).unwrap(),
                            mode: None,
                        }],
                        duet_ops::PlanOptions::default(),
                    );
                    write_dangling_journal(state_dir, job_id, JobKind::CreateDir, &plan, 0, None);
                }
            },
            {
                let new_dir_path = new_dir_path.clone();
                move |workspace, vcx, _data_dir| {
                    let _ = recovery_dialog_state(&workspace, vcx);
                    vcx.dispatch_action(RecoveryDialogResume);

                    let state_dir = duet_config::paths::duet_state_dir().unwrap();
                    let original = || {
                        let reports = JournalReader::scan(&state_dir).unwrap();
                        let mut reports = reports.into_iter();
                        reports
                            .find(|r| r.job_id == job_id)
                            .expect("the original job's journal must still exist")
                    };
                    // (The queue closes it once the new job has begun.)
                    wait_until(vcx, |vcx| {
                        new_dir_path.is_dir()
                            && workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_none())
                            && original().last_outcome.is_some()
                    });

                    let original = original();
                    assert!(
                        original.incomplete_steps.is_empty(),
                        "resume must resolve the original job's dangling intent"
                    );
                    assert_eq!(original.last_outcome, Some(JobOutcome::Cancelled));
                }
            },
        );
    }

    /// Enter and `D` on a job somebody has: it stays in the list, and the dialog
    /// takes keys again.
    #[gpui::test]
    fn a_job_that_is_being_worked_on_stays_in_the_recovery_dialog(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let new = dir.path().join("new");
        let job_id = JobId(204);
        with_configured_workspace_and_recovery_seed(
            cx,
            {
                let new = new.clone();
                move |state_dir| {
                    let plan = duet_ops::Plan::new(
                        vec![duet_ops::Step::CreateDir {
                            dest: crate::file_table::local_vpath(&new).unwrap(),
                            mode: None,
                        }],
                        duet_ops::PlanOptions::default(),
                    );
                    write_dangling_journal(state_dir, job_id, JobKind::CreateDir, &plan, 0, None);
                }
            },
            move |workspace, vcx, _data_dir| {
                let state = recovery_dialog_state(&workspace, vcx);
                let state_dir = duet_config::paths::duet_state_dir().unwrap();
                let held = Journal::open(job_id, &state_dir).unwrap();
                for discards in [false, true] {
                    if discards {
                        vcx.dispatch_action(RecoveryDialogDiscard);
                    } else {
                        vcx.dispatch_action(RecoveryDialogResume);
                    }
                    wait_until(vcx, |vcx| state.read_with(vcx, |state, _| !state.busy()));
                    state.read_with(vcx, |state, _| assert_eq!(state.reports().len(), 1));
                    workspace.read_with(vcx, |ws, _| assert!(ws.recovery_dialog.is_some()));
                }
                assert!(!new.exists());
                drop(held);
                vcx.dispatch_action(RecoveryDialogResume);
                wait_until(vcx, |vcx| {
                    new.is_dir() && workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_none())
                });
            },
        );
    }

    /// Enter on a job whose destination folder is away (its drive is not
    /// mounted, say): the job stays, in the dialog and in its journal, and can
    /// be resumed once the folder is back. (What
    /// the user is told: `crate::recovery_dialog`'s own tests.)
    #[gpui::test]
    fn a_job_whose_destination_is_away_stays_in_the_recovery_dialog(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let away = dir.path().join("away");
        let job_id = JobId(203);
        with_configured_workspace_and_recovery_seed(
            cx,
            {
                let away = away.clone();
                move |state_dir| {
                    let mut plan = duet_ops::Plan::new(
                        vec![duet_ops::Step::CreateDir {
                            dest: crate::file_table::local_vpath(&away.join("new")).unwrap(),
                            mode: None,
                        }],
                        duet_ops::PlanOptions::default(),
                    );
                    plan.roots = vec![duet_ops::JobRoot {
                        path: crate::file_table::local_vpath(&away).unwrap(),
                        identity: None,
                        born: None,
                        mount: None,
                        role: duet_ops::AnchorRole::Destination,
                    }];
                    write_dangling_journal(state_dir, job_id, JobKind::CreateDir, &plan, 0, None);
                }
            },
            move |workspace, vcx, _data_dir| {
                let state = recovery_dialog_state(&workspace, vcx);
                vcx.dispatch_action(RecoveryDialogResume);
                wait_until(vcx, |vcx| state.read_with(vcx, |state, _| !state.busy()));
                state.read_with(vcx, |state, _| assert_eq!(state.reports().len(), 1));
                workspace.read_with(vcx, |ws, _| assert!(ws.recovery_dialog.is_some()));
                let state_dir = duet_config::paths::duet_state_dir().unwrap();
                let reports = JournalReader::scan(&state_dir).unwrap();
                let original = reports.iter().find(|r| r.job_id == job_id).unwrap();
                assert_eq!(original.incomplete_steps, [0]);
                assert!(original.last_outcome.is_none());
                assert!(!away.exists());

                std::fs::create_dir(&away).unwrap();
                vcx.dispatch_action(RecoveryDialogResume);
                wait_until(vcx, |vcx| {
                    away.join("new").is_dir()
                        && workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_none())
                });
            },
        );
    }

    /// `D` (`RecoveryDialogDiscard`) on a crashed copy with a real orphaned
    /// `.duet-partial-*` file actually deletes it from disk, removes that
    /// report from the dialog, and a fresh rescan shows the original job
    /// fully resolved the same way the resume test proves.
    #[gpui::test]
    fn discarding_a_crashed_copy_deletes_the_orphaned_partial_and_resolves_the_original_journal(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let dest_dir = dir.path().join("dst");
        std::fs::create_dir_all(&dest_dir).unwrap();
        let dest_file = dest_dir.join("a.txt");
        let partial_name = ".duet-partial-abc123-a.txt";
        let partial_path = dest_dir.join(partial_name);
        std::fs::write(&partial_path, b"partial content").unwrap();
        let job_id = JobId(303);

        with_configured_workspace_and_recovery_seed(
            cx,
            {
                let dest_file = dest_file.clone();
                move |state_dir| {
                    let plan = duet_ops::Plan::new(
                        vec![duet_ops::Step::CopyFile {
                            source: crate::file_table::local_vpath(Path::new(
                                "/tmp/duet-recovery-test-nonexistent-source",
                            ))
                            .unwrap(),
                            dest: crate::file_table::local_vpath(&dest_file).unwrap(),
                            size: 4,
                            conflict: None,
                        }],
                        duet_ops::PlanOptions::default(),
                    );
                    write_dangling_journal(
                        state_dir,
                        job_id,
                        JobKind::Copy,
                        &plan,
                        0,
                        Some(partial_name),
                    );
                }
            },
            {
                let partial_path = partial_path.clone();
                move |workspace, vcx, _data_dir| {
                    let _ = recovery_dialog_state(&workspace, vcx);
                    vcx.dispatch_action(RecoveryDialogDiscard);

                    let state_dir = duet_config::paths::duet_state_dir().unwrap();
                    wait_until(vcx, |vcx| {
                        !partial_path.exists()
                            && workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_none())
                    });

                    let reports = JournalReader::scan(&state_dir).unwrap();
                    let original = reports
                        .iter()
                        .find(|r| r.job_id == job_id)
                        .expect("the original job's journal must still exist");
                    assert!(
                        original.incomplete_steps.is_empty(),
                        "discard must resolve the original job's dangling intent"
                    );
                    assert_eq!(original.last_outcome, Some(JobOutcome::Cancelled));
                }
            },
        );
    }

    /// Escape closes the dialog without resolving anything -- a *fresh*
    /// `JournalReader::scan` (called directly here, not through the UI)
    /// must still report the exact same `incomplete_steps`/
    /// `orphaned_partials` as before Escape was pressed, proving nothing
    /// was silently written. See `crate::recovery_dialog`'s module doc
    /// comment for why this is the deliberate, disclosed behaviour.
    #[gpui::test]
    fn escaping_the_recovery_dialog_resolves_nothing_and_the_report_is_unmutated(
        cx: &mut TestAppContext,
    ) {
        let job_id = JobId(404);
        with_configured_workspace_and_recovery_seed(
            cx,
            move |state_dir| {
                let plan = duet_ops::Plan::new(
                    vec![duet_ops::Step::CreateDir {
                        dest: crate::file_table::local_vpath(Path::new(
                            "/tmp/duet-recovery-test-escape",
                        ))
                        .unwrap(),
                        mode: None,
                    }],
                    duet_ops::PlanOptions::default(),
                );
                write_dangling_journal(state_dir, job_id, JobKind::CreateDir, &plan, 0, None);
            },
            |workspace, vcx, _data_dir| {
                let _ = recovery_dialog_state(&workspace, vcx);
                let state_dir = duet_config::paths::duet_state_dir().unwrap();
                let before_report = JournalReader::scan(&state_dir)
                    .unwrap()
                    .into_iter()
                    .find(|r| r.job_id == job_id)
                    .expect("must exist before Escape");

                vcx.dispatch_action(CloseRecoveryDialog);
                let _ = vcx.update(|window, cx| window.draw(cx));

                workspace.read_with(vcx, |ws, _| assert!(ws.recovery_dialog.is_none()));

                let after_report = JournalReader::scan(&state_dir)
                    .unwrap()
                    .into_iter()
                    .find(|r| r.job_id == job_id)
                    .expect("must still exist after Escape -- nothing was resolved");
                assert_eq!(
                    after_report.incomplete_steps,
                    before_report.incomplete_steps
                );
                assert_eq!(
                    after_report.orphaned_partials,
                    before_report.orphaned_partials
                );
                assert_eq!(after_report.last_outcome, before_report.last_outcome);
            },
        );
    }

    /// A journal representing a cleanly finished job (`JobStarted` + a
    /// matching `Intent`+`Completion` for its one step + `JobFinished {
    /// outcome: Completed }`, no orphaned partials) does not cause the
    /// dialog to open at all.
    #[gpui::test]
    fn a_cleanly_finished_job_does_not_open_the_recovery_dialog(cx: &mut TestAppContext) {
        with_configured_workspace_and_recovery_seed(
            cx,
            |state_dir| {
                let plan = duet_ops::Plan::new(
                    vec![duet_ops::Step::CreateDir {
                        dest: crate::file_table::local_vpath(Path::new(
                            "/tmp/duet-recovery-test-finished",
                        ))
                        .unwrap(),
                        mode: None,
                    }],
                    duet_ops::PlanOptions::default(),
                );
                let job_id = JobId(505);
                let mut journal = Journal::open(job_id, state_dir).unwrap();
                journal
                    .append(&JournalRecord::JobStarted {
                        job_id,
                        started_at: Timestamp::EPOCH,
                        plan: plan.clone(),
                        kind: JobKind::CreateDir,
                    })
                    .unwrap();
                journal
                    .append(&JournalRecord::Intent {
                        step_index: 0,
                        step: plan.steps[0].clone(),
                        partial_name: None,
                    })
                    .unwrap();
                journal
                    .append(&JournalRecord::Completion {
                        step_index: 0,
                        outcome: StepOutcome::Succeeded,
                    })
                    .unwrap();
                journal
                    .append(&JournalRecord::JobFinished {
                        outcome: JobOutcome::Completed,
                        finished_at: Timestamp::EPOCH,
                    })
                    .unwrap();
            },
            |workspace, vcx, _data_dir| {
                let _ = vcx.update(|window, cx| window.draw(cx));
                workspace.read_with(vcx, |ws, _| {
                    assert!(
                        ws.recovery_dialog.is_none(),
                        "a cleanly finished job with no orphaned partials must not surface \
                         anything"
                    );
                });
            },
        );
    }

    /// A corrupt journal file (a real parse failure, not the expected
    /// torn-trailing-record artifact `JournalReader::scan` already
    /// tolerates -- mirrors `duet_ops::journal`'s own
    /// `scan_treats_a_truncated_trailing_record_as_absent_not_an_error`
    /// test for the exact shape this must differ from) produces a notice
    /// rather than crashing `Workspace::new`, and the dialog does not
    /// open.
    #[gpui::test]
    fn a_corrupt_journal_surfaces_a_notice_instead_of_crashing_workspace_new(
        cx: &mut TestAppContext,
    ) {
        with_configured_workspace_and_recovery_seed(
            cx,
            |state_dir| {
                let job_id = JobId(606);
                let path;
                {
                    let mut journal = Journal::open(job_id, state_dir).unwrap();
                    journal
                        .append(&JournalRecord::JobStarted {
                            job_id,
                            started_at: Timestamp::EPOCH,
                            plan: duet_ops::Plan::new(Vec::new(), duet_ops::PlanOptions::default()),
                            kind: JobKind::Copy,
                        })
                        .unwrap();
                    path = journal.path().to_path_buf();
                }
                // A non-JSON line *followed by a valid record*. Since the
                // journal moved to batched writes (2026-09-06), any trailing
                // run of unparseable lines is the tolerated torn-tail crash
                // artifact; what `JournalReader::scan` still rejects as
                // real corruption is garbage with durable records after it
                // (see `duet_ops::journal`'s module doc comment, "Wire
                // format" section), which an append-only file cannot
                // produce by crashing.
                use std::io::Write as _;
                //
                // Written raw, in one go: since T-10.2.1 `Journal::open`
                // repairs a torn tail before appending (that is how the
                // product itself used to manufacture this very shape, by
                // closing out a journal a kill had torn), so reopening
                // the journal to append the valid record would simply
                // remove the garbage first.
                {
                    let mut file = std::fs::OpenOptions::new()
                        .append(true)
                        .open(&path)
                        .unwrap();
                    writeln!(file, "not valid json at all").unwrap();
                    writeln!(
                        file,
                        r#"{{"Completion":{{"step_index":0,"outcome":"Succeeded"}}}}"#
                    )
                    .unwrap();
                }
            },
            |workspace, vcx, _data_dir| {
                let _ = vcx.update(|window, cx| window.draw(cx));
                workspace.read_with(vcx, |ws, _| {
                    assert!(
                        ws.recovery_dialog.is_none(),
                        "nothing is known of that journal's operation to show"
                    );
                });
                let notification_count = vcx.update(|window, cx| window.notifications(cx).len());
                assert!(
                    notification_count > 0,
                    "a corrupt journal must surface a notice, not silently no-op"
                );
            },
        );
    }

    // -- T-5.3.2 phase 2: trash browser ------------------------------------

    fn trash_dialog_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<TrashDialogState> {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, cx| {
                ws.trash_dialog
                    .as_ref()
                    .is_some_and(|dialog| !dialog.read(cx).is_loading())
            })
        });
        workspace
            .read_with(vcx, |ws, _| ws.trash_dialog.clone())
            .expect("the trash dialog must be open by now")
    }

    /// Writes `name` under `dir`, trashes it end-to-end through the real
    /// F8 delete dialog (trash mode -- the caller is expected to have
    /// configured `delete_settings("trash", "always", true)` or
    /// equivalent), and returns its real on-disk path once it's confirmed
    /// gone. The shared seeding step every trash-browser test below needs,
    /// per this task's own instruction to seed through a real
    /// `duet_ops::plan_delete`/`DeleteMode::Trash` job run through the real
    /// executor rather than hand-writing `.trashinfo` files.
    fn seed_trashed_file(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        dir: &Path,
        name: &str,
    ) -> PathBuf {
        let victim = dir.join(name);
        std::fs::write(&victim, name.as_bytes()).unwrap();
        focus_left_panel_at(workspace, vcx, dir);
        vcx.dispatch_action(DeleteDialog);
        let _ = open_delete_dialog_state(workspace, vcx);
        vcx.dispatch_action(ConfirmDelete);
        wait_until(vcx, |vcx| {
            !victim.exists() && workspace.read_with(vcx, |ws, _| ws.delete_dialog.is_none())
        });
        victim
    }

    /// Real trashed entries on disk (seeded via the real F8-trash path),
    /// `Alt+T` opens the browser, and it lists them sorted newest-first --
    /// the two seeds are separated by a real >1s sleep since `.trashinfo`'s
    /// own `DeletionDate` only has one-second resolution.
    #[gpui::test]
    fn opening_the_trash_browser_shows_real_entries_sorted_newest_first(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                seed_trashed_file(&workspace, vcx, dir.path(), "old.txt");
                std::thread::sleep(std::time::Duration::from_millis(1100));
                seed_trashed_file(&workspace, vcx, dir.path(), "new.txt");

                vcx.dispatch_action(OpenTrashDialog);
                let state = trash_dialog_state(&workspace, vcx);

                state.read_with(vcx, |state, _| {
                    let entries = state.entries();
                    assert_eq!(entries.len(), 2, "{entries:?}");
                    assert_eq!(
                        entries[0].original_path.file_name().unwrap(),
                        "new.txt",
                        "the more recently deleted entry must sort first"
                    );
                    assert_eq!(entries[1].original_path.file_name().unwrap(), "old.txt");
                });
            },
        );
    }

    /// Restoring the cursor entry (nothing marked) moves the real content
    /// back to `original_path` on real disk and removes it from the
    /// dialog's own list.
    #[gpui::test]
    fn restoring_the_cursor_entry_moves_it_back_and_removes_it_from_the_list(
        cx: &mut TestAppContext,
    ) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let victim = seed_trashed_file(&workspace, vcx, dir.path(), "a.txt");

                vcx.dispatch_action(OpenTrashDialog);
                let state = trash_dialog_state(&workspace, vcx);

                vcx.dispatch_action(TrashDialogRestore);
                wait_until(vcx, |vcx| {
                    victim.exists() && state.read_with(vcx, |s, _| s.entries().is_empty())
                });
                assert_eq!(std::fs::read(&victim).unwrap(), b"a.txt");
            },
        );
    }

    /// A marked multi-entry restore restores every marked entry and leaves
    /// every unmarked one alone -- `docs/commands.md`'s own
    /// `selection.nonempty` precondition for `trash.restore`.
    #[gpui::test]
    fn restoring_a_marked_set_restores_every_marked_entry_and_leaves_the_rest(
        cx: &mut TestAppContext,
    ) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let a = seed_trashed_file(&workspace, vcx, dir.path(), "a.txt");
                let b = seed_trashed_file(&workspace, vcx, dir.path(), "b.txt");
                let c = seed_trashed_file(&workspace, vcx, dir.path(), "c.txt");

                vcx.dispatch_action(OpenTrashDialog);
                let state = trash_dialog_state(&workspace, vcx);

                // Mark the cursor row and the one right after it, leaving
                // the third entry unmarked -- which two that ends up being
                // (deletion order can tie within the same second) doesn't
                // matter: the assertions below check every path against
                // the dialog's own recorded marked set, not a hard-coded
                // name.
                vcx.dispatch_action(TrashDialogToggleMark);
                vcx.dispatch_action(TrashDialogCursorDown);
                state.read_with(vcx, |s, _| assert_eq!(s.cursor(), 1));
                vcx.dispatch_action(TrashDialogToggleMark);

                let marked_names: std::collections::HashSet<String> =
                    state.read_with(vcx, |s, _| {
                        (0..s.entries().len())
                            .filter(|&ix| s.is_marked(ix))
                            .map(|ix| {
                                s.entries()[ix]
                                    .original_path
                                    .file_name()
                                    .unwrap()
                                    .to_string_lossy()
                                    .into_owned()
                            })
                            .collect()
                    });
                assert_eq!(marked_names.len(), 2, "{marked_names:?}");

                vcx.dispatch_action(TrashDialogRestore);
                wait_until(vcx, |vcx| {
                    state.read_with(vcx, |s, _| s.entries().len() == 1)
                });

                for path in [&a, &b, &c] {
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    if marked_names.contains(&name) {
                        assert!(path.exists(), "{name} should have been restored");
                    } else {
                        assert!(!path.exists(), "{name} should still be in the trash");
                    }
                }
            },
        );
    }

    /// The AC's own "recreates it" clause, end to end through the dialog:
    /// restoring into a path whose parent directory no longer exists
    /// recreates that parent and still lands the file at the right place.
    #[gpui::test]
    fn restoring_into_a_deleted_parent_recreates_it(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                let sub = dir.path().join("sub");
                std::fs::create_dir(&sub).unwrap();
                let victim = seed_trashed_file(&workspace, vcx, &sub, "a.txt");
                std::fs::remove_dir(&sub).unwrap();
                assert!(!sub.exists());

                vcx.dispatch_action(OpenTrashDialog);
                let state = trash_dialog_state(&workspace, vcx);

                vcx.dispatch_action(TrashDialogRestore);
                wait_until(vcx, |vcx| {
                    victim.exists() && state.read_with(vcx, |s, _| s.entries().is_empty())
                });
                assert!(sub.is_dir(), "the deleted parent must have been recreated");
            },
        );
    }

    /// The AC's other clause -- "...or reports clearly": when the parent
    /// genuinely can't be recreated (a permission-denied ancestor), the
    /// entry must survive in the dialog's own list rather than vanishing
    /// as if it had been restored. The job's own `JobEvent::Finished`
    /// failure toast is this app's general "reports clearly" mechanism
    /// (already exercised directly, without a GPUI dialog in the loop, by
    /// `duet_ops::trash_restore`'s own
    /// `restore_reports_clearly_when_parent_recreation_fails` test) -- this
    /// test's own job is only to prove the *dialog* doesn't optimistically
    /// drop the entry.
    #[gpui::test]
    fn restoring_when_parent_recreation_fails_keeps_the_entry_in_the_list(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                use std::os::unix::fs::PermissionsExt as _;

                let dir = tempfile::tempdir().unwrap();
                let locked = dir.path().join("locked");
                std::fs::create_dir(&locked).unwrap();
                let sub = locked.join("newdir");
                std::fs::create_dir(&sub).unwrap();
                let victim = seed_trashed_file(&workspace, vcx, &sub, "a.txt");
                std::fs::remove_dir(&sub).unwrap();
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

                vcx.dispatch_action(OpenTrashDialog);
                let state = trash_dialog_state(&workspace, vcx);

                vcx.dispatch_action(TrashDialogRestore);
                wait_until(vcx, |vcx| !state.read_with(vcx, |s, _| s.busy()));

                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

                state.read_with(vcx, |s, _| {
                    assert_eq!(
                        s.entries().len(),
                        1,
                        "a genuinely failed restore must not vanish from the list"
                    );
                });
                assert!(!victim.exists(), "content must never have moved");
            },
        );
    }

    /// `trash.empty` requires its own confirmation: a single `E` only arms
    /// it (nothing destroyed yet); a second `E` within the confirmation
    /// window actually empties the trash.
    #[gpui::test]
    fn empty_requires_pressing_e_twice_before_purging_anything(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                seed_trashed_file(&workspace, vcx, dir.path(), "a.txt");

                vcx.dispatch_action(OpenTrashDialog);
                let state = trash_dialog_state(&workspace, vcx);

                vcx.dispatch_action(TrashDialogEmpty);
                let _ = vcx.update(|window, cx| window.draw(cx));
                state.read_with(vcx, |s, _| {
                    assert!(s.confirm_armed(), "the first E must only arm, not fire");
                    assert_eq!(s.entries().len(), 1, "arming must not delete anything");
                });

                vcx.dispatch_action(TrashDialogEmpty);
                wait_until(vcx, |vcx| {
                    state.read_with(vcx, |s, _| s.entries().is_empty())
                });
            },
        );
    }

    /// Same confirmation gate, `trash.delete_selected`'s own `D` this time,
    /// scoped to the marked-or-cursor target set rather than the whole
    /// trash.
    #[gpui::test]
    fn delete_selected_requires_pressing_d_twice_before_purging_the_target(
        cx: &mut TestAppContext,
    ) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                seed_trashed_file(&workspace, vcx, dir.path(), "a.txt");
                seed_trashed_file(&workspace, vcx, dir.path(), "b.txt");

                vcx.dispatch_action(OpenTrashDialog);
                let state = trash_dialog_state(&workspace, vcx);

                vcx.dispatch_action(TrashDialogDeleteSelected);
                let _ = vcx.update(|window, cx| window.draw(cx));
                state.read_with(vcx, |s, _| {
                    assert!(s.confirm_armed(), "the first D must only arm, not fire");
                    assert_eq!(s.entries().len(), 2, "arming must not delete anything");
                });

                vcx.dispatch_action(TrashDialogDeleteSelected);
                wait_until(vcx, |vcx| {
                    state.read_with(vcx, |s, _| s.entries().len() == 1)
                });
            },
        );
    }

    /// An empty trash still opens the browser (rather than the keypress
    /// silently doing nothing), showing an empty list -- see
    /// `crate::trash_dialog`'s module doc comment for why this dialog
    /// chooses that over declining to open at all.
    #[gpui::test]
    fn opening_the_browser_on_an_empty_trash_still_opens_it(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            focus_left_panel(&workspace, vcx);
            vcx.dispatch_action(OpenTrashDialog);
            let state = trash_dialog_state(&workspace, vcx);
            state.read_with(vcx, |s, _| assert!(s.entries().is_empty()));
        });
    }

    /// G3 UAT round 2: "Open trash browser command does nothing". The
    /// real key, typed into a focused panel, opens the browser.
    #[gpui::test]
    fn alt_t_typed_in_a_panel_opens_the_trash_browser(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            focus_left_panel(&workspace, vcx);
            vcx.simulate_keystrokes("alt-t");
            let state = trash_dialog_state(&workspace, vcx);
            let focused = vcx.update(|window, cx| state.focus_handle(cx).is_focused(window));
            assert!(focused, "the browser takes the keyboard");
        });
    }

    /// G3 UAT round 2: the palette's "Open Trash Browser" entry opens the
    /// browser instead of saying it isn't wired up.
    #[gpui::test]
    fn the_palette_opens_the_trash_browser(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            focus_left_panel(&workspace, vcx);
            run_palette_entry(&workspace, vcx, "trash.open_browser");
            let state = trash_dialog_state(&workspace, vcx);
            let focused = vcx.update(|window, cx| state.focus_handle(cx).is_focused(window));
            assert!(
                focused,
                "the browser takes the keyboard after the palette closes"
            );
            state.read_with(vcx, |s, _| assert!(s.entries().is_empty()));

            vcx.simulate_keystrokes("escape");
            assert!(workspace.read_with(vcx, |ws, _| ws.trash_dialog.is_none()));
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            let back = vcx.update(|window, _| left_handle.is_focused(window));
            assert!(back, "Esc returns to the panel the palette was opened from");
        });
    }

    /// The browser shows up on the keypress itself, before the scan has
    /// answered, so a slow scan never looks like a dead key.
    #[gpui::test]
    fn the_trash_browser_opens_before_the_scan_answers(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            focus_left_panel(&workspace, vcx);
            workspace.update_in(vcx, |ws, window, cx| ws.open_trash_dialog(window, cx));
            let dialog = workspace
                .read_with(vcx, |ws, _| ws.trash_dialog.clone())
                .expect("open synchronously, in the loading state");
            assert!(dialog.read_with(vcx, |d, _| d.is_loading()));
            let state = trash_dialog_state(&workspace, vcx);
            assert_eq!(state, dialog, "the scan fills the same dialog in");
        });
    }

    /// A genuine `duet_ops::TrashError` from the scan (the trash `info`
    /// directory exists but can't be read at all, per `duet_platform::
    /// trash::list_trash_entries`'s own documented error case -- distinct
    /// from a single malformed `.trashinfo`, which phase 1's own
    /// `list_trash_entries` already tolerates and skips, not something this
    /// test re-proves) surfaces a notice rather than crashing, and the
    /// dialog does not open with whatever partial/garbage data.
    #[gpui::test]
    fn a_trash_scan_failure_closes_the_browser_with_a_notice_and_returns_focus(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            use std::os::unix::fs::PermissionsExt as _;

            let data_dir = duet_config::paths::xdg_data_home().unwrap();
            let info_dir = data_dir.join("Trash").join("info");
            std::fs::create_dir_all(&info_dir).unwrap();
            std::fs::set_permissions(&info_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

            if std::fs::read_dir(&info_dir).is_ok() {
                // Running as a user (root, e.g.) that can read a mode-000
                // directory regardless -- this environment can't verify
                // the failure path, so this test degrades to a no-op
                // rather than asserting something false. Same "don't claim
                // untested results" convention `duet_platform::trash`'s own
                // permission-dependent tests already follow.
                eprintln!(
                    "a_trash_scan_failure_closes_the_browser_with_a_notice_and_returns_focus: \
                     running as a user that can read a mode-000 directory -- not verified here"
                );
                std::fs::set_permissions(&info_dir, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
                return;
            }

            focus_left_panel(&workspace, vcx);
            vcx.dispatch_action(OpenTrashDialog);
            wait_until(vcx, |vcx| {
                vcx.update(|window, cx| window.notifications(cx).len()) > 0
            });

            std::fs::set_permissions(&info_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

            workspace.read_with(vcx, |ws, _| {
                assert!(
                    ws.trash_dialog.is_none(),
                    "a scan that fails outright closes the browser"
                );
            });
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            let back = vcx.update(|window, _| left_handle.is_focused(window));
            assert!(back, "the keyboard is back on the panel");
        });
    }

    /// Waits until `n` trash scan results in all have reached the
    /// workspace (used or dropped), so a check that a late result was
    /// dropped is made after it arrived, not merely after some time.
    #[track_caller]
    fn wait_for_trash_answers(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        n: usize,
    ) {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.trash_scan_answers) >= n
        });
    }

    /// Opens the browser with its scan held at the gate.
    fn open_trash_browser_gated(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> (Arc<tokio::sync::Semaphore>, Entity<TrashDialogState>) {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        workspace.update(vcx, |ws, _| ws.trash_scan_gate = Some(gate.clone()));
        focus_left_panel(workspace, vcx);
        vcx.simulate_keystrokes("alt-t");
        let dialog = workspace
            .read_with(vcx, |ws, _| ws.trash_dialog.clone())
            .expect("the browser opens on the keypress");
        assert!(dialog.read_with(vcx, |d, _| d.is_loading()));
        (gate, dialog)
    }

    /// Review: `E` pressed before the list is on screen must not arm the
    /// purge, or the next `E` would empty a trash the user never saw.
    #[gpui::test]
    fn e_pressed_while_the_trash_loads_purges_nothing(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("trash", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = tempfile::tempdir().unwrap();
                seed_trashed_file(&workspace, vcx, dir.path(), "keep.txt");
                let (gate, dialog) = open_trash_browser_gated(&workspace, vcx);

                vcx.simulate_keystrokes("e d enter");
                assert!(!dialog.read_with(vcx, |d, _| d.confirm_armed()));

                gate.add_permits(1);
                let state = trash_dialog_state(&workspace, vcx);
                assert_eq!(state, dialog);
                let content = state.read_with(vcx, |d, _| {
                    assert!(!d.confirm_armed(), "nothing armed when the list arrives");
                    assert_eq!(d.entries().len(), 1);
                    d.entries()[0].content_path.clone()
                });

                vcx.simulate_keystrokes("e");
                vcx.run_until_parked();
                // Long enough for a purge job, had one been started.
                std::thread::sleep(Duration::from_millis(300));
                vcx.run_until_parked();
                state.read_with(vcx, |d, _| {
                    assert!(d.confirm_armed(), "the first E after loading only arms");
                    assert_eq!(d.entries().len(), 1);
                });
                assert!(content.exists(), "nothing was purged");
            },
        );
    }

    /// Esc while the scan runs closes the browser; the late result is
    /// dropped instead of reopening it, and the panel has the keyboard.
    #[gpui::test]
    fn esc_while_the_trash_loads_drops_the_late_result(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (gate, _dialog) = open_trash_browser_gated(&workspace, vcx);
            vcx.simulate_keystrokes("escape");
            assert!(workspace.read_with(vcx, |ws, _| ws.trash_dialog.is_none()));

            gate.add_permits(1);
            wait_for_trash_answers(&workspace, vcx, 1);
            assert!(workspace.read_with(vcx, |ws, _| ws.trash_dialog.is_none()));
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            let back = vcx.update(|window, _| left_handle.is_focused(window));
            assert!(back, "Esc returns the keyboard to the panel");
        });
    }

    /// Closed and reopened while the first scan still runs: the first
    /// scan's result does not fill the second browser.
    #[gpui::test]
    fn a_stale_trash_scan_does_not_fill_a_reopened_browser(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (gate, first) = open_trash_browser_gated(&workspace, vcx);
            vcx.simulate_keystrokes("escape");
            vcx.simulate_keystrokes("alt-t");
            let second = workspace
                .read_with(vcx, |ws, _| ws.trash_dialog.clone())
                .expect("reopened");
            assert_ne!(first, second);

            gate.add_permits(1); // the first scan (FIFO) finishes
            wait_for_trash_answers(&workspace, vcx, 1);
            assert_eq!(gate.available_permits(), 0);
            assert!(
                second.read_with(vcx, |d, _| d.is_loading()),
                "the first scan's result was dropped"
            );

            gate.add_permits(1);
            let state = trash_dialog_state(&workspace, vcx);
            assert_eq!(state, second);
        });
    }

    // -- F3 internal viewer (T-5.3.6) --------------------------------------

    fn open_viewer_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<ViewerState> {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.viewer.is_some())
        });
        workspace
            .read_with(vcx, |ws, _| ws.viewer.clone())
            .expect("the viewer must be open by now")
    }

    fn viewer_rows(viewer: &Entity<ViewerState>, vcx: &mut VisualTestContext) -> Vec<String> {
        viewer.read_with(vcx, |v, _| v.visible_rows())
    }

    fn write_numbered(dir: &Path, name: &str, lines: usize) {
        let body: String = (1..=lines).map(|i| format!("line {i}\n")).collect();
        std::fs::write(dir.join(name), body).unwrap();
    }

    #[gpui::test]
    fn f3_opens_the_viewer_on_the_cursor_file_and_esc_returns_to_the_panel(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            write_numbered(dir.path(), "a.txt", 100);
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(ViewFile);
            let viewer = open_viewer_state(&workspace, vcx);
            let handle = viewer.read_with(vcx, |v, cx| v.focus_handle(cx));
            vcx.update(|window, _| {
                assert!(
                    handle.is_focused(window),
                    "F3 hands the keyboard to the viewer"
                );
            });
            wait_until(vcx, |vcx| !viewer_rows(&viewer, vcx).is_empty());
            let rows = viewer_rows(&viewer, vcx);
            assert_eq!(rows[0], "line 1");
            assert!(rows.len() > 1, "a page, not a line: {rows:?}");
            viewer.read_with(vcx, |v, _| {
                assert_eq!(v.mode(), Some(crate::viewer::Mode::Text));
                assert_eq!(v.encoding().map(|e| e.name()), Some("UTF-8"));
                assert_eq!(v.file_name(), "a.txt");
            });

            vcx.dispatch_action(crate::viewer::ViewerClose);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.viewer.is_none())
            });
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _| {
                assert!(
                    left_handle.is_focused(window),
                    "Esc returns focus to the panel F3 was pressed in"
                );
            });
        });
    }

    #[gpui::test]
    fn f3_on_a_directory_opens_nothing(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("sub")).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.dispatch_action(ViewFile);
            vcx.run_until_parked();
            assert!(workspace.read_with(vcx, |ws, _| ws.viewer.is_none()));
        });
    }

    #[gpui::test]
    fn viewer_end_home_modes_and_wrap(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            write_numbered(dir.path(), "a.txt", 100);
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.dispatch_action(ViewFile);
            let viewer = open_viewer_state(&workspace, vcx);
            wait_until(vcx, |vcx| !viewer_rows(&viewer, vcx).is_empty());

            vcx.dispatch_action(crate::viewer::ViewerEnd);
            wait_until(vcx, |vcx| {
                viewer_rows(&viewer, vcx).last().map(String::as_str) == Some("line 100")
            });
            let rows = viewer_rows(&viewer, vcx);
            assert!(
                rows.len() > 1 && rows[0] != "line 1",
                "End shows the last full page"
            );

            vcx.dispatch_action(crate::viewer::ViewerModeHex);
            wait_until(vcx, |vcx| {
                viewer.read_with(vcx, |v, _| v.mode() == Some(crate::viewer::Mode::Hex))
                    && viewer_rows(&viewer, vcx)
                        .first()
                        .is_some_and(|r| r.contains("  |"))
            });
            let rows = viewer_rows(&viewer, vcx);
            assert!(
                rows[0].contains(" 6C 69 6E 65 "),
                "hex of 'line': {}",
                rows[0]
            );

            // The palette's command ids route into the viewer.
            vcx.update(|window, cx| {
                viewer.update(cx, |v, cx| {
                    assert!(v.run_command("view.mode_text", window, cx))
                });
            });
            wait_until(vcx, |vcx| {
                viewer.read_with(vcx, |v, _| v.mode() == Some(crate::viewer::Mode::Text))
                    && viewer_rows(&viewer, vcx)
                        .first()
                        .is_some_and(|r| r.starts_with("line "))
            });

            vcx.dispatch_action(crate::viewer::ViewerWrap);
            wait_until(vcx, |vcx| viewer.read_with(vcx, |v, _| v.wrap()));
            vcx.dispatch_action(crate::viewer::ViewerHome);
            wait_until(vcx, |vcx| {
                viewer_rows(&viewer, vcx).first().map(String::as_str) == Some("line 1")
            });
        });
    }

    #[gpui::test]
    fn viewer_find_highlights_the_hit_and_ctrl_pgdn_walks_the_panel_files(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            write_numbered(dir.path(), "a.txt", 100);
            write_numbered(dir.path(), "b.txt", 3);
            std::fs::create_dir(dir.path().join("zdir")).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            // Directories sort first; park the cursor on a.txt.
            wait_until(vcx, |vcx| {
                left_table
                    .read_with(vcx, |t, cx| t.cursor_entry_name(cx))
                    .is_some()
            });
            left_table.update(vcx, |t, cx| t.select_file_by_name("a.txt", cx));
            assert_eq!(
                left_table
                    .read_with(vcx, |t, cx| t.cursor_entry_name(cx))
                    .as_deref(),
                Some("a.txt")
            );

            vcx.dispatch_action(ViewFile);
            let viewer = open_viewer_state(&workspace, vcx);
            wait_until(vcx, |vcx| !viewer_rows(&viewer, vcx).is_empty());

            vcx.dispatch_action(crate::viewer::ViewerFind);
            assert!(viewer.read_with(vcx, |v, _| v.find_bar_open()));
            vcx.update(|window, cx| {
                let input = viewer.read(cx).find_input().clone();
                input.update(cx, |s, cx| s.set_value("LINE 77", window, cx));
                viewer.update(cx, |v, cx| v.find(false, cx));
            });
            wait_until(vcx, |vcx| {
                viewer.read_with(vcx, |v, _| v.highlight().is_some())
            });
            wait_until(vcx, |vcx| {
                viewer_rows(&viewer, vcx).iter().any(|r| r == "line 77")
            });
            let hit = viewer.read_with(vcx, |v, _| v.highlight().unwrap());
            assert_eq!(hit.end - hit.start, 7, "case-insensitive by default");

            vcx.update(|window, cx| {
                let input = viewer.read(cx).find_input().clone();
                input.update(cx, |s, cx| s.set_value("no such text", window, cx));
                viewer.update(cx, |v, cx| v.find(false, cx));
            });
            wait_until(vcx, |vcx| {
                viewer.read_with(vcx, |v, _| v.status() == Some("Not found"))
            });

            // Esc closes the find bar first, not the viewer.
            vcx.dispatch_action(crate::viewer::ViewerClose);
            assert!(!viewer.read_with(vcx, |v, _| v.find_bar_open()));
            assert!(workspace.read_with(vcx, |ws, _| ws.viewer.is_some()));

            vcx.dispatch_action(crate::viewer::ViewerNextFile);
            wait_until(vcx, |vcx| {
                viewer.read_with(vcx, |v, _| v.file_name() == "b.txt")
            });
            wait_until(vcx, |vcx| {
                viewer_rows(&viewer, vcx).last().map(String::as_str) == Some("line 3")
            });
            assert_eq!(
                left_table
                    .read_with(vcx, |t, cx| t.cursor_entry_name(cx))
                    .as_deref(),
                Some("b.txt"),
                "the panel cursor follows the viewer"
            );
            // Already at the last file: a no-op.
            vcx.dispatch_action(crate::viewer::ViewerNextFile);
            vcx.run_until_parked();
            assert_eq!(
                viewer.read_with(vcx, |v, _| v.file_name().to_string()),
                "b.txt"
            );
            vcx.dispatch_action(crate::viewer::ViewerPrevFile);
            wait_until(vcx, |vcx| {
                viewer.read_with(vcx, |v, _| v.file_name() == "a.txt")
            });
            assert_eq!(
                left_table
                    .read_with(vcx, |t, cx| t.cursor_entry_name(cx))
                    .as_deref(),
                Some("a.txt")
            );
        });
    }

    fn two_text_files() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_numbered(dir.path(), "a.txt", 3);
        write_numbered(dir.path(), "b.txt", 3);
        dir
    }

    /// Image mode chosen for one file is not carried to the next, which
    /// would hand every file passed to an image decoder.
    #[gpui::test]
    fn image_mode_ends_with_the_file_in_the_viewer(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = two_text_files();
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.dispatch_action(crate::workspace::ViewFile);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.viewer.is_some())
            });
            let viewer = workspace.read_with(vcx, |ws, _| ws.viewer.clone().unwrap());
            let mode = |vcx: &mut VisualTestContext| viewer.read_with(vcx, |v, _| v.mode());
            wait_until(vcx, |vcx| mode(vcx) == Some(crate::viewer::Mode::Text));
            viewer.update(vcx, |v, cx| v.set_mode(crate::viewer::Mode::Image, cx));
            vcx.dispatch_action(crate::viewer::ViewerNextFile);
            assert_ne!(mode(vcx), Some(crate::viewer::Mode::Image));
            wait_until(vcx, |vcx| mode(vcx) == Some(crate::viewer::Mode::Text));

            // Hex, which decodes nothing, does stay.
            viewer.update(vcx, |v, cx| v.set_mode(crate::viewer::Mode::Hex, cx));
            vcx.dispatch_action(crate::viewer::ViewerPrevFile);
            wait_until(vcx, |vcx| {
                viewer.read_with(vcx, |v, _| v.encoding().is_some())
            });
            assert_eq!(mode(vcx), Some(crate::viewer::Mode::Hex));
        });
    }

    fn quick_file(dir: &Path, name: &str) -> QuickTarget {
        QuickTarget::File(ViewTarget {
            place: crate::viewer::ViewPlace {
                location: PanelLocation::Local(dir.to_path_buf()),
                archive: None,
            },
            name: name.to_string(),
        })
    }

    #[gpui::test]
    fn image_mode_ends_with_the_file_in_the_quick_view(cx: &mut TestAppContext) {
        use crate::viewer::Mode;
        with_workspace(cx, |workspace, vcx| {
            let dir = two_text_files();
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.dispatch_action(QuickViewToggle);
            let viewer = quick_view_viewer(&workspace, vcx);
            let file = |name: &str| quick_file(dir.path(), name);
            let mode = |vcx: &mut VisualTestContext| viewer.read_with(vcx, |v, _| v.mode());
            for between in [None, Some(QuickTarget::Nothing)] {
                viewer.update(vcx, |v, cx| v.show(file("a.txt"), cx));
                wait_until(vcx, |vcx| mode(vcx) == Some(Mode::Text));
                viewer.update(vcx, |v, cx| v.set_mode(Mode::Image, cx));
                // The same file again keeps it.
                viewer.update(vcx, |v, cx| v.show(file("a.txt"), cx));
                assert_eq!(mode(vcx), Some(Mode::Image));
                if let Some(between) = between {
                    viewer.update(vcx, |v, cx| v.show(between, cx));
                }
                viewer.update(vcx, |v, cx| v.show(file("b.txt"), cx));
                assert_ne!(mode(vcx), Some(Mode::Image));
                wait_until(vcx, |vcx| mode(vcx) == Some(Mode::Text));
            }
        });
    }

    #[gpui::test]
    fn why_there_is_no_picture_is_not_shown_in_text_mode(cx: &mut TestAppContext) {
        use crate::viewer::Mode;
        with_workspace(cx, |workspace, vcx| {
            let dir = two_text_files();
            std::fs::write(dir.path().join("a.svg"), "<svg").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.dispatch_action(QuickViewToggle);
            let viewer = quick_view_viewer(&workspace, vcx);
            let file = quick_file(dir.path(), "a.svg");
            viewer.update(vcx, |v, cx| v.show(file, cx));
            wait_until(vcx, |vcx| {
                viewer.read_with(vcx, |v, _| v.mode()) == Some(Mode::Text)
            });
            let status = |vcx: &mut VisualTestContext| {
                viewer.read_with(vcx, |v, _| v.status().map(str::to_string))
            };
            for _ in 0..2 {
                viewer.update(vcx, |v, cx| v.set_mode(Mode::Image, cx));
                wait_until(vcx, |vcx| {
                    status(vcx).is_some_and(|s| s.starts_with("This image can't be shown."))
                });
                viewer.update(vcx, |v, cx| v.set_mode(Mode::Text, cx));
                assert_eq!(status(vcx), None);
            }
        });
    }

    /// What the previous file's worker sent last, when the view has moved
    /// on before seeing it, is not taken for the new file's.
    #[gpui::test]
    fn late_answers_about_the_previous_file_are_dropped(cx: &mut TestAppContext) {
        use crate::viewer::Mode;
        with_workspace(cx, |workspace, vcx| {
            let dir = two_text_files();
            let mut png = std::io::Cursor::new(Vec::new());
            // Large enough to be still drawn when the view looks away.
            image::RgbaImage::new(2000, 2000)
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            std::fs::write(dir.path().join("a.png"), png.into_inner()).unwrap();
            let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'/>";
            std::fs::write(dir.path().join("b.svg"), svg).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.dispatch_action(QuickViewToggle);
            let viewer = quick_view_viewer(&workspace, vcx);
            let file = |name: &str| quick_file(dir.path(), name);
            let mode = |vcx: &mut VisualTestContext| viewer.read_with(vcx, |v, _| v.mode());
            let has_image =
                |vcx: &mut VisualTestContext| viewer.read_with(vcx, |v, _| v.has_image());
            // Long enough for the worker to answer, with the view not
            // looking.
            let pause = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));

            // Late "opened": says it is a picture.
            viewer.update(vcx, |v, cx| v.show(file("a.png"), cx));
            pause(300);
            viewer.update(vcx, |v, cx| v.show(file("b.svg"), cx));
            wait_until(vcx, |vcx| mode(vcx).is_some());
            assert_eq!(mode(vcx), Some(Mode::Text));

            // A late picture, under a file and under nothing.
            for next in [file("b.svg"), QuickTarget::Nothing] {
                viewer.update(vcx, |v, cx| v.show(file("a.png"), cx));
                wait_until(vcx, |vcx| mode(vcx) == Some(Mode::Image));
                // The view has looked away, so this answer waits to be seen.
                pause(2000);
                viewer.update(vcx, |v, cx| v.show(next, cx));
                vcx.run_until_parked();
                assert!(!has_image(vcx));
            }
        });
    }

    // -- Ctrl+Q quick view (T-5.3.8) ---------------------------------------

    fn quick_view_viewer(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<ViewerState> {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.quick_view.is_some())
        });
        workspace
            .read_with(vcx, |ws, _| {
                ws.quick_view.as_ref().map(|qv| qv.viewer.clone())
            })
            .expect("the quick view must be open by now")
    }

    /// Waits for `condition`, letting the debounce timer fire on the way:
    /// the timer is scheduled by an observer callback that runs on the
    /// next effects flush, so the clock is advanced on every iteration
    /// (after `wait_until`'s tick), not once up front -- advancing it
    /// before the timer exists leaves the timer waiting for a clock that
    /// never moves again.
    fn settle_quick_view(
        vcx: &mut VisualTestContext,
        mut condition: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        wait_until(vcx, |vcx| {
            vcx.executor()
                .advance_clock(QUICK_VIEW_DEBOUNCE + std::time::Duration::from_millis(10));
            condition(vcx)
        });
    }

    #[gpui::test]
    fn ctrl_q_previews_the_cursor_file_in_the_other_panel_and_follows_the_cursor(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            write_numbered(dir.path(), "a.txt", 100);
            write_numbered(dir.path(), "b.txt", 3);
            std::fs::create_dir(dir.path().join("zdir")).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            wait_until(vcx, |vcx| {
                left_table
                    .read_with(vcx, |t, cx| t.cursor_entry_name(cx))
                    .is_some()
            });
            left_table.update(vcx, |t, cx| t.select_file_by_name("a.txt", cx));

            vcx.dispatch_action(QuickViewToggle);
            let viewer = quick_view_viewer(&workspace, vcx);
            assert_eq!(
                workspace.read_with(vcx, |ws, _| ws.quick_view.as_ref().map(|qv| qv.side)),
                Some(PanelSide::Right),
                "the preview takes the panel opposite the focused one"
            );
            assert!(viewer.read_with(vcx, |v, _| v.embedded()));
            settle_quick_view(vcx, |vcx| {
                viewer_rows(&viewer, vcx).first().map(String::as_str) == Some("line 1")
            });
            assert_eq!(
                viewer.read_with(vcx, |v, _| v.file_name().to_string()),
                "a.txt"
            );
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _| {
                assert!(
                    left_handle.is_focused(window),
                    "the file panel keeps the keyboard"
                );
            });

            // The cursor moves: the preview follows after the debounce.
            left_table.update(vcx, |t, cx| t.select_file_by_name("b.txt", cx));
            settle_quick_view(vcx, |vcx| {
                viewer_rows(&viewer, vcx).last().map(String::as_str) == Some("line 3")
            });
            assert_eq!(
                viewer.read_with(vcx, |v, _| v.file_name().to_string()),
                "b.txt"
            );

            // A directory shows a label, not a page.
            left_table.update(vcx, |t, cx| t.select_file_by_name("zdir", cx));
            settle_quick_view(vcx, |vcx| {
                viewer.read_with(vcx, |v, _| {
                    v.placeholder().is_some_and(|p| p.starts_with("zdir/"))
                })
            });
            assert!(viewer_rows(&viewer, vcx).is_empty());

            // Ctrl+Q again restores the panel.
            vcx.dispatch_action(QuickViewToggle);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.quick_view.is_none())
            });
            vcx.update(|window, _| assert!(left_handle.is_focused(window)));
        });
    }

    #[gpui::test]
    fn tab_enters_the_quick_view_and_esc_leaves_it(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            write_numbered(dir.path(), "a.txt", 10);
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.dispatch_action(QuickViewToggle);
            let viewer = quick_view_viewer(&workspace, vcx);
            settle_quick_view(vcx, |vcx| !viewer_rows(&viewer, vcx).is_empty());

            vcx.dispatch_action(FocusOtherPanel);
            let viewer_handle = viewer.read_with(vcx, |v, cx| v.focus_handle(cx));
            vcx.update(|window, _| {
                assert!(viewer_handle.is_focused(window), "Tab lands on the preview");
            });
            // From inside the preview, commands act on the panel it follows.
            vcx.update(|window, cx| {
                workspace.update(cx, |ws, cx| {
                    assert_eq!(ws.focused_panel_side(window, cx), PanelSide::Left);
                });
            });
            vcx.dispatch_action(FocusOtherPanel);
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _| {
                assert!(
                    left_handle.is_focused(window),
                    "Tab again goes back to the panel"
                );
            });

            vcx.dispatch_action(FocusOtherPanel);
            vcx.dispatch_action(crate::viewer::ViewerClose);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.quick_view.is_none())
            });
            vcx.update(|window, _| {
                assert!(
                    left_handle.is_focused(window),
                    "Esc in the preview closes it and returns"
                );
            });
        });
    }

    // -- T-5.3.7 search (Alt+F7) and feed to panel -----------------------------

    /// `dir/a.rs`, `dir/sub/b.rs`, `dir/sub/c.txt`.
    fn search_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), b"fn a() {} // TODO\n").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/b.rs"), b"fn b() {}\n").unwrap();
        std::fs::write(dir.path().join("sub/c.txt"), b"todo list\n").unwrap();
        dir
    }

    fn open_search_dialog_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<SearchDialogState> {
        vcx.dispatch_action(OpenSearchDialog);
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.search_dialog.is_some())
        });
        workspace
            .read_with(vcx, |ws, _| ws.search_dialog.clone())
            .expect("the search dialog must be open by now")
    }

    /// Types `name` (and `content`) into the dialog, presses Enter in the
    /// name field and waits for the search to finish.
    fn run_search(
        vcx: &mut VisualTestContext,
        dialog: &Entity<SearchDialogState>,
        name: &str,
        content: &str,
    ) {
        dialog.update_in(vcx, |dialog, window, cx| {
            dialog.set_field(0, name, window, cx);
            dialog.set_field(2, content, window, cx);
            dialog.focus_name_field(window, cx);
        });
        press_enter(vcx);
        wait_until(vcx, |vcx| {
            dialog.read_with(vcx, |dialog, _| {
                !dialog.is_running()
                    && dialog.form_error().is_none()
                    && !dialog.results().is_empty()
            })
        });
    }

    fn table_names(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> Vec<String> {
        table.read_with(vcx, |table, cx| {
            let mut names: Vec<String> = table
                .state()
                .read(cx)
                .delegate()
                .model()
                .ordered_names()
                .map(|(_, n)| n.to_string())
                .collect();
            names.sort();
            names
        })
    }

    /// Opens the dialog over the left panel at `dir`, searches `*.rs`
    /// and feeds the results to the panel.
    fn feed_rs_files(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        dir: &Path,
    ) -> Entity<FileTable> {
        focus_left_panel_at(workspace, vcx, dir);
        let dialog = open_search_dialog_state(workspace, vcx);
        run_search(vcx, &dialog, "*.rs", "");
        vcx.dispatch_action(crate::search_dialog::SearchFeedToPanel);
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.search_dialog.is_none())
        });
        workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone())
    }

    #[gpui::test]
    fn alt_f7_opens_the_search_dialog_on_the_focused_panels_folder(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let dialog = open_search_dialog_state(&workspace, vcx);
            dialog.read_with(vcx, |dialog, cx| {
                let memory = dialog.memory(cx);
                assert_eq!(memory.fields.roots, dir.path().to_string_lossy());
                assert_eq!(memory.fields.name, "*");
            });
        });
    }

    /// F9, the GNOME-safe alias (Alt+F7 is GNOME's "move window"), as a
    /// real keystroke from a focused panel -- safe to simulate for the
    /// reason `ctrl_a_opens_the_attributes_dialog_...` gives.
    #[gpui::test]
    fn f9_in_a_panel_opens_the_search_dialog(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.simulate_keystrokes("f9");
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.search_dialog.is_some())
            });
        });
    }

    /// F9 also works from the command line, where Ctrl+F never could: the
    /// input binds Ctrl+F to its own find and swallows it.
    #[gpui::test]
    fn f9_in_the_command_line_opens_the_search_dialog(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.dispatch_action(CmdlineToggleFocus);
            let cl = workspace.read_with(vcx, |ws, _| ws.command_line.clone());
            let handle = cl.read_with(vcx, |cl, cx| cl.focus_handle(cx));
            assert!(vcx.update(|window, _| handle.is_focused(window)));

            vcx.simulate_keystrokes("f9");
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.search_dialog.is_some())
            });
        });
    }

    /// The card is sized to the window: in a short one the result list
    /// gives up rows and the hint line under it stays on screen; in a tall
    /// one the list keeps its full height.
    #[gpui::test]
    fn the_search_dialog_fits_the_window_height(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            focus_left_panel_at(&workspace, vcx, dir.path());
            open_search_dialog_state(&workspace, vcx);

            for height in [px(560.), px(1000.)] {
                vcx.simulate_resize(gpui::size(px(1000.), height));
                vcx.run_until_parked();
                let hints = vcx
                    .debug_bounds("search-dialog-hints")
                    .expect("the hint line is drawn");
                assert!(hints.bottom() <= height, "{height:?}: hints at {hints:?}");
            }
            let hints_bottom = vcx
                .debug_bounds("search-dialog-hints")
                .map(|hints| hints.bottom())
                .unwrap();
            assert!(
                hints_bottom > px(SEARCH_CARD_HEIGHT),
                "a tall window shows the whole card, not a shrunk one: {hints_bottom:?}"
            );
        });
    }

    #[gpui::test]
    fn search_streams_name_and_content_matches(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let dialog = open_search_dialog_state(&workspace, vcx);

            run_search(vcx, &dialog, "*.rs", "");
            let mut found: Vec<PathBuf> = dialog.read_with(vcx, |d, _| {
                d.results().iter().map(|h| h.shown().into_owned()).collect()
            });
            found.sort();
            assert_eq!(
                found,
                [dir.path().join("a.rs"), dir.path().join("sub/b.rs")]
            );

            // Content, case-insensitive by default, across both extensions.
            run_search(vcx, &dialog, "*", "todo");
            let mut found: Vec<PathBuf> = dialog.read_with(vcx, |d, _| {
                d.results().iter().map(|h| h.shown().into_owned()).collect()
            });
            found.sort();
            assert_eq!(
                found,
                [dir.path().join("a.rs"), dir.path().join("sub/c.txt")]
            );

            // Alt+V: case matters now.
            dialog.update(vcx, |d, _| d.options_mut().case_sensitive = true);
            run_search(vcx, &dialog, "*", "TODO");
            let found: Vec<PathBuf> = dialog.read_with(vcx, |d, _| {
                d.results().iter().map(|h| h.shown().into_owned()).collect()
            });
            assert_eq!(found, [dir.path().join("a.rs")]);
        });
    }

    #[gpui::test]
    fn a_bad_field_is_reported_and_starts_nothing(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let dialog = open_search_dialog_state(&workspace, vcx);
            dialog.update_in(vcx, |dialog, window, cx| {
                dialog.set_field(3, "lots", window, cx)
            });
            press_enter(vcx);
            let _ = vcx.update(|window, cx| window.draw(cx));
            dialog.read_with(vcx, |dialog, _| {
                assert!(dialog.form_error().is_some_and(|e| e.contains("lots")));
                assert!(!dialog.is_running());
                assert!(dialog.results().is_empty());
            });
        });
    }

    /// The mark stays below the mistake.
    #[gpui::test]
    fn a_bad_regular_expression_is_told_in_lines(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let dialog = open_search_dialog_state(&workspace, vcx);
            dialog.update_in(vcx, |dialog, window, cx| {
                dialog.options_mut().name_regex = true;
                dialog.set_field(0, "a(\u{202e}", window, cx);
            });
            press_enter(vcx);
            dialog.read_with(vcx, |dialog, _| {
                let error = dialog.form_error().expect("it isn't one");
                assert!(error.contains("\n    a([U+202E]\n     ^"), "{error}");
                assert!(!error.contains("[U+000A]"), "{error}");
            });
        });
    }

    #[gpui::test]
    fn feed_to_panel_lists_results_relative_to_the_search_root(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            let table = feed_rs_files(&workspace, vcx, dir.path());

            assert_eq!(table_names(vcx, &table), ["a.rs", "sub/b.rs"]);
            table.read_with(vcx, |table, _| {
                assert_eq!(table.current_dir(), dir.path());
                assert_eq!(table.fed_listing().map(|f| f.label.as_str()), Some("*.rs"));
            });
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _| assert!(left_handle.is_focused(window)));
        });
    }

    /// The AC's "fully operable synthetic listing": F5 on a nested hit
    /// copies the real file, through the ordinary copy dialog and queue.
    #[gpui::test]
    fn a_fed_listing_is_operable_f5_copies_a_nested_hit(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            let dest = tempfile::tempdir().unwrap();
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &right_table, dest.path().to_path_buf());
            let table = feed_rs_files(&workspace, vcx, dir.path());

            table.update(vcx, |table, cx| table.select_file_by_name("sub/b.rs", cx));
            vcx.dispatch_action(CopyDialog);
            workspace.read_with(vcx, |ws, _| assert!(ws.copy_move_dialog.is_some()));
            press_enter(vcx);

            let copied = dest.path().join("b.rs");
            wait_until(vcx, |vcx| {
                copied.is_file() && workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
            });
            assert_eq!(std::fs::read(&copied).unwrap(), b"fn b() {}\n");
            // The finished job refreshes both panels; the fed one stays fed.
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| !t.state().read(cx).delegate().loading(cx))
            });
            table.read_with(vcx, |table, _| assert!(table.fed_listing().is_some()));
            assert_eq!(table_names(vcx, &table), ["a.rs", "sub/b.rs"]);
        });
    }

    #[gpui::test]
    fn rereading_a_fed_listing_drops_what_is_gone_and_stays_fed(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            let table = feed_rs_files(&workspace, vcx, dir.path());
            std::fs::remove_file(dir.path().join("sub/b.rs")).unwrap();

            table.update(vcx, |table, cx| table.reread_current_dir(true, cx));
            wait_until(vcx, |vcx| table_names(vcx, &table) == ["a.rs"]);
            table.read_with(vcx, |table, _| {
                assert!(table.fed_listing().is_some());
                assert_eq!(table.current_dir(), dir.path());
            });
        });
    }

    // -- T-6.1.13 branch view (Ctrl+B) ----------------------------------------

    /// `top.txt`, `sub/b.txt`, `sub/deep/c.rs`, and `.git/config` (hidden).
    fn branch_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("sub/deep")).unwrap();
        std::fs::create_dir_all(p.join(".git")).unwrap();
        std::fs::write(p.join("top.txt"), b"top\n").unwrap();
        std::fs::write(p.join("sub/b.txt"), b"bee\n").unwrap();
        std::fs::write(p.join("sub/deep/c.rs"), b"fn c() {}\n").unwrap();
        std::fs::write(p.join(".git/config"), b"x\n").unwrap();
        dir
    }

    /// `n` folders of `per` empty files each.
    fn wide_tree(n: usize, per: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for d in 0..n {
            let sub = dir.path().join(format!("d{d:03}"));
            std::fs::create_dir(&sub).unwrap();
            for f in 0..per {
                std::fs::write(sub.join(format!("f{f:04}")), b"").unwrap();
            }
        }
        dir
    }

    fn left_table(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Entity<FileTable> {
        workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone())
    }

    /// Shows `dir` in the focused left panel, presses Ctrl+B and waits for
    /// the walk to finish.
    fn open_branch_view(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        dir: &Path,
    ) -> Entity<FileTable> {
        focus_left_panel_at(workspace, vcx, dir);
        vcx.simulate_keystrokes("ctrl-b");
        let table = left_table(workspace, vcx);
        wait_until(vcx, |vcx| table.read_with(vcx, |t, _| t.branch_done()));
        table
    }

    fn cursor_name(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> Option<String> {
        table.read_with(vcx, |t, cx| {
            t.state().read(cx).delegate().cursor_entry_name()
        })
    }

    fn files(names: &[&str]) -> Vec<(String, duet_types::Metadata)> {
        names
            .iter()
            .map(|n| {
                (
                    n.to_string(),
                    duet_types::Metadata::minimal(duet_types::EntryKind::File),
                )
            })
            .collect()
    }

    #[gpui::test]
    fn ctrl_b_lists_every_file_below_by_relative_path_and_toggles_back(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = branch_tree();
            let table = open_branch_view(&workspace, vcx, dir.path());

            // Files only, named relative to the folder; dot-folders are
            // skipped by default (`navigation.branch_view_show_hidden`),
            // and the header says so.
            assert_eq!(
                table_names(vcx, &table),
                ["sub/b.txt", "sub/deep/c.rs", "top.txt"]
            );
            table.read_with(vcx, |t, _| {
                assert!(t.is_branch_view());
                assert_eq!(t.current_dir(), dir.path());
                assert_eq!(t.branch_status_text(), None);
            });
            let (header, footer) =
                workspace.read_with(vcx, |ws, cx| panel_header_footer(&ws.left_panel, cx));
            assert_eq!(
                header.fed.as_ref().map(|f| f.as_ref()),
                Some("Branch view (hidden files not listed)")
            );
            assert!(footer.starts_with("0 of 3 files selected"), "{footer}");
            // Untouched, the cursor is on the first file.
            assert_eq!(cursor_name(vcx, &table).as_deref(), Some("sub/b.txt"));

            // Ctrl+B again: the folder's own listing, the cursor on the
            // folder the cursor file was in.
            table.update(vcx, |t, cx| t.select_file_by_name("sub/deep/c.rs", cx));
            vcx.simulate_keystrokes("ctrl-b");
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| {
                    !t.is_branch_view() && !t.state().read(cx).delegate().loading(cx)
                })
            });
            assert_eq!(table_names(vcx, &table), [".git", "sub", "top.txt"]);
            assert_eq!(cursor_name(vcx, &table).as_deref(), Some("sub"));
        });
    }

    /// `..`/Backspace in a branch view is Ctrl+B: same folder, history
    /// untouched, the cursor on the folder.
    #[gpui::test]
    fn backspace_leaves_a_branch_view_without_touching_the_history(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = branch_tree();
            let table = open_branch_view(&workspace, vcx, dir.path());
            let history = table.read_with(vcx, |t, _| t.history_back_len_for_test());
            table.update(vcx, |t, cx| t.select_file_by_name("sub/deep/c.rs", cx));
            vcx.simulate_keystrokes("backspace");
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| {
                    !t.is_branch_view() && !t.state().read(cx).delegate().loading(cx)
                })
            });
            table.read_with(vcx, |t, _| {
                assert_eq!(t.current_dir(), dir.path());
                assert_eq!(t.history_back_len_for_test(), history);
            });
            assert_eq!(cursor_name(vcx, &table).as_deref(), Some("sub"));
        });
    }

    #[gpui::test]
    fn the_branch_view_shows_hidden_files_when_the_setting_says_so(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some("schema_version = 1\n\n[navigation]\nbranch_view_show_hidden = true\n"),
            |workspace, vcx, _| {
                let dir = branch_tree();
                let table = open_branch_view(&workspace, vcx, dir.path());
                assert_eq!(
                    table_names(vcx, &table),
                    [".git/config", "sub/b.txt", "sub/deep/c.rs", "top.txt"]
                );
                table.read_with(vcx, |t, _| {
                    assert_eq!(t.branch_header_text(), "Branch view")
                });
            },
        );
    }

    /// `navigation.branch_view_max_entries` bounds the listing, and the
    /// footer says it stopped.
    #[gpui::test]
    fn the_branch_view_stops_at_its_entry_cap(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some("schema_version = 1\n\n[navigation]\nbranch_view_max_entries = 5\n"),
            |workspace, vcx, _| {
                let dir = wide_tree(3, 4);
                let table = open_branch_view(&workspace, vcx, dir.path());
                assert_eq!(table_names(vcx, &table).len(), 5);
                // Exactly at the cap is not past it: a tree of five lists
                // in full, with no "stopped" message.
                let five = wide_tree(1, 5);
                let table = open_branch_view(&workspace, vcx, five.path());
                assert_eq!(table_names(vcx, &table).len(), 5);
                table.read_with(vcx, |t, _| assert_eq!(t.branch_status_text(), None));
                let dir = wide_tree(3, 4);
                let table = open_branch_view(&workspace, vcx, dir.path());
                table.read_with(vcx, |t, _| {
                    assert_eq!(
                        t.branch_status_text().as_deref(),
                        Some("Listing stopped at 5 files (navigation.branch_view_max_entries)")
                    );
                });
            },
        );
    }

    /// The AC's "remains fully operable": operations act on the real
    /// files below, Enter's target is the real path, and the palette
    /// command toggles too.
    #[gpui::test]
    fn a_branch_view_is_operable_f5_copies_a_nested_file(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = branch_tree();
            let dest = tempfile::tempdir().unwrap();
            let right_table =
                workspace.read_with(vcx, |ws, cx| ws.right_panel.read(cx).active_table().clone());
            navigate_panel_to(vcx, &right_table, dest.path().to_path_buf());
            let table = open_branch_view(&workspace, vcx, dir.path());

            table.update(vcx, |t, cx| t.select_file_by_name("sub/deep/c.rs", cx));
            table.read_with(vcx, |t, cx| {
                assert_eq!(
                    t.cursor_file_path(cx),
                    Some(dir.path().join("sub/deep/c.rs"))
                );
            });
            vcx.dispatch_action(CopyDialog);
            workspace.read_with(vcx, |ws, _| assert!(ws.copy_move_dialog.is_some()));
            press_enter(vcx);
            let copied = dest.path().join("c.rs");
            wait_until(vcx, |vcx| {
                copied.is_file() && workspace.read_with(vcx, |ws, _| ws.copy_move_dialog.is_none())
            });
            assert_eq!(std::fs::read(&copied).unwrap(), b"fn c() {}\n");
            // The refresh after the job walks again; the view stays a
            // branch view and the cursor comes back to its file.
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, _| t.is_branch_view() && t.branch_done())
                    && cursor_name(vcx, &table).as_deref() == Some("sub/deep/c.rs")
            });
            assert_eq!(
                table_names(vcx, &table),
                ["sub/b.txt", "sub/deep/c.rs", "top.txt"]
            );

            // The palette command leaves it again.
            workspace.update_in(vcx, |ws, window, cx| {
                ws.dispatch_palette_command(
                    &CommandId::new("panel.branch_view").unwrap(),
                    "Toggle branch view",
                    window,
                    cx,
                )
            });
            table.read_with(vcx, |t, _| assert!(!t.is_branch_view()));
        });
    }

    /// F8 deletes the real file; the reread after the job drops it and
    /// puts the cursor on the next file, as TC does.
    #[gpui::test]
    fn f8_in_a_branch_view_deletes_the_real_file_and_the_cursor_moves_on(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = branch_tree();
                let table = open_branch_view(&workspace, vcx, dir.path());
                table.update(vcx, |t, cx| t.select_file_by_name("sub/b.txt", cx));
                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);
                state.read_with(vcx, |d, _| {
                    assert_eq!(
                        d.title_text(),
                        "Delete \u{201c}sub/b.txt\u{201d} permanently?"
                    );
                });
                vcx.dispatch_action(ConfirmDelete);
                wait_until(vcx, |vcx| {
                    !dir.path().join("sub/b.txt").exists()
                        && table.read_with(vcx, |t, _| t.branch_done())
                        && table_names(vcx, &table) == ["sub/deep/c.rs", "top.txt"]
                });
                assert!(dir.path().join("top.txt").exists());
                assert_eq!(cursor_name(vcx, &table).as_deref(), Some("sub/deep/c.rs"));
            },
        );
    }

    /// The delete confirmation says where a flat list's items come from.
    #[gpui::test]
    fn the_delete_confirmation_lists_where_flat_items_come_from(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = branch_tree();
            let table = open_branch_view(&workspace, vcx, dir.path());
            table.update(vcx, |t, cx| {
                t.with_selection(cx, crate::file_table::FileTableDelegate::select_all)
            });
            vcx.dispatch_action(DeleteDialog);
            let state = open_delete_dialog_state(&workspace, vcx);
            let base = dir
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            state.read_with(vcx, |d, _| {
                assert_eq!(d.title_text(), "Move 3 items to trash?");
                assert_eq!(
                    d.scope_lines(),
                    [
                        format!("From 3 folders in \u{201c}{base}\u{201d}:"),
                        "sub/b.txt".to_string(),
                        "sub/deep/c.rs".to_string(),
                        "top.txt".to_string(),
                    ]
                );
            });
            press_escape(vcx);
        });
    }

    /// The safety check before planning: a folder between the panel's
    /// folder and the entry swapped for a symlink refuses the operation,
    /// so F8 cannot delete a file outside the tree.
    #[gpui::test]
    fn f8_refuses_when_a_folder_was_replaced_by_a_symlink(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "always", true)),
            |workspace, vcx, _data_dir| {
                let dir = branch_tree();
                let outside = tempfile::tempdir().unwrap();
                std::fs::write(outside.path().join("c.rs"), b"precious").unwrap();
                let table = open_branch_view(&workspace, vcx, dir.path());
                table.update(vcx, |t, cx| t.select_file_by_name("sub/deep/c.rs", cx));
                // After listing: `sub/deep` becomes a link to the outside.
                std::fs::remove_file(dir.path().join("sub/deep/c.rs")).unwrap();
                std::fs::remove_dir(dir.path().join("sub/deep")).unwrap();
                std::os::unix::fs::symlink(outside.path(), dir.path().join("sub/deep")).unwrap();
                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);
                vcx.dispatch_action(ConfirmDelete);
                wait_until(vcx, |vcx| state.read_with(vcx, |d, _| !d.is_busy()));
                // Refused: the dialog stays open (with a toast saying why)
                // and the file outside is untouched.
                workspace.read_with(vcx, |ws, _| assert!(ws.delete_dialog.is_some()));
                assert_eq!(
                    std::fs::read(outside.path().join("c.rs")).unwrap(),
                    b"precious"
                );
            },
        );
    }

    /// Selection is by entry id, so entries streaming in -- before and
    /// after the selected one in the sort order -- leave it selected, and
    /// the cursor, once the user moved it, stays on its entry.
    #[gpui::test]
    fn the_selection_and_cursor_survive_entries_streaming_in(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = branch_tree();
            let table = open_branch_view(&workspace, vcx, dir.path());
            table.update(vcx, |t, cx| t.select_file_by_name("sub/b.txt", cx));
            vcx.simulate_keystrokes("insert");
            table.update(vcx, |t, cx| t.select_file_by_name("sub/deep/c.rs", cx));
            table.update(vcx, |t, cx| {
                t.feed_branch_entries_for_test(
                    files(&["a/first.txt", "sub/a.txt", "zz/last.txt"]),
                    false,
                    cx,
                )
            });
            table.read_with(vcx, |t, cx| {
                let delegate = t.state().read(cx).delegate();
                assert_eq!(
                    delegate.selected_names(),
                    std::collections::HashSet::from(["sub/b.txt".to_string()])
                );
                assert_eq!(
                    delegate.cursor_entry_name().as_deref(),
                    Some("sub/deep/c.rs")
                );
            });
            assert_eq!(table_names(vcx, &table).len(), 6);
        });
    }

    /// Untouched, the view stays at the top with the cursor on the first
    /// file however the list grows -- it does not follow the first file
    /// that happened to arrive.
    #[gpui::test]
    fn an_untouched_branch_view_keeps_the_cursor_on_the_first_row(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let table = open_branch_view(&workspace, vcx, dir.path());
            table.update(vcx, |t, cx| {
                t.feed_branch_entries_for_test(files(&["m/1", "n/2"]), false, cx);
                t.feed_branch_entries_for_test(files(&["a/0", "b/0"]), false, cx);
            });
            assert_eq!(cursor_name(vcx, &table).as_deref(), Some("a/0"));
            table.read_with(vcx, |t, cx| {
                assert_eq!(t.state().read(cx).delegate().display_row(), Some(1));
            });
        });
    }

    /// A reread gives back the selection and cursor by name -- but never
    /// over what the user did since: after they moved the cursor and
    /// cleared the selection, the old entries arriving change neither.
    #[gpui::test]
    fn a_reread_never_overrides_what_the_user_did_meanwhile(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let table = open_branch_view(&workspace, vcx, dir.path());
            let old = ["a/1", "a/2", "b/3", "b/4"];
            table.update(vcx, |t, cx| {
                t.feed_branch_entries_for_test(files(&old), true, cx);
                t.select_file_by_name("b/3", cx);
                t.with_selection(cx, crate::file_table::FileTableDelegate::select_all);
                // F2 (no ticking: the real walk of the empty folder stays
                // out of the way).
                t.reread_current_dir(true, cx);
            });
            table.read_with(vcx, |t, _| {
                assert_eq!(t.branch_restore_pending(), (4, Some("b/3".to_string())));
            });
            table.update(vcx, |t, cx| {
                // The first half comes back: restored.
                t.feed_branch_entries_for_test(files(&old[..2]), false, cx);
            });
            table.read_with(vcx, |t, cx| {
                assert_eq!(t.state().read(cx).delegate().selected_names().len(), 2);
            });
            table.update(vcx, |t, cx| {
                // The user moves the cursor and clears the selection.
                t.select_file_by_name("a/2", cx);
                t.with_selection(cx, crate::file_table::FileTableDelegate::deselect_all);
                // The rest comes back, the old cursor entry with it.
                t.feed_branch_entries_for_test(files(&old[2..]), true, cx);
            });
            table.read_with(vcx, |t, cx| {
                let delegate = t.state().read(cx).delegate();
                assert!(delegate.selected_names().is_empty());
                assert_eq!(delegate.cursor_entry_name().as_deref(), Some("a/2"));
            });
        });
    }

    /// Two rereads close together (two jobs finishing): the second one
    /// carries over what the first had not restored yet.
    #[gpui::test]
    fn a_second_reread_during_a_refill_keeps_the_whole_restore(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let table = open_branch_view(&workspace, vcx, dir.path());
            let old = ["a/1", "a/2", "b/3", "b/4"];
            table.update(vcx, |t, cx| {
                t.feed_branch_entries_for_test(files(&old), true, cx);
                t.select_file_by_name("b/3", cx);
                t.with_selection(cx, crate::file_table::FileTableDelegate::select_all);
                t.reread_current_dir(true, cx);
                t.feed_branch_entries_for_test(files(&old[..2]), false, cx);
                // The second reread, half-way through the refill.
                t.reread_current_dir(true, cx);
            });
            table.read_with(vcx, |t, _| {
                assert_eq!(t.branch_restore_pending(), (4, Some("b/3".to_string())));
            });
            table.update(vcx, |t, cx| {
                t.feed_branch_entries_for_test(files(&old), true, cx)
            });
            table.read_with(vcx, |t, cx| {
                let delegate = t.state().read(cx).delegate();
                assert_eq!(delegate.selected_names().len(), 4);
                assert_eq!(delegate.cursor_entry_name().as_deref(), Some("b/3"));
            });
        });
    }

    /// The user's commands count even when they leave nothing different
    /// to see: Num- on a still-empty refill, Up onto `..`.
    #[gpui::test]
    fn user_commands_before_anything_arrives_stop_the_restore(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let table = open_branch_view(&workspace, vcx, dir.path());
            let old = ["a/1", "b/3"];
            table.update(vcx, |t, cx| {
                t.feed_branch_entries_for_test(files(&old), true, cx);
                t.select_file_by_name("b/3", cx);
                t.with_selection(cx, crate::file_table::FileTableDelegate::select_all);
                t.reread_current_dir(true, cx);
                // Nothing has come back yet: deselecting changes nothing
                // visible, Up lands on `..`.
                t.with_selection(cx, crate::file_table::FileTableDelegate::deselect_all);
                t.with_selection(cx, |d| {
                    d.move_cursor_to(0);
                });
                t.feed_branch_entries_for_test(files(&old), true, cx);
            });
            table.read_with(vcx, |t, cx| {
                let delegate = t.state().read(cx).delegate();
                assert!(delegate.selected_names().is_empty());
                assert_eq!(delegate.cursor_entry_name(), None, "still on ..");
            });
        });
    }

    /// While listing, F8 always asks -- even with `confirm_delete =
    /// "never"` -- and the dialog names the file.
    #[gpui::test]
    fn f8_while_listing_always_confirms_and_names_the_file(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some(&delete_settings("permanent", "never", true)),
            |workspace, vcx, _data_dir| {
                let dir = wide_tree(40, 500);
                let (table, _slot) = start_a_stalled_branch_view(&workspace, vcx, dir.path());
                table.update(vcx, |t, cx| {
                    t.feed_branch_entries_for_test(files(&["d000/f0000"]), false, cx)
                });
                focus_left_panel(&workspace, vcx);
                vcx.dispatch_action(DeleteDialog);
                let state = open_delete_dialog_state(&workspace, vcx);
                state.read_with(vcx, |d, _| {
                    assert_eq!(
                        d.title_text(),
                        "Delete \u{201c}d000/f0000\u{201d} permanently?"
                    );
                    assert_eq!(
                        d.scope_lines(),
                        [crate::flat_source::STILL_LISTING.to_string()]
                    );
                });
                assert!(dir.path().join("d000/f0000").exists());
                press_escape(vcx);
            },
        );
    }

    #[gpui::test]
    fn quick_search_finds_a_nested_file_in_a_branch_view(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = branch_tree();
            let table = open_branch_view(&workspace, vcx, dir.path());
            vcx.simulate_keystrokes("c period r s");
            assert_eq!(cursor_name(vcx, &table).as_deref(), Some("sub/deep/c.rs"));
            table.read_with(vcx, |t, _| assert!(t.is_branch_view()));
        });
    }

    /// Starts a branch view of a 20k-file tree without letting the UI
    /// take anything, and waits (on the walk's own counter, without
    /// running the UI's executor) until the walk is under way. With the
    /// queues as small as they are in tests, the walk then waits on the
    /// table, far from done.
    fn start_a_stalled_branch_view(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        dir: &Path,
    ) -> (
        Entity<FileTable>,
        Arc<std::sync::Mutex<Option<duet_vfs::walk::WalkSummary>>>,
    ) {
        focus_left_panel_at(workspace, vcx, dir);
        let table = left_table(workspace, vcx);
        table.update(vcx, |t, cx| t.toggle_branch_view(cx));
        let (slot, walked) = table.read_with(vcx, |t, _| {
            (
                t.branch_summary_slot().expect("a branch view is showing"),
                t.branch_walked_handle().expect("a branch view is showing"),
            )
        });
        let deadline = std::time::Instant::now() + WAIT_UNTIL_DEADLINE;
        while walked.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the walk never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            slot.lock().unwrap().is_none(),
            "the walk cannot have finished"
        );
        (table, slot)
    }

    /// Leaving the view stops the walk.
    #[gpui::test]
    fn leaving_a_branch_view_cancels_its_walk(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = wide_tree(40, 500);
            let (table, slot) = start_a_stalled_branch_view(&workspace, vcx, dir.path());
            vcx.simulate_keystrokes("backspace");
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| {
                    !t.is_branch_view() && !t.state().read(cx).delegate().loading(cx)
                })
            });
            wait_until_no_draw(vcx, |_| slot.lock().unwrap().is_some());
            let summary = slot.lock().unwrap().unwrap();
            assert!(summary.cancelled, "{summary:?}");
            assert!(summary.entries < 20_000, "{summary:?}");
            assert_eq!(table_names(vcx, &table).len(), 40);
        });
    }

    /// Esc stops a running walk and keeps what was listed.
    #[gpui::test]
    fn esc_stops_the_walk_and_keeps_the_partial_list(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = wide_tree(40, 500);
            let (table, slot) = start_a_stalled_branch_view(&workspace, vcx, dir.path());
            // What the table has taken so far.
            table.update(vcx, |t, cx| {
                t.feed_branch_entries_for_test(files(&["x/1", "x/2"]), false, cx)
            });
            vcx.simulate_keystrokes("escape");
            table.read_with(vcx, |t, _| {
                assert!(t.is_branch_view());
                assert!(t.branch_done());
                assert_eq!(
                    t.branch_status_text().as_deref(),
                    Some("Listing stopped. F2 lists again.")
                );
            });
            wait_until_no_draw(vcx, |_| slot.lock().unwrap().is_some());
            assert!(slot.lock().unwrap().unwrap().cancelled);
            assert_eq!(table_names(vcx, &table), ["x/1", "x/2"]);
        });
    }

    #[gpui::test]
    fn the_footer_reports_progress_and_unreadable_folders(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;
        with_workspace(cx, |workspace, vcx| {
            let dir = branch_tree();
            let locked = dir.path().join("sub/deep");
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let readable = std::fs::read_dir(&locked).is_ok();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table = left_table(&workspace, vcx);
            table.update(vcx, |t, cx| t.toggle_branch_view(cx));
            table.read_with(vcx, |t, _| {
                assert_eq!(
                    t.branch_status_text().as_deref(),
                    Some("Listing\u{2026} 0 files")
                );
            });
            wait_until(vcx, |vcx| table.read_with(vcx, |t, _| t.branch_done()));
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            if readable {
                return; // running as root: nothing is unreadable
            }
            assert_eq!(table_names(vcx, &table), ["sub/b.txt", "top.txt"]);
            let (_, footer) =
                workspace.read_with(vcx, |ws, cx| panel_header_footer(&ws.left_panel, cx));
            assert!(
                footer.ends_with("1 folder could not be read; its files are not listed"),
                "{footer}"
            );
        });
    }

    /// FR-SEL-04 fixture: `keep.txt`, `gone.txt` and `cursor.txt` in a
    /// fresh directory shown in the left panel, `keep.txt` and `gone.txt`
    /// selected, the cursor on `cursor.txt`; then `gone.txt` is deleted
    /// and `new.txt` created behind the panel's back.
    fn selection_reread_fixture(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> (tempfile::TempDir, Entity<FileTable>) {
        let dir = tempfile::tempdir().unwrap();
        for name in ["keep.txt", "gone.txt", "cursor.txt"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        focus_left_panel_at(workspace, vcx, dir.path());
        let table =
            workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
        table.update(vcx, |table, cx| {
            table.state().update(cx, |state, _| {
                let delegate = state.delegate_mut();
                delegate.select_row_by_name_row("cursor.txt");
                let model = delegate.model_mut();
                let ids: Vec<EntryId> = model
                    .ordered_names()
                    .filter(|(_, name)| ["keep.txt", "gone.txt"].contains(name))
                    .map(|(id, _)| id)
                    .collect();
                model.select_many(ids);
            });
        });
        std::fs::remove_file(dir.path().join("gone.txt")).unwrap();
        std::fs::write(dir.path().join("new.txt"), b"new").unwrap();
        (dir, table)
    }

    fn selected_names_of(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> Vec<String> {
        table.read_with(vcx, |table, cx| {
            let mut names: Vec<String> = table
                .state()
                .read(cx)
                .delegate()
                .selected_names()
                .into_iter()
                .collect();
            names.sort();
            names
        })
    }

    fn wait_for_reread(vcx: &mut VisualTestContext, table: &Entity<FileTable>) {
        wait_until(vcx, |vcx| {
            table_names(vcx, table) == ["cursor.txt", "keep.txt", "new.txt"]
                && table.read_with(vcx, |t, cx| !t.state().read(cx).delegate().loading(cx))
        });
    }

    /// FR-SEL-04, `restore_selection_after_operation = true` (the
    /// default): the reread after a job keeps what is still there
    /// selected, drops what is gone, and the cursor stays on its entry.
    #[gpui::test]
    fn reread_keeps_surviving_selection(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (_dir, table) = selection_reread_fixture(&workspace, vcx);
            workspace.update(vcx, |ws, cx| {
                ws.request_panel_refresh_after_job();
                cx.notify();
            });
            wait_for_reread(vcx, &table);
            assert_eq!(selected_names_of(vcx, &table), ["keep.txt"]);
            let cursor = table.read_with(vcx, |t, cx| t.cursor_entry_name(cx));
            assert_eq!(cursor.as_deref(), Some("cursor.txt"));
            table.read_with(vcx, |t, cx| {
                let stats = t.state().read(cx).delegate().model().selection_stats();
                assert_eq!(
                    (stats.count, stats.total_bytes),
                    (1, "keep.txt".len() as u64)
                );
            });
        });
    }

    /// FR-SEL-04 with `restore_selection_after_operation = false`: the
    /// reread after a job clears the selection, but the cursor still stays
    /// on its entry.
    #[gpui::test]
    fn post_job_reread_drops_the_selection_when_restore_is_off(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some("schema_version = 1\n\n[selection]\nrestore_selection_after_operation = false\n"),
            |workspace, vcx, _data_dir| {
                let (_dir, table) = selection_reread_fixture(&workspace, vcx);
                workspace.update(vcx, |ws, cx| {
                    ws.request_panel_refresh_after_job();
                    cx.notify();
                });
                // A live refresh of the fixture's changes keeps the
                // selection and may land first; wait for the post-job one.
                wait_until(vcx, |vcx| selected_names_of(vcx, &table).is_empty());
                wait_for_reread(vcx, &table);
                assert!(selected_names_of(vcx, &table).is_empty());
                let cursor = table.read_with(vcx, |t, cx| t.cursor_entry_name(cx));
                assert_eq!(cursor.as_deref(), Some("cursor.txt"));
            },
        );
    }

    /// FR-SEL-04: the setting governs only the reread after a job; any
    /// other reread (here the one after a command-line command) keeps the
    /// selection even with it off.
    #[gpui::test]
    fn other_rereads_keep_the_selection_when_restore_is_off(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some("schema_version = 1\n\n[selection]\nrestore_selection_after_operation = false\n"),
            |workspace, vcx, _data_dir| {
                let (_dir, table) = selection_reread_fixture(&workspace, vcx);
                workspace.update(vcx, |ws, cx| ws.request_panel_refresh(cx));
                wait_for_reread(vcx, &table);
                assert_eq!(selected_names_of(vcx, &table), ["keep.txt"]);
            },
        );
    }

    // -- T-3.2.5 live refresh ----------------------------------------------

    /// [`wait_until`] for live refresh: each check also moves GPUI's fake
    /// clock on by 100 ms, so the refresh throttle's timers (500 ms) come
    /// due while the real watcher thread delivers its events. No draw
    /// between checks: nothing here waits on `render`.
    #[track_caller]
    fn wait_until_live(
        vcx: &mut VisualTestContext,
        mut condition: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        wait_until_inner(vcx, false, std::panic::Location::caller(), |vcx| {
            vcx.background_executor
                .advance_clock(std::time::Duration::from_millis(100));
            condition(vcx)
        });
    }

    fn left_active_table(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<FileTable> {
        workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone())
    }

    /// Waits until `table` watches `dir` with the watch in place, so a
    /// change made after this is reported.
    #[track_caller]
    fn wait_for_watch(vcx: &mut VisualTestContext, table: &Entity<FileTable>, dir: &Path) {
        wait_until_live(vcx, |vcx| {
            table.read_with(vcx, |t, _| t.watching() == Some((dir, true)))
        });
    }

    fn cursor_of(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> Option<String> {
        table.read_with(vcx, |t, cx| t.cursor_entry_name(cx))
    }

    /// T-3.2.5: a file another program creates in the shown directory
    /// appears, and one it deletes disappears, without the user doing
    /// anything -- and the selection of the others and the cursor stay.
    #[gpui::test]
    fn changes_made_outside_duet_show_up_keeping_selection_and_cursor(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            for name in ["a.txt", "b.txt", "c.txt"] {
                std::fs::write(dir.path().join(name), name).unwrap();
            }
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &table, dir.path());
            table.update(vcx, |table, cx| {
                table.state().update(cx, |state, _| {
                    let delegate = state.delegate_mut();
                    delegate.select_row_by_name_row("c.txt");
                    let model = delegate.model_mut();
                    let ids: Vec<EntryId> = model
                        .ordered_names()
                        .filter(|(_, name)| ["a.txt", "c.txt"].contains(name))
                        .map(|(id, _)| id)
                        .collect();
                    model.select_many(ids);
                });
            });

            std::fs::write(dir.path().join("new.txt"), b"new").unwrap();
            wait_until_live(vcx, |vcx| {
                table_names(vcx, &table) == ["a.txt", "b.txt", "c.txt", "new.txt"]
            });
            assert_eq!(selected_names_of(vcx, &table), ["a.txt", "c.txt"]);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("c.txt"));

            std::fs::remove_file(dir.path().join("b.txt")).unwrap();
            wait_until_live(vcx, |vcx| {
                table_names(vcx, &table) == ["a.txt", "c.txt", "new.txt"]
            });
            assert_eq!(selected_names_of(vcx, &table), ["a.txt", "c.txt"]);
            assert_eq!(cursor_of(vcx, &table).as_deref(), Some("c.txt"));
            table.read_with(vcx, |t, cx| {
                assert!(
                    !t.state().read(cx).delegate().loading(cx),
                    "no loading flash"
                );
                assert!(t.live_rereads() >= 2);
            });
        });
    }

    /// T-3.2.5: a reread reads the directory, and reading it is not a
    /// change -- otherwise every live reread would set off the next one
    /// (found in the smoke run: a refresh every 500 ms on an idle
    /// directory).
    #[gpui::test]
    fn a_reread_does_not_set_off_a_live_refresh(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &table, dir.path());

            table.update(vcx, |t, cx| t.reread_current_dir(true, cx));
            // A second of real time (the watcher's debounce is 50 ms)
            // and ten seconds of the throttle's clock.
            let start = std::time::Instant::now();
            wait_until_live(vcx, |_| {
                start.elapsed() >= std::time::Duration::from_secs(1)
            });
            table.read_with(vcx, |t, cx| {
                assert!(!t.state().read(cx).delegate().loading(cx));
                assert_eq!(
                    t.live_rereads(),
                    0,
                    "the reread's own reads were taken as a change"
                );
            });
        });
    }

    /// T-3.2.5: a burst of a thousand creates is throttled -- live rereads
    /// at least 500 ms apart on the throttle's clock -- and the panel ends
    /// up showing every file (the trailing reread).
    #[gpui::test]
    fn a_burst_of_creates_is_throttled(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &table, dir.path());
            let before = table.read_with(vcx, |t, _| t.live_rereads());

            for i in 0..1000 {
                std::fs::write(dir.path().join(format!("f{i:04}")), b"x").unwrap();
            }
            wait_until_live(vcx, |vcx| table_names(vcx, &table).len() == 1000);
            table.read_with(vcx, |t, _| {
                assert!(t.live_rereads() > before);
                let times = t.live_reread_times();
                for pair in times.windows(2) {
                    assert!(
                        pair[1] - pair[0] >= crate::live_refresh::MIN_REFRESH_INTERVAL,
                        "two live rereads {:?} apart",
                        pair[1] - pair[0]
                    );
                }
            });
        });
    }

    /// T-3.2.5: navigating points the watch at the new directory.
    #[gpui::test]
    fn navigation_points_the_watch_at_the_new_directory(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let one = tempfile::tempdir().unwrap();
            let two = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, one.path());
            let table = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &table, one.path());

            navigate_panel_to(vcx, &table, two.path().to_path_buf());
            wait_for_watch(vcx, &table, two.path());
            std::fs::write(two.path().join("new.txt"), b"new").unwrap();
            wait_until_live(vcx, |vcx| table_names(vcx, &table) == ["new.txt"]);
        });
    }

    /// T-3.2.5: only the shown tab watches; a hidden tab misses changes
    /// while hidden and rereads its directory when shown again.
    #[gpui::test]
    fn a_hidden_tab_does_not_watch_and_catches_up_when_shown(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let first = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &first, dir.path());

            let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
            panel.update_in(vcx, |panel, window, cx| panel.new_tab(window, cx));
            let second = left_active_table(&workspace, vcx);
            assert_ne!(first, second);
            wait_for_watch(vcx, &second, dir.path());
            wait_until_live(vcx, |vcx| {
                first.read_with(vcx, |t, _| t.watching().is_none())
            });

            std::fs::write(dir.path().join("while-hidden.txt"), b"x").unwrap();
            wait_until_live(vcx, |vcx| {
                table_names(vcx, &second) == ["a.txt", "while-hidden.txt"]
            });
            assert_eq!(
                table_names(vcx, &first),
                ["a.txt"],
                "the hidden tab did not reread"
            );

            panel.update_in(vcx, |panel, window, cx| panel.switch_to(0, window, cx));
            wait_until_live(vcx, |vcx| {
                table_names(vcx, &first) == ["a.txt", "while-hidden.txt"]
            });
            wait_for_watch(vcx, &first, dir.path());
            second.read_with(vcx, |t, _| assert!(t.watching().is_none()));
        });
    }

    /// T-3.2.5: a change made just before its tab is hidden -- before the
    /// tab had a chance to reread -- is not lost: the tab's listing is
    /// checked against the disk when it is shown again.
    #[gpui::test]
    fn a_change_just_before_hiding_shows_when_the_tab_returns(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let first = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &first, dir.path());

            // No tick between the change and the switch.
            std::fs::write(dir.path().join("late.txt"), b"x").unwrap();
            let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
            panel.update_in(vcx, |panel, window, cx| panel.new_tab(window, cx));
            let second = left_active_table(&workspace, vcx);
            wait_until_live(vcx, |vcx| {
                table_names(vcx, &second) == ["a.txt", "late.txt"]
            });
            assert_eq!(table_names(vcx, &first), ["a.txt"]);

            panel.update_in(vcx, |panel, window, cx| panel.switch_to(0, window, cx));
            wait_until_live(vcx, |vcx| table_names(vcx, &first) == ["a.txt", "late.txt"]);
        });
    }

    /// T-3.2.5, TC's behaviour: when the shown directory is deleted, the
    /// panel moves up to the nearest directory that exists and says so.
    #[gpui::test]
    fn a_deleted_directory_moves_the_panel_up(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let root = tempfile::tempdir().unwrap();
            let gone = root.path().join("gone/deeper");
            std::fs::create_dir_all(&gone).unwrap();
            std::fs::write(root.path().join("keep.txt"), b"x").unwrap();
            focus_left_panel_at(&workspace, vcx, &gone);
            let table = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &table, &gone);

            std::fs::remove_dir_all(root.path().join("gone")).unwrap();
            wait_until_live(vcx, |vcx| {
                table.read_with(vcx, |t, _| t.current_dir() == root.path())
                    && table_names(vcx, &table) == ["keep.txt"]
            });
            table.read_with(vcx, |t, _| {
                let notice = t.last_live_notice().unwrap_or_default();
                assert!(notice.contains("no longer exists"), "{notice}");
            });
            wait_for_watch(vcx, &table, root.path());
        });
    }

    /// T-3.2.5: `rm -rf d && mkdir d` on the shown directory -- the
    /// reread succeeds (there is a `d` again), and the watch, which was on
    /// the deleted directory, is pointed at the new one: changes in it
    /// keep showing up. The old directory is held open meanwhile (as a
    /// shell whose working directory it is would), so inotify never
    /// reports it deleted: the new directory is told apart by its inode.
    #[gpui::test]
    fn a_replaced_directory_keeps_being_followed(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("d");
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("old.txt"), b"x").unwrap();
            focus_left_panel_at(&workspace, vcx, &dir);
            let table = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &table, &dir);

            let hold = std::fs::File::open(&dir).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
            std::fs::create_dir(&dir).unwrap();
            wait_until_live(vcx, |vcx| {
                table_names(vcx, &table).is_empty()
                    && table.read_with(vcx, |t, _| {
                        t.live_rereads() >= 1 && t.watching() == Some((dir.as_path(), true))
                    })
            });
            table.read_with(vcx, |t, _| assert_eq!(t.current_dir(), dir.as_path()));

            std::fs::write(dir.join("new.txt"), b"x").unwrap();
            wait_until_live(vcx, |vcx| table_names(vcx, &table) == ["new.txt"]);
            drop(hold);
        });
    }

    /// T-3.2.5: a walk up out of a vanished directory that lands after the
    /// tab has moved on decides nothing, and does not stop the walk for
    /// the directory the tab shows now.
    #[gpui::test]
    fn a_stale_walk_up_does_not_block_a_newer_one(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let root = tempfile::tempdir().unwrap();
            let a = root.path().join("a");
            let x = root.path().join("x");
            let b = x.join("b");
            std::fs::create_dir(&a).unwrap();
            std::fs::create_dir_all(&b).unwrap();
            focus_left_panel_at(&workspace, vcx, &a);
            let table = left_active_table(&workspace, vcx);

            // A walk for `a` starts; before it lands the tab goes to `b`,
            // which then vanishes too.
            table.update(vcx, |t, cx| t.relocate_for_test(cx));
            table.update_in(vcx, |t, window, cx| {
                t.navigate_to_path(b.clone(), window, cx)
            });
            std::fs::remove_dir(&b).unwrap();
            table.update(vcx, |t, cx| t.relocate_for_test(cx));

            wait_until_live(vcx, |vcx| {
                table.read_with(vcx, |t, _| t.current_dir() == x.as_path())
            });
            // `a`'s walk (which would have led to `root`) changed nothing.
            wait_for_watch(vcx, &table, &x);
            table.read_with(vcx, |t, _| assert_eq!(t.current_dir(), x.as_path()));
        });
    }

    /// T-3.2.5: a directory replaced by a file of the same name
    /// (`ENOTDIR`): the panel moves up, with the cursor on `..`: a key
    /// pressed for a file of the directory must not hit the new file.
    #[gpui::test]
    fn a_directory_replaced_by_a_file_puts_the_cursor_on_the_parent_row(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let root = tempfile::tempdir().unwrap();
            let child = root.path().join("child");
            std::fs::create_dir(&child).unwrap();
            for name in ["a.txt", "z.txt"] {
                std::fs::write(root.path().join(name), b"x").unwrap();
            }
            focus_left_panel_at(&workspace, vcx, &child);
            let table = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &table, &child);

            std::fs::remove_dir(&child).unwrap();
            std::fs::write(&child, b"now a file").unwrap();
            wait_until_live(vcx, |vcx| {
                table.read_with(vcx, |t, _| t.current_dir() == root.path())
                    && table_names(vcx, &table) == ["a.txt", "child", "z.txt"]
            });
            assert_eq!(cursor_of(vcx, &table), None);
            table.read_with(vcx, |t, cx| {
                assert!(t.state().read(cx).delegate().cursor_on_parent());
            });
        });
    }

    /// T-3.2.5: a hidden tab whose directory was deleted meanwhile moves
    /// up when it is shown.
    #[gpui::test]
    fn a_hidden_tab_whose_directory_went_moves_up_when_shown(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let root = tempfile::tempdir().unwrap();
            let child = root.path().join("child");
            std::fs::create_dir(&child).unwrap();
            focus_left_panel_at(&workspace, vcx, &child);
            let first = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &first, &child);
            let panel = workspace.read_with(vcx, |ws, _| ws.left_panel.clone());
            panel.update_in(vcx, |panel, window, cx| panel.new_tab(window, cx));
            let second = left_active_table(&workspace, vcx);
            navigate_panel_to(vcx, &second, root.path().to_path_buf());
            wait_for_watch(vcx, &second, root.path());

            std::fs::remove_dir(&child).unwrap();
            wait_until_live(vcx, |vcx| table_names(vcx, &second).is_empty());
            first.read_with(vcx, |t, _| assert_eq!(t.current_dir(), child.as_path()));

            panel.update_in(vcx, |panel, window, cx| panel.switch_to(0, window, cx));
            wait_until_live(vcx, |vcx| {
                first.read_with(vcx, |t, _| t.current_dir() == root.path())
            });
        });
    }

    /// T-3.2.5: a directory that can no longer be read keeps its listing;
    /// the panel says so once and stops watching it.
    #[gpui::test]
    fn an_unreadable_directory_keeps_its_listing_and_stops_watching(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;
        with_workspace(cx, |workspace, vcx| {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("dir");
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("a.txt"), b"x").unwrap();
            focus_left_panel_at(&workspace, vcx, &dir);
            let table = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &table, &dir);

            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
            let readable_anyway = std::fs::read_dir(&dir).is_ok();
            if !readable_anyway {
                wait_until_live(vcx, |vcx| {
                    table.read_with(vcx, |t, _| t.last_live_notice().is_some())
                });
                table.read_with(vcx, |t, _| {
                    let notice = t.last_live_notice().unwrap_or_default();
                    assert!(notice.contains("can no longer be read"), "{notice}");
                    assert_eq!(t.watching(), None);
                    assert_eq!(t.current_dir(), dir.as_path());
                });
                assert_eq!(table_names(vcx, &table), ["a.txt"]);
            }
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if readable_anyway {
                eprintln!("skipped: running with permission to read a mode-000 directory");
            }
        });
    }

    /// T-3.2.5: a change does not reread the listing under a quick filter
    /// (it would drop the filter); the reread follows once it ends.
    #[gpui::test]
    fn a_live_refresh_waits_for_the_quick_filter_to_end(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            for name in ["alpha.txt", "beta.txt"] {
                std::fs::write(dir.path().join(name), name).unwrap();
            }
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table = left_active_table(&workspace, vcx);
            wait_for_watch(vcx, &table, dir.path());

            vcx.simulate_keystrokes("ctrl-p");
            vcx.simulate_input("al");
            assert_eq!(table_names(vcx, &table), ["alpha.txt"]);
            std::fs::write(dir.path().join("alpha2.txt"), b"x").unwrap();
            wait_until_live(vcx, |vcx| {
                table.read_with(vcx, |t, _| t.live_refresh_pending())
            });
            assert_eq!(table_names(vcx, &table), ["alpha.txt"]);
            assert!(left_quick_search_text(&workspace, vcx).contains("filter: al"));

            vcx.simulate_keystrokes("escape");
            wait_until_live(vcx, |vcx| {
                table_names(vcx, &table) == ["alpha.txt", "alpha2.txt", "beta.txt"]
            });
        });
    }

    /// T-3.2.5: `panels.auto_refresh = false` -- no tab watches.
    #[gpui::test]
    fn auto_refresh_off_watches_nothing(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some("schema_version = 1\n\n[panels]\nauto_refresh = false\n"),
            |workspace, vcx, _| {
                let dir = tempfile::tempdir().unwrap();
                focus_left_panel_at(&workspace, vcx, dir.path());
                let table = left_active_table(&workspace, vcx);
                table.read_with(vcx, |t, _| {
                    assert_eq!(t.watching(), None);
                    assert_eq!(t.live_refresh_marker(), Some("auto-refresh off"));
                });
            },
        );
    }

    /// FR-SEL-02: Space on a directory selects it and computes its
    /// recursive size off the UI thread; the size cell, the panel's
    /// "of y bytes" and the selected bytes all take it in.
    #[gpui::test]
    fn space_on_a_directory_shows_its_computed_size(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("file.txt"), vec![b'x'; 10]).unwrap();
            let sub = dir.path().join("sub");
            std::fs::create_dir_all(sub.join("deeper")).unwrap();
            std::fs::write(sub.join("a.bin"), vec![b'a'; 1000]).unwrap();
            std::fs::write(sub.join("deeper/b.bin"), vec![b'b'; 24]).unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            table.update(vcx, |t, cx| {
                t.state().update(cx, |state, _| {
                    state.delegate_mut().select_row_by_name_row("sub");
                })
            });
            let size_cell = |vcx: &mut VisualTestContext| {
                table.read_with(vcx, |t, cx| t.state().read(cx).delegate().size_cell("sub"))
            };
            assert_eq!(size_cell(vcx).as_deref(), Some("<DIR>"));

            vcx.dispatch_action(crate::file_table::ToggleSelection);
            wait_until(vcx, |vcx| {
                table.read_with(vcx, |t, cx| {
                    t.state().read(cx).delegate().dir_sizes_in_flight() == 0
                })
            });
            assert_eq!(size_cell(vcx).as_deref(), Some("1.0 KB"));
            table.read_with(vcx, |t, cx| {
                let delegate = t.state().read(cx).delegate();
                let stats = delegate.model().selection_stats();
                assert_eq!((stats.count, stats.dirs, stats.total_bytes), (1, 1, 1024));
                assert_eq!(delegate.total_bytes_in_view(), 1034);
                // Space toggles in place, as before: the cursor stays.
                assert_eq!(delegate.cursor_entry_name().as_deref(), Some("sub"));
            });

            // A second Space deselects it without walking again; the size
            // stays.
            vcx.dispatch_action(crate::file_table::ToggleSelection);
            table.read_with(vcx, |t, cx| {
                assert_eq!(t.state().read(cx).delegate().dir_sizes_in_flight(), 0);
            });
            assert_eq!(size_cell(vcx).as_deref(), Some("1.0 KB"));
            table.read_with(vcx, |t, cx| {
                let stats = t.state().read(cx).delegate().model().selection_stats();
                assert_eq!((stats.count, stats.total_bytes), (0, 0));
            });
        });
    }

    /// A directory `big` shown in the left panel with the cursor on it,
    /// the panel's size worker held busy, and Space pressed: returns the
    /// table, the cancel token of the walk Space queued (still waiting,
    /// for certain) and the sender that frees the worker.
    fn start_a_held_size_walk(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        dir: &Path,
    ) -> (
        Entity<FileTable>,
        duet_index::SizeCancel,
        std::sync::mpsc::Sender<()>,
    ) {
        std::fs::create_dir(dir.join("big")).unwrap();
        std::fs::write(dir.join("big/f"), b"x").unwrap();
        focus_left_panel_at(workspace, vcx, dir);
        let table =
            workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
        let hold = table.update(vcx, |t, cx| {
            t.state().update(cx, |state, _| {
                state.delegate_mut().select_row_by_name_row("big");
            });
            t.hold_dir_size_worker()
        });
        vcx.dispatch_action(crate::file_table::ToggleSelection);
        let cancels = table.read_with(vcx, |t, cx| {
            t.state().read(cx).delegate().dir_size_cancels()
        });
        assert_eq!(cancels.len(), 1, "the walk must be queued");
        assert!(!cancels[0].is_cancelled());
        (table, cancels[0].clone(), hold)
    }

    /// Frees the held worker and lets anything it reports land.
    fn release_size_worker(vcx: &mut VisualTestContext, hold: std::sync::mpsc::Sender<()>) {
        hold.send(()).unwrap();
        for _ in 0..5 {
            let _ = vcx.update(|window, cx| window.draw(cx));
            vcx.background_executor.run_until_parked();
        }
    }

    /// FR-SEL-02: leaving the directory while a size is being computed
    /// cancels that walk's own token, and the next listing -- which has an
    /// entry of the same name -- shows no size for it.
    #[gpui::test]
    fn navigating_away_cancels_the_walk_and_drops_its_result(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            std::fs::create_dir(elsewhere.path().join("big")).unwrap();
            let (table, cancel, hold) = start_a_held_size_walk(&workspace, vcx, dir.path());

            navigate_panel_to(vcx, &table, elsewhere.path().to_path_buf());
            assert!(cancel.is_cancelled());
            release_size_worker(vcx, hold);
            table.read_with(vcx, |t, cx| {
                let delegate = t.state().read(cx).delegate();
                assert_eq!(delegate.dir_sizes_in_flight(), 0);
                assert_eq!(delegate.size_cell("big").as_deref(), Some("<DIR>"));
            });
        });
    }

    /// FR-SEL-02: Esc, with no quick search running, cancels the walk and
    /// puts the cell back; the directory stays selected.
    #[gpui::test]
    fn esc_cancels_a_directory_size_walk(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            let (table, cancel, hold) = start_a_held_size_walk(&workspace, vcx, dir.path());

            vcx.dispatch_action(crate::file_table::QuickSearchCancel);
            assert!(cancel.is_cancelled());
            release_size_worker(vcx, hold);
            table.read_with(vcx, |t, cx| {
                let delegate = t.state().read(cx).delegate();
                assert_eq!(delegate.dir_sizes_in_flight(), 0);
                assert_eq!(delegate.size_cell("big").as_deref(), Some("<DIR>"));
                assert_eq!(delegate.model().selection_stats().dirs, 1);
            });
        });
    }

    /// `panel.reread` (TC's F2): rereads the focused panel and keeps the
    /// selection, whatever `restore_selection_after_operation` says.
    #[gpui::test]
    fn f2_rereads_and_keeps_the_selection(cx: &mut TestAppContext) {
        with_configured_workspace(
            cx,
            Some("schema_version = 1\n\n[selection]\nrestore_selection_after_operation = false\n"),
            |workspace, vcx, _data_dir| {
                let (_dir, table) = selection_reread_fixture(&workspace, vcx);
                vcx.simulate_keystrokes("f2");
                wait_for_reread(vcx, &table);
                assert_eq!(selected_names_of(vcx, &table), ["keep.txt"]);
                std::fs::write(table_dir(vcx, &table).join("later.txt"), b"l").unwrap();
                vcx.simulate_keystrokes("ctrl-r");
                wait_until(vcx, |vcx| {
                    table_names(vcx, &table).contains(&"later.txt".to_string())
                });
                assert_eq!(selected_names_of(vcx, &table), ["keep.txt"]);
            },
        );
    }

    fn table_dir(vcx: &mut VisualTestContext, table: &Entity<FileTable>) -> PathBuf {
        table.read_with(vcx, |t, _| t.current_dir().to_path_buf())
    }

    #[gpui::test]
    fn dot_dot_in_a_fed_listing_returns_to_the_search_roots_own_listing(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            let table = feed_rs_files(&workspace, vcx, dir.path());
            vcx.dispatch_action(crate::file_table::NavigateParent);
            wait_until(vcx, |vcx| table_names(vcx, &table) == ["a.rs", "sub"]);
            table.read_with(vcx, |table, _| {
                assert!(table.fed_listing().is_none());
                assert_eq!(table.current_dir(), dir.path());
            });
        });
    }

    #[gpui::test]
    fn enter_on_a_result_opens_its_folder_with_the_cursor_on_it(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let dialog = open_search_dialog_state(&workspace, vcx);
            run_search(vcx, &dialog, "b.rs", "");
            // A finished search with results moves the focus to the list.
            let _ = vcx.update(|window, cx| window.draw(cx));
            vcx.dispatch_action(crate::search_dialog::SearchResultsOpen);

            let table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            let sub = dir.path().join("sub");
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.search_dialog.is_none())
                    && table.read_with(vcx, |t, cx| {
                        t.current_dir() == sub && t.cursor_entry_name(cx).as_deref() == Some("b.rs")
                    })
            });
        });
    }

    #[gpui::test]
    fn escape_closes_the_dialog_and_alt_f7_brings_the_fields_back(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let dialog = open_search_dialog_state(&workspace, vcx);
            dialog.update_in(vcx, |dialog, window, cx| {
                dialog.set_field(0, "*.txt", window, cx);
                dialog.set_field(2, "todo", window, cx);
                dialog.options_mut().whole_words = true;
            });
            press_escape(vcx);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.search_dialog.is_none())
            });
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _| assert!(left_handle.is_focused(window)));

            let dialog = open_search_dialog_state(&workspace, vcx);
            dialog.read_with(vcx, |dialog, cx| {
                let memory = dialog.memory(cx);
                assert_eq!(memory.fields.name, "*.txt");
                assert_eq!(memory.fields.content, "todo");
                assert!(memory.options.whole_words);
            });
        });
    }

    /// Shift+F6 on a nested fed entry edits only its base name and renames
    /// it inside its own folder (`plan_rename_in_place` takes a plain name).
    #[gpui::test]
    fn shift_f6_on_a_fed_entry_renames_it_in_its_own_folder(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            let table = feed_rs_files(&workspace, vcx, dir.path());
            table.update(vcx, |table, cx| table.select_file_by_name("sub/b.rs", cx));

            vcx.dispatch_action(RenameDialog);
            let state = open_rename_dialog_state(&workspace, vcx);
            state.read_with(vcx, |state, cx| {
                assert_eq!(state.name_value(cx), "b.rs");
                assert_eq!(
                    state.source(),
                    &crate::file_table::local_vpath(&dir.path().join("sub/b.rs")).unwrap()
                );
            });
            state.update_in(vcx, |state, window, cx| {
                state.set_name_value("renamed.rs", window, cx)
            });
            press_enter(vcx);
            let renamed = dir.path().join("sub/renamed.rs");
            wait_until(vcx, |vcx| {
                renamed.is_file() && workspace.read_with(vcx, |ws, _| ws.rename_dialog.is_none())
            });
            assert!(!dir.path().join("sub/b.rs").exists());
        });
    }

    #[gpui::test]
    fn tab_walks_the_fields_then_the_result_list(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = search_tree();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let dialog = open_search_dialog_state(&workspace, vcx);
            // Shift+Tab from the first field wraps round to the list.
            vcx.dispatch_action(duet_widgets::input::OutdentInline);
            let list = dialog.read_with(vcx, |d, cx| d.focus_handle(cx));
            vcx.update(|window, _| assert!(list.is_focused(window)));
            // Tab from the list goes back to the first field.
            vcx.dispatch_action(crate::search_dialog::SearchFocusNext);
            vcx.update(|window, _| assert!(!list.is_focused(window)));
            // Eight Tabs from the first field reach the list again.
            for _ in 0..8 {
                vcx.dispatch_action(IndentInline);
            }
            vcx.update(|window, _| assert!(list.is_focused(window)));
        });
    }

    fn footer_for(entries: &[(&str, duet_types::EntryKind, u64)], selected: &[&str]) -> String {
        let mut model = duet_index::DirectoryModel::new();
        for &(name, kind, size) in entries {
            let mut meta = duet_types::Metadata::minimal(kind);
            meta.size = size;
            model.entries_mut().push(name, &meta);
        }
        model.sort_by(duet_index::SortColumn::Name, true);
        let ids: Vec<_> = model
            .ordered_names()
            .filter(|(_, name)| selected.contains(name))
            .map(|(id, _)| id)
            .collect();
        model.select_many(ids);
        let delegate = crate::file_table::FileTableDelegate::new(model);
        let (files, dirs) = delegate.entries_in_view();
        selection_footer_text(
            delegate.model().selection_stats(),
            files,
            dirs,
            delegate.total_bytes_in_view(),
        )
    }

    #[test]
    fn panel_footer_text_counts_files_without_a_folder_clause_when_there_are_none() {
        let text = footer_for(
            &[
                ("a", duet_types::EntryKind::File, 100),
                ("b", duet_types::EntryKind::File, 250),
            ],
            &["b"],
        );
        assert_eq!(text, "1 of 2 files selected, 250 B of 350 B");
    }

    #[test]
    fn panel_footer_text_counts_directories_apart_from_files() {
        let text = footer_for(
            &[
                ("a", duet_types::EntryKind::File, 100),
                ("b", duet_types::EntryKind::File, 250),
                ("d1", duet_types::EntryKind::Directory, 4096),
                ("d2", duet_types::EntryKind::Directory, 4096),
            ],
            &["a", "d1"],
        );
        assert_eq!(
            text,
            "1 of 2 files and 1 of 2 directories selected, 100 B of 350 B"
        );
    }

    #[test]
    fn panel_footer_text_leaves_a_selected_directorys_inode_size_out() {
        // Before the fix a selected directory added its 4 KB inode size
        // to x while y left directories out, so x could exceed y.
        let text = footer_for(
            &[
                ("f", duet_types::EntryKind::File, 10),
                ("d", duet_types::EntryKind::Directory, 4096),
            ],
            &["f", "d"],
        );
        assert_eq!(
            text,
            "1 of 1 file and 1 of 1 directory selected, 10 B of 10 B"
        );
    }

    #[test]
    fn panel_footer_text_with_nothing_selected() {
        let text = footer_for(&[("d", duet_types::EntryKind::Directory, 4096)], &[]);
        assert_eq!(
            text,
            "0 of 0 files and 0 of 1 directory selected, 0 B of 0 B"
        );
    }

    #[test]
    fn the_short_footer_keeps_the_counts_and_leaves_the_sizes_out_last() {
        let stats = |count, dirs, total_bytes| duet_index::SelectionStats {
            count,
            dirs,
            total_bytes,
        };
        let text = |s, with_sizes| short_selection_text(s, 2, 1, 1434, with_sizes);
        assert_eq!(
            text(stats(0, 0, 0), true),
            "0/2 files, 0/1 dir \u{b7} 0 B/1.4 KB"
        );
        assert_eq!(text(stats(0, 0, 0), false), "0/2 files, 0/1 dir");
        assert_eq!(
            short_selection_text(stats(0, 0, 0), 1, 0, 0, false),
            "0/1 file"
        );
        assert_eq!(
            short_selection_text(stats(0, 0, 0), 0, 3, 0, false),
            "0/0 files, 0/3 dirs"
        );
    }

    #[gpui::test]
    fn the_footer_says_as_much_as_there_is_room_for(cx: &mut TestAppContext) {
        let vcx = cx.add_empty_window();
        vcx.update(|window, _| {
            let long: SharedString = "a long text of a footer".into();
            let shorter = |form| match form {
                FooterForm::Shortest => SharedString::from("short"),
                _ => SharedString::from("rather short"),
            };
            let of = |text: &'static str| line_width(&text.into(), window);
            let at = |width| footer_that_fits(width, long.clone(), shorter, window);
            assert_eq!(at(of("a long text of a footer")), (long.clone(), true));
            let less = of("a long text of a footer") - px(1.);
            assert_eq!(at(less), ("rather short".into(), true));
            assert_eq!(at(of("rather short") - px(1.)), ("short".into(), true));
            assert_eq!(at(of("short") - px(1.)), ("short".into(), false));
        });
    }

    /// Two names that are cut to the same in their rows are told apart below.
    #[gpui::test]
    fn the_footer_has_the_name_its_row_has_no_room_for(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            vcx.simulate_resize(gpui::size(px(640.), px(480.)));
            let dir = tempfile::tempdir().unwrap();
            let names = [
                "IMG_20251224_183012_holid.jpeg",
                "IMG_20251224_201544_holid.jpeg",
                "a.txt",
            ];
            for name in names {
                std::fs::write(dir.path().join(name), "x").unwrap();
            }
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table = active_table_on(&workspace, vcx, PanelSide::Left);
            let footer = |vcx: &mut VisualTestContext, width: f32| {
                vcx.run_until_parked();
                let _ = vcx.update(|window, cx| window.draw(cx));
                vcx.update(|window, cx| {
                    let table = table.read(cx);
                    let long = panel_footer_text(table, cx);
                    footer_text(long, table, px(width), window, cx).0
                })
            };
            let on = |vcx: &mut VisualTestContext, name: &str| {
                table.update(vcx, |table, cx| table.select_file_by_name(name, cx));
            };
            for name in &names[..2] {
                on(vcx, name);
                let text = footer(vcx, 2000.);
                assert!(text.starts_with(&format!("{name} \u{b7} ")), "{text}");
                let text = footer(vcx, 60.);
                assert!(
                    text.contains('\u{2026}') && !text.contains("free"),
                    "{text}"
                );
            }
            // What is typed is seen in the place of the name, where all the
            // rest has no room too.
            on(vcx, names[0]);
            focus_left_panel(&workspace, vcx);
            for (keys, typed) in [
                ("2 0 1 5", "find: 2015 (1/1)"),
                ("z", "find: 2015z (no match)"),
            ] {
                vcx.simulate_keystrokes(keys);
                for width in [2000., 180.] {
                    let text = footer(vcx, width);
                    assert!(text.ends_with(typed), "{width}: {text}");
                }
                let _ = vcx.update(|window, cx| window.draw(cx));
                let drawn = DRAWN_FOOTER.with_borrow(|drawn| drawn[&table.entity_id()].clone());
                assert!(drawn.contains(typed), "{drawn}");
            }
            vcx.simulate_keystrokes("escape");
            // One that is whole in its row leaves the counts.
            on(vcx, "a.txt");
            assert!(footer(vcx, 2000.).starts_with("0 of 3 files"));
            // So does a selection.
            on(vcx, names[0]);
            table.update(vcx, |table, cx| {
                table.state().update(cx, |state, _| {
                    state.delegate_mut().select_all();
                });
            });
            assert!(footer(vcx, 2000.).starts_with("3 of 3 files"));
        });
    }

    /// Too long for its panel, the footer ends in an ellipsis.
    #[gpui::test]
    fn a_long_footer_ends_in_an_ellipsis(cx: &mut TestAppContext) {
        let vcx = cx.add_empty_window();
        let mut shown = |text: &'static str, width: f32| {
            vcx.update(|window, cx| {
                let (text, runs) = shortened(text.into(), px(width), window, cx);
                assert_eq!(runs.iter().map(|run| run.len).sum::<usize>(), text.len());
                text
            })
        };
        let long =
            "0 of 3 files selected \u{2014} 10 GB free of 20 GB \u{2014} sorted by extension";
        assert_eq!(shown("3 files", 300.), "3 files");
        assert_eq!(shown(long, 5000.), long);
        let cut = shown(long, 300.);
        assert!(cut.starts_with("0 of 3"), "{cut}");
        assert!(cut.ends_with('\u{2026}') && cut.len() < long.len(), "{cut}");
    }

    /// Ctrl+F4 with no Ext column: the footer says the order; with the
    /// column there is an arrow, and nothing to say.
    #[gpui::test]
    fn the_footer_says_an_order_no_column_header_shows(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());
            let table = left_active_table(&workspace, vcx);
            let footer = |vcx: &mut VisualTestContext| {
                vcx.update(|_, cx| panel_footer_text(table.read(cx), cx))
            };
            let order =
                |vcx: &mut VisualTestContext| table.read_with(vcx, |t, cx| t.unseen_order_text(cx));
            assert_eq!(order(vcx), None);
            for (keys, text) in [
                ("ctrl-f4", Some("sorted by extension, A to Z")),
                ("ctrl-f4", Some("sorted by extension, Z to A")),
                ("ctrl-f6", None),
                ("ctrl-f7", Some("unsorted")),
                ("ctrl-f3", None),
                // No headers at all.
                ("ctrl-1", None),
                ("ctrl-f6", Some("sorted by size, largest first")),
            ] {
                vcx.simulate_keystrokes(keys);
                assert_eq!(order(vcx), text, "{keys}");
                if let Some(text) = text {
                    assert!(footer(vcx).contains(text), "{keys}");
                }
            }
            vcx.simulate_keystrokes("ctrl-2");
            vcx.simulate_keystrokes("ctrl-f4");
            assert!(order(vcx).is_some());
            table.update(vcx, |t, cx| {
                t.state().clone().update(cx, |state, cx| {
                    state
                        .delegate_mut()
                        .toggle_column(crate::columns::ColumnKind::Extension, cx);
                });
            });
            assert_eq!(order(vcx), None);
        });
    }

    // -- Num + / Num - mask dialog (FR-SEL-03) ---------------------------------

    fn open_mask_dialog_state(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Entity<MaskDialogState> {
        wait_until(vcx, |vcx| {
            workspace.read_with(vcx, |ws, _| ws.mask_dialog.is_some())
        });
        workspace
            .read_with(vcx, |ws, _| ws.mask_dialog.clone())
            .expect("the mask dialog must be open by now")
    }

    fn left_selected_names(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Vec<String> {
        workspace.read_with(vcx, |ws, cx| {
            let table = ws.left_panel.read(cx).active_table().read(cx);
            let model = table.state().read(cx).delegate().model();
            let mut names: Vec<String> = model
                .ordered_names()
                .filter(|(id, _)| model.is_selected(*id))
                .map(|(_, name)| name.to_string())
                .collect();
            names.sort();
            names
        })
    }

    fn mask_fixture(dir: &Path) {
        for name in ["a.jpg", "b.JPG", "c.png", "a.png"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::create_dir(dir.join("d.jpg")).unwrap();
    }

    /// Num +, a typed mask, Enter: the matching files are selected (not
    /// the directory, which the box leaves out by default), the dialog
    /// closes, focus goes back to the panel and the mask is written to
    /// `mask_history.toml` off the UI thread.
    #[gpui::test]
    fn num_plus_selects_by_mask_and_records_the_mask(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            mask_fixture(dir.path());
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.simulate_keystrokes("add");
            let state = open_mask_dialog_state(&workspace, vcx);
            state.read_with(vcx, |state, cx| {
                assert_eq!(state.mode(), MaskMode::Select);
                assert_eq!(state.value(cx), "*.*", "a fresh history opens on *.*");
                assert!(!state.include_dirs());
            });
            state.update_in(vcx, |state, window, cx| {
                state.set_value("*.jpg", window, cx)
            });
            press_enter(vcx);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.mask_dialog.is_none())
            });

            assert_eq!(left_selected_names(&workspace, vcx), ["a.jpg", "b.JPG"]);
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            vcx.update(|window, _cx| assert!(left_handle.is_focused(window)));

            let path = workspace
                .read_with(vcx, |ws, _| ws.mask_history.path().map(Path::to_path_buf))
                .expect("the test redirects $XDG_STATE_HOME");
            wait_until(vcx, |_| {
                duet_config::mask_history::load(&path)
                    .is_ok_and(|h| h.masks() == ["*.jpg".to_string()])
            });
        });
    }

    /// Num - opens on the last mask used, and unselects only what matches.
    #[gpui::test]
    fn num_minus_unselects_by_mask_and_opens_on_the_last_mask(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            mask_fixture(dir.path());
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.dispatch_action(crate::file_table::SelectAll);
            workspace.update(vcx, |ws, cx| ws.record_mask("a.*", cx));

            vcx.simulate_keystrokes("subtract");
            let state = open_mask_dialog_state(&workspace, vcx);
            state.read_with(vcx, |state, cx| {
                assert_eq!(state.mode(), MaskMode::Unselect);
                assert_eq!(state.value(cx), "a.*");
            });
            press_enter(vcx);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.mask_dialog.is_none())
            });
            assert_eq!(
                left_selected_names(&workspace, vcx),
                ["b.JPG", "c.png", "d.jpg"]
            );
        });
    }

    /// Alt+D includes directories; Escape changes nothing.
    #[gpui::test]
    fn mask_dialog_directory_switch_and_escape(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            mask_fixture(dir.path());
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.dispatch_action(crate::file_table::SelectGroup);
            let state = open_mask_dialog_state(&workspace, vcx);
            state.update_in(vcx, |state, window, cx| {
                state.set_value("*.jpg", window, cx)
            });
            press_escape(vcx);
            let _ = vcx.update(|window, cx| window.draw(cx));
            workspace.read_with(vcx, |ws, _| assert!(ws.mask_dialog.is_none()));
            assert!(left_selected_names(&workspace, vcx).is_empty());

            vcx.dispatch_action(crate::file_table::SelectGroup);
            let state = open_mask_dialog_state(&workspace, vcx);
            vcx.dispatch_action(crate::mask_dialog::MaskToggleDirectories);
            state.read_with(vcx, |state, _| assert!(state.include_dirs()));
            state.update_in(vcx, |state, window, cx| {
                state.set_value("*.jpg", window, cx)
            });
            press_enter(vcx);
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.mask_dialog.is_none())
            });
            assert_eq!(
                left_selected_names(&workspace, vcx),
                ["a.jpg", "b.JPG", "d.jpg"]
            );
        });
    }

    /// A mask history written by an earlier session is read at startup.
    #[gpui::test]
    fn the_mask_history_is_loaded_at_startup(cx: &mut TestAppContext) {
        with_configured_workspace_and_recovery_seed(
            cx,
            |state_dir| {
                let history = duet_config::MaskHistory::from_newest_first(["*.rs", "*.md"]);
                duet_config::mask_history::save(&state_dir.join("mask_history.toml"), &history)
                    .unwrap();
            },
            |workspace, vcx, _| {
                let dir = tempfile::tempdir().unwrap();
                mask_fixture(dir.path());
                focus_left_panel_at(&workspace, vcx, dir.path());
                wait_until(vcx, |vcx| {
                    workspace.read_with(vcx, |ws, _| !ws.mask_history.is_empty())
                });
                vcx.dispatch_action(crate::file_table::SelectGroup);
                let state = open_mask_dialog_state(&workspace, vcx);
                state.read_with(vcx, |state, cx| assert_eq!(state.value(cx), "*.rs"));
            },
        );
    }

    fn left_quick_search_text(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> String {
        workspace.read_with(vcx, |ws, cx| {
            let table = ws.left_panel.read(cx).active_table().read(cx);
            table.quick_search_indicator_text(cx).unwrap_or_default()
        })
    }

    /// Review of #105: quick search is gated on the table's own focus
    /// handle being focused (so typing into a row menu does not search).
    /// A real click on a row must leave the focus there, or typing after
    /// a click would silently do nothing.
    #[gpui::test]
    fn typing_after_clicking_a_row_starts_quick_search(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            mask_fixture(dir.path());
            focus_left_panel_at(&workspace, vcx, dir.path());
            // Give the focus to the other panel, so the click is what
            // brings it back.
            let right_handle = workspace.read_with(vcx, |ws, cx| {
                ws.right_panel.read(cx).active_focus_handle(cx)
            });
            vcx.update(|window, _| window.focus(&right_handle));
            let _ = vcx.update(|window, cx| window.draw(cx));

            let left_table =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            let (_, row) = left_table
                .read_with(vcx, |table, cx| table.cursor_row_bounds(cx))
                .expect("the cursor row was drawn");
            // The row below the cursor's.
            let point = gpui::point(
                row.origin.x + row.size.width / 4.,
                row.origin.y + row.size.height * 1.5,
            );
            vcx.simulate_click(point, gpui::Modifiers::default());
            let _ = vcx.update(|window, cx| window.draw(cx));
            let left_handle =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_focus_handle(cx));
            assert!(
                vcx.update(|window, _| left_handle.is_focused(window)),
                "the click gives the table's own handle the focus"
            );

            vcx.simulate_keystrokes("c");
            assert!(
                !left_quick_search_text(&workspace, vcx).is_empty(),
                "a letter typed after the click opens quick search"
            );
        });
    }

    /// Shift+Num + opens Select group with directories included (TC 11
    /// flips the dialog's files/directories choice).
    #[gpui::test]
    fn shift_num_plus_opens_select_group_with_directories_included(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            mask_fixture(dir.path());
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.simulate_keystrokes("shift-add");
            let state = open_mask_dialog_state(&workspace, vcx);
            state.read_with(vcx, |state, _| {
                assert_eq!(state.mode(), MaskMode::Select);
                assert!(state.include_dirs());
            });
        });
    }

    /// Alt+Num + / Alt+Num − select and unselect the cursor entry's
    /// extension (TC 11); Alt+Shift+Num + selects the same name.
    #[gpui::test]
    fn alt_num_keys_select_by_extension_and_alt_shift_by_name(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            mask_fixture(dir.path());
            focus_left_panel_at(&workspace, vcx, dir.path());
            workspace.update(vcx, |ws, cx| {
                let table = ws.left_panel.read(cx).active_table().clone();
                table.update(cx, |table, cx| {
                    table.state().update(cx, |state, _| {
                        state.delegate_mut().select_row_by_name_row("a.jpg");
                    });
                });
            });

            vcx.simulate_keystrokes("alt-add");
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert_eq!(left_selected_names(&workspace, vcx), ["a.jpg", "b.JPG"]);
            workspace.read_with(vcx, |ws, _| assert!(ws.mask_dialog.is_none()));

            vcx.simulate_keystrokes("alt-subtract");
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert!(left_selected_names(&workspace, vcx).is_empty());

            vcx.simulate_keystrokes("alt-shift-add");
            let _ = vcx.update(|window, cx| window.draw(cx));
            assert_eq!(left_selected_names(&workspace, vcx), ["a.jpg", "a.png"]);
        });
    }

    /// The top-row `+` opens the dialog when no quick search is running.
    #[gpui::test]
    fn top_row_plus_opens_the_dialog_without_a_quick_search(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            mask_fixture(dir.path());
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.simulate_keystrokes("+");
            let state = open_mask_dialog_state(&workspace, vcx);
            state.read_with(vcx, |state, _| assert_eq!(state.mode(), MaskMode::Select));
        });
    }

    /// While a quick search runs, the top-row `+` and `-` type into the
    /// query (names contain dashes) instead of opening the dialog.
    #[gpui::test]
    fn top_row_plus_and_minus_type_into_an_active_quick_search(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a-b+c.txt"), b"x").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.simulate_input("a");
            vcx.simulate_keystrokes("- +");
            let _ = vcx.update(|window, cx| window.draw(cx));

            workspace.read_with(vcx, |ws, _| assert!(ws.mask_dialog.is_none()));
            let text = left_quick_search_text(&workspace, vcx);
            assert!(text.contains("a-+"), "{text}");
        });
    }

    /// The keypad keys always open the dialog, even during a quick filter:
    /// a filter typed as `2024` followed by Num + must not become `2024+`.
    #[gpui::test]
    fn keypad_plus_during_a_quick_filter_opens_the_dialog(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("2024-a.txt"), b"x").unwrap();
            std::fs::write(dir.path().join("2023-b.txt"), b"x").unwrap();
            focus_left_panel_at(&workspace, vcx, dir.path());

            vcx.simulate_keystrokes("ctrl-p");
            vcx.simulate_input("2024");
            vcx.simulate_keystrokes("add");
            let _state = open_mask_dialog_state(&workspace, vcx);
            let text = left_quick_search_text(&workspace, vcx);
            assert!(text.contains("filter: 2024 "), "{text}");
            assert!(!text.contains("2024+"), "{text}");
        });
    }

    /// The tree view has no listing to select in: Num + does nothing.
    #[gpui::test]
    fn keypad_plus_in_the_tree_view_does_nothing(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            mask_fixture(dir.path());
            focus_left_panel_at(&workspace, vcx, dir.path());
            vcx.dispatch_action(crate::file_table::ToggleTree);
            let _ = vcx.update(|window, cx| window.draw(cx));

            vcx.simulate_keystrokes("add");
            let _ = vcx.update(|window, cx| window.draw(cx));
            workspace.read_with(vcx, |ws, _| assert!(ws.mask_dialog.is_none()));
        });
    }

    /// Opened on the newest history entry, the first Up goes to the one
    /// before it rather than showing the same mask again.
    #[gpui::test]
    fn the_first_up_recalls_the_second_newest_mask(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let dir = tempfile::tempdir().unwrap();
            mask_fixture(dir.path());
            focus_left_panel_at(&workspace, vcx, dir.path());
            workspace.update(vcx, |ws, cx| {
                ws.record_mask("*.png", cx);
                ws.record_mask("*.jpg", cx);
            });

            vcx.simulate_keystrokes("add");
            let state = open_mask_dialog_state(&workspace, vcx);
            vcx.dispatch_action(crate::mask_dialog::MaskHistoryOlder);
            state.read_with(vcx, |state, cx| assert_eq!(state.value(cx), "*.png"));
        });
    }

    // ---- T-6.1.14: the drive menu (Alt+F1 / Alt+F2) ------------------

    fn focus_right_panel(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
        let handle = workspace.read_with(vcx, |ws, cx| {
            ws.right_panel.read(cx).active_focus_handle(cx)
        });
        vcx.update(|window, _cx| window.focus(&handle));
        let _ = vcx.update(|window, cx| window.draw(cx));
    }

    fn install_fake_drives(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        volumes: Vec<duet_platform::mounts::Volume>,
    ) -> Arc<crate::drive_menu::fake::FakeDrives> {
        let fake = crate::drive_menu::fake::FakeDrives::new(volumes);
        let backend: Arc<dyn DriveBackend> = fake.clone();
        workspace.update(vcx, |ws, _| ws.drive_backend = Some(backend));
        fake
    }

    fn drive_menu_side(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
    ) -> Option<PanelSide> {
        workspace.read_with(vcx, |ws, cx| {
            ws.drive_menu.as_ref().map(|m| m.read(cx).target())
        })
    }

    fn drive_notices(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> Vec<String> {
        workspace.read_with(vcx, |ws, _| ws.drive_notices.clone())
    }

    fn draw(vcx: &mut VisualTestContext) {
        let _ = vcx.update(|window, cx| window.draw(cx));
    }

    fn canonical_tempdir() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(dir.path()).unwrap();
        let s = path.to_str().unwrap().to_owned();
        (dir, s)
    }

    #[gpui::test]
    fn alt_f1_targets_the_left_panel_from_the_right_and_esc_gives_the_focus_back(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            install_fake_drives(&workspace, vcx, vec![]);
            focus_right_panel(&workspace, vcx);
            let right = workspace.read_with(vcx, |ws, cx| {
                ws.right_panel.read(cx).active_focus_handle(cx)
            });

            vcx.simulate_keystrokes("alt-f1");
            draw(vcx);
            assert_eq!(drive_menu_side(&workspace, vcx), Some(PanelSide::Left));
            let menu_focus = workspace.read_with(vcx, |ws, cx| {
                ws.drive_menu.as_ref().unwrap().read(cx).focus_handle(cx)
            });
            vcx.update(|window, _| assert!(menu_focus.is_focused(window)));

            // While it is open the workspace's keys are off: F7 opens no
            // dialog under it.
            vcx.simulate_keystrokes("f7");
            workspace.read_with(vcx, |ws, _| assert!(ws.mkdir_dialog.is_none()));

            vcx.simulate_keystrokes("escape");
            draw(vcx);
            assert_eq!(drive_menu_side(&workspace, vcx), None);
            vcx.update(|window, _| assert!(right.is_focused(window), "Esc gives the focus back"));
        });
    }

    #[gpui::test]
    fn alt_f2_then_alt_f1_moves_the_menu_and_the_same_key_closes_it(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            install_fake_drives(&workspace, vcx, vec![]);
            focus_left_panel(&workspace, vcx);
            vcx.simulate_keystrokes("alt-f2");
            draw(vcx);
            assert_eq!(drive_menu_side(&workspace, vcx), Some(PanelSide::Right));
            vcx.simulate_keystrokes("alt-f1");
            draw(vcx);
            assert_eq!(drive_menu_side(&workspace, vcx), Some(PanelSide::Left));
            vcx.simulate_keystrokes("alt-f1");
            draw(vcx);
            assert_eq!(drive_menu_side(&workspace, vcx), None);
            // The GNOME-safe alternates open the same menus.
            vcx.simulate_keystrokes("alt-shift-f2");
            draw(vcx);
            assert_eq!(drive_menu_side(&workspace, vcx), Some(PanelSide::Right));
        });
    }

    #[gpui::test]
    fn enter_in_the_right_drive_menu_navigates_the_right_panel(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let left_dir = tempfile::tempdir().unwrap();
            let (mount, mount_str) = canonical_tempdir();
            install_fake_drives(
                &workspace,
                vcx,
                vec![crate::drive_menu::fake::stick(
                    "sdb1",
                    "STICK",
                    Some(&mount_str),
                )],
            );
            focus_left_panel_at(&workspace, vcx, left_dir.path());

            vcx.simulate_keystrokes("alt-f2 s enter");
            draw(vcx);
            assert_eq!(
                drive_menu_side(&workspace, vcx),
                None,
                "Enter closes the menu"
            );
            let (left, right) = workspace.read_with(vcx, |ws, cx| {
                (
                    ws.left_panel.read(cx).active_table().clone(),
                    ws.right_panel.read(cx).active_table().clone(),
                )
            });
            let mount_path = PathBuf::from(&mount_str);
            wait_until(vcx, |vcx| {
                right.read_with(vcx, |t, _| t.current_dir() == mount_path)
            });
            left.read_with(vcx, |t, _| {
                assert_eq!(t.current_dir(), left_dir.path(), "the left panel stays")
            });
            let right_focus = workspace.read_with(vcx, |ws, cx| {
                ws.right_panel.read(cx).active_focus_handle(cx)
            });
            vcx.update(|window, _| {
                assert!(
                    right_focus.is_focused(window),
                    "the changed panel gets the focus"
                )
            });
            drop(mount);
        });
    }

    #[gpui::test]
    fn mounting_from_the_menu_opens_the_new_mount_in_the_target_panel(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let mount = tempfile::tempdir().unwrap();
            let fake = install_fake_drives(
                &workspace,
                vcx,
                vec![crate::drive_menu::fake::stick("sdc1", "Camera", None)],
            );
            let answer = fake.hold_next();
            focus_right_panel(&workspace, vcx);
            vcx.simulate_keystrokes("alt-f1 c enter");
            wait_until(vcx, |_| fake.calls() == ["mount sdc1"]);
            assert_eq!(drive_menu_side(&workspace, vcx), Some(PanelSide::Left));
            let menu = workspace.read_with(vcx, |ws, _| ws.drive_menu.clone().unwrap());
            assert!(
                menu.read_with(vcx, |m, _| m.is_pending(&VolumeId::new("sdc1"))),
                "the row says Mounting… while udisks (and polkit) answer"
            );

            answer.send(Ok(Some(mount.path().to_path_buf()))).unwrap();
            let left =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());
            wait_until(vcx, |vcx| {
                left.read_with(vcx, |t, _| t.current_dir() == mount.path())
            });
            assert_eq!(drive_menu_side(&workspace, vcx), None);
        });
    }

    #[gpui::test]
    fn a_mount_after_the_menu_closed_does_not_move_the_panel_but_a_failure_still_says_so(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let start = tempfile::tempdir().unwrap();
            let mount = tempfile::tempdir().unwrap();
            let fake = install_fake_drives(
                &workspace,
                vcx,
                vec![
                    crate::drive_menu::fake::stick("sdc1", "Camera", None),
                    crate::drive_menu::fake::stick("sdd1", "Disk", None),
                ],
            );
            focus_left_panel_at(&workspace, vcx, start.path());
            let left =
                workspace.read_with(vcx, |ws, cx| ws.left_panel.read(cx).active_table().clone());

            let ok = fake.hold_next();
            vcx.simulate_keystrokes("alt-f1 c enter");
            wait_until(vcx, |_| fake.calls().len() == 1);
            vcx.simulate_keystrokes("escape");
            draw(vcx);
            ok.send(Ok(Some(mount.path().to_path_buf()))).unwrap();
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, _| ws.drive_pending.is_empty())
            });
            left.read_with(vcx, |t, _| {
                assert_eq!(
                    t.current_dir(),
                    start.path(),
                    "no navigation for a closed menu"
                )
            });

            let failed = fake.hold_next();
            vcx.simulate_keystrokes("alt-f1 d enter");
            wait_until(vcx, |_| fake.calls().len() == 2);
            vcx.simulate_keystrokes("escape");
            draw(vcx);
            failed.send(Err(DriveError::NotAuthorized)).unwrap();
            wait_until(vcx, |vcx| !drive_notices(&workspace, vcx).is_empty());
            assert_eq!(
                drive_notices(&workspace, vcx),
                ["Could not mount \u{201c}Disk\u{201d}: not authorized."]
            );
        });
    }

    #[gpui::test]
    fn an_unmount_reports_after_the_menu_closed_and_shows_pending_on_reopen(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let fake = install_fake_drives(
                &workspace,
                vcx,
                vec![crate::drive_menu::fake::stick(
                    "sdb1",
                    "STICK",
                    Some("/run/media/test/STICK"),
                )],
            );
            focus_left_panel(&workspace, vcx);
            let answer = fake.hold_next();
            vcx.simulate_keystrokes("alt-f1 s delete");
            wait_until(vcx, |_| fake.calls() == ["unmount sdb1"]);
            vcx.simulate_keystrokes("escape");
            draw(vcx);
            vcx.simulate_keystrokes("alt-f1");
            draw(vcx);
            let menu = workspace.read_with(vcx, |ws, _| ws.drive_menu.clone().unwrap());
            assert!(menu.read_with(vcx, |m, _| m.is_pending(&VolumeId::new("sdb1"))));
            vcx.simulate_keystrokes("escape");
            draw(vcx);
            // The volume leaves the list as udisks answers (a power-off).
            fake.publish(vec![]);
            answer.send(Ok(None)).unwrap();
            wait_until(vcx, |vcx| !drive_notices(&workspace, vcx).is_empty());
            assert_eq!(
                drive_notices(&workspace, vcx),
                ["\u{201c}STICK\u{201d} was unmounted."]
            );
        });
    }

    #[gpui::test]
    fn after_the_selected_drive_vanishes_shift_delete_reaches_no_other_drive(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let stick = |id, label, mp| crate::drive_menu::fake::stick(id, label, Some(mp));
            let fake = install_fake_drives(
                &workspace,
                vcx,
                vec![
                    stick("sdb1", "STICK", "/run/media/test/STICK"),
                    stick("sdc1", "OTHER", "/run/media/test/OTHER"),
                ],
            );
            focus_left_panel(&workspace, vcx);
            vcx.simulate_keystrokes("alt-f1 s shift-delete");
            wait_until(vcx, |_| fake.calls() == ["eject sdb1"]);
            fake.publish(vec![stick("sdc1", "OTHER", "/run/media/test/OTHER")]);
            let menu = workspace.read_with(vcx, |ws, _| ws.drive_menu.clone().unwrap());
            wait_until(vcx, |vcx| {
                menu.read_with(vcx, |m, _| !m.items().iter().any(|i| i.label == "STICK"))
            });
            vcx.simulate_keystrokes("shift-delete shift-delete delete");
            draw(vcx);
            assert_eq!(fake.calls(), ["eject sdb1"], "no second backend call");
        });
    }

    #[gpui::test]
    fn an_unfinished_job_on_the_drive_stops_the_unmount(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (mount, mount_str) = canonical_tempdir();
            let fake = install_fake_drives(
                &workspace,
                vcx,
                vec![crate::drive_menu::fake::stick(
                    "sdb1",
                    "STICK",
                    Some(&mount_str),
                )],
            );
            // A queue whose runtime never runs: the job stays unfinished.
            let idle = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let queue = Arc::new(QueueManager::with_runtime(1, tx, idle.handle().clone()));
            let p = |s: &str| VPath::local(UnixPathBuf::new(s).unwrap());
            let state = tempfile::tempdir().unwrap();
            queue.enqueue(
                JobKind::Copy,
                duet_ops::Plan::new(
                    vec![duet_ops::Step::CopyFile {
                        source: p("/home/me/a"),
                        dest: p(&format!("{mount_str}/a")),
                        size: 1,
                        conflict: None,
                    }],
                    PlanOptions::default(),
                ),
                0,
                Arc::new(LocalFs),
                state.path().to_path_buf(),
                1,
                None,
            );
            workspace.update(vcx, |ws, _| ws.queue = queue);
            focus_left_panel(&workspace, vcx);
            vcx.simulate_keystrokes("alt-f1 s delete");
            wait_until(vcx, |vcx| !drive_notices(&workspace, vcx).is_empty());
            assert!(fake.calls().is_empty(), "the backend is never asked");
            let notice = &drive_notices(&workspace, vcx)[0];
            assert!(
                notice
                    .starts_with("\u{201c}STICK\u{201d} is not unmounted: Duet's Copy operation #"),
                "{notice}"
            );
            drop(mount);
        });
    }

    #[gpui::test]
    fn palette_unmount_and_eject_ask_naming_the_panel_drive_then_act(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (mount, mount_str) = canonical_tempdir();
            let fake = install_fake_drives(
                &workspace,
                vcx,
                vec![crate::drive_menu::fake::stick(
                    "sdb1",
                    "STICK",
                    Some(&mount_str),
                )],
            );
            focus_left_panel_at(&workspace, vcx, Path::new(&mount_str));
            for (id, call) in [
                ("drive.unmount", "unmount sdb1"),
                ("drive.eject", "eject sdb1"),
            ] {
                workspace.update_in(vcx, |ws, window, cx| {
                    ws.palette_target_panel = PanelSide::Left;
                    ws.dispatch_palette_command(&CommandId::new(id).unwrap(), id, window, cx);
                });
                wait_until(vcx, |vcx| {
                    workspace.read_with(vcx, |ws, cx| {
                        ws.drive_menu
                            .as_ref()
                            .is_some_and(|m| m.read(cx).is_asking())
                    })
                });
                assert!(
                    !fake.calls().iter().any(|c| c == call),
                    "nothing happens before the answer"
                );
                vcx.simulate_keystrokes("enter");
                wait_until(vcx, |_| fake.calls().iter().any(|c| c == call));
                wait_until(vcx, |vcx| {
                    workspace.read_with(vcx, |ws, _| ws.drive_pending.is_empty())
                });
                vcx.simulate_keystrokes("escape");
                draw(vcx);
            }
            assert_eq!(fake.calls(), ["unmount sdb1", "eject sdb1"]);
            drop(mount);
        });
    }

    #[gpui::test]
    fn palette_unmount_on_a_folder_of_no_volume_says_so(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (_mount, mount_str) = canonical_tempdir();
            let elsewhere = tempfile::tempdir().unwrap();
            let fake = install_fake_drives(
                &workspace,
                vcx,
                vec![crate::drive_menu::fake::stick(
                    "sdb1",
                    "STICK",
                    Some(&mount_str),
                )],
            );
            focus_left_panel_at(&workspace, vcx, elsewhere.path());
            workspace.update_in(vcx, |ws, window, cx| {
                ws.palette_target_panel = PanelSide::Left;
                ws.dispatch_palette_command(
                    &CommandId::new("drive.unmount").unwrap(),
                    "Unmount",
                    window,
                    cx,
                );
            });
            wait_until(vcx, |vcx| !drive_notices(&workspace, vcx).is_empty());
            assert_eq!(
                drive_notices(&workspace, vcx),
                ["The folder shown is not on a volume Duet can unmount."]
            );
            assert_eq!(drive_menu_side(&workspace, vcx), None);
            assert!(fake.calls().is_empty());
        });
    }

    #[gpui::test]
    fn palette_drive_mount_opens_the_menu_and_keeps_the_focus_on_it(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            install_fake_drives(&workspace, vcx, vec![]);
            focus_right_panel(&workspace, vcx);
            workspace.update_in(vcx, |ws, window, cx| ws.open_command_palette(window, cx));
            workspace.update_in(vcx, |ws, window, cx| {
                ws.palette_target_panel = PanelSide::Right;
                ws.dispatch_palette_command(
                    &CommandId::new("drive.mount").unwrap(),
                    "Mount",
                    window,
                    cx,
                );
            });
            draw(vcx);
            assert_eq!(drive_menu_side(&workspace, vcx), Some(PanelSide::Right));
            let menu_focus = workspace.read_with(vcx, |ws, cx| {
                ws.drive_menu.as_ref().unwrap().read(cx).focus_handle(cx)
            });
            vcx.update(|window, _| {
                assert!(
                    menu_focus.is_focused(window),
                    "the palette's focus restore does not take the focus from the menu"
                )
            });
        });
    }

    #[gpui::test]
    fn the_palette_row_shows_both_drive_menu_keys(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            workspace.read_with(vcx, |ws, _| {
                let entry = ws
                    .palette_index
                    .iter()
                    .find(|e| e.id.as_str() == "drive.change_left")
                    .unwrap();
                let row = crate::command_palette::PaletteRow::for_entry(0, entry);
                assert_eq!(row.binding(), "alt-f1 / alt-shift-f1");
                // Other multi-bound commands keep both keys too.
                let entry = ws
                    .palette_index
                    .iter()
                    .find(|e| e.id.as_str() == "ops.delete")
                    .unwrap();
                let row = crate::command_palette::PaletteRow::for_entry(0, entry);
                assert!(row.binding().contains(" / "), "{}", row.binding());
            });
        });
    }

    #[gpui::test]
    fn a_late_drive_answer_does_not_ask_over_whatever_was_opened_meanwhile(
        cx: &mut TestAppContext,
    ) {
        with_workspace(cx, |workspace, vcx| {
            let (mount, mount_str) = canonical_tempdir();
            let other = tempfile::tempdir().unwrap();
            let fake = install_fake_drives(
                &workspace,
                vcx,
                vec![crate::drive_menu::fake::stick(
                    "sdb1",
                    "STICK",
                    Some(&mount_str),
                )],
            );
            focus_left_panel_at(&workspace, vcx, Path::new(&mount_str));
            let stopped = "Duet stopped before asking: the folder or the window changed while \
                           it looked for the drive. Run the command again.";

            // The focus moves on (the command line, standing in for any
            // dialog or menu) before the answer is back.
            workspace.update_in(vcx, |ws, window, cx| {
                ws.palette_target_panel = PanelSide::Left;
                ws.dispatch_palette_command(
                    &CommandId::new("drive.unmount").unwrap(),
                    "Unmount",
                    window,
                    cx,
                );
                ws.focus_command_line(false, window, cx);
            });
            wait_until(vcx, |vcx| !drive_notices(&workspace, vcx).is_empty());
            assert_eq!(drive_notices(&workspace, vcx), [stopped]);
            assert_eq!(drive_menu_side(&workspace, vcx), None, "no question");

            // The panel's folder changes before the answer is back.
            focus_left_panel(&workspace, vcx);
            let other_path = other.path().to_path_buf();
            workspace.update_in(vcx, |ws, window, cx| {
                ws.dispatch_palette_command(
                    &CommandId::new("drive.unmount").unwrap(),
                    "Unmount",
                    window,
                    cx,
                );
                ws.navigate_panel_to_path(PanelSide::Left, other_path, window, cx);
            });
            wait_until(vcx, |vcx| drive_notices(&workspace, vcx).len() == 2);
            assert_eq!(drive_notices(&workspace, vcx)[1], stopped);
            assert_eq!(drive_menu_side(&workspace, vcx), None);
            assert!(fake.calls().is_empty());
            drop(mount);
        });
    }

    #[gpui::test]
    fn a_held_enter_does_not_answer_the_question(cx: &mut TestAppContext) {
        with_workspace(cx, |workspace, vcx| {
            let (mount, mount_str) = canonical_tempdir();
            let fake = install_fake_drives(
                &workspace,
                vcx,
                vec![crate::drive_menu::fake::stick(
                    "sdb1",
                    "STICK",
                    Some(&mount_str),
                )],
            );
            focus_left_panel_at(&workspace, vcx, Path::new(&mount_str));
            workspace.update_in(vcx, |ws, window, cx| {
                ws.palette_target_panel = PanelSide::Left;
                ws.dispatch_palette_command(
                    &CommandId::new("drive.eject").unwrap(),
                    "Eject",
                    window,
                    cx,
                );
            });
            wait_until(vcx, |vcx| {
                workspace.read_with(vcx, |ws, cx| {
                    ws.drive_menu
                        .as_ref()
                        .is_some_and(|m| m.read(cx).is_asking())
                })
            });
            vcx.simulate_event(gpui::KeyDownEvent {
                keystroke: gpui::Keystroke::parse("enter").unwrap(),
                is_held: true,
            });
            draw(vcx);
            assert!(fake.calls().is_empty(), "a repeating Enter answers nothing");
            vcx.simulate_keystrokes("enter");
            wait_until(vcx, |_| fake.calls() == ["eject sdb1"]);
            drop(mount);
        });
    }

    fn active_table_on(
        workspace: &Entity<Workspace>,
        vcx: &mut VisualTestContext,
        side: PanelSide,
    ) -> Entity<FileTable> {
        workspace.read_with(vcx, |ws, cx| {
            let panel = match side {
                PanelSide::Left => &ws.left_panel,
                PanelSide::Right => &ws.right_panel,
            };
            panel.read(cx).active_table().clone()
        })
    }

    // A panel inside an archive (T-6.1.1, T-6.1.2).
    mod archives;
}
