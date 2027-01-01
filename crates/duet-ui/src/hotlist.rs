// SPDX-License-Identifier: MIT
//! The directory hotlist overlay (T-4.3.5, FR-NAV-08): a `Ctrl+D`-invoked
//! list of bookmarked directories, arrow+Enter navigates, entries persist
//! to `hotlist.toml`.
//!
//! Architecture mirrors T-4.3.6's command palette
//! (`crate::command_palette`) almost exactly -- `duet_widgets::list::
//! {List, ListState, ListDelegate}`, an absolutely-positioned `.occlude()`
//! backdrop, `Workspace` owning open/close state and the previous-focus
//! save/restore. The one real difference: the palette is read-only (its
//! `ListDelegate` only ever searches an existing index), while this one is
//! *editable* -- `hotlist.add`/`hotlist.remove`/`hotlist.reorder`
//! (`docs/commands.md`) mutate `HotlistDelegate::entries` directly and
//! persist the result, so there's no existing precedent for that half in
//! this codebase.
//!
//! **Explicitly out of scope** (see the T-4.3.5 PR description for the
//! full reasoning): `hotlist.rename_entry` (needs new inline-text-edit UI
//! with no precedent anywhere in this app; every entry's `label` stays
//! `None`, displayed by `path`) and `hotlist.add_submenu` (nested
//! categories -- the catalogue has this command with no keybinding, no
//! notes, and no FR trace anywhere).

use duet_config::HotlistEntry;
use duet_widgets::cut;
use duet_widgets::list::{IndexPath, ListDelegate, ListState, Selectable};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{App, Context, InteractiveElement as _, IntoElement, ParentElement as _, RenderOnce};
use gpui::{Pixels, SharedString, Styled as _, Task, WeakEntity, Window, div, px};

use crate::location::escape_for_display;
use crate::workspace::Workspace;

/// The width of the overlay's card.
pub(crate) const CARD_WIDTH: Pixels = px(480.);

/// What a row has for its text: the card without its border and the row's
/// padding (`px_2`).
const ROW_ROOM: Pixels = px(480. - 2. - 16.);

/// The text size of the path below a label.
const PATH_SIZE: Pixels = px(11.);

/// One rendered row: the entry's label (or, absent one, its path),
/// highlighted when it's the row the keyboard currently has selected.
/// Mirrors `command_palette::PaletteRow` -- see that struct's own doc
/// comment for why `#[derive(IntoElement)]` is the right way to get
/// `IntoElement` for a `RenderOnce` type here.
#[derive(gpui::IntoElement)]
pub(crate) struct HotlistRow {
    ix: usize,
    display_name: SharedString,
    path: SharedString,
    selected: bool,
}

impl HotlistRow {
    fn new(ix: usize, entry: &HotlistEntry) -> Self {
        // A folder in an archive has a name its maker chose.
        let path = SharedString::new(escape_for_display(&entry.path));
        Self {
            ix,
            display_name: entry.label.clone().map_or_else(|| path.clone(), Into::into),
            path,
            selected: false,
        }
    }
}

impl Selectable for HotlistRow {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl RenderOnce for HotlistRow {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = TokenPalette::current(cx);
        let color = &tokens.color;
        let (bg, fg, small_fg) = if self.selected {
            (color.cursor_bg, color.cursor_fg, color.cursor_fg)
        } else {
            (
                color.panel_bg_active,
                color.panel_fg_active,
                color.statusbar_fg,
            )
        };
        // Path is shown as a secondary line only when it differs from
        // what's already on the first line -- an entry with no label
        // (the only kind T-4.3.5 itself ever creates) would otherwise
        // show the exact same string twice.
        let show_path_line = self.display_name != self.path;
        let style = window.text_style();
        let (font, size) = (style.font(), style.font_size.to_pixels(window.rem_size()));
        let cut_path = |size| {
            let cut = cut::fit_path(&self.path, 0, ROW_ROOM, &font, size, window);
            cut.unwrap_or_else(|| self.path.clone())
        };
        div()
            .id(("hotlist-row", self.ix))
            .relative()
            .debug_selector(|| format!("hotlist-{}", self.path))
            .when(self.selected, |row| {
                // The row has a selector of its own already.
                let mark = div().debug_selector(|| "hotlist-cursor".into());
                row.child(mark.absolute().top_0().left_0().size_full())
            })
            .w_full()
            .px_2()
            .py_1()
            .flex()
            .flex_col()
            .gap_0p5()
            .bg(bg)
            .text_color(fg)
            .child(if show_path_line {
                let label = div().flex_1().min_w_0().child(self.display_name.clone());
                div()
                    .flex()
                    .child(duet_widgets::compat::cut_with_ellipsis(label))
            } else {
                div().whitespace_nowrap().child(cut_path(size))
            })
            .when(show_path_line, |row| {
                row.child(
                    div()
                        .whitespace_nowrap()
                        .text_size(PATH_SIZE)
                        .text_color(small_fg)
                        .child(cut_path(PATH_SIZE)),
                )
            })
    }
}

/// Wraps a working copy of the hotlist's entries (T-4.3.5's `hotlist.add`/
/// `remove`/`reorder` all mutate `entries` directly, then hand the updated
/// `Vec` back to `Workspace` to persist -- see `Workspace::
/// persist_hotlist`) into a `ListDelegate`. `confirm`/`cancel` call back
/// into `Workspace` (via `workspace`) exactly like
/// `CommandPaletteDelegate`'s own -- `window` is already in scope on both
/// signatures, no cross-entity `Window::spawn` dance needed, same
/// reasoning as that struct's own doc comment.
pub(crate) struct HotlistDelegate {
    pub(crate) entries: Vec<HotlistEntry>,
    pub(crate) selected: Option<usize>,
    workspace: WeakEntity<Workspace>,
}

impl HotlistDelegate {
    pub(crate) fn new(entries: Vec<HotlistEntry>, workspace: WeakEntity<Workspace>) -> Self {
        let selected = if entries.is_empty() { None } else { Some(0) };
        Self {
            entries,
            selected,
            workspace,
        }
    }
}

impl ListDelegate for HotlistDelegate {
    type Item = HotlistRow;

    fn perform_search(
        &mut self,
        _query: &str,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        // No search box: the hotlist is a short, curated list (unlike the
        // palette's 300+ commands), browsed by arrow keys alone.
        Task::ready(())
    }

    fn items_count(&self, _section: usize, _cx: &App) -> usize {
        self.entries.len()
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let entry = self.entries.get(ix.row)?;
        Some(HotlistRow::new(ix.row, entry))
    }

    fn render_empty(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> impl IntoElement {
        div()
            .debug_selector(|| "hotlist-empty".into())
            .p_3()
            .text_size(px(12.))
            .text_color(TokenPalette::current(cx).color.panel_fg_active)
            .child("The hotlist is empty. In a panel, Ctrl+Shift+D adds its folder.")
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix.map(|i| i.row);
    }

    fn confirm(
        &mut self,
        _secondary: bool,
        window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) {
        // Enter held down since what opened this list is not meant for it.
        if duet_widgets::compat::key_is_held(cx) {
            return;
        }
        let Some(entry) = self.selected.and_then(|ix| self.entries.get(ix)) else {
            return;
        };
        let path = entry.path.clone();
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.navigate_to_hotlist_entry(path, window, cx);
        });
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_hotlist(window, cx);
        });
    }
}
