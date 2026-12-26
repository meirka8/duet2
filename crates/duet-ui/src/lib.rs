// SPDX-License-Identifier: MIT
//! Panels, tabs, dialogs, viewer, editor, palette -- the only other GPUI-aware layer besides duet-widgets -- ADR-002.
//!
//! T-4.1.1 lands the application bootstrap: [`run`] opens the GPUI
//! `Application`, initialises `gpui-component` (via `duet-widgets`),
//! syncs the theme to the desktop's light/dark preference and opens the
//! main window. The `duet` binary crate calls [`run`] and otherwise never imports `gpui` itself --
//! ADR-002 restricts that dependency to this crate and `duet-widgets`.
//!
//! T-4.1.4 builds out the real workspace shell: a draggable/keyboard
//! -resizable splitter between the two panels, a command-line row and a
//! function-key bar (`workspace::Workspace`).
//! T-4.1.5 builds out a real theme system on top of T-4.1.1's one-shot
//! appearance sync: Duet's own documented token palette
//! (`docs/config-schema.md` §4), live desktop light/dark follow, and
//! `themes/*.toml` loading with hot reload (`theme_controller`).

mod archives;
mod as_shown;
mod attributes_dialog;
mod clipboard;
mod columns;
mod command_line;
mod command_palette;
mod conflict_dialog;
mod copy_move_dialog;
mod copy_out;
mod delete_dialog;
mod dialog_job;
mod drive_menu;
mod entry_key;
pub mod file_table;
mod flat_source;
mod follow_cursor;
mod function_bar;
mod hotlist;
pub mod icons;
mod job_report_dialog;
mod launcher;
mod link_dialog;
mod live_refresh;
mod location;
mod mask_dialog;
mod mkdir_dialog;
mod open_with;
mod operation_manager;
mod own_removals;
pub mod panel;
mod password_dialog;
mod path_bar;
mod pause;
mod plain_errors;
mod recovery_dialog;
mod rename_dialog;
mod resume_job;
mod search_dialog;
mod settings_notice;
mod space_pause;
pub mod svg_helper;
mod theme_controller;
mod trash_dialog;
mod tree_view;
#[cfg(test)]
mod user_texts;
mod view_mode;
mod viewer;
mod workspace;

pub use workspace::run;
