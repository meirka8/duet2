// SPDX-License-Identifier: MIT
//! `FileTable`: the real, virtualised directory-listing view (T-4.2.1),
//! replacing one of `workspace.rs`'s two placeholder panels.
//!
//! This is "S-1's spike, for real" (`spikes/s1-virtualised-table/`, Phase
//! 0): a `duet_widgets::table::TableDelegate` implementation that reads a
//! real `duet_index::DirectoryModel`/`EntryStore` -- the Phase 3 SoA panel
//! model, not a parallel/duplicate structure built for this view -- by
//! index, directly from its columns, with no per-row heap allocation
//! during render/scroll (design.md §9.5: "FileTable ... reads directly
//! from the EntryStore columns by index. No per-frame allocation, no
//! per-row `String` formatting: size and date strings are formatted into a
//! per-frame arena and cached by value").
//!
//! # The text-cache strategy, and how it maps onto design.md §9.5's wording
//!
//! `EntryStore` stores raw `u64` sizes and `i64` mtimes, not display text --
//! formatting has to happen somewhere. This delegate ([`FileTableDelegate`])
//! formats every row's size/modified text (and, for the same
//! zero-per-frame-allocation reason, wraps its name) exactly once per
//! [`DirectoryModel`] generation (population/sort/filter), not once per
//! frame: [`FileTableDelegate::rebuild_row_text`] does one linear pass
//! writing through a single reused scratch buffer (the "arena" -- sized
//! once, at most a handful of bytes, and never freed for the delegate's
//! lifetime) and commits each result as an owned [`gpui::SharedString`]
//! (one `Arc<str>` allocation) into a per-row cache. Every subsequent
//! frame's `render_td` reads that cache and clones the `SharedString` --
//! an `Arc` refcount bump, not a heap allocation -- so scrolling among
//! already-cached rows is genuinely allocation-free, which is what the
//! AC's counting-allocator check (`examples/bench_file_table.rs`) verifies.
//!
//! The name column gets the same treatment even though it needs no
//! *formatting*: `EntryStore::name` returns a `&str` borrowed from the
//! store's internal `NameArena`, and GPUI's `IntoElement` bound needs
//! either a `String`/`SharedString` or a genuinely `'static` `&str` --
//! S-1's spike had the latter (its arena was `Box::leak`ed, safe there
//! because that spike's data was static for the process's whole life).
//! Duet's model is not: a directory can be re-listed, replacing the whole
//! `EntryStore`, so leaking would leak unboundedly across repopulations.
//! Caching an owned `SharedString` per name once, alongside size/date,
//! avoids both the leak and any unsafe lifetime extension.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use duet_index::{
    DirSize, DirSizeQueue, DirectoryModel, FilterSpec, SizeCancel, SizeOutcome, SortColumn,
    SortOptions, WatchUpdate, extension_of,
};
use duet_meta::EntryClass;
use duet_search::NameMask;
use duet_types::{EntryId, EntryKind, Timestamp, UnixPathBuf, VPath};
use duet_vfs::{DirEntry, FileSystem, ListFields, ListOpts, LocalFs};
use duet_widgets::cut::{self, Keep};
use duet_widgets::layout::WindowExt as _;
use duet_widgets::layout::{h_flex, v_flex};
use duet_widgets::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use duet_widgets::table::{
    CELL_PADDING, Column, ColumnSort, Table, TableDelegate, TableEvent, TableRow, TableState,
};
use duet_widgets::theme::{TokenPalette, suppress_row_hover, unsuppress_row_hover};
use duet_widgets::toast;
use futures_util::StreamExt;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext as _, BorrowAppContext as _, Bounds, ClickEvent,
    Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    HighlightStyle, ImageSource, InteractiveElement as _, IntoElement, KeyBinding, Modifiers,
    MouseButton, ParentElement as _, Pixels, Render, ScrollHandle, ScrollStrategy,
    ScrollWheelEvent, SharedString, Size, StatefulInteractiveElement as _, Styled as _, StyledText,
    Subscription, UniformListScrollHandle, WeakEntity, Window, actions, div, img, point, px,
    uniform_list,
};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::archives::ArchiveStamp;
use crate::clipboard::CutMarks;
use crate::columns::{ColumnEntry, ColumnKind, ColumnLayout, ColumnLayoutStore, write_mode};
use crate::entry_key::{entry_key, is_lossy, key_of, listed_name, top_of};
use crate::icons::{ICON_PX, IconCache, IconId, IconTables};
use crate::launcher::{self, LaunchSettings, OpenTarget};
use crate::live_refresh::{
    ListFailure, ListingFingerprint, LiveEvent, PanelWatch, PendingChanges, RefreshThrottle,
    ThrottleStep,
};
use crate::location::{LocalAction, PanelLocation, escape_for_display, require_local};
use crate::own_removals::{OwnJobs, OwnRemovals};
use crate::pause::Pause;
use crate::settings_notice::SettingsNotice;
use crate::tree_view::{EnterHandler, TreeView};
use crate::view_mode::{
    BRIEF_COLUMN_WIDTH, BRIEF_ROW_HEIGHT, BriefGeometry, GridGeometry, THUMB_CELL_HEIGHT,
    THUMB_CELL_WIDTH, THUMB_ICON_PX, ViewMode,
};

mod archive;
mod branch;
mod targets;

#[cfg(test)]
pub(crate) use targets::Chosen;
pub(crate) use targets::{FileTargets, TargetFile, Unchosen};

pub(crate) use archive::AfterOpening;

/// `RowText::icon` for a row with no icon (icons disabled).
const ICON_NONE: u32 = u32::MAX;
/// `RowText::icon` for a row whose icon couldn't be assigned yet because
/// the lookup tables were still loading -- see
/// [`FileTableDelegate::resolve_pending_icons`].
const ICON_UNRESOLVED: u32 = u32::MAX - 1;

/// One distinct icon a listing needs (T-4.2.6): its cache identity and
/// the theme candidate names behind it. Interned per delegate by
/// [`icon_slot_for`], so a 100k-row listing of `.txt` files holds one.
struct IconSlot {
    id: IconId,
    names: Arc<Vec<String>>,
}

/// The interning key for a file name's icon: its suffix after the first
/// dot (`tar.gz` for `a.tar.gz` -- what the MIME database matches on),
/// the whole name when a whole-name MIME rule exists for it
/// (`Makefile`), and `""` for every other extension-less name, so a
/// directory of a million such files interns one slot, not a million.
fn icon_key_for_name<'a>(name: &'a str, tables: &IconTables) -> &'a str {
    let start = usize::from(name.starts_with('.'));
    match name[start..].find('.') {
        Some(ix) => &name[start + ix + 1..],
        None if tables.is_literal_name(name) => name,
        None => "",
    }
}

/// `gap_1`, between a row's icon and its name.
const ICON_GAP: f32 = 4.;

/// `text` with `ranges` of it in bold.
fn marked_text(text: SharedString, ranges: Option<Vec<std::ops::Range<usize>>>) -> AnyElement {
    let Some(ranges) = ranges else {
        return text.into_any_element();
    };
    let highlight = HighlightStyle {
        font_weight: Some(FontWeight::BOLD),
        ..Default::default()
    };
    StyledText::new(text)
        .with_highlights(ranges.into_iter().map(|range| (range, highlight)))
        .into_any_element()
}

/// [`marked_text`], cut to `room` px if it is wider, and whether it was. Must
/// be called where the text style is the one it is drawn in.
fn fitted_text(
    text: SharedString,
    keep: Keep,
    room: f32,
    ranges: Option<Vec<std::ops::Range<usize>>>,
    window: &Window,
) -> (AnyElement, bool) {
    let style = window.text_style();
    let size = style.font_size.to_pixels(window.rem_size());
    // Room for all of it in bold, the widest it gets, if some of it is.
    let mut font = style.font();
    if ranges.as_ref().is_some_and(|ranges| !ranges.is_empty()) {
        font.weight = FontWeight::BOLD;
    }
    match cut::fit(&text, keep, px(room), font, size, window) {
        None => (marked_text(text, ranges), false),
        Some(cut) => {
            let ranges = ranges.map(|r| r.into_iter().flat_map(|r| cut.place(r)).collect());
            let shown = cut.text.clone();
            let element = div()
                .debug_selector(move || format!("file-text-{shown}"))
                .child(marked_text(cut.text, ranges))
                .into_any_element();
            (element, true)
        }
    }
}

/// The last component of an entry name -- the name itself, except in a
/// fed search listing (T-5.3.7), whose entries are relative paths.
pub(crate) fn base_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// The ascending ids of the entries in `snapshot` whose base name matches
/// `mask` (directories only with `include_dirs`). Pure, so it runs on the
/// core runtime for `FileTable::apply_mask`.
pub(crate) fn mask_matches(
    snapshot: &duet_index::VisibleNames,
    mask: &NameMask,
    include_dirs: bool,
) -> Vec<u32> {
    snapshot.matching_ids(|name, is_dir| {
        let base = name.rsplit(|&b| b == b'/').next().unwrap_or(name);
        (include_dirs || !is_dir) && mask.matches(base)
    })
}

/// `name` without its extension, by the same rule as `Path::file_stem`:
/// up to the last dot, except that a leading dot (`.bashrc`) is part of
/// the name, not an extension separator.
fn name_stem(name: &str) -> &str {
    std::path::Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name)
}

/// The slot index for a listing entry -- see [`IconSlot`]. A free
/// function over the delegate's individual fields so it can run inside
/// `rebuild_row_text`'s loop, which already holds `model` borrowed.
fn icon_slot_for(
    tables: &OnceLock<IconTables>,
    by_key: &mut HashMap<String, u32>,
    slots: &mut Vec<IconSlot>,
    name: &str,
    kind: EntryKind,
) -> u32 {
    let Some(tables) = tables.get() else {
        return ICON_UNRESOLVED;
    };
    let class = match kind {
        EntryKind::Directory => EntryClass::Directory,
        EntryKind::File => EntryClass::File,
        EntryKind::Symlink => EntryClass::Symlink,
        _ => EntryClass::Special,
    };
    let key: &str = match class {
        EntryClass::File => icon_key_for_name(name, tables),
        EntryClass::Directory => "\0dir",
        EntryClass::Symlink => "\0link",
        EntryClass::Special => "\0special",
    };
    if let Some(&slot) = by_key.get(key) {
        return slot;
    }
    let names = tables.icon_names(name, class);
    let id: IconId = Arc::from(names.join("|"));
    let slot = match slots.iter().position(|s| s.id == id) {
        Some(ix) => ix,
        None => {
            slots.push(IconSlot {
                id,
                names: Arc::new(names),
            });
            slots.len() - 1
        }
    };
    by_key.insert(key.to_string(), slot as u32);
    slot as u32
}

/// `duet_widgets::table::TableDelegate::render_last_empty_col`'s default
/// (`gpui-component-0.5.1/src/table/delegate.rs`) unconditionally appends
/// a `w_3()` (12px) filler column after the real ones, plus the table's
/// own `.bordered(true)` border -- so a column-width sum that exactly
/// matches the measured panel width still overflows by a few pixels and
/// trips the built-in horizontal scrollbar. Reserved out of every
/// [`FileTableDelegate::apply_responsive_widths`] call so "fits exactly"
/// really means fits, with a little slack for rounding.
const TABLE_CHROME_RESERVE: f32 = 20.0;

/// Derives the table widget's column definitions from a [`ColumnLayout`]
/// (T-4.2.4): header text, order, widths and the widget's own flags from
/// `shown` (what [`ColumnLayout::fitted`] draws at the current panel width),
/// and the sort indicator from `sort` (the model's actual
/// sort state), so the header can never show a column, an order or a
/// sort arrow the table isn't really using. Name is `resizable(false)`:
/// it is the elastic column, and a user drag on it would be undone by
/// the very next responsive pass -- the other columns are what the user
/// resizes, Name absorbs the difference.
///
/// The one place `FileTableDelegate::columns` is ever built; every path
/// that changes the layout, the width or the sort goes through
/// [`FileTableDelegate::rebuild_columns`].
fn build_columns(shown: &[ColumnEntry], sort: (SortColumn, bool)) -> Vec<Column> {
    shown
        .iter()
        .map(|entry| {
            let mut column = Column::new(entry.kind.key(), entry.kind.title())
                .width(px(entry.width))
                .sortable();
            if entry.kind == ColumnKind::Name {
                column = column.resizable(false);
            }
            if entry.kind.sort_column() == sort.0 {
                column = if sort.1 {
                    column.ascending()
                } else {
                    column.descending()
                };
            }
            column
        })
        .collect()
}

/// The sort rule shared by a header click ([`FileTableDelegate::perform_sort`],
/// instead of the widget's own three-state cycle) and the sort keys
/// (Ctrl+F3..F7, [`FileTable::sort_by_key`]):
///
/// - the column the listing is already sorted by flips its direction;
/// - any other column starts in its natural direction: size and date
///   largest / newest first, name, extension and attributes A to Z
///   (TC's behaviour as the owner describes it; not hand-verified on a
///   TC 11 install);
/// - `Unsorted` is always listing order, ascending, never reversed: the
///   key has no hidden second state.
///
/// Pure, so it's unit-testable.
fn next_sort(current: (SortColumn, bool), clicked: SortColumn) -> (SortColumn, bool) {
    if clicked == SortColumn::Unsorted {
        (SortColumn::Unsorted, true)
    } else if current.0 == clicked {
        (clicked, !current.1)
    } else {
        (clicked, first_direction(clicked))
    }
}

/// [`FileTable::unseen_order_text`]: one whole phrase per case, ready to
/// become Fluent messages (T-9.1.14).
fn order_text(order: (SortColumn, bool)) -> Option<&'static str> {
    Some(match order {
        (SortColumn::Name, true) => return None,
        (SortColumn::Name, false) => "sorted by name, Z to A",
        (SortColumn::Extension, true) => "sorted by extension, A to Z",
        (SortColumn::Extension, false) => "sorted by extension, Z to A",
        (SortColumn::Size, true) => "sorted by size, smallest first",
        (SortColumn::Size, false) => "sorted by size, largest first",
        (SortColumn::Modified, true) => "sorted by date, oldest first",
        (SortColumn::Modified, false) => "sorted by date, newest first",
        (SortColumn::Kind, true) => "sorted by kind",
        (SortColumn::Kind, false) => "sorted by kind, reversed",
        (SortColumn::Attributes, true) => "sorted by attributes",
        (SortColumn::Attributes, false) => "sorted by attributes, reversed",
        (SortColumn::Unsorted, _) => "unsorted",
    })
}

/// The direction a column starts in when first chosen: `false`
/// (descending) for size and date, so the largest / newest entries come
/// first; `true` for everything else.
fn first_direction(column: SortColumn) -> bool {
    !matches!(column, SortColumn::Size | SortColumn::Modified)
}

/// The header right-click menu (T-4.2.4's add/remove): one checkable
/// entry per column in the catalogue, plus a reset. Name is listed but
/// disabled -- it can't be hidden (see `columns.rs`). Each entry reaches
/// back into the table through its `WeakEntity`, the same captured-weak-
/// handle pattern every other menu in this module uses.
fn column_menu(
    menu: PopupMenu,
    layout: &ColumnLayout,
    table: &WeakEntity<TableState<FileTableDelegate>>,
    cx: &App,
) -> PopupMenu {
    // Focus returns to the table when the menu closes (read here, when
    // the menu is built, not on every header render).
    let focus = table
        .upgrade()
        .and_then(|state| state.read(cx).delegate().table_focus.clone());
    let mut menu = match focus {
        Some(handle) => menu.action_context(handle),
        None => menu,
    };
    let state = table.upgrade();
    let drawn = |kind: ColumnKind| {
        state
            .as_ref()
            .is_none_or(|state| state.read(cx).delegate().is_drawn(kind))
    };
    for kind in ColumnKind::ALL {
        let table = table.clone();
        // Chosen, but left out while the panel is this narrow.
        let title = if layout.contains(kind) && !drawn(kind) {
            SharedString::from(format!("{} (no room)", kind.title()))
        } else {
            SharedString::from(kind.title())
        };
        menu = menu.item(
            PopupMenuItem::new(title)
                .checked(layout.contains(kind))
                .disabled(!kind.removable())
                .on_click(move |_, _window, app| {
                    let _ = table.update(app, |state, cx| {
                        state.delegate_mut().toggle_column(kind, cx);
                    });
                }),
        );
    }
    let table = table.clone();
    menu.separator().item(
        PopupMenuItem::new("Reset Columns").on_click(move |_, _window, app| {
            let _ = table.update(app, |state, cx| {
                state.delegate_mut().reset_columns(cx);
            });
        }),
    )
}

/// One row's pre-formatted display text -- see the module doc comment for
/// why every field is cached by value rather than recomputed per frame.
#[derive(Clone, Default)]
struct RowText {
    name: SharedString,
    size: SharedString,
    modified: SharedString,
    /// Empty (no allocation) unless the layout shows the Ext column --
    /// see [`FileTableDelegate::rebuild_row_text`].
    ext: SharedString,
    /// Empty (no allocation) unless the layout shows the Attr column.
    attrs: SharedString,
    /// Index into `FileTableDelegate::icon_slots`, or [`ICON_NONE`] /
    /// [`ICON_UNRESOLVED`] (T-4.2.6).
    icon: u32,
}

/// How a row shows the cursor (FR-NAV-02: "active panel indicated by
/// cursor rendering"). Total Commander fills the cursor row only in the
/// active panel and draws a dotted frame in the other; Duet does the
/// same with a `cursor_inactive` frame, so the row keeps its own
/// background (plain, or `selection_bg` when selected) and text colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorPaint {
    /// Not the cursor row.
    None,
    /// The active panel's cursor: `cursor_bg` fill, `cursor_fg` text.
    Filled,
    /// The inactive panel's cursor: a frame only.
    Frame,
}

impl CursorPaint {
    fn for_row(is_cursor: bool, panel_active: bool) -> Self {
        match (is_cursor, panel_active) {
            (false, _) => Self::None,
            (true, true) => Self::Filled,
            (true, false) => Self::Frame,
        }
    }
}

/// The inactive cursor's frame: a solid 2 px border (a dashed one breaks
/// up at fractional scale factors, and a 1 px line is too faint to find
/// at a glance), as an absolutely positioned overlay, so it takes no
/// layout space and the row's cells do not shift when the panel loses
/// focus. The row it is added to must be `relative()`; a rounded cell
/// (Thumbnails) rounds the frame to match.
pub(crate) fn inactive_cursor_frame(color: gpui::Hsla) -> gpui::Div {
    div().absolute().inset_0().border_2().border_color(color)
}

/// The fill of the active cursor's row or of a marked one: under the cells and
/// over the row's background, which the widget replaces under the mouse.
fn row_fill(name: &'static str, color: gpui::Hsla) -> gpui::Div {
    div()
        .debug_selector(|| name.into())
        .absolute()
        .inset_0()
        .bg(color)
}

/// `duet_widgets::table::TableDelegate` (gpui-component's `TableDelegate`,
/// reached only through the façade -- R-G7) over a real
/// `duet_index::DirectoryModel`. Reads `order`/`EntryStore` columns by
/// index (never scans, never rebuilds a parallel row list) and only ever
/// allocates when [`Self::rebuild_row_text`] runs -- once per model
/// generation, never per frame. See the module doc comment.
pub struct FileTableDelegate {
    model: DirectoryModel,
    /// T-4.2.4: which columns, in what order, how wide -- this table's
    /// copy of the shared [`ColumnLayoutStore`]'s layout. `columns` is
    /// derived from it (plus the measured width and the model's sort
    /// state) by [`Self::rebuild_columns`]; never edited directly.
    layout: ColumnLayout,
    /// The shared store every table in both panels renders from, so a
    /// header change made here fans out to all of them (and to
    /// `settings.toml`, via the workspace's observer). `None` only for
    /// delegates built outside a `FileTable` (unit tests, the row
    /// benchmark), where a change stays local.
    layout_store: Option<WeakEntity<ColumnLayoutStore>>,
    /// The columns of `layout` that fit the panel, as drawn: the widget's
    /// column indices are indices into this, not into `layout`.
    shown: Vec<ColumnEntry>,
    /// The widget-facing column definitions, always derived -- see
    /// [`build_columns`].
    columns: Vec<Column>,
    /// The panel width `columns` was last computed for -- lets
    /// `apply_responsive_widths` skip recomputation (and the `cx.notify()`
    /// that would follow) when the measured width hasn't materially
    /// changed since the last frame.
    last_available_width: Option<f32>,
    /// The model row that was the cursor's when it was last drawn, if its
    /// name was cut then: the footer shows it whole.
    cut_at_cursor: Cell<Option<usize>>,
    /// `row_text[row_ix]` corresponds to `model.order()[row_ix]` as of
    /// `cached_generation`. See the module doc comment.
    row_text: Vec<RowText>,
    cached_generation: u64,
    /// Sum of `entries.size(id)` over every non-directory entry currently
    /// in view (T-4.2.3, the panel footer's "N of M items
    /// selected, X of Y bytes" -- FR-SEL-05), plus the computed size of
    /// every directory in view Space has sized (FR-SEL-02, as TC adds
    /// them). A directory's raw stored size is its inode's, not a
    /// meaningful byte count, so an unsized directory adds nothing --
    /// `write_size`'s `<DIR>` convention. Kept right by
    /// [`Self::finish_dir_size`] when a size lands. Computed inside
    /// `rebuild_row_text`'s existing per-generation pass over `order()`
    /// rather than a separate scan -- selection changes (which don't bump
    /// `generation()`) never re-trigger it, so reading this on every
    /// footer render (i.e. on every selection change) is genuinely O(1).
    total_bytes_in_view: u64,
    /// Non-directory / directory entries currently in view, counted in the
    /// same pass as `total_bytes_in_view` -- the "m files" and "D folders"
    /// of the footer (FR-SEL-05), so neither is a per-render scan.
    files_in_view: u64,
    dirs_in_view: u64,
    /// Reused scratch buffer for every `write!`-based size/date format in
    /// [`Self::rebuild_row_text`] -- cleared and reused per entry rather
    /// than allocating a fresh `String` each time. Never shrinks once
    /// grown, so after the first few rows it costs nothing further.
    scratch: String,
    /// `true` until the first real model arrives ([`Self::set_model`]) --
    /// drives `gpui_component`'s built-in loading-skeleton view
    /// (`TableDelegate::loading`) while a background directory listing is
    /// still in flight.
    loading: bool,
    /// The cursor's current row position within `model.order()` (T-4.2.2),
    /// cached alongside `model`'s own `EntryId`-based cursor rather than
    /// recomputed from it. Keyboard movement (`move_cursor_by`/
    /// `move_cursor_to`) reads and writes this directly -- an `O(1)` row
    /// computation, not a scan over `order()` -- which is what keeps
    /// holding an arrow key smooth even over a near-1M-row listing (the
    /// same reasoning `selected_bytes` documents for selection stats).
    /// Only ever goes stale across a sort (`order()` itself changes), and
    /// [`Self::perform_sort`] -- called by the user sorting, not per
    /// frame -- re-derives it there with the one `O(n)` scan that's
    /// actually necessary ([`Self::sync_cursor_row_from_model`]).
    cursor_row: Option<usize>,
    /// The fixed end of an in-progress Shift+movement range-selection
    /// (T-4.2.3), or `None` when no such session is active. Set on the
    /// first `extend_selection_to` after a reset, held fixed across
    /// repeated Shift+movements (so extending then shrinking back removes
    /// exactly what the same session added), and cleared by any *plain*
    /// cursor movement ([`Self::move_cursor_by`]/[`Self::move_cursor_to`])
    /// -- TC keeps cursor and selection independent (FR-SEL-01), so a
    /// plain arrow key never touches selection itself, but it does end
    /// the current range-select session, matching Explorer/TC's own
    /// behaviour of starting a fresh anchor at wherever the cursor lands
    /// next.
    range_anchor: Option<usize>,
    /// Bumped by [`Self::bump_nav_generation`] on every `navigate_to`
    /// (T-4.3.1) call, before its background directory-listing/volume-
    /// stats queries are spawned. Each spawned task captures the
    /// generation it was started for and checks it against this field's
    /// *current* value before applying its result -- if they've since
    /// diverged, a *newer* navigation has started in the meantime, and
    /// the (now-stale) result is silently discarded rather than
    /// overwriting the newer one. Guards against a real, not just
    /// theoretical, race: two navigations issued in quick succession
    /// (e.g. pressing Backspace twice before the first listing finishes)
    /// have no guaranteed completion order, and without this a slower
    /// first load completing after a faster second one would leave the
    /// panel showing the wrong directory's contents under the *right*
    /// directory's path/header.
    nav_generation: u64,
    /// Whether to show a synthetic ".." row above every real entry
    /// (T-4.3.1's parent-directory navigation affordance) -- `false` at
    /// the filesystem root, where there's nowhere to go up to. This
    /// delegate deliberately doesn't know `location` itself (that
    /// lives on `FileTable`, the one thing that changes across
    /// navigation); `FileTable::navigate_to`/`FileTable::new` compute it
    /// and push it in via [`Self::set_has_parent_row`] whenever the
    /// directory changes. Not part of `model`/`EntryStore` at all -- see
    /// [`Self::display_row`]'s doc comment for why.
    has_parent_row: bool,
    /// Whether the *display* cursor is on the synthetic ".." row
    /// (display row 0, whenever `has_parent_row`) rather than pointing
    /// at `cursor_row`, which is then `None`: there is no entry under the
    /// cursor for any command to act on, so none can take the one it was
    /// on last (or, after a reread, the first) for it.
    /// [`Self::display_row`]/[`Self::set_display_cursor`] are the
    /// translation boundary cursor *movement* and *rendering* go through.
    cursor_on_parent: bool,
    /// FR-SEL-06: which mouse gesture selects a row. See [`MouseMode`]'s
    /// own doc comment. Set once, at construction, by [`FileTable::new`]
    /// -- there is no live-reload path yet.
    mouse_mode: MouseMode,
    /// The owning [`FileTable`]'s focus handle (`None` for delegates
    /// built outside one). The row context menu acts on *this* table:
    /// it is the menu's action context (focus returns here when the
    /// menu closes) and the workspace commands its items dispatch
    /// (`OpenDefault`, `OpenWith`) are dispatched with it focused, so
    /// the workspace resolves their targets from this panel rather than
    /// from whatever its focus fallback names (G3 UAT: "Open With" from
    /// the right panel's menu launched the left panel's cursor file).
    table_focus: Option<FocusHandle>,
    /// Where the cursor row (or grid cell) was last painted, with its
    /// display row: the keyboard-opened context menu (Shift+F10, the
    /// Menu key) is anchored there. Written by a probe the cursor row
    /// alone carries (`cursor_bounds_probe`), so it costs one tiny
    /// element per frame, never one per row.
    cursor_bounds: CursorBoundsSlot,
    /// T-4.3.8's middle-click "open in a new tab" gesture -- see
    /// [`NewTabHandler`]'s doc comment and `render_tr`'s
    /// `with_middle_click_new_tab`. Always `Some` once
    /// `Panel::add_tab_entry` has wired it up (unlike `locked_navigation`,
    /// this one is never conditional) -- `None` only for a bare
    /// `FileTable` built outside a `Panel` (e.g. most tests), where
    /// middle-click is simply inert.
    new_tab_handler: Option<NewTabHandler>,
    /// FR-NAV-07/FR-NAV-13: the active quick-search/quick-filter session,
    /// if any. See [`QuickSearchState`]'s doc comment.
    quick_search: Option<QuickSearchState>,
    /// T-5.3.3: the names in this listing that are cut and not yet
    /// pasted (see `clipboard::CutMarks`), for dimming. `None` = none.
    cut_names: Option<Arc<HashSet<String>>>,
    /// FR-NAV-02: whether this table's panel is the active one. The
    /// active panel fills its cursor row (`cursor_bg`); the other draws
    /// it as a `cursor_inactive` frame (see [`CursorPaint`]).
    /// Pushed by the workspace every frame through
    /// [`FileTable::set_panel_active`]; `true` for a table outside a
    /// workspace (tests, the row benchmark).
    panel_active: bool,
    /// Which regime plain typing starts a new session in -- read once
    /// from `settings.toml`'s `navigation.quick_search_mode` by
    /// `FileTable::new`, same "no live-reload path yet" story as
    /// `mouse_mode`.
    quick_search_default_mode: QuickSearchMode,
    /// T-4.2.6: the icon lookup tables shared through [`IconCache`], or
    /// `None` when icons are off (`appearance.show_icons = false`, or a
    /// delegate built outside a `FileTable`). See `icons.rs`.
    icon_tables: Option<Arc<OnceLock<IconTables>>>,
    /// Distinct icons this listing needs, interned -- see [`IconSlot`].
    icon_slots: Vec<IconSlot>,
    /// [`icon_key_for_name`] -> index into `icon_slots`.
    icon_by_key: HashMap<String, u32>,
    /// Set when a `rebuild_row_text` ran before the tables were loaded;
    /// cleared by [`Self::resolve_pending_icons`].
    icons_unresolved: bool,
    /// FR-SEL-02: directories (`EntryId::index()`) whose size Space asked
    /// for and that have not come back yet -- their size cell reads
    /// [`DIR_SIZE_COMPUTING`] -- with the request each result must match
    /// and the token that cancels its walk. The computed sizes themselves
    /// live in the model (`DirectoryModel::dir_size`).
    dir_size_pending: HashMap<u32, PendingDirSize>,
    /// Computed sizes that are lower bounds (some subdirectory could not
    /// be read): their cell reads "≥ …".
    dir_size_partial: HashSet<u32>,
    /// Source of [`PendingDirSize::request`]: never reset, so a result
    /// can only ever match the one request that started it, whatever
    /// listing is showing by the time it lands.
    next_dir_size_request: u64,
    /// T-6.1.13: the user moved the cursor / changed the selection (keys,
    /// mouse, quick search, mask dialog) since [`Self::take_user_touch`]
    /// last looked -- what tells a branch view's streaming not to undo
    /// it. Set by the user-facing commands themselves, not inferred from
    /// state, so a change that leaves the state as it was still counts.
    user_moved_cursor: bool,
    user_changed_selection: bool,
    /// What about the cursor and the marks is not the user's choice.
    unchosen: targets::Unchosen,
    /// Where the user expects the cursor after a delete or a move.
    expected: Option<targets::Expected>,
    /// When the listing last started was, and when the one shown was: a
    /// job that ended before that did not take away what it shows.
    reading_since: Timestamp,
    listed_since: Timestamp,
    /// The rows of the folder just left, for the Brief and Thumbnails
    /// views to go on painting until the new ones arrive (Full shows the
    /// table's loading view). Paint only: see [`Self::leave_listing`].
    left_rows: Option<Box<FileTableDelegate>>,
    /// Which listing the rows are from: a new number whenever they are
    /// replaced by another listing (not by a live refresh of the same
    /// one). An open row menu remembers it ([`MenuListing`]).
    listing_epoch: u64,
    /// Where the cursor goes when the listing being read arrives, whichever
    /// read brings it (the navigation's, or a reread that overtook it).
    next_cursor: NextCursor,
    /// What a [`NextCursor::Found`] was to be on, when the listing came
    /// without it, until [`FileTable::tell_missed`] says so.
    missed: Option<String>,
}

/// See [`FileTableDelegate::next_cursor`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum NextCursor {
    #[default]
    First,
    /// The first of these entries that is there: the folder just left
    /// (T-4.3.1), what the cursor was on when the tab was last here. `..` when none is: the first
    /// entry is not what the user came back for. With which file the first of
    /// them was, as far as known, and what the user had not chosen about it.
    Named(Vec<String>, targets::Unchosen),
    /// This entry, which a search found here. `..` when it is gone, and the
    /// user hears of it.
    Found(String),
    /// A restored tab's entry, else the first one: opening a tab afresh.
    /// With what the user had not chosen about it.
    Restored(Option<String>, targets::Unchosen),
    /// `..`, on no entry: the panel moved by itself -- see
    /// [`FileTable::directory_gone`].
    Parent,
}

impl NextCursor {
    fn named(name: Option<String>) -> Self {
        name.map_or(Self::First, |name| {
            Self::Named(vec![name], targets::Unchosen::default())
        })
    }

    fn restored(name: Option<String>, unchosen: targets::Unchosen) -> Self {
        if name.is_none() && unchosen == targets::Unchosen::default() {
            return Self::First;
        }
        Self::Restored(name, unchosen)
    }
}

/// One size walk Space started (FR-SEL-02).
struct PendingDirSize {
    request: u64,
    /// `None` until the walk is queued
    /// ([`FileTableDelegate::attach_dir_size_cancel`]).
    cancel: Option<SizeCancel>,
}

/// What Space asks the panel to size: see
/// [`FileTableDelegate::begin_cursor_dir_size`].
pub(crate) struct DirSizeRequest {
    pub(crate) name: String,
    pub(crate) request: u64,
}

impl Drop for FileTableDelegate {
    /// The listing is gone with its panel: stop its walks.
    fn drop(&mut self) {
        self.cancel_dir_sizes();
    }
}

/// The size cell of a directory whose size is being computed (FR-SEL-02).
/// One whole word, ready to become a Fluent message (T-9.1.14).
pub(crate) const DIR_SIZE_COMPUTING: &str = "computing\u{2026}";

impl FileTableDelegate {
    /// Builds a delegate over `model` (which may be empty -- see
    /// `loading`'s doc comment for the "still populating" case).
    pub fn new(model: DirectoryModel) -> Self {
        // Starts at the layout's narrowest answer (`fitted(None)`
        // -- Name at its floor), not its ideal: `duet_widgets::resizable`'s
        // `ResizablePanel` treats a panel with no stored size yet as
        // non-shrinkable on its very first render (`flex_none()` in
        // `gpui-component-0.5.1/src/resizable/panel.rs`), and an
        // automatic min-content size still applies underneath that --
        // wide enough first-frame content could in principle inflate a
        // heavily off-center splitter ratio's panel width beyond what the
        // ratio itself asks for. Cheap insurance against that: start
        // narrow, and let `FileTable::render`'s measuring canvas correct
        // `columns` to the real available width within a frame or two,
        // same as any other resize.
        let layout = ColumnLayout::default();
        let shown = layout.fitted(None);
        let columns = build_columns(&shown, (SortColumn::Name, true));
        let mut delegate = Self {
            model,
            layout,
            layout_store: None,
            shown,
            columns,
            last_available_width: None,
            cut_at_cursor: Cell::new(None),
            row_text: Vec::new(),
            cached_generation: u64::MAX, // guarantees the first rebuild runs
            total_bytes_in_view: 0,
            files_in_view: 0,
            dirs_in_view: 0,
            scratch: String::new(),
            loading: true,
            cursor_row: None,
            range_anchor: None,
            nav_generation: 0,
            has_parent_row: false,
            cursor_on_parent: false,
            mouse_mode: MouseMode::default(),
            table_focus: None,
            cursor_bounds: Rc::default(),
            new_tab_handler: None,
            quick_search: None,
            cut_names: None,
            panel_active: true,
            quick_search_default_mode: QuickSearchMode::default(),
            icon_tables: None,
            icon_slots: Vec::new(),
            icon_by_key: HashMap::new(),
            icons_unresolved: false,
            dir_size_pending: HashMap::new(),
            dir_size_partial: HashSet::new(),
            next_dir_size_request: 0,
            user_moved_cursor: false,
            user_changed_selection: false,
            unchosen: targets::Unchosen::default(),
            expected: None,
            reading_since: Timestamp::EPOCH,
            listed_since: Timestamp::EPOCH,
            left_rows: None,
            listing_epoch: 0,
            next_cursor: NextCursor::First,
            missed: None,
        };
        delegate.rebuild_row_text();
        delegate.set_cursor_row(Some(0));
        delegate
    }

    /// Recomputes `columns` for `available` pixels of real panel width
    /// (see `FileTable::render`'s measuring `canvas`) -- see `columns.rs`'s
    /// responsive rule. Returns whether anything actually changed, so the
    /// caller only `refresh()`es on a real change rather than every frame.
    fn apply_responsive_widths(&mut self, available: f32) -> bool {
        if let Some(last) = self.last_available_width
            && (last - available).abs() < 1.0
        {
            return false;
        }
        self.last_available_width = Some(available);
        self.rebuild_columns();
        true
    }

    /// Whether the columns are wider than the panel. If not, the table must
    /// have no horizontal scroll bar: it is not seen, but keeps every click
    /// on the lowest 16 pixels from the row there.
    fn scrolls_sideways(&self) -> bool {
        let columns: f32 = self.columns.iter().map(|c| f32::from(c.width)).sum();
        self.last_available_width
            .is_some_and(|available| columns + TABLE_CHROME_RESERVE > available + 0.5)
    }

    /// Re-derives `columns` from the layout, the last measured width and
    /// the model's sort state -- see [`build_columns`]. Cheap (a handful
    /// of small clones), and the only writer of `columns`.
    fn rebuild_columns(&mut self) {
        self.shown = self.layout.fitted(self.usable_width());
        let options = self.model.sort_options();
        self.columns = build_columns(&self.shown, (options.column, options.ascending));
    }

    /// The panel's width for columns, once it is measured.
    fn usable_width(&self) -> Option<f32> {
        self.last_available_width
            .map(|available| (available - TABLE_CHROME_RESERVE).max(0.0))
    }

    fn is_drawn(&self, kind: ColumnKind) -> bool {
        self.shown.iter().any(|c| c.kind == kind)
    }

    /// What the widget's column `col_ix` shows.
    fn kind_at(&self, col_ix: usize) -> Option<ColumnKind> {
        self.shown.get(col_ix).map(|c| c.kind)
    }

    /// Re-sorts the listing with `options` and re-derives everything that
    /// follows the order: the cached row text, the cursor's row (it stays
    /// on the same entry) and the header arrow. The caller refreshes the
    /// table state afterwards, as for any model change.
    pub(crate) fn apply_sort(&mut self, options: SortOptions) {
        self.model.set_sort_options(options);
        self.rebuild_row_text();
        self.sync_cursor_row_from_model();
        self.rebuild_columns();
    }

    /// The panel width this table's columns were last computed for --
    /// `None` until the measuring canvas has actually run at least once
    /// (see `apply_responsive_widths`). T-4.3.2's `Panel::add_tab_entry`
    /// uses this to seed a freshly-created sibling tab directly from one
    /// that's already been measured (every tab in a `Panel` renders at
    /// the same panel width, so a sibling's answer is exactly right, not
    /// an approximation), skipping the one-frame narrow-then-corrects
    /// dance [`Self::new`] otherwise commits to. Purely cosmetic --
    /// `apply_responsive_widths` would converge to the same answer
    /// regardless -- but without this, a tab opened mid-session (unlike
    /// the very first tab at app startup, which rides along with several
    /// other early re-renders that mask the same glitch) visibly flashes
    /// narrow until some unrelated later action happens to trigger the
    /// next repaint.
    pub(crate) fn responsive_seed(&self) -> Option<f32> {
        self.last_available_width
    }

    /// The inverse of [`Self::responsive_seed`]: adopts an already-
    /// measured panel width directly.
    fn seed_available_width(&mut self, available: f32) {
        self.last_available_width = Some(available);
        self.rebuild_columns();
    }

    /// This table's current column layout (T-4.2.4).
    #[cfg(test)]
    pub(crate) fn layout(&self) -> &ColumnLayout {
        &self.layout
    }

    /// See the `layout_store` field's doc comment.
    pub(crate) fn set_layout_store(&mut self, store: WeakEntity<ColumnLayoutStore>) {
        self.layout_store = Some(store);
    }

    /// Adopts `layout` (from the shared store, or a local change about to
    /// be published to it). Rebuilds the per-row text cache only when the
    /// *set* of text-bearing columns changed (Ext/Attr appearing or
    /// disappearing -- see `rebuild_row_text`); a pure reorder or resize
    /// never touches it. Returns whether anything changed, so an
    /// observer can skip the widget `refresh()` for the echo of its own
    /// publish.
    pub(crate) fn apply_layout(&mut self, layout: ColumnLayout) -> bool {
        if self.layout == layout {
            return false;
        }
        let text_columns = |layout: &ColumnLayout| {
            (
                layout.contains(ColumnKind::Extension),
                layout.contains(ColumnKind::Attributes),
            )
        };
        let before = text_columns(&self.layout);
        self.layout = layout;
        if text_columns(&self.layout) != before {
            self.cached_generation = u64::MAX;
            self.rebuild_row_text();
        }
        self.rebuild_columns();
        true
    }

    /// Pushes this delegate's layout to the shared store -- every other
    /// table follows through its own observer, and the workspace persists
    /// it -- and refreshes this table's own header on the next effect
    /// flush. Deferred, not immediate: this is called from inside the
    /// widget's own event handlers (a header menu click, `move_column`,
    /// the resize mouse-up), where `TableState` is already borrowed and
    /// `refresh()` can't be called on it directly.
    fn publish_layout(&self, cx: &mut Context<TableState<Self>>) {
        if let Some(store) = self.layout_store.as_ref().and_then(WeakEntity::upgrade) {
            let layout = self.layout.clone();
            store.update(cx, |store, cx| {
                store.set_full(layout, cx);
            });
        }
        let this = cx.weak_entity();
        cx.defer(move |app| {
            let _ = this.update(app, |state, cx| state.refresh(cx));
        });
    }

    /// Header menu: show `kind` if hidden, hide it if shown (Name: no-op).
    pub(crate) fn toggle_column(&mut self, kind: ColumnKind, cx: &mut Context<TableState<Self>>) {
        let mut layout = self.layout.clone();
        if layout.toggle(kind) && self.apply_layout(layout) {
            self.publish_layout(cx);
        }
    }

    /// Header menu: back to the default three columns at default widths.
    pub(crate) fn reset_columns(&mut self, cx: &mut Context<TableState<Self>>) {
        if self.apply_layout(ColumnLayout::default()) {
            self.publish_layout(cx);
        }
    }

    /// `TableEvent::ColumnWidthsChanged`: the widths the widget settled on
    /// after a drag-resize, one per drawn column. Only the one the user
    /// dragged is recorded: the others may be narrower than their own width
    /// for want of room. Nor is it made so wide that a column, itself even,
    /// would have to go: it could not be dragged back. The columns are then
    /// fitted again.
    pub(crate) fn record_column_widths(
        &mut self,
        widths: &[f32],
        cx: &mut Context<TableState<Self>>,
    ) {
        if widths.len() != self.shown.len() {
            return;
        }
        let mut layout = self.layout.clone();
        let mut dragged = false;
        for (drawn, &width) in self.shown.iter().zip(widths) {
            if drawn.kind != ColumnKind::Name && (drawn.width - width).abs() >= 1.0 {
                dragged = true;
                let widest = self.usable_width().map_or(f32::INFINITY, |usable| {
                    ColumnLayout::widest(&self.shown, drawn.kind, usable)
                });
                // Wider than it is, but there was no room to: as it was set.
                if width < drawn.width || widest >= drawn.width + 1.0 {
                    layout.set_width(drawn.kind, width.min(widest));
                }
            }
        }
        if dragged {
            // Also when the layout is the same: the widget has to go back to
            // the widths that fit.
            self.apply_layout(layout);
            self.publish_layout(cx);
        }
    }

    pub fn model(&self) -> &DirectoryModel {
        &self.model
    }

    /// Mutable access to the backing model -- e.g. for
    /// `examples/bench_file_table.rs` to pre-select a stride of rows before
    /// timing a scroll, exercising the multi-selection highlight path
    /// `render_tr` reads on every frame. Selection changes don't bump
    /// `DirectoryModel::generation()`, so callers that only touch selection
    /// through this don't need to worry about invalidating `row_text`
    /// (which caches name/size/date text, unrelated to selection).
    pub fn model_mut(&mut self) -> &mut DirectoryModel {
        &mut self.model
    }

    /// Replaces the backing model wholesale (a fresh directory listing
    /// finished loading, or the 1M-row synthetic benchmark corpus) and
    /// forces the text cache to rebuild for it. Cursor resets to the first
    /// row (TC's own behaviour on entering/refreshing a listing) --
    /// there's no previous row position that would still mean anything
    /// against an entirely new entry set.
    pub fn set_model(&mut self, model: DirectoryModel) {
        self.listing_epoch += 1;
        self.set_model_carrying(model, HashSet::new(), HashMap::new());
    }

    /// The panel now shows another folder, whose rows are not here yet:
    /// takes the old rows away at once, so that no command can pair one of
    /// them with the new folder -- `old name` in `new folder` may well be
    /// a real, different file. Everything that acts on rows (the cursor
    /// entry, the selection, every name lookup) reads the model, and until
    /// the new listing arrives the model is empty.
    ///
    /// The old rows are kept aside for painting only, in a delegate of
    /// their own with no cursor and no handlers.
    /// `next`: where the cursor goes in the new listing.
    fn leave_listing(&mut self, next: NextCursor) {
        self.expected = None;
        if !self.model.order().is_empty() {
            let mut left = Box::new(Self::new(DirectoryModel::new()));
            std::mem::swap(&mut left.model, &mut self.model);
            left.row_text = std::mem::take(&mut self.row_text);
            left.cached_generation = self.cached_generation;
            left.icon_tables = self.icon_tables.clone();
            left.icon_slots = std::mem::take(&mut self.icon_slots);
            left.icon_by_key = std::mem::take(&mut self.icon_by_key);
            left.has_parent_row = self.has_parent_row;
            left.cursor_row = None;
            left.panel_active = false;
            self.left_rows = Some(left);
        }
        let left = self.left_rows.take();
        let mut model = DirectoryModel::new();
        let sort = left.as_ref().map_or(&self.model, |left| &left.model);
        model.set_sort_options(sort.sort_options());
        self.set_model(model);
        self.set_has_parent_row(false);
        self.next_cursor = next;
        self.missed = None;
        self.left_rows = left;
        self.loading = true;
    }

    /// Whether the panel's folder has not been listed yet: there are no
    /// rows to act on.
    pub(crate) fn awaiting_listing(&self) -> bool {
        self.loading && self.model.entries().is_empty()
    }

    /// The folder [`Self::leave_listing`] was called for cannot be listed:
    /// no rows, but a way out (`..`).
    fn listing_unavailable(&mut self, has_parent: bool) {
        self.left_rows = None;
        self.loading = false;
        self.set_has_parent_row(has_parent);
        self.cursor_on_parent = has_parent;
    }

    /// What the Brief and Thumbnails views paint: the rows, or while the
    /// next folder is being read the ones left behind.
    // An `if let` would keep the borrow for the `self` branch too (the
    // conditional-return case the borrow checker rejects).
    #[allow(clippy::unnecessary_unwrap)]
    fn painted(&mut self) -> &mut Self {
        if self.left_rows.is_some() {
            return self.left_rows.as_mut().expect("just checked");
        }
        self
    }

    /// How many rows [`Self::painted`] has.
    pub(crate) fn painted_rows_count(&self) -> usize {
        self.left_rows
            .as_deref()
            .unwrap_or(self)
            .display_rows_count()
    }

    /// [`Self::set_model`], with the partial-size marks and the size walks
    /// a live refresh carried over to `model`'s ids
    /// ([`Self::apply_live_listing`]).
    fn set_model_carrying(
        &mut self,
        model: DirectoryModel,
        partial: HashSet<u32>,
        pending: HashMap<u32, PendingDirSize>,
    ) {
        self.left_rows = None;
        self.model = model;
        self.unchosen = targets::Unchosen::default();
        self.listed_since = self.reading_since;
        // Pending and partial sizes were for the old listing's ids; their
        // walks are of no use any more.
        self.cancel_dir_sizes();
        self.dir_size_partial = partial;
        self.dir_size_pending = pending;
        self.cached_generation = u64::MAX;
        self.rebuild_row_text();
        // The new model carries its own sort (a restored session's, an
        // inherited tab's); the header's arrow must follow it.
        self.rebuild_columns();
        // Every fresh listing starts the cursor on real row 0, not
        // wherever `cursor_on_parent` happened to be left over from
        // whatever directory was showing before -- without this, a plain
        // `Enter`/`nav.enter_dir` into a subdirectory while sitting on the
        // ".." row would silently land the new listing's cursor back on
        // its own ".." row instead of row 0, since `set_has_parent_row`
        // (called right after this, once the new directory's parent-ness
        // is known) only clears it when there's no parent row to be on.
        // Unless the navigation wanted it elsewhere.
        let next = std::mem::take(&mut self.next_cursor);
        let row = match &next {
            NextCursor::First => Some(0),
            NextCursor::Named(names, _) => names.iter().find_map(|name| self.model_row_of(name)),
            NextCursor::Found(name) => {
                let known = !self.is_ambiguous(name);
                known.then(|| self.model_row_of(name)).flatten()
            }
            NextCursor::Restored(name, _) => name
                .as_deref()
                .and_then(|name| self.model_row_of(name))
                .or(Some(0)),
            NextCursor::Parent => None,
        };
        self.cursor_on_parent = row.is_none();
        self.set_cursor_row(row);
        self.range_anchor = None;
        match next {
            // The same for a place in the history.
            NextCursor::Named(names, unchosen) if row.is_some() => {
                self.restore_unchosen(names.into_iter().next(), unchosen);
            }
            // The file a restored tab was on is gone, or was not chosen then.
            NextCursor::Restored(name, unchosen) => self.restore_unchosen(name, unchosen),
            NextCursor::Found(name) if row.is_none() => self.missed = Some(name),
            _ => {}
        }
    }

    /// T-3.2.5: replaces the listing with `entries`, a fresh read of the
    /// same directory, keeping what the user had in it, by name: the
    /// selection (with `keep_selection`), the cursor (on its neighbour if
    /// its entry is gone, see [`Self::put_back`]), the Shift range anchor, the walks still
    /// computing directory sizes, and the sizes already computed -- except
    /// for a directory that is named in `changed` or whose modification
    /// time moved (`changed` is `None` when the watcher could not say what
    /// changed, or for F2). Everything is read from the delegate now, not
    /// when the reread started, so a key pressed while the directory was
    /// being read is not undone. Entries are matched by [`crate::entry_key`].
    pub(crate) fn apply_live_listing(
        &mut self,
        entries: Vec<DirEntry>,
        changed: Option<&HashSet<String>>,
        keep_selection: bool,
        sort: SortOptions,
        has_parent: bool,
        own: &OwnRemovals,
    ) {
        // An empty folder leaves the cursor nowhere; the first file to
        // appear in it must not get it.
        if self.has_parent_row && !self.awaiting_listing() && self.model.entries().is_empty() {
            self.cursor_on_parent = true;
        }
        let place = self.keep_place(own);
        let no_cursor = self.display_row().is_none()
            && (!self.model.order().is_empty() || self.model.filter().is_some());
        let selected = if keep_selection {
            self.selected_names()
        } else {
            HashSet::new()
        };
        let anchor_name = self
            .range_anchor
            .and_then(|row| self.model.order().get(row).copied())
            .map(|ix| key_of(self.model.entries(), EntryId::new(ix)).into_owned());
        let old = self.model.entries();
        // name -> (bytes, mtime, partial)
        let sizes: HashMap<String, (u64, i64, bool)> = self
            .model
            .dir_sizes()
            .map(|(id, bytes)| {
                (
                    key_of(old, id).into_owned(),
                    (
                        bytes,
                        old.mtime_secs(id),
                        self.dir_size_partial.contains(&id.index()),
                    ),
                )
            })
            .collect();
        let mut walks: HashMap<String, PendingDirSize> = self
            .dir_size_pending
            .drain()
            .map(|(ix, walk)| (key_of(old, EntryId::new(ix)).into_owned(), walk))
            .collect();

        let mut model = DirectoryModel::new();
        let mut keep = Vec::new();
        let mut partial = HashSet::new();
        let mut pending = HashMap::new();
        for entry in entries {
            let id = model.entries_mut().push(&entry.name, &entry.metadata);
            let key = entry_key(&entry.name, entry.metadata.name_is_lossy);
            let key = key.as_ref();
            if selected.contains(key) {
                keep.push(id);
            }
            if model.entries().kind(id) != EntryKind::Directory {
                continue;
            }
            if let Some(walk) = walks.remove(key) {
                pending.insert(id.index(), walk);
            }
            if let Some(&(bytes, mtime, was_partial)) = sizes.get(key)
                && mtime == model.entries().mtime_secs(id)
                && !changed.is_some_and(|changed| changed.contains(key))
            {
                model.set_dir_size(id, bytes);
                if was_partial {
                    partial.insert(id.index());
                }
            }
        }
        // Walks of directories that are gone (or are no longer directories).
        for walk in walks.into_values() {
            if let Some(cancel) = walk.cancel {
                cancel.cancel();
            }
        }
        model.set_sort_options(sort);
        model.select_many(keep);
        self.keep_quick_filter(&mut model);
        self.set_model_carrying(model, partial, pending);
        self.set_has_parent_row(has_parent);
        self.put_back(place, own);
        if no_cursor {
            self.set_cursor_row(None);
        }
        // After the cursor: moving it ends a range session.
        self.range_anchor = anchor_name.and_then(|name| self.model_row_of(&name));
        self.refresh_quick_search();
    }

    /// T-6.1.13: adds a streamed batch to the listing without disturbing
    /// what is already there -- [`DirectoryModel::extend_sorted`] merges it
    /// into the order, and the cached row text is merged the same way, in
    /// place from the back, so only the new rows are formatted. The
    /// cursor, the Shift range anchor and a quick-search match stay on
    /// their entries (their rows move); the selection is by id and is not
    /// touched. An active quick filter applies to the new entries too.
    /// Returns the id of the first new entry, and the new row (in
    /// `model.order()`) of entry `track`, if it is visible.
    pub(crate) fn append_streamed<'a>(
        &mut self,
        batch: impl IntoIterator<Item = (&'a str, &'a duet_types::Metadata)>,
        track: Option<u32>,
    ) -> (u32, Option<usize>) {
        // The row text must describe the current order before the merge.
        self.rebuild_row_text();
        let order = self.model.order();
        let anchor_ix = self.range_anchor.and_then(|row| order.get(row).copied());
        let jump_ix = self
            .quick_search
            .as_ref()
            .and_then(|s| s.jump_match.as_ref())
            .and_then(|m| order.get(m.model_row).copied());
        let old_len = self.row_text.len();
        let start = self.model.extend_sorted(batch);
        let want_ext = self.layout.contains(ColumnKind::Extension);
        let want_attrs = self.layout.contains(ColumnKind::Attributes);
        let new_len = self.model.order().len();
        self.row_text.resize_with(new_len, RowText::default);
        // Backwards: an old row only ever moves down, so its new slot is
        // at or after its old one and is read before it is overwritten.
        let mut old = old_len;
        let cursor_ix = self.model.cursor().map(EntryId::index);
        let (mut cursor_row, mut anchor_row, mut jump_row, mut track_row) =
            (None, None, None, None);
        for row in (0..new_len).rev() {
            let ix = self.model.order()[row];
            if ix >= start {
                let text = self.make_row_text(ix, want_ext, want_attrs);
                self.row_text[row] = text;
            } else {
                old -= 1;
                if old != row {
                    self.row_text.swap(old, row);
                }
            }
            if Some(ix) == cursor_ix {
                cursor_row = Some(row);
            }
            if Some(ix) == anchor_ix {
                anchor_row = Some(row);
            }
            if Some(ix) == jump_ix {
                jump_row = Some(row);
            }
            if Some(ix) == track {
                track_row = Some(row);
            }
        }
        self.cached_generation = self.model.generation();
        self.cursor_row = cursor_row;
        if self.cursor_row.is_none() && !self.cursor_on_parent {
            self.set_cursor_row(Some(0));
        }
        self.range_anchor = anchor_row;
        if let Some(session) = self.quick_search.as_mut() {
            if let (Some(m), Some(row)) = (session.jump_match.as_mut(), jump_row) {
                m.model_row = row;
            }
            if session.filter_match_count.is_some() {
                session.filter_match_count = Some(self.model.found_by_filter());
            }
        }
        (start, track_row)
    }

    /// T-6.1.13: whether the user moved the cursor and changed the
    /// selection since the last call, clearing both.
    pub(crate) fn take_user_touch(&mut self) -> (bool, bool) {
        let touch = (self.user_moved_cursor, self.user_changed_selection);
        self.user_moved_cursor = false;
        self.user_changed_selection = false;
        touch
    }

    /// The row in `model.order()` of the entry `key` ([`crate::entry_key`];
    /// a name that is valid is its own).
    fn model_row_of(&self, key: &str) -> Option<usize> {
        self.model_rows_of(key).next()
    }

    fn model_rows_of(&self, key: &str) -> impl Iterator<Item = usize> {
        let entries = self.model.entries();
        let (name, lossy) = (listed_name(key), is_lossy(key));
        let rows = self.model.order().iter().enumerate();
        rows.filter_map(move |(row, &ix)| {
            let id = EntryId::new(ix);
            (entries.name(id) == name && entries.flags(id).name_lossy() == lossy).then_some(row)
        })
    }

    /// Whether several entries have the key of a name that is not valid.
    fn is_ambiguous(&self, key: &str) -> bool {
        is_lossy(key) && self.model_rows_of(key).nth(1).is_some()
    }

    /// The name of the entry at display row `row` (`None` for "..").
    #[cfg(test)]
    pub(crate) fn display_row_name(&self, row: usize) -> Option<String> {
        let ix = *self.model.order().get(self.model_row(row)?)?;
        Some(self.model.entries().name(EntryId::new(ix)).to_string())
    }

    /// The key of the entry at display row `row`.
    fn display_row_key(&self, row: usize) -> Option<String> {
        let ix = *self.model.order().get(self.model_row(row)?)?;
        Some(key_of(self.model.entries(), EntryId::new(ix)).into_owned())
    }

    /// Whether the listing has a directory with that key.
    pub(crate) fn has_directory(&self, key: &str) -> bool {
        self.model_row_of(key).is_some_and(|row| {
            let id = EntryId::new(self.model.order()[row]);
            self.model.entries().kind(id) == EntryKind::Directory
        })
    }

    /// The display row of the entry `key`.
    pub(crate) fn display_row_of(&self, key: &str) -> Option<usize> {
        Some(self.model_row_of(key)? + self.parent_offset())
    }

    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }

    /// Current navigation generation. See the `nav_generation` field's
    /// doc comment.
    pub fn nav_generation(&self) -> u64 {
        self.nav_generation
    }

    /// Starts a new navigation generation and returns it. See the
    /// `nav_generation` field's doc comment.
    pub fn bump_nav_generation(&mut self) -> u64 {
        self.nav_generation += 1;
        self.reading_since = std::time::SystemTime::now().into();
        self.nav_generation
    }

    /// The cursor's current row within `model.order()`, if any (an empty
    /// listing has none).
    pub fn cursor_row(&self) -> Option<usize> {
        self.cursor_row
    }

    /// Sets the cursor to `row` (clamped into range) and keeps
    /// `model`'s own `EntryId`-based cursor in lock-step -- the two must
    /// never disagree, so every write to either goes through this one
    /// method rather than setting `self.cursor_row` or calling
    /// `model.set_cursor` directly.
    fn set_cursor_row(&mut self, row: Option<usize>) {
        let row = row.filter(|_| !self.model.order().is_empty());
        self.cursor_row = row;
        let id = row
            .and_then(|r| self.model.order().get(r))
            .copied()
            .map(EntryId::new);
        self.model.set_cursor(id);
    }

    /// See the `has_parent_row` field's doc comment. Called by
    /// `FileTable::navigate_to`/`FileTable::new` whenever `location`
    /// changes; leaving the pseudo-row (clearing `cursor_on_parent`) if
    /// it's no longer showing (moving to the filesystem root) rather than
    /// leaving the cursor stuck nowhere real.
    pub fn set_has_parent_row(&mut self, has_parent: bool) {
        self.has_parent_row = has_parent;
        if !has_parent {
            self.cursor_on_parent = false;
        }
    }

    /// See the `mouse_mode` field's doc comment.
    pub(crate) fn mouse_mode(&self) -> MouseMode {
        self.mouse_mode
    }

    pub(crate) fn set_mouse_mode(&mut self, mode: MouseMode) {
        self.mouse_mode = mode;
    }

    /// See the `table_focus` field's doc comment.
    pub(crate) fn set_table_focus(&mut self, handle: FocusHandle) {
        self.table_focus = Some(handle);
    }

    /// See the `quick_search_default_mode` field's doc comment.
    pub(crate) fn set_quick_search_default_mode(&mut self, mode: QuickSearchMode) {
        self.quick_search_default_mode = mode;
    }

    fn quick_search_default_mode(&self) -> QuickSearchMode {
        self.quick_search_default_mode
    }

    /// See the `new_tab_handler` field's doc comment.
    pub(crate) fn set_new_tab_handler(&mut self, handler: Option<NewTabHandler>) {
        self.new_tab_handler = handler;
    }

    /// Test-only: exposes the installed handler so `panel.rs`'s tests can
    /// invoke `Panel::add_tab_entry`'s *real* production closure directly
    /// -- its actual business logic (resolve a name against
    /// `location`, open a new tab, make it active) is what's worth
    /// testing, not which exact pixel `gpui-component`'s `Table` maps to
    /// a given row, which is that crate's own concern to get right.
    #[cfg(test)]
    pub(crate) fn new_tab_handler(&self) -> Option<NewTabHandler> {
        self.new_tab_handler.clone()
    }

    /// T-4.3.8: middle-click a directory row to open it in a new tab --
    /// see [`NewTabHandler`]'s doc comment for why the handler takes just
    /// the entry's name. A no-op for a file row (nothing to open in a new
    /// tab) or while no handler is installed (`new_tab_handler` is `None`
    /// for a bare `FileTable` built outside a `Panel`, e.g. most tests --
    /// see that field's doc comment). `MouseButton::Middle` is one of
    /// `Div::on_mouse_down`'s own button-filtered overloads (confirmed by
    /// reading `gpui-0.2.2/src/elements/div.rs`), so no manual
    /// `event.button ==` check is needed here. Called from `render_tr`
    /// (the `TableDelegate` impl below).
    fn with_middle_click_new_tab<T: gpui::InteractiveElement>(
        &self,
        row: T,
        model_row: usize,
    ) -> T {
        let Some(handler) = self.new_tab_handler.clone() else {
            return row;
        };
        let name = self.model.order().get(model_row).copied().and_then(|ix| {
            let id = EntryId::new(ix);
            (self.model.entries().kind(id) == EntryKind::Directory)
                .then(|| key_of(self.model.entries(), id).into_owned())
        });
        let Some(name) = name else {
            return row;
        };
        row.on_mouse_down(MouseButton::Middle, move |_event, window, cx| {
            handler(name.clone(), window, cx);
        })
    }

    /// Translates a *display*-row index (what `TableEvent::SelectRow`/
    /// `DoubleClickedRow`/`Table`'s right-click all report) into
    /// `model.order()` space, or `None` if it's the synthetic ".." row --
    /// the inverse of [`Self::display_row`]. T-4.3.8's mouse handlers use
    /// this to turn a click's row index into what the existing
    /// selection methods (`extend_selection_to`, `toggle_cursor_selection`
    /// via a cursor move, ...) already expect; none of them need to learn
    /// about the pseudo-row themselves, same reasoning as
    /// `set_display_cursor`'s doc comment.
    pub(crate) fn model_row(&self, row_ix: usize) -> Option<usize> {
        if self.has_parent_row && row_ix == 0 {
            None
        } else {
            Some(row_ix - self.parent_offset())
        }
    }

    /// FR-NAV-07/FR-NAV-13: clears the active quick-search/quick-filter
    /// session, if any, restoring the model's filter back to `None`. A
    /// no-op if no session is active. Lives here (not solely as a
    /// `FileTable` method) so `context_menu`'s right-click handling
    /// (which only ever gets `&mut self`, never `FileTable`'s own
    /// `Context`) can call it directly too -- `FileTable::exit_quick_search`
    /// is a thin wrapper adding the `cx.notify()` a keyboard/mouse/timer
    /// -driven exit needs.
    fn clear_quick_search(&mut self) {
        let Some(session) = self.quick_search.take() else {
            return;
        };
        if session.mode == QuickSearchMode::Filter {
            self.show_all();
            if self.is_on_nothing()
                && let Some(before) = session.before
            {
                self.go_back_to(before);
            }
        }
    }

    /// Esc: [`Self::clear_quick_search`], and the cursor goes back to where
    /// it was, unless the user has moved it since the filter did. Whatever
    /// else ends a filter leaves it where the user sees it.
    fn leave_quick_search(&mut self) {
        let before = self.quick_search.as_mut().and_then(|s| s.before.take());
        self.clear_quick_search();
        if let Some(before) = before {
            self.go_back_to(before);
        }
    }

    /// [`Self::clear_quick_search`] for a click on display row `row`: where
    /// what was clicked is then.
    fn end_quick_search_at(&mut self, row: usize) -> usize {
        let model_row = self.model_row(row);
        let clicked = model_row.and_then(|row| self.model.order().get(row).copied());
        self.clear_quick_search();
        clicked
            .and_then(|ix| self.model.order().iter().position(|&other| other == ix))
            .map_or(row, |now| now + self.parent_offset())
    }

    fn show_all(&mut self) {
        self.model.set_filter(None);
        self.rebuild_row_text();
        self.sync_cursor_row_from_model();
    }

    fn is_on_nothing(&self) -> bool {
        self.cursor_row.is_none() && !self.cursor_on_parent
    }

    /// The active session's mode, if any -- `None` when no quick-search
    /// /quick-filter regime is active.
    pub(crate) fn quick_search_mode(&self) -> Option<QuickSearchMode> {
        self.quick_search.as_ref().map(|s| s.mode)
    }

    /// The active session's generation counter, if any -- what
    /// `FileTable`'s idle-timeout timer compares against to detect a
    /// stale (superseded by a newer keystroke) timer. See
    /// `QuickSearchState::generation`'s doc comment.
    pub(crate) fn quick_search_generation(&self) -> Option<u64> {
        self.quick_search.as_ref().map(|s| s.generation)
    }

    /// FR-NAV-07/FR-NAV-13's user-facing indicator text -- `None` when no
    /// session is active. `Jump` mode shows the literal query and the
    /// current match's ordinal position among every match (design.md's
    /// own example: "find: rmr (2/5)"); a query matching nothing reads
    /// "(no match)" rather than a bogus "0/0". `Filter` mode shows the
    /// query and how many entries currently pass it -- its own indicator
    /// format, deliberately different from `Jump`'s ordinal (design.md:
    /// filter mode "keeps its own match-count indicator... unaffected"
    /// by the ordinal-position requirement, which is specific to `Jump`).
    ///
    /// UAT: `Filter` mode's idle timeout is disabled (see
    /// `FileTable::schedule_quick_search_idle_timeout`'s doc comment) --
    /// unlike `Jump`, it now stays open until `Escape` however long the
    /// user leaves it, which is silently surprising without something
    /// saying so. Appending "(Esc to exit)" is that hint, and doubles as
    /// this codebase's answer to "nothing indicates the [regime]": it's
    /// visible for the entire time the filtered view sits there, not just
    /// the moment a keystroke lands.
    pub(crate) fn quick_search_indicator_text(&self) -> Option<String> {
        self.quick_search_text(0, true)
    }

    /// [`Self::quick_search_indicator_text`] without the first `left_out`
    /// characters typed; `None` if that leaves nothing of them. `hint`: how to
    /// leave the filter.
    fn quick_search_text(&self, left_out: usize, hint: bool) -> Option<String> {
        let session = self.quick_search.as_ref()?;
        let mut query = Cow::Borrowed(session.query.as_str());
        if left_out > 0 {
            let (from, _) = query.char_indices().nth(left_out)?;
            query = Cow::Owned(format!("\u{2026}{}", &query[from..]));
        }
        Some(match session.mode {
            QuickSearchMode::Jump => match &session.jump_match {
                Some(m) => format!("find: {query} ({}/{})", m.ordinal, m.total),
                None => format!("find: {query} (no match)"),
            },
            QuickSearchMode::Filter => {
                let count = session.filter_match_count.unwrap_or(0);
                let noun = if count == 1 { "match" } else { "matches" };
                let text = format!("filter: {query} ({count} {noun})");
                match hint {
                    true => format!("{text} (Esc to exit)"),
                    false => text,
                }
            }
        })
    }

    /// Re-scores (`Jump`) or re-filters (`Filter`) against the active
    /// session's current query buffer -- a no-op if no session is
    /// active. The one place every keystroke's effect on the model/
    /// cursor actually happens; `FileTable::push_quick_search_char`/
    /// `toggle_quick_filter` both call this after touching
    /// `self.quick_search` itself.
    /// Returns the display row the caller should scroll into view, if
    /// any -- `apply_quick_search_jump`/`_filter` both move the cursor
    /// (directly, or via `sync_cursor_row_from_model`) but neither has
    /// access to the `TableState` that `scroll_to_row` lives on, only
    /// `FileTable::apply_quick_search` (this delegate method's one
    /// caller) does.
    fn apply_quick_search(&mut self) -> Option<usize> {
        let session = self.quick_search.as_ref()?;
        let mode = session.mode;
        // Cloning just the query string (not the whole session) sidesteps
        // needing `self.quick_search` borrowed immutably (to read it) and
        // mutably (to write `jump_match`/`filter_match_count` back) at
        // the same time -- cheap, since a typed query is always short.
        let query = session.query.clone();
        match mode {
            QuickSearchMode::Jump => self.apply_quick_search_jump(&query),
            QuickSearchMode::Filter => self.apply_quick_search_filter(&query),
        }
    }

    /// `Jump` mode's per-keystroke work (FR-NAV-13): fuzzy-scores every
    /// visible entry against `query` (nucleo's subsequence matcher, same
    /// crate/usage `duet-commands`' command palette already establishes
    /// -- see `duet-commands/src/palette.rs`'s module doc comment),
    /// jumps the cursor to the single highest-scoring match (ties broken
    /// by distance from the cursor's row *before this keystroke* --
    /// FR-NAV-13's literal tiebreak rule), and records that match's
    /// *ordinal position in listing order* among every entry that
    /// matched at all -- not its score rank, which would trivially
    /// always be 1 since the cursor always jumps to the best scorer. (The
    /// `find: rmr (2/5)` example in design.md only makes sense under
    /// this reading: the winner is always the best match, but it isn't
    /// always the first one you'd encounter scrolling down from the
    /// top.) A query matching nothing clears `jump_match` and leaves the
    /// cursor where it was. Returns the winner's display row (UAT: the
    /// cursor was jumping to matches outside the visible scroll range
    /// with nothing bringing the viewport along -- `FileTable::
    /// apply_quick_search` scrolls to whatever this returns).
    fn apply_quick_search_jump(&mut self, query: &str) -> Option<usize> {
        // It was a filter until now (Ctrl+P).
        if self.model.filter().is_some() {
            self.show_all();
            let before = self.quick_search.as_mut().and_then(|s| s.before.take());
            if self.is_on_nothing()
                && let Some(before) = before
            {
                self.go_back_to(before);
            }
        }
        let anchor_row = self.cursor_row.unwrap_or(0);
        let mut matched = self.jump_matches(query);
        matched.sort_by(|a, b| {
            b.1.cmp(&a.1).then_with(|| {
                let da = (a.0 as i64 - anchor_row as i64).unsigned_abs();
                let db = (b.0 as i64 - anchor_row as i64).unsigned_abs();
                da.cmp(&db)
            })
        });
        let winner = matched.first().map(|&(row, _)| row);
        let found = winner.map(|row| self.jump_match_at(query, row, &matched));
        if let Some(session) = self.quick_search.as_mut() {
            session.jump_match = found;
        }
        winner.map(|winner_row| {
            let display_row = winner_row + self.parent_offset();
            self.move_cursor_to(display_row);
            display_row
        })
    }

    /// Every visible row `query` matches, in listing order, with its score.
    fn jump_matches(&self, query: &str) -> Vec<(usize, u32)> {
        let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut buf = Vec::new();
        self.model
            .ordered_names()
            .enumerate()
            .filter_map(|(row, (_, name))| {
                let score = pattern.score(Utf32Str::new(name, &mut buf), &mut matcher)?;
                Some((row, score))
            })
            .collect()
    }

    /// What the footer and the row at `row`, one of `matched`, show.
    fn jump_match_at(&self, query: &str, row: usize, matched: &[(usize, u32)]) -> JumpMatch {
        let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut buf = Vec::new();
        let id = EntryId::new(self.model.order()[row]);
        let name = self.model.entries().name(id);
        let mut indices = Vec::new();
        pattern.indices(Utf32Str::new(name, &mut buf), &mut matcher, &mut indices);
        indices.sort_unstable();
        indices.dedup();
        JumpMatch {
            ordinal: matched.iter().filter(|&&(other, _)| other < row).count() + 1,
            total: matched.len(),
            model_row: row,
            indices,
        }
    }

    /// The filter of `Filter` mode.
    fn quick_filter(query: &str) -> FilterSpec {
        FilterSpec {
            show_hidden: true,
            quick_filter: Some(query.into()),
            mask: None,
        }
    }

    /// A quick filter in effect stays so in `model`, a fresh reading of the
    /// folder shown. [`Self::refresh_quick_search`] once it is.
    fn keep_quick_filter(&self, model: &mut DirectoryModel) {
        if let Some(session) = &self.quick_search
            && session.mode == QuickSearchMode::Filter
        {
            model.set_filter(Some(Self::quick_filter(&session.query)));
        }
    }

    /// The rows were read again: what the search shows is about them. The
    /// cursor stays where it is.
    fn refresh_quick_search(&mut self) {
        let Some((mode, query)) = self
            .quick_search
            .as_ref()
            .map(|s| (s.mode, s.query.clone()))
        else {
            return;
        };
        let found = match (mode, self.cursor_row) {
            (QuickSearchMode::Jump, Some(row)) => {
                let matched = self.jump_matches(&query);
                let here = matched.iter().any(|&(other, _)| other == row);
                here.then(|| self.jump_match_at(&query, row, &matched))
            }
            _ => None,
        };
        let count = (mode == QuickSearchMode::Filter).then(|| self.model.found_by_filter());
        if let Some(session) = self.quick_search.as_mut() {
            session.jump_match = found;
            session.filter_match_count = count;
        }
    }

    /// `Filter` mode's per-keystroke work (FR-NAV-07): narrows
    /// `model.order()` to entries whose name contains `query`
    /// (case-insensitive substring -- `FilterSpec::quick_filter`'s
    /// existing behavior, not fuzzy; see [`QuickSearchMode`]'s doc
    /// comment for why reusing it as-is is the right call here).
    /// `show_hidden: true` is load-bearing, not a default left alone: no
    /// filter is ever otherwise applied in this app today (`order()` ==
    /// `full_order()` always, until this method's first call),
    /// `FilterSpec::default()`'s `show_hidden: false` would hide
    /// dotfiles as an unintended side effect of adding quick-filter.
    ///
    /// When that hides the entry the cursor was on, the cursor goes to the
    /// first one that matches: what the user typed leads there. Not to the
    /// first row, which may be a folder: those stay in view whether they
    /// match or not. If nothing matches the cursor is on nothing, or still
    /// on `..`. Returns its display row, to be scrolled into view.
    fn apply_quick_search_filter(&mut self, query: &str) -> Option<usize> {
        self.user_moved_cursor = true;
        let earlier = self.quick_search.as_mut().and_then(|s| s.before.take());
        let put_by_filter = earlier.is_some();
        let before = earlier.unwrap_or_else(|| self.where_it_is());
        self.model.set_filter(Some(Self::quick_filter(query)));
        self.rebuild_row_text();
        self.sync_cursor_row_from_model();
        let on = self.cursor_row;
        let stays = match on {
            // Only the filter has it here, and a folder that does not match
            // any more stays in view.
            Some(row) if put_by_filter => self.row_matches(row, query),
            Some(_) => true,
            // An empty filter must not aim at a file.
            None => self.cursor_on_parent && query.is_empty(),
        };
        if put_by_filter && self.can_go_back_to(&before, query) {
            self.go_back_to(before);
        } else if !stays {
            let first = (0..self.model.order().len()).find(|&row| self.row_matches(row, query));
            match first {
                Some(row) => {
                    self.touch_cursor();
                    self.cursor_on_parent = false;
                    self.set_cursor_row(Some(row));
                }
                None if before.on_parent => self.set_display_cursor(Some(0)),
                None => self.set_display_cursor(None),
            }
            if let Some(session) = self.quick_search.as_mut() {
                session.before = Some(before);
            }
        } else if put_by_filter && let Some(session) = self.quick_search.as_mut() {
            session.before = Some(before);
        }
        let count = self.model.found_by_filter();
        if let Some(session) = self.quick_search.as_mut() {
            session.filter_match_count = Some(count);
        }
        self.display_row()
    }

    /// Whether the entry in model row `row` has `query` in its name.
    fn row_matches(&self, row: usize, query: &str) -> bool {
        let name = |ix: &u32| self.model.entries().name(EntryId::new(*ix));
        let name = self.model.order().get(row).map(name);
        name.is_some_and(|name| {
            query.is_empty() || quick_filter_highlight_range(name, query).is_some()
        })
    }

    /// The row-preparation half of [`Self::context_menu`] (`TableDelegate`
    /// impl, below) -- moves the cursor to `row_ix` (display-row terms)
    /// and, in `MouseMode::Norton`, also toggles that row's selection
    /// (TC's own right-click convention -- see [`MouseMode`]'s doc
    /// comment). Returns `false` (a no-op) for the synthetic ".." row,
    /// same reasoning as every other mouse handler in this module.
    ///
    /// Split out from `context_menu` itself so it's directly unit
    /// -testable: `context_menu` needs a real `PopupMenu` (buildable only
    /// through `PopupMenu::build`, which itself needs a `Window`) and a
    /// real `Context<TableState<Self>>` (only ever supplied by `Table`'s
    /// own rendering, mid-paint) -- neither is obtainable from a plain
    /// `#[test]`. This method needs neither.
    fn prepare_context_menu_row(&mut self, row_ix: usize) -> bool {
        if !self.prepare_keyboard_menu_row(row_ix) {
            return false;
        }
        // A right-click is as much a "mouse click" as a left one --
        // FR-NAV-13's exit list applies the same way.
        let row_ix = self.end_quick_search_at(row_ix);
        self.move_cursor_to(row_ix);
        // Norton mode selects the right-clicked row; one already selected
        // stays selected, so the menu acts on the selection it belongs to
        // (a toggle would drop it from the very files the menu counts).
        if self.mouse_mode == MouseMode::Norton && !self.cursor_is_selected() {
            self.toggle_cursor_selection();
        }
        true
    }

    /// The keyboard counterpart of [`Self::prepare_context_menu_row`]:
    /// the menu opens on the cursor row as it is, so nothing moves and
    /// nothing is selected (Norton mode's select-on-right-click is a
    /// mouse convention). `false` for the ".." row, which has no menu, and
    /// for a row that is gone (clicked just as the panel left its folder).
    fn prepare_keyboard_menu_row(&self, row_ix: usize) -> bool {
        self.model_row(row_ix)
            .is_some_and(|row| row < self.model.order().len())
    }

    /// Whether the cursor row is a selected entry (never the ".." row).
    fn cursor_is_selected(&self) -> bool {
        self.cursor_row
            .and_then(|row| self.model.order().get(row))
            .copied()
            .is_some_and(|ix| self.model.is_selected(EntryId::new(ix)))
    }

    /// `0` or `1` -- how many rows the synthetic ".." row, if showing,
    /// adds ahead of every `model.order()`-indexed row. The one number
    /// every display-row/model-row translation in this file is built on.
    fn parent_offset(&self) -> usize {
        self.has_parent_row as usize
    }

    /// `TableDelegate::rows_count`'s real answer -- `model.order().len()`
    /// alone undercounts by one whenever the ".." row is showing.
    pub(crate) fn display_rows_count(&self) -> usize {
        self.model.order().len() + self.parent_offset()
    }

    /// The cursor's position in *display*-row terms: row 0 is the ".."
    /// row when [`Self::set_has_parent_row`] is showing one, matching
    /// exactly what `TableState::scroll_to_row`/`visible_range` index by
    /// (since `TableDelegate::rows_count` reports [`Self::display_rows_count`],
    /// not `model.order().len()`) -- this is deliberately a *different*
    /// number from [`Self::cursor_row`] (model-row terms) whenever a
    /// parent row is showing, and the two are never meant to be compared
    /// directly.
    pub fn display_row(&self) -> Option<usize> {
        if self.cursor_on_parent {
            Some(0)
        } else {
            self.cursor_row.map(|r| r + self.parent_offset())
        }
    }

    /// The inverse of [`Self::display_row`]: moves the cursor to `row`
    /// (display-row terms), translating into `cursor_on_parent`/
    /// `cursor_row` as appropriate. The one place that decides "is this
    /// display row the pseudo-row or a real one" -- `move_cursor_by`/
    /// `move_cursor_to` (the only callers) stay simple, uniform
    /// `0..display_rows_count()` arithmetic because of it.
    fn set_display_cursor(&mut self, row: Option<usize>) {
        match row {
            Some(0) if self.has_parent_row => {
                self.cursor_on_parent = true;
                self.set_cursor_row(None);
            }
            Some(r) => {
                self.cursor_on_parent = false;
                self.set_cursor_row(Some(r - self.parent_offset()));
            }
            None => {
                self.cursor_on_parent = false;
                self.set_cursor_row(None);
            }
        }
    }

    /// Moves the cursor by `delta` rows (negative for up), clamped to
    /// `[0, display_rows_count() - 1]` -- *display* rows, so the ".." row
    /// (if showing) is a real stop like any other. Returns the resulting
    /// display row so the caller (`FileTable`'s action handlers) can
    /// decide whether to scroll it into view, matching
    /// `TableState`'s own row indexing exactly (see
    /// `display_rows_count`'s doc comment) -- a no-op (empty listing, no
    /// parent row) returns `None`. Ends any in-progress range-select
    /// session -- see the `range_anchor` field's doc comment.
    fn move_cursor_by(&mut self, delta: i64) -> Option<usize> {
        self.touch_cursor();
        let len = self.display_rows_count();
        if len == 0 {
            return None;
        }
        self.range_anchor = None;
        // With no cursor yet, Down goes to the first row.
        let current = self.display_row().map_or(-1, |row| row as i64);
        let target = (current + delta).clamp(0, len as i64 - 1) as usize;
        self.set_display_cursor(Some(target));
        self.display_row()
    }

    /// Moves the cursor directly to `row` (display-row terms, like
    /// `move_cursor_by`), clamped into range (so `usize::MAX` is a
    /// convenient "last row" for End/Ctrl+End). Ends any in-progress
    /// range-select session, same as `move_cursor_by`. `pub(crate)` (not
    /// just used within this module any more) -- `copy_move_dialog.rs`'s
    /// own tests (T-5.2.1) need it to park the cursor on the synthetic
    /// ".." row and confirm `file_targets` correctly treats that
    /// as "nothing usable," same reasoning as `local_vpath`'s own
    /// visibility bump.
    pub(crate) fn move_cursor_to(&mut self, row: usize) -> Option<usize> {
        self.touch_cursor();
        let len = self.display_rows_count();
        if len == 0 {
            return None;
        }
        self.range_anchor = None;
        self.set_display_cursor(Some(row.min(len - 1)));
        self.display_row()
    }

    /// T-4.3.1's "cursor restores to the child directory when going up":
    /// after a fresh listing loads, finds `name` in `order()` and moves
    /// the cursor there instead of leaving it at row 0 (`set_model`'s
    /// default). Returns whether `name` was actually found -- it might
    /// not be (the directory was renamed/removed concurrently), in which
    /// case the caller leaves the row-0 default alone. `O(n)`, but this
    /// only ever runs once per completed directory load, never per frame.
    fn select_row_by_name(&mut self, name: &str) -> bool {
        let Some(row) = self.model_row_of(name) else {
            return false;
        };
        // `row` is a *model*-space index (into `model.order()`), but
        // `move_cursor_to` takes a *display*-space one (T-4.3.1's ".."
        // row, when showing, occupies display row 0 ahead of every real
        // model row -- see `display_row`'s doc comment). Without
        // `+ parent_offset()` here, restoring the cursor onto anything
        // but the very first real entry lands one row too early in every
        // directory that has a parent (i.e. every directory but the
        // filesystem root) -- caught by T-4.3.7's session-restore test,
        // which is also the only caller that actually exercises this with
        // `has_parent_row` set.
        self.move_cursor_to(row + self.parent_offset());
        true
    }

    /// [`Self::select_row_by_name`] plus the display row it landed on,
    /// for a caller that then scrolls to it.
    pub(crate) fn select_row_by_name_row(&mut self, name: &str) -> Option<usize> {
        self.touch_cursor();
        if self.select_row_by_name(name) {
            self.display_row()
        } else {
            None
        }
    }

    /// Names of the non-directory entries in display order -- the files
    /// T-5.3.6's viewer walks with Ctrl+PgDn/PgUp.
    pub(crate) fn file_names(&self) -> Vec<String> {
        let entries = self.model.entries();
        self.model
            .order()
            .iter()
            .filter_map(|&ix| {
                let id = EntryId::new(ix);
                let shown =
                    entries.kind(id) != EntryKind::Directory && !entries.flags(id).name_lossy();
                shown.then(|| entries.name(id).to_string())
            })
            .collect()
    }

    /// The cursor entry's name, if (and only if) it's a directory
    /// (T-4.3.1's Enter-to-descend) -- `None` for files, symlinks
    /// (`nav.follow_symlink` isn't implemented), an empty/cursor-less
    /// listing, or -- deliberately -- while [`Self::cursor_on_parent`] is
    /// true: `cursor_row` isn't guaranteed to still point at anything
    /// meaningful once the display cursor has moved onto the pseudo-row,
    /// and returning it anyway would risk `FileTable::enter_cursor_directory`
    /// descending into a stale, wrong directory. `FileTable` checks
    /// `cursor_on_parent` first and handles that case itself (routing to
    /// `navigate_to_parent`), so this never needs to.
    fn cursor_dir_name(&self) -> Option<String> {
        if self.cursor_on_parent {
            return None;
        }
        let row = self.cursor_row?;
        let &ix = self.model.order().get(row)?;
        let id = EntryId::new(ix);
        (self.model.entries().kind(id) == EntryKind::Directory)
            .then(|| self.model.entries().name(id).to_string())
    }

    /// The cursor entry's name regardless of kind (files included, unlike
    /// [`Self::cursor_dir_name`]) -- T-4.3.7's "restore the cursor
    /// position across a restart". Same `None` cases as `cursor_dir_name`
    /// otherwise: an empty/cursor-less listing, or the cursor sitting on
    /// the synthetic ".." row (nothing meaningful to restore there;
    /// landing back on row 0, `set_model`'s own default, is exactly
    /// right).
    pub(crate) fn cursor_entry_name(&self) -> Option<String> {
        if self.cursor_on_parent {
            return None;
        }
        let row = self.cursor_row?;
        let &ix = self.model.order().get(row)?;
        Some(self.model.entries().name(EntryId::new(ix)).to_string())
    }

    /// The cursor entry's key ([`crate::entry_key`]): what puts the cursor
    /// on it again.
    pub(crate) fn cursor_key(&self) -> Option<String> {
        self.display_row_key(self.display_row()?)
    }

    /// The keys of every selected entry, filtered out or not -- what a reread
    /// selects again (FR-SEL-04). `O(selected)`.
    pub(crate) fn selected_names(&self) -> HashSet<String> {
        let entries = self.model.entries();
        self.model
            .selection()
            .iter()
            .map(|ix| key_of(entries, EntryId::new(ix)).into_owned())
            .collect()
    }

    /// T-5.3.4: the cursor entry's name, kind and mode bits (`None` on
    /// the ".." row or an empty listing) -- what opening it needs.
    pub(crate) fn cursor_entry_info(&self) -> Option<(String, EntryKind, Option<u32>)> {
        if self.cursor_on_parent {
            return None;
        }
        let row = self.cursor_row?;
        let &ix = self.model.order().get(row)?;
        let id = EntryId::new(ix);
        let entries = self.model.entries();
        Some((
            entries.name(id).to_string(),
            entries.kind(id),
            entries.mode(id),
        ))
    }

    fn cursor_name_is_lossy(&self) -> bool {
        self.cursor_row
            .filter(|_| !self.cursor_on_parent)
            .and_then(|row| self.model.order().get(row))
            .is_some_and(|&ix| self.model.entries().flags(EntryId::new(ix)).name_lossy())
    }

    /// How many files the row menu's "Open" is about.
    fn open_target_count(&self) -> usize {
        let files = self.file_targets().files;
        let no_folder = |file: &&TargetFile| file.kind != EntryKind::Directory;
        files.iter().filter(no_folder).count()
    }

    /// See the `cut_names` field.
    pub(crate) fn set_cut_names(&mut self, names: Option<Arc<HashSet<String>>>) {
        self.cut_names = names;
    }

    /// Whether the entry at `model_row` is cut (T-5.3.3).
    fn is_cut(&self, model_row: usize) -> bool {
        let Some(names) = &self.cut_names else {
            return false;
        };
        self.model.order().get(model_row).is_some_and(|&ix| {
            names.contains(key_of(self.model.entries(), EntryId::new(ix)).as_ref())
        })
    }

    /// Whether the display cursor is on the synthetic ".." row. See the
    /// `cursor_on_parent` field's doc comment.
    pub fn cursor_on_parent(&self) -> bool {
        self.cursor_on_parent
    }

    /// Shift+movement's range-select: extends/shrinks the selection
    /// between a fixed anchor (established the first time this runs after
    /// a reset, held fixed across repeated calls) and `row`, leaving any
    /// selection made by other means (Ins, mask, ...) outside that range
    /// untouched. See the `range_anchor` field's doc comment for the full
    /// algorithm walkthrough. A no-op on an empty listing.
    fn extend_selection_to(&mut self, row: usize) {
        self.touch_selection();
        let len = self.model.order().len();
        if len == 0 {
            return;
        }
        let row = row.min(len - 1);
        // From ".." the range starts at the first entry.
        let old_row = self.cursor_row.unwrap_or(0);
        let anchor = *self.range_anchor.get_or_insert(old_row);

        let prev_lo = anchor.min(old_row);
        let prev_hi = anchor.max(old_row);
        let new_lo = anchor.min(row);
        let new_hi = anchor.max(row);

        for r in prev_lo..=prev_hi {
            if (r < new_lo || r > new_hi)
                && let Some(&ix) = self.model.order().get(r)
            {
                self.model.deselect(EntryId::new(ix));
            }
        }
        for r in new_lo..=new_hi {
            if let Some(&ix) = self.model.order().get(r) {
                self.model.select(EntryId::new(ix));
            }
        }
        self.cursor_on_parent = false;
        self.set_cursor_row(Some(row));
    }

    /// Ins/Space (T-4.2.3): toggles selection of the entry at the cursor.
    /// Ins additionally advances the cursor afterward
    /// (`FileTable::on_action`'s job, via `move_cursor_by`); Space also
    /// computes a directory's size (FR-SEL-02,
    /// `FileTable::toggle_selection_and_size`).
    fn toggle_cursor_selection(&mut self) {
        let row = self.cursor_row;
        self.change_selection(false, |model| {
            if let Some(&ix) = row.and_then(|row| model.order().get(row)) {
                model.toggle_selection(EntryId::new(ix));
            }
        });
    }

    /// Num* (T-4.2.3): flips every currently-visible entry's selection
    /// state. `O(n)` in the visible entry count -- fine here the same way
    /// `sync_cursor_row_from_model`'s scan is: this runs once per
    /// keypress, not per frame.
    fn invert_selection(&mut self) {
        let ids: Vec<EntryId> = self
            .model
            .order()
            .iter()
            .copied()
            .map(EntryId::new)
            .collect();
        self.change_selection(false, |model| {
            for id in ids {
                model.toggle_selection(id);
            }
        });
    }

    /// Ctrl+Num+ (T-4.2.3): selects every currently-visible entry.
    pub(crate) fn select_all(&mut self) {
        let ids: Vec<EntryId> = self
            .model
            .order()
            .iter()
            .copied()
            .map(EntryId::new)
            .collect();
        self.change_selection(false, |model| model.select_many(ids));
    }

    /// Ctrl+Num- (T-4.2.3): unconditionally clears the selection.
    pub(crate) fn deselect_all(&mut self) {
        self.change_selection(true, DirectoryModel::clear_selection);
    }

    /// Alt+Num + (TC 11's `cm_SelectCurrentExtension`; `sel.same_extension`
    /// in `docs/commands.md`, `sel.by_same_ext` in `docs/keymap-tc.csv`):
    /// selects every file sharing the cursor entry's extension. A no-op
    /// if the cursor entry has none.
    pub(crate) fn select_same_extension(&mut self) {
        self.set_selected_same_extension(true);
    }

    /// Alt+Num − (TC 11's `cm_UnselectCurrentExtension`): the inverse of
    /// [`Self::select_same_extension`].
    pub(crate) fn unselect_same_extension(&mut self) {
        self.set_selected_same_extension(false);
    }

    fn set_selected_same_extension(&mut self, select: bool) {
        let Some(cursor_name) = self
            .cursor_row
            .and_then(|row| self.model.order().get(row))
            .map(|&ix| self.model.entries().name(EntryId::new(ix)).to_string())
        else {
            return;
        };
        let Some(ext) = std::path::Path::new(&cursor_name)
            .extension()
            .and_then(|e| e.to_str())
        else {
            return;
        };
        // Case-insensitive, like the mask dialog and TC: `IMG_1.JPG` and
        // `img_2.jpg` share an extension. Files only, as TC's command says
        // ("all files with the same extension") and as Num + defaults to:
        // a `photos.jpg/` directory is not swept up.
        self.change_selection(!select, |model| {
            model.set_selected_where(select, |entries, id| {
                entries.kind(id) != EntryKind::Directory
                    && std::path::Path::new(entries.name(id))
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
            })
        });
    }

    /// Num + (FR-SEL-03, `sel.by_mask`): selects every visible entry whose
    /// name matches `mask`. Directories only when `include_dirs` (the
    /// dialog's "Include directories" box; TC's Num + selects files only
    /// by default). A fed search result is matched on its base name, so
    /// `*.rs` finds `src/main.rs`. Returns how many entries changed.
    #[cfg(test)]
    pub(crate) fn select_by_mask(&mut self, mask: &NameMask, include_dirs: bool) -> u64 {
        self.set_selected_by_mask(mask, include_dirs, true)
    }

    /// Num − (FR-SEL-03, `unsel.by_mask`): the inverse of
    /// [`Self::select_by_mask`], with the same directory rule, so
    /// `*.*` with the box clear leaves selected directories alone.
    #[cfg(test)]
    pub(crate) fn unselect_by_mask(&mut self, mask: &NameMask, include_dirs: bool) -> u64 {
        self.set_selected_by_mask(mask, include_dirs, false)
    }

    /// The same snapshot-match-apply steps `FileTable::apply_mask` runs
    /// across threads, run inline, so the selection rules can be tested
    /// without a runtime.
    #[cfg(test)]
    fn set_selected_by_mask(&mut self, mask: &NameMask, include_dirs: bool, select: bool) -> u64 {
        let ids = mask_matches(&self.model.visible_names(), mask, include_dirs);
        self.change_selection(!select, |model| model.set_selected_ids(select, &ids))
    }

    /// Alt+Shift+Num + (FR-SEL-03 "select all with same name",
    /// `sel.same_name`; TC 11 has no default key for it, see design.md
    /// Appendix A.4):
    /// selects every visible entry whose name without its extension
    /// equals the cursor entry's -- `photo.jpg` selects `photo.png` and
    /// `photo.xcf`. The extension is what follows the last dot, as for
    /// [`Self::select_same_extension`], so `a.tar.gz` pairs with
    /// `a.tar.xz`. Files pair with files and directories with
    /// directories, so a `photo/` folder is not swept up by `photo.jpg`.
    /// A no-op on the ".." row or an empty listing.
    pub(crate) fn select_same_name(&mut self) {
        let Some(cursor_id) = self
            .cursor_row
            .and_then(|row| self.model.order().get(row))
            .map(|&ix| EntryId::new(ix))
        else {
            return;
        };
        let entries = self.model.entries();
        let cursor_is_dir = entries.kind(cursor_id) == EntryKind::Directory;
        let stem = name_stem(base_name(entries.name(cursor_id))).to_string();
        self.change_selection(false, |model| {
            model.set_selected_where(true, |entries, id| {
                (entries.kind(id) == EntryKind::Directory) == cursor_is_dir
                    && name_stem(base_name(entries.name(id))) == stem
            })
        });
    }

    /// Re-derives `cursor_row` from `model`'s `EntryId`-based cursor after
    /// `order()` itself changes (a resort) -- the one place an `O(n)` scan
    /// over `order()` is actually necessary, and it's fine here because
    /// sorting is already `O(n log n)` and user-triggered, not a per-frame
    /// cost. See the `cursor_row` field's doc comment.
    fn sync_cursor_row_from_model(&mut self) {
        self.cursor_row = self
            .model
            .cursor()
            .and_then(|id| self.model.order().iter().position(|&ix| ix == id.index()));
        // A resort invalidates row positions out from under any
        // in-progress range-select session just as much as it does the
        // cursor -- see the `range_anchor` field's doc comment.
        self.range_anchor = None;
    }

    /// Rebuilds `row_text` for the current `model.order()`/`generation()`
    /// if (and only if) it's stale. `O(n)` in the visible entry count, run
    /// from population/sort/filter call sites -- never from `render_td`/
    /// `render_tr`, which is what keeps this off the per-frame path.
    fn rebuild_row_text(&mut self) {
        if self.cached_generation == self.model.generation()
            && self.row_text.len() == self.model.order().len()
        {
            return;
        }

        self.row_text.clear();
        self.row_text.reserve(self.model.order().len());
        self.total_bytes_in_view = 0;
        self.files_in_view = 0;
        self.dirs_in_view = 0;
        // Ext/Attr text is only materialised while those columns are
        // shown: two more `SharedString`s per row would otherwise cost
        // ~100 MB on a 1M-row listing that never displays them (NFR-06).
        // Toggling either column on re-runs this pass (`apply_layout`).
        let want_ext = self.layout.contains(ColumnKind::Extension);
        let want_attrs = self.layout.contains(ColumnKind::Attributes);
        self.icons_unresolved = false;
        for row in 0..self.model.order().len() {
            let ix = self.model.order()[row];
            let text = self.make_row_text(ix, want_ext, want_attrs);
            self.row_text.push(text);
        }
        self.cached_generation = self.model.generation();
    }

    /// One row's cached text for entry `ix`, counted into the in-view
    /// totals -- the per-entry half of [`Self::rebuild_row_text`], also
    /// what [`Self::append_streamed`] builds the new rows with.
    fn make_row_text(&mut self, ix: u32, want_ext: bool, want_attrs: bool) -> RowText {
        let id = EntryId::new(ix);
        let entries = self.model.entries();
        let kind = entries.kind(id);

        // As shown: a plain name is copied once, as before.
        let name = SharedString::new(escape_for_display(entries.name(id)));
        let icon = match &self.icon_tables {
            // The base name: a fed search result is named by its
            // relative path (T-5.3.7), and `a.d/Makefile` is a Makefile.
            Some(tables) => icon_slot_for(
                tables,
                &mut self.icon_by_key,
                &mut self.icon_slots,
                base_name(entries.name(id)),
                kind,
            ),
            None => ICON_NONE,
        };
        if icon == ICON_UNRESOLVED {
            self.icons_unresolved = true;
        }

        self.scratch.clear();
        write_entry_size(
            &mut self.scratch,
            kind,
            entries.size(id),
            self.model.dir_size(id),
            self.dir_size_partial.contains(&ix),
            self.dir_size_pending.contains_key(&ix),
        );
        let size = SharedString::new(self.scratch.as_str());
        if kind == EntryKind::Directory {
            self.dirs_in_view += 1;
            self.total_bytes_in_view += self.model.dir_size(id).unwrap_or(0);
        } else {
            self.files_in_view += 1;
            self.total_bytes_in_view += entries.size(id);
        }

        self.scratch.clear();
        write_date(&mut self.scratch, entries.mtime_secs(id));
        let modified = SharedString::new(self.scratch.as_str());

        let ext = match extension_of(entries.name(id)) {
            e if want_ext && !e.is_empty() => SharedString::new(escape_for_display(e)),
            _ => SharedString::default(),
        };
        let attrs = if want_attrs {
            self.scratch.clear();
            write_mode(&mut self.scratch, entries.mode(id), kind);
            SharedString::new(self.scratch.as_str())
        } else {
            SharedString::default()
        };

        RowText {
            name,
            size,
            modified,
            ext,
            attrs,
            icon,
        }
    }

    /// The Name column as drawn.
    #[cfg(test)]
    pub(crate) fn shown_names(&self) -> Vec<String> {
        self.row_text.iter().map(|r| r.name.to_string()).collect()
    }

    /// Space on a directory (FR-SEL-02), called right after Space toggled
    /// the cursor entry: if that entry is a directory Space has just
    /// *selected*, marks it pending (its size cell reads
    /// [`DIR_SIZE_COMPUTING`]) and returns what to walk. `None` -- no walk
    /// -- on the ".." row, on a file, on a directory Space just
    /// deselected, while that directory's size is already in flight, and
    /// while the listing is still loading (the cursor entry may be about
    /// to be replaced).
    pub(crate) fn begin_cursor_dir_size(&mut self) -> Option<DirSizeRequest> {
        if self.loading || self.cursor_name_is_lossy() {
            return None;
        }
        let name = self.cursor_dir_name()?;
        let row = self.cursor_row?;
        let ix = *self.model.order().get(row)?;
        let id = EntryId::new(ix);
        if !self.model.is_selected(id) || self.dir_size_pending.contains_key(&ix) {
            return None;
        }
        self.next_dir_size_request += 1;
        let request = self.next_dir_size_request;
        self.dir_size_pending.insert(
            ix,
            PendingDirSize {
                request,
                cancel: None,
            },
        );
        self.patch_size_cell(id);
        Some(DirSizeRequest { name, request })
    }

    /// The entry whose pending walk is request `request`, if it is still
    /// pending. Looked up by request rather than remembered by entry id:
    /// a live refresh (T-3.2.5) replaces the listing with the walk still
    /// running, and the entry then has a new id.
    fn pending_dir_size_entry(&self, request: u64) -> Option<u32> {
        self.dir_size_pending
            .iter()
            .find(|(_, pending)| pending.request == request)
            .map(|(&ix, _)| ix)
    }

    /// Hands request `request`'s cancel token to the pending entry; if
    /// that request is no longer pending, cancels the walk at once.
    pub(crate) fn attach_dir_size_cancel(&mut self, request: u64, cancel: SizeCancel) {
        match self
            .pending_dir_size_entry(request)
            .and_then(|ix| self.dir_size_pending.get_mut(&ix))
        {
            Some(pending) => pending.cancel = Some(cancel),
            None => cancel.cancel(),
        }
    }

    /// Request `request` finished: `Some(size)` records it in the model
    /// (the footer totals follow; sorted by Size, the listing re-sorts with
    /// the cursor kept on its entry), `None` (failed or cancelled) puts
    /// the cell back to what it showed before. Returns whether the result
    /// applied: a result whose request is no longer pending (cancelled,
    /// superseded, another listing) is dropped.
    pub(crate) fn finish_dir_size(&mut self, request: u64, size: Option<DirSize>) -> bool {
        let Some(ix) = self.pending_dir_size_entry(request) else {
            return false;
        };
        self.dir_size_pending.remove(&ix);
        let id = EntryId::new(ix);
        if let Some(size) = size {
            let old = self.model.dir_size(id).unwrap_or(0);
            self.model.set_dir_size(id, size.bytes);
            if size.unreadable > 0 {
                self.dir_size_partial.insert(id.index());
            } else {
                self.dir_size_partial.remove(&id.index());
            }
            let options = self.model.sort_options();
            if options.column == SortColumn::Size {
                self.model.sort_by(options.column, options.ascending);
                self.rebuild_row_text();
                self.sync_cursor_row_from_model();
                return true;
            }
            if self.cached_generation == self.model.generation()
                && self.model.order().contains(&id.index())
            {
                self.total_bytes_in_view = self.total_bytes_in_view - old + size.bytes;
            }
        }
        self.patch_size_cell(id);
        true
    }

    /// Cancels every pending size walk and puts their cells back (FR-SEL-02:
    /// navigation, a reread, Esc). Returns whether there were any.
    pub(crate) fn cancel_dir_sizes(&mut self) -> bool {
        if self.dir_size_pending.is_empty() {
            return false;
        }
        let pending: Vec<(u32, PendingDirSize)> = self.dir_size_pending.drain().collect();
        for (ix, walk) in pending {
            if let Some(cancel) = walk.cancel {
                cancel.cancel();
            }
            self.patch_size_cell(EntryId::new(ix));
        }
        true
    }

    /// The size cell text of the entry named `name`, as drawn.
    #[cfg(test)]
    pub(crate) fn size_cell(&self, name: &str) -> Option<String> {
        let row = self
            .model
            .order()
            .iter()
            .position(|&ix| self.model.entries().name(EntryId::new(ix)) == name)?;
        self.row_text.get(row).map(|text| text.size.to_string())
    }

    /// How many directory sizes are being computed (FR-SEL-02).
    #[cfg(test)]
    pub(crate) fn dir_sizes_in_flight(&self) -> usize {
        self.dir_size_pending.len()
    }

    /// The cancel tokens of the walks in flight, to check they were
    /// cancelled.
    #[cfg(test)]
    pub(crate) fn dir_size_cancels(&self) -> Vec<SizeCancel> {
        self.dir_size_pending
            .values()
            .filter_map(|pending| pending.cancel.clone())
            .collect()
    }

    /// Rewrites the cached size text of `id`'s row, if it is in view --
    /// one row, not a [`Self::rebuild_row_text`] pass over the listing.
    fn patch_size_cell(&mut self, id: EntryId) {
        if self.cached_generation != self.model.generation() {
            return;
        }
        let Some(row) = self.model.order().iter().position(|&ix| ix == id.index()) else {
            return;
        };
        let entries = self.model.entries();
        self.scratch.clear();
        write_entry_size(
            &mut self.scratch,
            entries.kind(id),
            entries.size(id),
            self.model.dir_size(id),
            self.dir_size_partial.contains(&id.index()),
            self.dir_size_pending.contains_key(&id.index()),
        );
        if let Some(text) = self.row_text.get_mut(row) {
            text.size = SharedString::new(self.scratch.as_str());
        }
    }

    /// See the `total_bytes_in_view` field's doc comment.
    pub fn total_bytes_in_view(&self) -> u64 {
        self.total_bytes_in_view
    }

    /// `(files, directories)` currently in view; see the `files_in_view`
    /// field's doc comment.
    pub fn entries_in_view(&self) -> (u64, u64) {
        (self.files_in_view, self.dirs_in_view)
    }

    /// See the `icon_tables` field's doc comment. Re-assigns every row's
    /// icon so a delegate switched on after its first listing catches up.
    pub fn set_icon_tables(&mut self, tables: Option<Arc<OnceLock<IconTables>>>) {
        self.icon_tables = tables;
        self.icon_slots.clear();
        self.icon_by_key.clear();
        let placeholder = if self.icon_tables.is_some() {
            ICON_UNRESOLVED
        } else {
            ICON_NONE
        };
        for row in &mut self.row_text {
            row.icon = placeholder;
        }
        self.icons_unresolved = self.icon_tables.is_some();
        self.resolve_pending_icons();
    }

    /// Fills in icons for rows listed before the lookup tables were
    /// loaded (see `icons.rs`). Cheap when there is nothing to do (one
    /// flag, one `OnceLock` probe); returns whether any row changed.
    pub(crate) fn resolve_pending_icons(&mut self) -> bool {
        if !self.icons_unresolved {
            return false;
        }
        let Some(tables) = &self.icon_tables else {
            self.icons_unresolved = false;
            return false;
        };
        if tables.get().is_none() {
            return false;
        }
        for (row, &ix) in self.model.order().iter().enumerate() {
            let Some(text) = self.row_text.get_mut(row) else {
                break;
            };
            let id = EntryId::new(ix);
            let entries = self.model.entries();
            text.icon = icon_slot_for(
                tables,
                &mut self.icon_by_key,
                &mut self.icon_slots,
                entries.name(id),
                entries.kind(id),
            );
        }
        self.icons_unresolved = false;
        true
    }

    /// The slot for the synthetic ".." row: a folder, like any directory.
    fn parent_row_icon_slot(&mut self) -> u32 {
        match &self.icon_tables {
            Some(tables) => icon_slot_for(
                tables,
                &mut self.icon_by_key,
                &mut self.icon_slots,
                "..",
                EntryKind::Directory,
            ),
            None => ICON_NONE,
        }
    }

    #[cfg(test)]
    pub(crate) fn row_icon_slot(&self, model_row: usize) -> Option<u32> {
        self.row_text.get(model_row).map(|r| r.icon)
    }

    #[cfg(test)]
    pub(crate) fn icon_slot_count(&self) -> usize {
        self.icon_slots.len()
    }

    /// The image to draw in a Name cell for `slot`, if it is already in
    /// the [`IconCache`] (a miss schedules the load and yields `None`).
    fn icon_image(
        &self,
        slot: u32,
        window: &Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Option<Arc<gpui::RenderImage>> {
        self.icon_image_px(slot, ICON_PX, window, cx)
    }

    /// [`Self::icon_image`] at an arbitrary logical size (the Thumbnails
    /// view draws the same icons at [`THUMB_ICON_PX`]).
    fn icon_image_px(
        &self,
        slot: u32,
        logical_px: f32,
        window: &Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Option<Arc<gpui::RenderImage>> {
        if slot >= ICON_UNRESOLVED || !cx.has_global::<IconCache>() {
            return None;
        }
        let slot = self.icon_slots.get(slot as usize)?;
        // Integer scale factors only: a 1.5x display gets 2x pixels drawn
        // into a 16 px box, which is crisper than 1x stretched.
        let scale = window.scale_factor().ceil().max(1.0) as u32;
        cx.update_global::<IconCache, _>(|cache, cx| {
            cache.get_or_load(&slot.id, &slot.names, logical_px as u32, scale, cx)
        })
    }

    /// Cursor/selection state of a display row, as `render_tr` paints it.
    fn row_state(&self, row_ix: usize) -> (bool, bool) {
        if self.has_parent_row && row_ix == 0 {
            return (self.cursor_on_parent, false);
        }
        let model_row = row_ix - self.parent_offset();
        let is_cursor = !self.cursor_on_parent && self.cursor_row == Some(model_row);
        let selected = self
            .model
            .order()
            .get(model_row)
            .copied()
            .is_some_and(|ix| self.model.is_selected(EntryId::new(ix)));
        (is_cursor, selected)
    }

    /// Remembers whether `model_row`'s name was cut, if the cursor is on it.
    fn note_cut(&self, model_row: usize, cut: bool) {
        if !self.cursor_on_parent && self.cursor_row == Some(model_row) {
            self.cut_at_cursor.set(cut.then_some(model_row));
        }
    }

    /// The whole name under the cursor, as rows show it, if its row had no
    /// room for it when it was last drawn.
    pub(crate) fn cut_name_at_cursor(&self) -> Option<SharedString> {
        let row = self.cut_at_cursor.get()?;
        let is_there = !self.cursor_on_parent && self.cursor_row == Some(row);
        let text = is_there.then(|| self.row_text.get(row)).flatten()?;
        Some(text.name.clone())
    }

    /// The icon slot of a display row (the ".." row's folder included).
    fn display_icon_slot(&mut self, row_ix: usize) -> u32 {
        if self.has_parent_row && row_ix == 0 {
            return self.parent_row_icon_slot();
        }
        self.row_text
            .get(row_ix - self.parent_offset())
            .map_or(ICON_NONE, |row| row.icon)
    }

    /// The name of a display row with the active quick-search match
    /// bolded -- the same rule `render_td` applies to the Name column.
    /// `room`: the width to cut it to; the element is not to be wider.
    fn name_text_element(&self, row_ix: usize, room: Option<f32>, window: &Window) -> AnyElement {
        if self.has_parent_row && row_ix == 0 {
            return SharedString::from("..").into_any_element();
        }
        let model_row = row_ix - self.parent_offset();
        let text = self
            .row_text
            .get(model_row)
            .map(|row| row.name.clone())
            .unwrap_or_default();
        let ranges: Option<Vec<std::ops::Range<usize>>> = (|| {
            let session = self.quick_search.as_ref()?;
            match session.mode {
                QuickSearchMode::Jump => {
                    let jump_match = session.jump_match.as_ref()?;
                    (jump_match.model_row == model_row)
                        .then(|| char_indices_to_byte_ranges(&text, &jump_match.indices))
                }
                QuickSearchMode::Filter => {
                    quick_filter_highlight_range(&text, &session.query).map(|r| vec![r])
                }
            }
        })();
        match room {
            Some(room) => {
                let keep = self.keep_of_name(model_row, &text);
                let (element, cut) = fitted_text(text, keep, room, ranges, window);
                self.note_cut(model_row, cut);
                element
            }
            None => {
                self.note_cut(model_row, false);
                marked_text(text, ranges)
            }
        }
    }

    /// What of `text`, the name in `model_row` as shown, stays when it is
    /// cut: a file's extension, and the end of any name.
    fn keep_of_name(&self, model_row: usize, text: &str) -> Keep {
        let is_file =
            self.model.order().get(model_row).is_some_and(|ix| {
                self.model.entries().kind(EntryId::new(*ix)) != EntryKind::Directory
            });
        let base = base_name(text);
        let extension = if is_file {
            base.len() - name_stem(base).len()
        } else {
            0
        };
        Keep::Name { extension }
    }

    /// One Brief or Thumbnails cell for a display row (T-4.2.5): icon and
    /// name, painted with the cursor/selection colours `render_tr` uses,
    /// middle-click-to-new-tab attached. Click handlers are the
    /// `FileTable`'s to add (see `attach_cell_handlers`).
    fn list_cell(
        &mut self,
        row_ix: usize,
        style: CellStyle,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> gpui::Stateful<gpui::Div> {
        let (cursor_bg, cursor_fg, cursor_inactive, selection, disabled_fg) = {
            let tokens = TokenPalette::current(cx);
            (
                tokens.color.cursor_bg,
                tokens.color.cursor_fg,
                tokens.color.cursor_inactive,
                (tokens.color.selection_bg, tokens.color.selection_fg),
                tokens.color.disabled_fg,
            )
        };
        let (is_cursor, selected) = self.row_state(row_ix);
        let paint = CursorPaint::for_row(is_cursor, self.panel_active);
        let slot = self.display_icon_slot(row_ix);
        let icons_on = slot != ICON_NONE;
        let room = (style == CellStyle::Brief).then(|| {
            let icon = if icons_on { ICON_PX + ICON_GAP } else { 0. };
            BRIEF_COLUMN_WIDTH - f32::from(window.rem_size()) - icon
        });
        let name = self.name_text_element(row_ix, room, window);
        let mut cell =
            match style {
                CellStyle::Brief => {
                    let image = icons_on
                        .then(|| self.icon_image(slot, window, cx))
                        .flatten();
                    h_flex()
                        .id(("brief-cell", row_ix))
                        .w(px(BRIEF_COLUMN_WIDTH))
                        .h_full()
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .px_2()
                        .overflow_hidden()
                        .when(icons_on, |cell| {
                            cell.child(div().flex_none().size(px(ICON_PX)).when_some(
                                image,
                                |slot, image| {
                                    slot.child(img(ImageSource::Render(image)).size_full())
                                },
                            ))
                        })
                        .child(div().flex_1().min_w_0().truncate().child(name))
                }
                CellStyle::Thumbnail => {
                    let image = icons_on
                        .then(|| self.icon_image_px(slot, THUMB_ICON_PX, window, cx))
                        .flatten();
                    v_flex()
                        .id(("thumb-cell", row_ix))
                        .w(px(THUMB_CELL_WIDTH))
                        .h(px(THUMB_CELL_HEIGHT))
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .p_1()
                        .overflow_hidden()
                        .rounded_sm()
                        .child(
                            div().flex_none().size(px(THUMB_ICON_PX)).when_some(
                                image,
                                |slot, image| {
                                    slot.child(img(ImageSource::Render(image)).size_full())
                                },
                            ),
                        )
                        .child(
                            div()
                                .w_full()
                                .text_xs()
                                .text_center()
                                .line_clamp(2)
                                .overflow_hidden()
                                .child(name),
                        )
                }
            };
        if paint == CursorPaint::Filled {
            cell = cell.bg(cursor_bg).text_color(cursor_fg);
        } else if selected {
            cell = cell.bg(selection.0).text_color(selection.1);
        }
        if paint == CursorPaint::Frame {
            let frame = inactive_cursor_frame(cursor_inactive);
            let frame = match style {
                CellStyle::Thumbnail => frame.rounded_sm(),
                CellStyle::Brief => frame,
            };
            cell = cell.relative().child(frame);
        }
        if is_cursor {
            cell = cell
                .relative()
                .child(cursor_bounds_probe(&self.cursor_bounds, row_ix));
        }
        if paint != CursorPaint::Filled
            && !(self.has_parent_row && row_ix == 0)
            && self.is_cut(row_ix - self.parent_offset())
        {
            cell = cell.text_color(disabled_fg);
        }
        if self.has_parent_row && row_ix == 0 {
            cell
        } else {
            self.with_middle_click_new_tab(cell, row_ix - self.parent_offset())
        }
    }
}

/// The cursor row's last painted bounds and display row, shared between
/// the delegate (which reads it) and the probe drawn in that row.
type CursorBoundsSlot = Rc<Cell<Option<(usize, Bounds<Pixels>)>>>;

/// The row menu opened from the keyboard (see
/// [`FileTable::open_context_menu`]): the menu, what closes it, and the
/// cursor-row bounds its position was last computed from.
struct KeyboardMenu {
    menu: Entity<PopupMenu>,
    /// Closes the menu when it dismisses itself (Esc, an item, a click
    /// outside) and when the focus leaves it any other way -- a key the
    /// menu does not handle that opens something else, say -- so no menu
    /// and no occluding layer is ever left over another surface.
    _closers: [Subscription; 2],
    /// The probe reading the anchor was computed from at render; a
    /// different reading after the next paint asks for another frame.
    anchored_to: Option<(usize, Bounds<Pixels>)>,
}

/// Records where the cursor row was painted -- see
/// `FileTableDelegate::cursor_bounds`. An empty, absolutely positioned
/// canvas over the row: it draws nothing and takes no input.
fn cursor_bounds_probe(slot: &CursorBoundsSlot, row_ix: usize) -> impl IntoElement {
    let slot = slot.clone();
    gpui::canvas(
        move |bounds, _window, _cx| slot.set(Some((row_ix, bounds))),
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// Where a keyboard-opened row menu appears: just below the cursor row,
/// a little in from its left edge (over the name, where the eye already
/// is), or at the top-left of the listing when the cursor row was not
/// painted (scrolled out, or not drawn yet).
pub(crate) fn keyboard_menu_anchor(
    cursor: Option<(usize, Bounds<Pixels>)>,
    cursor_row: usize,
    listing_origin: gpui::Point<Pixels>,
) -> gpui::Point<Pixels> {
    match cursor {
        Some((row, bounds)) if row == cursor_row => {
            let inset = (bounds.size.width / 2.).min(px(24.));
            point(
                bounds.origin.x + inset,
                bounds.origin.y + bounds.size.height,
            )
        }
        _ => point(listing_origin.x + px(24.), listing_origin.y + px(24.)),
    }
}

/// Which grid view a [`FileTableDelegate::list_cell`] is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CellStyle {
    Brief,
    Thumbnail,
}

/// Wires a grid cell's mouse behaviour to the `FileTable`: click moves
/// the cursor (with the same Shift/Ctrl/mouse-mode rules as a table
/// row), double-click enters, right-click opens the row context menu
/// the delegate already builds for the table.
fn attach_cell_handlers(
    cell: gpui::Stateful<gpui::Div>,
    row_ix: usize,
    table: &WeakEntity<FileTable>,
    state: &Entity<TableState<FileTableDelegate>>,
) -> AnyElement {
    let this = table.clone();
    let cell = cell.on_click(move |event: &ClickEvent, window, app| {
        let _ = this.update(app, |table, cx| {
            if event.click_count() >= 2 {
                table.move_cursor_to(row_ix, cx);
                table.enter_cursor_directory(window, cx);
            } else {
                table.handle_left_click(row_ix, event.modifiers(), cx);
            }
        });
    });
    let state = state.clone();
    cell.context_menu(move |menu, window, cx| {
        state.update(cx, |state, cx| {
            state.delegate_mut().context_menu(row_ix, menu, window, cx)
        })
    })
    .into_any_element()
}

impl TableDelegate for FileTableDelegate {
    fn columns_count(&self, _cx: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _cx: &App) -> usize {
        self.display_rows_count()
    }

    fn column(&self, col_ix: usize, _cx: &App) -> &Column {
        &self.columns[col_ix]
    }

    /// Header click. The widget's own `sort` argument (its three-state
    /// Default/Descending/Ascending cycle) is deliberately ignored in
    /// favour of [`next_sort`]: the model is the one source of truth for
    /// the sort, the header arrow is rebuilt from it (`rebuild_columns` +
    /// the deferred `refresh()`), and the widget's cycle would otherwise
    /// fall out of step with it after any refresh -- T-4.2.4's "header
    /// sort indicator correct" AC, which also covers a restored session's
    /// sort (T-4.3.7) showing its arrow from the first frame.
    fn perform_sort(
        &mut self,
        col_ix: usize,
        _sort: ColumnSort,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let Some(kind) = self.kind_at(col_ix) else {
            return;
        };
        let options = self.model.sort_options();
        let (column, ascending) =
            next_sort((options.column, options.ascending), kind.sort_column());
        self.apply_sort(SortOptions {
            column,
            ascending,
            ..options
        });
        let this = cx.weak_entity();
        cx.defer(move |app| {
            let _ = this.update(app, |state, cx| state.refresh(cx));
        });
    }

    /// Header drag-reorder (T-4.2.4). The widget reorders its own column
    /// groups right after this returns; the layout change is published so
    /// every other table (and `settings.toml`) follows.
    fn move_column(
        &mut self,
        col_ix: usize,
        to_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        // Past the columns left out for want of room, too.
        let index = |ix| self.layout.index_of(self.kind_at(ix)?);
        let (Some(from), Some(to)) = (index(col_ix), index(to_ix)) else {
            return;
        };
        let mut layout = self.layout.clone();
        if layout.move_column(from, to) && self.apply_layout(layout) {
            self.publish_layout(cx);
        }
    }

    /// Header cell: the column title, with the add/remove menu on
    /// right-click ([`column_menu`]). The widget wraps this in its own
    /// left-click-to-sort / drag-to-move / resize-handle chrome.
    fn render_th(
        &mut self,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let title = self.kind_at(col_ix).map(ColumnKind::title).unwrap_or("");
        let layout = self.layout.clone();
        let table = cx.weak_entity();
        let state_id = cx.entity_id();
        div()
            .size_full()
            .debug_selector(move || format!("file-table-header-{state_id}-{col_ix}"))
            .child(title)
            .context_menu(move |menu, _window, cx| column_menu(menu, &layout, &table, cx))
    }

    /// Row container: the only per-row work is an `order`/selection-bitmap
    /// lookup and a conditional background color -- no string formatting,
    /// no allocation (matching S-1 spike's `render_tr`).
    /// Cursor and selection are visually distinct (TC convention, and
    /// `docs/config-schema.md` §4 gives them separate tokens for exactly
    /// this): selection is a subtle background tint that can span many
    /// rows, the cursor is a single, strongly-highlighted row showing
    /// where keyboard commands (T-4.2.2 movement now, T-4.2.3 selection
    /// commands next) actually act. A row can be both -- the cursor's
    /// stronger fill wins in that case, same as TC's own rendering. In
    /// the inactive panel the cursor is a frame instead of a fill
    /// ([`CursorPaint::Frame`], FR-NAV-02).
    fn render_tr(
        &mut self,
        row_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> TableRow {
        let row = div().id(("file-row", row_ix));
        let tokens = TokenPalette::current(cx);
        let (is_cursor, selected) = self.row_state(row_ix);
        let paint = CursorPaint::for_row(is_cursor, self.panel_active);

        let row = match paint {
            // `cursor_fg` is only readable on this.
            CursorPaint::Filled => row
                .relative()
                .text_color(tokens.color.cursor_fg)
                .child(row_fill("file-table-cursor-fill", tokens.color.cursor_bg)),
            CursorPaint::None | CursorPaint::Frame if selected => row
                .relative()
                .text_color(tokens.color.selection_fg)
                .child(row_fill(
                    "file-table-marked-fill",
                    tokens.color.selection_bg,
                )),
            CursorPaint::None | CursorPaint::Frame => row,
        };
        // FR-NAV-02: the inactive panel's cursor is a frame over the
        // row's own background, not a fill.
        let row = if paint == CursorPaint::Frame {
            row.relative()
                .child(inactive_cursor_frame(tokens.color.cursor_inactive))
        } else {
            row
        };
        let row = if is_cursor {
            row.relative()
                .child(cursor_bounds_probe(&self.cursor_bounds, row_ix))
        } else {
            row
        };

        // The synthetic ".." row (T-4.3.1) is always display row 0 when
        // showing -- see `has_parent_row`'s doc comment. It can never be
        // selected (there's no underlying entry to select), only ever
        // shown as the cursor.
        if self.has_parent_row && row_ix == 0 {
            return row;
        }
        let model_row = row_ix - self.parent_offset();

        // T-5.3.3: a cut entry is shown dimmed until it is pasted (Nautilus
        // and Dolphin do the same), unless it is the filled cursor row.
        let row = if paint != CursorPaint::Filled && self.is_cut(model_row) {
            row.text_color(tokens.color.disabled_fg)
        } else {
            row
        };

        self.with_middle_click_new_tab(row, model_row)
    }

    /// Cell content: a `SharedString` clone out of `row_text` -- an `Arc`
    /// refcount bump, never a heap allocation. See the module doc comment.
    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        // The synthetic ".." row (T-4.3.1) has no `row_text` entry -- it
        // isn't a model row at all -- so it's rendered directly here
        // instead of going through the `row_text` lookup below.
        let kind = self.kind_at(col_ix);
        let text = if self.has_parent_row && row_ix == 0 {
            match kind {
                Some(ColumnKind::Name) => SharedString::from(".."),
                _ => SharedString::default(),
            }
        } else {
            let model_row = row_ix - self.parent_offset();
            self.row_text
                .get(model_row)
                .map(|row| match kind {
                    Some(ColumnKind::Name) => row.name.clone(),
                    Some(ColumnKind::Extension) => row.ext.clone(),
                    Some(ColumnKind::Size) => row.size.clone(),
                    Some(ColumnKind::Modified) => row.modified.clone(),
                    Some(ColumnKind::Attributes) => row.attrs.clone(),
                    None => SharedString::default(),
                })
                .unwrap_or_default()
        };

        // A text wider than its column is cut by `fitted_text`: once for a
        // text and a width, not on every frame.
        //
        // Right-alignment can't come from `Column::text_right()` --
        // `duet_widgets::table::Column::align` is set by that call but
        // never read anywhere in `gpui-component-0.5.1`'s table rendering
        // (confirmed by reading the crate source: no `.align` reference
        // outside the setter itself), so it's a dead field. Applying
        // `gpui::Styled::text_right()` directly to this cell -- a
        // different, unrelated `text_right` that genuinely sets the
        // element's own text-alignment style -- is what actually works.
        // `w_full()` first so there's room within the cell to align into
        // (this div would otherwise shrink-wrap to the text's own width).
        // The column without the widget's padding, and the text's part of it
        // (without `px_2`).
        let width = self.shown.get(col_ix).map_or(0., |c| c.width) - CELL_PADDING;
        let room = width - f32::from(window.rem_size());
        let mut cell = div()
            .id(("file-cell", row_ix as u64 * 8 + col_ix as u64))
            .px_2()
            .overflow_hidden()
            .whitespace_nowrap();
        // Name's is given, as its text was cut to it; the others follow the
        // column while it is dragged.
        cell = if kind == Some(ColumnKind::Name) {
            cell.w(px(width))
        } else {
            cell.w_full()
        };
        if kind.is_some_and(ColumnKind::right_aligned) {
            cell = cell.text_right();
        }

        // T-4.3.3: bold the characters the active quick-search/quick-filter
        // session actually matched -- the same "show your work" convention
        // every mainstream fuzzy finder (fzf, VS Code's Quick Open, ...)
        // uses. Plain `BOLD` weight only, deliberately no color change: a
        // `Jump`-mode match row is also always the cursor row (`Jump`
        // moves the cursor to its own match), so a highlight color would
        // have to work against both `cursor_bg`'s light background *and*
        // an ordinary row's dark one -- the exact contrast trap
        // `duet-widgets::theme`'s `table_hover` mapping already got wrong
        // once this same task (see that fix's own commit); weight alone
        // sidesteps it entirely, and reusing it for `Filter` mode keeps
        // both regimes visually consistent.
        //
        // `Jump` only ever highlights its single winner row (the one the
        // cursor sits on -- every other row wasn't the best match, so
        // there's nothing to "show the work" of there). `Filter` mode is
        // different: every *visible* row passed the filter by containing
        // `query` somewhere (barring directories, exempt from the filter
        // itself -- see `quick_filter_highlight_range`'s doc comment), so
        // every row gets its own match highlighted, not just one --
        // UAT: this was also explicitly requested as a second, ambient
        // signal that the panel is currently in quick-filter regime,
        // visible for as long as the (now no-longer-timing-out) filtered
        // view stays up, not just on the keystroke that produced it.
        if kind == Some(ColumnKind::Name) {
            let model_row =
                (!self.has_parent_row || row_ix != 0).then(|| row_ix - self.parent_offset());
            let ranges: Option<Vec<std::ops::Range<usize>>> = model_row.and_then(|model_row| {
                let session = self.quick_search.as_ref()?;
                match session.mode {
                    QuickSearchMode::Jump => {
                        let jump_match = session.jump_match.as_ref()?;
                        // The match counts characters of the name itself.
                        let as_is = self.model.order().get(model_row).is_some_and(|ix| {
                            self.model.entries().name(EntryId::new(*ix)) == text.as_ref()
                        });
                        (jump_match.model_row == model_row && as_is)
                            .then(|| char_indices_to_byte_ranges(&text, &jump_match.indices))
                    }
                    QuickSearchMode::Filter => {
                        quick_filter_highlight_range(&text, &session.query).map(|r| vec![r])
                    }
                }
            });
            // T-4.2.6: a fixed 16 px icon slot ahead of the name -- always
            // present once icons are on (empty while the icon loads, or
            // when the theme has none), so the text never shifts. The
            // ".." row gets a folder like any directory.
            let slot = if self.has_parent_row && row_ix == 0 {
                self.parent_row_icon_slot()
            } else {
                model_row
                    .and_then(|row| self.row_text.get(row))
                    .map_or(ICON_NONE, |row| row.icon)
            };
            let keep = model_row.map_or(Keep::Start, |row| self.keep_of_name(row, &text));
            let icon = if slot == ICON_NONE {
                0.
            } else {
                ICON_PX + ICON_GAP
            };
            let room = room - icon;
            let (content, cut) = fitted_text(text, keep, room, ranges, window);
            if let Some(model_row) = model_row {
                self.note_cut(model_row, cut);
            }
            if slot == ICON_NONE {
                return cell.child(content);
            }
            let image = self.icon_image(slot, window, cx);
            return cell
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .flex_none()
                        .size(px(ICON_PX))
                        .when_some(image, |slot, image| {
                            slot.child(img(ImageSource::Render(image)).size_full())
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .w(px(room))
                        .overflow_hidden()
                        .child(content),
                );
        }
        cell.child(fitted_text(text, Keep::Start, room, None, window).0)
    }

    fn loading(&self, _cx: &App) -> bool {
        self.loading
    }

    /// T-4.3.8's right-click menu (FR-SEL-06). `Table`'s own rendering
    /// already calls this automatically for whichever row was last
    /// right-clicked (`state.rs`'s `right_clicked_row`, set by
    /// `on_row_right_click`) -- confirmed by reading
    /// `gpui-component-0.5.1/src/table/state.rs:1307`'s `context_menu`
    /// call site, so overriding just this one method is the whole
    /// integration, no manual `render_tr` wiring needed.
    ///
    /// `row_ix` is display-row terms, same as every other `TableEvent`;
    /// the synthetic ".." row gets no menu at all (there's no entry to
    /// act on, and TC itself doesn't show one there either).
    ///
    /// Every item is built from the same selection primitives the
    /// keyboard already uses (Ins/Num*/Ctrl+Num+/Ctrl+Num-/Shift+Num+),
    /// via a cloned `Entity<TableState<Self>>` captured into each
    /// `on_click` closure -- `PopupMenuItem::on_click`'s handler only
    /// gets `&mut App`, not this method's own `Context`, so reaching back
    /// into the delegate has to go through `Entity::update` the same way
    /// any other later-invoked callback in this module does (see
    /// `locked_navigation`'s doc comment) -- ordinary `update`, not
    /// `update_in`, since none of these actions need a `Window`.
    ///
    /// Norton mode (FR-SEL-06): right-click *selects* the clicked row
    /// (an already selected row stays selected) and shows this same menu,
    /// applied before the menu is built so "Toggle Selection"'s checkmark
    /// and the "Open N Files" count already include it. `Windows`/`None` leave
    /// selection untouched on right-click, matching their own plain-click
    /// semantics (see [`MouseMode`]'s doc comment) -- only the cursor
    /// moves.
    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        if self.prepare_context_menu_row(row_ix) {
            return self.row_menu_items(menu, window, cx);
        }
        // ".." stands for the folder being shown: its menu acts on it,
        // as the keyboard's does (`menu_for_row`).
        if self.has_parent_row && row_ix == 0 {
            self.clear_quick_search();
            self.move_cursor_to(row_ix);
            return self.directory_menu_items(menu, cx);
        }
        menu
    }
}

impl FileTableDelegate {
    /// The keyboard menu for display row `row_ix` (the cursor row): the
    /// entry's menu, or on ".." the current folder's
    /// ([`Self::directory_menu_items`]). Nothing is moved or selected.
    fn menu_for_row(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        if self.prepare_keyboard_menu_row(row_ix) {
            self.row_menu_items(menu, window, cx)
        } else {
            self.directory_menu_items(menu, cx)
        }
    }

    /// The menu of the folder the panel shows (on its ".." row): only
    /// commands that already work, each dispatched from this table as if
    /// typed in it -- Paste here (Ctrl+V), New Folder (F7), Add to
    /// Hotlist (Ctrl+Shift+D), Reread (Ctrl+R).
    fn directory_menu_items(
        &self,
        menu: PopupMenu,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let listing = MenuListing::of(self, cx);
        let menu = match &self.table_focus {
            Some(handle) => menu.action_context(handle.clone()),
            None => menu,
        };
        let item = |label: &'static str, action: fn() -> Box<dyn gpui::Action>| {
            let focus = self.table_focus.clone();
            let listing = listing.clone();
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                if listing.is_shown(window, cx) {
                    dispatch_from_table(focus.as_ref(), action(), window, cx);
                }
            })
        };
        menu.item(item("Paste", || Box::new(crate::workspace::PasteFiles)))
            .item(item("New Folder\u{2026}", || {
                Box::new(crate::workspace::MkdirDialog)
            }))
            .separator()
            .item(item("Add Folder to Hotlist", || {
                Box::new(crate::workspace::AddCurrentDirToHotlist)
            }))
            .item(item("Reread", || Box::new(Reread)))
    }

    /// The row context menu's items, for the cursor row as it now
    /// stands -- shared by the right-click menu ([`TableDelegate::
    /// context_menu`]) and the keyboard one ([`FileTable::
    /// open_context_menu`]), so both offer exactly the same commands.
    fn row_menu_items(
        &mut self,
        menu: PopupMenu,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        // The menu belongs to this table: closing it puts the focus back
        // here (`gpui_component` leaves it on the dead menu otherwise,
        // and neither panel would take the keyboard).
        let menu = match &self.table_focus {
            Some(handle) => menu.action_context(handle.clone()),
            None => menu,
        };
        // T-5.3.4: a file row leads with what Enter does and the chooser.
        // Both are workspace actions dispatched from the click, exactly
        // as the keyboard would dispatch them, so one code path handles
        // the launch and its notices -- with this table focused first,
        // so the workspace reads the targets from the panel the menu was
        // opened on (the ones counted in the labels below).
        let listing = MenuListing::of(self, cx);
        let target_count = self.open_target_count();
        let menu = if target_count > 0 {
            let (open, open_with) = if target_count > 1 {
                (
                    format!("Open {target_count} Files"),
                    format!("Open {target_count} Files With…"),
                )
            } else {
                ("Open".to_string(), "Open With…".to_string())
            };
            let focus = self.table_focus.clone();
            let focus_with = focus.clone();
            let (listing, listing_with) = (listing.clone(), listing.clone());
            menu.item(PopupMenuItem::new(open).on_click(move |_, window, cx| {
                if !listing.is_shown(window, cx) {
                    return;
                }
                dispatch_from_table(
                    focus.as_ref(),
                    Box::new(crate::workspace::OpenDefault),
                    window,
                    cx,
                );
            }))
            .item(
                PopupMenuItem::new(open_with).on_click(move |_, window, cx| {
                    if !listing_with.is_shown(window, cx) {
                        return;
                    }
                    dispatch_from_table(
                        focus_with.as_ref(),
                        Box::new(crate::workspace::OpenWith),
                        window,
                        cx,
                    );
                }),
            )
            .separator()
        } else {
            menu
        };
        let is_selected = self.cursor_is_selected();

        let entity = cx.entity();
        let with_delegate =
            move |window: &mut Window, cx: &mut App, f: fn(&mut FileTableDelegate)| {
                if !listing.is_shown(window, cx) {
                    return;
                }
                let entity = entity.clone();
                entity.update(cx, |state, cx| {
                    f(state.delegate_mut());
                    cx.notify();
                });
            };

        menu.item(
            PopupMenuItem::new("Toggle Selection")
                .checked(is_selected)
                .on_click({
                    let with_delegate = with_delegate.clone();
                    move |_, window, cx| {
                        with_delegate(window, cx, FileTableDelegate::toggle_cursor_selection)
                    }
                }),
        )
        .separator()
        .item(PopupMenuItem::new("Select All").on_click({
            let with_delegate = with_delegate.clone();
            move |_, window, cx| with_delegate(window, cx, FileTableDelegate::select_all)
        }))
        .item(PopupMenuItem::new("Deselect All").on_click({
            let with_delegate = with_delegate.clone();
            move |_, window, cx| with_delegate(window, cx, FileTableDelegate::deselect_all)
        }))
        .item(PopupMenuItem::new("Invert Selection").on_click({
            let with_delegate = with_delegate.clone();
            move |_, window, cx| with_delegate(window, cx, FileTableDelegate::invert_selection)
        }))
        .item(PopupMenuItem::new("Select Same Extension").on_click({
            let with_delegate = with_delegate.clone();
            move |_, window, cx| with_delegate(window, cx, FileTableDelegate::select_same_extension)
        }))
        .item(PopupMenuItem::new("Select Same Name").on_click({
            move |_, window, cx| with_delegate(window, cx, FileTableDelegate::select_same_name)
        }))
    }
}

/// The listing a menu (or the mask dialog) was opened on. The panel can
/// leave it while that is open (its folder is deleted, a drive goes away), and the commands
/// look their files up only when they run: they would then act on whatever
/// the panel shows by that time.
#[derive(Clone)]
pub(crate) struct MenuListing {
    state: WeakEntity<TableState<FileTableDelegate>>,
    epoch: u64,
}

impl MenuListing {
    pub(crate) fn of(
        delegate: &FileTableDelegate,
        cx: &Context<TableState<FileTableDelegate>>,
    ) -> Self {
        Self {
            state: cx.weak_entity(),
            epoch: delegate.listing_epoch,
        }
    }

    /// Whether the table still shows it.
    pub(crate) fn is_current(&self, cx: &App) -> bool {
        self.state
            .upgrade()
            .is_some_and(|state| state.read(cx).delegate().listing_epoch == self.epoch)
    }

    /// [`Self::is_current`]; says so if not.
    pub(crate) fn is_shown(&self, window: &mut Window, cx: &mut App) -> bool {
        let shown = self.is_current(cx);
        if !shown {
            window.push_notification(
                toast::info("The listing changed while the menu was open; nothing was done."),
                cx,
            );
        }
        shown
    }
}

/// Dispatches a workspace command from a row context-menu item as if it
/// had been typed in the table the menu belongs to: `table` takes the
/// focus first, so the action is routed from it and the workspace's
/// `focused_panel_side` names its panel. While the menu is open the
/// focus is on the menu itself, which neither panel's handle matches;
/// the workspace's fallback (the active panel) is only right when this
/// table's panel is already active, so the menu says which one it means
/// (G3 UAT, T-5.3.4).
fn dispatch_from_table(
    table: Option<&FocusHandle>,
    action: Box<dyn gpui::Action>,
    window: &mut Window,
    cx: &mut App,
) {
    if let Some(handle) = table {
        window.focus(handle);
    }
    window.dispatch_action(action, cx);
}

/// `Filter` mode's equivalent of `Jump`'s per-character highlight (UAT: no
/// visual indication of *why* a row passed the filter, and this doubles as
/// an at-a-glance "this panel is in quick-filter regime" signal on every
/// visible row, not just whichever one the cursor happens to sit on).
/// Returns the byte range of `query`'s first case-insensitive match in
/// `name`, or `None` if it doesn't actually occur there -- directories
/// pass `FilterSpec::matches` unconditionally regardless of whether their
/// name contains the query (see that method's own doc comment), so a miss
/// here is expected and just means "don't highlight anything," not a bug.
///
/// Deliberately ASCII-only case-folding, mirroring `duet_index::filter`'s
/// own private `ascii_icontains` byte-for-byte (that function isn't
/// exported at a visibility this crate can reach, and re-deriving its
/// exact semantics here -- rather than reaching for `str::to_lowercase`,
/// whose Unicode case-folding can change a match's byte length, e.g. the
/// Turkish dotted capital 'İ' -- keeps the highlighted range provably
/// aligned with what the model actually matched).
fn quick_filter_highlight_range(name: &str, query: &str) -> Option<std::ops::Range<usize>> {
    if query.is_empty() {
        return None;
    }
    let h = name.as_bytes();
    let n = query.as_bytes();
    if n.len() > h.len() {
        return None;
    }
    let start = h
        .windows(n.len())
        .position(|w| w.iter().zip(n).all(|(&a, &b)| a.eq_ignore_ascii_case(&b)))?;
    Some(start..start + n.len())
}

/// Converts `nucleo_matcher`'s per-*character* match indices (positions
/// into the `Utf32Str` it scored, per `Pattern::indices`'s own doc
/// comment -- not byte offsets) into the byte ranges `StyledText::
/// with_highlights` needs, merging adjacent characters into a single
/// range rather than emitting one run per character. `indices` need not
/// be sorted/deduplicated on entry -- this sorts its own copy first,
/// matching `Pattern::indices`'s documented raw-output caveat.
fn char_indices_to_byte_ranges(name: &str, indices: &[u32]) -> Vec<std::ops::Range<usize>> {
    let mut indices = indices.to_vec();
    indices.sort_unstable();
    indices.dedup();

    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    let mut target = indices.iter().copied();
    let mut next_target = target.next();
    for (char_ord, (byte_off, ch)) in name.char_indices().enumerate() {
        if next_target != Some(char_ord as u32) {
            continue;
        }
        let end = byte_off + ch.len_utf8();
        match ranges.last_mut() {
            Some(r) if r.end == byte_off => r.end = end,
            _ => ranges.push(byte_off..end),
        }
        next_target = target.next();
    }
    ranges
}

/// Directories show `<DIR>` (a Total-Commander-style convention) rather
/// than a byte count -- `Metadata::size`'s own doc comment notes it's not
/// meaningful for directories on backends that don't report a real one.
pub(crate) fn write_size(out: &mut String, kind: EntryKind, bytes: u64) {
    if kind == EntryKind::Directory {
        out.push_str("<DIR>");
        return;
    }
    write_byte_count(out, bytes);
}

/// A row's size cell: [`write_size`], except that a directory shows its
/// computed size once Space has computed one (FR-SEL-02) -- prefixed
/// "≥ " when `partial` (some subdirectory could not be read) -- and
/// [`DIR_SIZE_COMPUTING`] while that is under way.
fn write_entry_size(
    out: &mut String,
    kind: EntryKind,
    bytes: u64,
    computed: Option<u64>,
    partial: bool,
    pending: bool,
) {
    if kind == EntryKind::Directory {
        if pending {
            out.push_str(DIR_SIZE_COMPUTING);
            return;
        }
        if let Some(size) = computed {
            if partial {
                out.push_str("\u{2265} ");
            }
            write_byte_count(out, size);
            return;
        }
    }
    write_size(out, kind, bytes);
}

/// The byte-count half of [`write_size`]: the panel footer's "N items,
/// X bytes selected" (T-4.2.3) can format a *sum* of bytes the same way.
pub(crate) use duet_types::write_byte_count;

/// Unix-seconds -> `YYYY-MM-DD HH:MM`, via Howard Hinnant's `civil_from_days`
/// algorithm -- the same one S-1's spike used
/// (`spikes/s1-virtualised-table/src/store.rs`), reused here rather than
/// pulling in a date/time crate dependency for one display format.
pub(crate) fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let time_of_day = secs.rem_euclid(86_400);
    let hour = (time_of_day / 3600) as u32;
    let minute = ((time_of_day % 3600) / 60) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };

    (y, m, d, hour, minute)
}

/// The exact inverse of [`civil_from_unix`]: `YYYY-MM-DD HH:MM` parts back
/// to Unix seconds, via Howard Hinnant's `days_from_civil` -- the mirror
/// algorithm his own page publishes alongside the `civil_from_days` above.
/// Kept immediately next to its forward twin, and round-trip-tested
/// against it, so the pair can't drift.
///
/// Added by T-5.2.8, whose attributes dialog needs to turn an edited
/// `YYYY-MM-DD HH:MM` field back into a `duet_types::Timestamp`. Seconds
/// are always `0`: the format this codebase displays has minute
/// resolution, so there is nothing finer for a user to have typed.
///
/// **Does no validation.** `unix_from_civil(2023, 2, 30, ...)` happily
/// returns the instant `civil_from_unix` would call `2023-03-02` --
/// exactly as Hinnant's own algorithm is specified to. Callers that need
/// to reject an impossible date do it by round-tripping the result back
/// through [`civil_from_unix`] and checking it comes back unchanged (see
/// `crate::attributes_dialog::parse_date_time`), which catches every
/// out-of-range component with no month-length table of its own.
pub(crate) fn unix_from_civil(y: i64, m: u32, d: u32, hh: u32, mm: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = if m > 2 { m as i64 - 3 } else { m as i64 + 9 };
    let doy = (153 * mp + 2) / 5 + d as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + i64::from(hh) * 3600 + i64::from(mm) * 60
}

/// The `YYYY-MM-DD HH:MM` formatter itself -- `pub(crate)` (T-5.2.3) so
/// `crate::conflict_dialog`'s side-by-side metadata block can format a
/// `Metadata::modified` timestamp the same way this table's own Date
/// column does, rather than duplicating the format string.
pub(crate) fn write_date(out: &mut String, mtime_secs: i64) {
    if mtime_secs == 0 {
        out.push('-');
        return;
    }
    let (y, mo, d, hh, mm) = civil_from_unix(mtime_secs);
    let _ = write!(out, "{y:04}-{mo:02}-{d:02} {hh:02}:{mm:02}");
}

// T-4.2.2's keyboard cursor movement, per `docs/keymap-tc.csv`'s
// `nav.cursor_up`/`nav.cursor_down`/`nav.cursor_top`/`nav.cursor_bottom`/
// `nav.page_up`/`nav.page_down` rows -- Home and Ctrl+Home (same for
// End/Ctrl+End) both bind to the same action since the CSV itself marks
// the Ctrl variants "uncertain... may be redundant with plain Home/End".
//
// These are plain GPUI actions bound directly to keys, the same shape
// T-4.1.4's `ResizeSplitterLeft`/`ResizeSplitterRight` already established
// in `workspace.rs`, not routed through `duet-commands`' registry/
// predicate/keymap-CSV pipeline. That pipeline exists and the CSV is what
// these bindings are faithful to, but nothing yet turns a loaded keymap
// entry into a live GPUI keybinding at runtime -- building that generic
// bridge is bigger than "cursor rendering, keyboard movement" and belongs
// to whichever task first needs more than a handful of hand-wired
// commands (T-4.3.x territory), not this one.
actions!(
    duet_file_table,
    [
        CursorUp,
        CursorDown,
        CursorHome,
        CursorEnd,
        CursorPageUp,
        CursorPageDown
    ]
);

// T-4.2.3's selection commands, per `docs/keymap-tc.csv`'s `sel.*`/
// `unsel.*` rows -- same "plain GPUI action, not routed through
// duet-commands" shape and rationale as T-4.2.2's cursor actions above.
//
// `SelectGroup`/`SelectGroupFlipped`/`UnselectGroup` (Num +, Shift+Num +,
// Num −; `sel.by_mask`/`unsel.by_mask`) open the mask dialog
// (`crate::mask_dialog`), which the workspace owns: the table lets them
// bubble up. gpui names the keypad keys apart from the top row (KP_Add
// arrives as key `add`, KP_Subtract as `subtract`), so the keypad keys
// always open the dialog, even during a quick search or filter, while the
// top-row `+`/`-` (`TopRowPlus`/`TopRowMinus`) type into an active quick
// search and open the dialog only when none is running. `ToggleSelection`
// (Space, `sel.toggle_and_size`) also computes the size of a directory
// under the cursor (FR-SEL-02); a Ctrl+click toggles without sizing.
actions!(
    duet_file_table,
    [
        ToggleSelectionAndAdvance,
        ToggleSelection,
        InvertSelection,
        SelectAll,
        DeselectAll,
        SelectSameExtension,
        UnselectSameExtension,
        SelectSameName,
        SelectGroup,
        SelectGroupFlipped,
        UnselectGroup,
        TopRowPlus,
        TopRowMinus,
        ExtendSelectionUp,
        ExtendSelectionDown,
        ExtendSelectionToTop,
        ExtendSelectionToBottom,
        ExtendSelectionPageUp,
        ExtendSelectionPageDown
    ]
);

// T-4.3.1's navigation commands, per `docs/keymap-tc.csv`'s `nav.*` rows
// -- same "plain GPUI action, not routed through duet-commands" shape as
// every other action block above.
//
// `EnterDirectory` covers only `nav.enter_dir`, not plain Enter's real TC
// behaviour (`nav.open_or_enter`, which also opens/executes files under
// the cursor) -- file execution/associations is a separate, larger
// feature, out of scope here. `NavigateHome`'s binding (Alt+Home) is my
// own choice, not a verified TC one -- see that action's handler doc
// comment. `nav.root`'s "root of the active drive" is `/` outright until
// real multi-mount navigation exists. `nav.history_open` (a history
// overlay dialog), `nav.goto_path`/`nav.path_complete` (breadcrumb/path-
// bar editing, T-4.3.4's job), and the directory hotlist/bookmarks
// (T-4.3.5's job, FR-NAV-08's other half) are all deliberately not here.
// T-4.2.5: view modes and the Left/Right keys the grid and tree views
// give a meaning to (`nav.cursor_left_or_collapse` /
// `nav.cursor_right_or_expand`).
actions!(
    duet_file_table,
    [
        ViewFull,
        ViewBrief,
        ViewThumbnails,
        ToggleTree,
        CursorLeft,
        CursorRight
    ]
);

actions!(
    duet_file_table,
    [
        EnterDirectory,
        // Ctrl+PgDn (`archive.enter`): Enter's twin that never launches: a
        // file is entered as an archive whatever its name.
        EnterArchive,
        NavigateParent,
        // Backspace's own action, distinct from `NavigateParent` (bound to
        // Ctrl+PgUp/Alt+Up) -- see `FileTable::handle_backspace`'s doc
        // comment for why Backspace specifically needs to check for an
        // active quick-search session first, and the other two don't.
        NavigateParentBackspace,
        NavigateRoot,
        NavigateHome,
        HistoryBack,
        HistoryForward
    ]
);

// T-4.3.3's quick-search (FR-NAV-13) and quick-filter (FR-NAV-07)
// regimes. Plain printable characters are deliberately *not* bound
// actions here (there is no `KeyBinding` for "any letter") -- they're
// captured by a raw `on_key_down` listener on this view's root `div()`
// in `render()` instead, since GPUI's action-binding system is
// chord-based, not a catch-all for arbitrary text input. `QuickSearchCancel`
// (Escape) and `QuickFilterToggle` (`Ctrl+P`, this codebase's own choice
// -- see `QuickSearchMode`'s doc comment) are the only two regime
// -related *actions*.
actions!(
    duet_file_table,
    [QuickSearchCancel, QuickFilterToggle, Reread]
);

// T-6.1.13 (FR-NAV-10): `panel.branch_view`, TC's Ctrl+B (cm_ShowBranch,
// `docs/keymap-tc.csv`): every file below the current directory in one
// listing -- see `file_table/branch.rs`.
actions!(duet_file_table, [ToggleBranchView]);

// `menu.context` (`docs/keymap-tc.csv`: Shift+F10, the Windows-standard
// equivalent of the Menu/Application key): the row context menu, opened
// from the keyboard on the cursor row. gpui's Linux backend names the
// Menu key `menu` (its xkb keysym name, lowercased -- the same name the
// Windows backend gives VK_APPS), so both keys bind to the one action.
actions!(duet_file_table, [OpenContextMenu]);

// FR-NAV-06's keyboard sorting, `docs/keymap-tc.csv`'s `sort.*` rows (TC
// 11: Ctrl+F3 name, Ctrl+F4 extension, Ctrl+F5 date, Ctrl+F6 size,
// Ctrl+F7 unsorted; the mapping is not hand-verified on TC 11). The
// direction follows [`next_sort`], the header-click rule. Ctrl+F3/F4 are
// taken by "switch to desktop 3/4" on stock KDE and Xfce, which then
// never pass them on; kept by owner decision, design.md Appendix A.3.
actions!(
    duet_file_table,
    [
        SortByName,
        SortByExtension,
        SortByDate,
        SortBySize,
        SortUnsorted
    ]
);

/// Registers [`FileTable`]'s keybindings. Called once from
/// `workspace::run`, before any window opens -- see `bind_workspace_keys`
/// for the identical pattern this mirrors. `Some("FileTable")` scopes
/// every binding to elements tagged with that key context (`FileTable`'s
/// own render root), so they only fire while a file table has focus.
///
/// Keypad keys: gpui's Linux backend names them apart from the top row
/// (`vendor/gpui/src/platform/linux/platform.rs`: a keypad keysym loses
/// its `kp_` prefix, so KP_Add is key `add`, KP_Subtract `subtract`,
/// KP_Multiply `multiply`) and also reports the typed character (`+`) as
/// `key_char`. A binding on the character (`"+"`, `"ctrl-+"`) therefore
/// matches the keypad key too, except with Alt or Shift held:
/// `Keystroke::should_match` drops those two modifiers when it compares
/// `key_char`, so `"alt-+"` never sees Alt+KP_Add. The FR-SEL-03 keys are
/// bound on the keypad names, and registered *after* the top-row `"+"`/
/// `"-"`, so for a keypad press (which matches both) the keypad binding
/// wins. They are scoped `FileTable && !PopupMenu` so the keys do nothing
/// while the row context menu is open.
const SELECTION_KEYS: &str = "FileTable && !PopupMenu";

pub fn bind_file_table_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", CursorUp, Some(SELECTION_KEYS)),
        KeyBinding::new("down", CursorDown, Some(SELECTION_KEYS)),
        KeyBinding::new("home", CursorHome, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-home", CursorHome, Some(SELECTION_KEYS)),
        KeyBinding::new("end", CursorEnd, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-end", CursorEnd, Some(SELECTION_KEYS)),
        KeyBinding::new("pageup", CursorPageUp, Some(SELECTION_KEYS)),
        KeyBinding::new("pagedown", CursorPageDown, Some(SELECTION_KEYS)),
        KeyBinding::new("insert", ToggleSelectionAndAdvance, Some(SELECTION_KEYS)),
        KeyBinding::new("space", ToggleSelection, Some(SELECTION_KEYS)),
        KeyBinding::new("*", InvertSelection, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-+", SelectAll, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl--", DeselectAll, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-add", SelectAll, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-subtract", DeselectAll, Some(SELECTION_KEYS)),
        // FR-SEL-03, TC 11 parity (design.md Appendix A): top row first,
        // keypad after it so the keypad binding wins a keypad press.
        KeyBinding::new("+", TopRowPlus, Some(SELECTION_KEYS)),
        KeyBinding::new("-", TopRowMinus, Some(SELECTION_KEYS)),
        KeyBinding::new("add", SelectGroup, Some(SELECTION_KEYS)),
        KeyBinding::new("shift-add", SelectGroupFlipped, Some(SELECTION_KEYS)),
        KeyBinding::new("subtract", UnselectGroup, Some(SELECTION_KEYS)),
        KeyBinding::new("alt-add", SelectSameExtension, Some(SELECTION_KEYS)),
        KeyBinding::new("alt-subtract", UnselectSameExtension, Some(SELECTION_KEYS)),
        // Duet's own key: TC 11 has no default one (Appendix A.4).
        KeyBinding::new("alt-shift-add", SelectSameName, Some(SELECTION_KEYS)),
        KeyBinding::new("shift-up", ExtendSelectionUp, Some(SELECTION_KEYS)),
        KeyBinding::new("shift-down", ExtendSelectionDown, Some(SELECTION_KEYS)),
        KeyBinding::new("shift-home", ExtendSelectionToTop, Some(SELECTION_KEYS)),
        KeyBinding::new("shift-end", ExtendSelectionToBottom, Some(SELECTION_KEYS)),
        KeyBinding::new("shift-pageup", ExtendSelectionPageUp, Some(SELECTION_KEYS)),
        KeyBinding::new(
            "shift-pagedown",
            ExtendSelectionPageDown,
            Some(SELECTION_KEYS),
        ),
        KeyBinding::new("enter", EnterDirectory, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-pagedown", EnterArchive, Some(SELECTION_KEYS)),
        KeyBinding::new("backspace", NavigateParentBackspace, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-pageup", NavigateParent, Some(SELECTION_KEYS)),
        // Not from docs/keymap-tc.csv (no row binds Alt+Up to anything) --
        // added on request as a third, common-convention way to go up,
        // alongside the two TC-verified ones above.
        KeyBinding::new("alt-up", NavigateParent, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-\\", NavigateRoot, Some(SELECTION_KEYS)),
        KeyBinding::new("alt-home", NavigateHome, Some(SELECTION_KEYS)),
        KeyBinding::new("alt-left", HistoryBack, Some(SELECTION_KEYS)),
        KeyBinding::new("alt-right", HistoryForward, Some(SELECTION_KEYS)),
        KeyBinding::new("escape", QuickSearchCancel, Some(SELECTION_KEYS)),
        // `panel.reread` (docs/keymap-tc.csv rows 14-15, TC's F2 and
        // Ctrl+R): rereads the listing, keeping the selection (FR-SEL-04).
        KeyBinding::new("f2", Reread, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-r", Reread, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-p", QuickFilterToggle, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-b", ToggleBranchView, Some(SELECTION_KEYS)),
        // T-4.2.5 view modes (`view.mode_*` in docs/keymap-tc.csv; Ctrl+3
        // is TC's Wide view, which FR-NAV-04 doesn't list -- Thumbnails
        // takes the slot, see task.md's deviation note) and the tree
        // toggle (`panel.toggle_tree`).
        KeyBinding::new("ctrl-1", ViewBrief, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-2", ViewFull, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-3", ViewThumbnails, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-f10", ToggleTree, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-f3", SortByName, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-f4", SortByExtension, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-f5", SortByDate, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-f6", SortBySize, Some(SELECTION_KEYS)),
        KeyBinding::new("ctrl-f7", SortUnsorted, Some(SELECTION_KEYS)),
        KeyBinding::new("left", CursorLeft, Some(SELECTION_KEYS)),
        KeyBinding::new("right", CursorRight, Some(SELECTION_KEYS)),
        // Not while a row menu is open: the menu is drawn inside the
        // table, so its keys would otherwise reopen it over itself.
        KeyBinding::new("shift-f10", OpenContextMenu, Some(SELECTION_KEYS)),
        KeyBinding::new("menu", OpenContextMenu, Some(SELECTION_KEYS)),
    ]);
}

/// The real virtualised directory-table view: a thin `Render` wrapper
/// around `duet_widgets::table::TableState<FileTableDelegate>`, populated
/// from a real local directory listing via the core Tokio runtime --
/// design.md §8.2's "main thread does no I/O, ever".
pub struct FileTable {
    state: Entity<TableState<FileTableDelegate>>,
    focus_handle: FocusHandle,
    /// Where this panel is -- `navigate_to` (T-4.3.1) is the only thing
    /// that changes it after construction.
    location: PanelLocation,
    /// The volume's free/total space as of the last successful query
    /// (T-4.2.7's free-space indicator), or `None` until
    /// `spawn_volume_stats_load` finishes at least once. Refreshed
    /// whenever `location` changes -- there's no mount-change *event*
    /// to react to yet (no filesystem-watcher-driven mount table exists),
    /// so "the directory changed" is the practical proxy for "the volume
    /// might have changed" until real multi-mount navigation lands.
    volume_stats: Option<duet_vfs::VolumeStats>,
    /// Retained (rather than only ever borrowed transiently through
    /// `new`) so `navigate_to` (T-4.3.1) can re-spawn a directory listing
    /// and a volume-stats query later, not just once at construction.
    tokio_handle: tokio::runtime::Handle,
    /// Per-panel directory history (FR-NAV-08), browser-style: `navigate_to`
    /// pushes the *previous* directory here and clears `history_forward`
    /// on every ordinary navigation (entering a directory, going to the
    /// parent/root/home); `history_back`/`history_forward` themselves move
    /// between the two stacks without disturbing either past that.
    history_back: Vec<Visited>,
    history_forward: Vec<Visited>,
    /// The archive this tab stands in, kept open while it does (and only
    /// then). `None` on disk, and while a new tab opens its archive.
    mount: Option<duet_vfs::MountLease>,
    /// An archive being opened for this tab.
    opening: Option<archive::Opening>,
    /// Counts openings started and given up, so that one that finishes
    /// late decides nothing.
    opening_seq: u64,
    /// What the archive the tab is in was on disk when it was opened.
    archive_stamp: ArchiveStamp,
    /// When [`Self::tell_still_reading`] was last asked.
    told_reading: Option<Instant>,
    /// The archive's file changed and could not be read again: the listing
    /// is of the old version.
    archive_stale: bool,
    /// T-4.3.2's tab lock (`tab.lock`, *without* `tab.lock_dir_change`):
    /// when `Some`, `navigate_to` hands off to this callback instead of
    /// navigating in place -- see `navigate_to`'s doc comment. `None` for
    /// an unlocked tab (the default for every tab, and the only state a
    /// bare `FileTable` constructed outside a `Panel` -- e.g. in a test --
    /// ever has). Set via [`Self::set_locked_navigation`] by `Panel`,
    /// which owns the actual lock flags this reduces to a single "redirect
    /// or don't" callback; this module deliberately has no `Panel`/tab
    /// concept of its own, matching every other crate-internal boundary in
    /// this codebase (a `FileTable` must remain meaningful standalone).
    locked_navigation: Option<LockedNavigationHandler>,
    /// FR-NAV-03: the locked directory of a tab locked with directory
    /// changes allowed, set by `Panel` ([`Self::set_lock_root`]). `Ctrl+\`
    /// (`nav.root`) goes there instead of to `/`, as TC's "\" does on
    /// such a tab. `None` on every other tab.
    lock_root: Option<PanelLocation>,
    /// FR-NAV-13's idle-timeout duration (`settings.toml`'s
    /// `navigation.quick_search_idle_timeout_ms`, default 1200ms) -- read
    /// once from settings, same as `mouse_mode`/`quick_search_default_mode`.
    /// Lives here rather than on `FileTableDelegate` since only the
    /// idle-timer `cx.spawn` (this struct's own job, not rendering) reads
    /// it.
    quick_search_idle_timeout: Duration,
    /// T-4.2.5: how the listing is drawn -- see `view_mode.rs`.
    view_mode: ViewMode,
    /// The list mode to come back to when leaving `Tree`.
    list_mode: ViewMode,
    /// The table body's measured size (the canvas in `render`), which the
    /// Brief and Thumbnails layouts and the tree's paging need.
    viewport: Size<Pixels>,
    /// Where that canvas sits in the window -- the keyboard menu's
    /// fallback anchor ([`keyboard_menu_anchor`]).
    viewport_origin: gpui::Point<Pixels>,
    /// The row context menu opened from the keyboard (Shift+F10, Menu),
    /// while it is open -- see [`Self::open_context_menu`]. The
    /// subscription closes it when the menu dismisses itself.
    keyboard_menu: Option<KeyboardMenu>,
    thumb_scroll: UniformListScrollHandle,
    brief_scroll: ScrollHandle,
    /// The Tree view, created on first use.
    tree: Option<Entity<TreeView>>,
    /// The cursor display row the grid views last scrolled to -- see
    /// [`Self::scroll_grid_to_cursor`].
    grid_scrolled_cursor: Option<Option<usize>>,
    /// T-5.3.3: the `CutMarks` generation and directory the delegate's
    /// cut-name set was last synced for, and whether the listing was a
    /// fed one (T-5.3.7) -- see `render`.
    cut_sync: (u64, PanelLocation, bool),
    /// T-5.3.7: set while this tab shows a fed search result set instead
    /// of `location`'s own listing -- see [`FedListing`].
    fed: Option<FedListing>,
    /// T-6.1.13: the branch view's walk, while this tab shows one (with
    /// `fed` set to [`FedKind::Branch`]). Dropping it stops the walk.
    branch: Option<branch::BranchWalk>,
    /// `navigation.branch_view_show_hidden` (FR-NAV-10).
    branch_show_hidden: bool,
    /// `navigation.branch_view_cross_filesystems`: whether the walk
    /// enters mount points.
    branch_cross_filesystems: bool,
    /// `navigation.branch_view_max_entries`: where a branch view stops.
    branch_max_entries: u64,
    /// FR-SEL-02: this panel's directory-size worker, started by the
    /// first Space on a directory. One per panel, walking one directory at
    /// a time in the order Space asked for them, as TC does. The walks in
    /// flight and their cancel tokens live on the delegate
    /// (`FileTableDelegate::dir_size_pending`). Not `DirSizeService`'s
    /// cache: nothing feeds it watch events yet, and a top directory's
    /// `(dev, ino, mtime)` does not change when a file deep inside it
    /// grows, so Space always walks afresh, as TC does.
    dir_size_queue: Option<DirSizeQueue>,
    /// T-3.2.5: following changes other programs make to `location`.
    live: LiveState,
    /// `location` could not be listed, so there are no rows: the
    /// footer's word on it, until a listing succeeds.
    unlisted: Option<&'static str>,
    /// No program is started before the user saw the files of the folder the
    /// tab went to, nor by the second half of the press that started one.
    /// (Going into folders does not wait.)
    launch_pause: Pause,
}

/// A tab's live refresh (T-3.2.5, `panels.auto_refresh`): see
/// `live_refresh.rs` for the watch and the throttle, and
/// [`FileTable::set_visible`] for when a tab watches.
#[derive(Default)]
struct LiveState {
    /// `panels.auto_refresh`.
    enabled: bool,
    /// Whether this is the tab its panel shows ([`FileTable::set_visible`]).
    visible: bool,
    /// The panel's watch (`Panel` hands it to each of its tabs); only the
    /// visible tab points it.
    panel_watch: Option<PanelWatch>,
    /// What this tab asked the watch for: the directory and, once the
    /// watch reported it in place, `Some(polling)`. `None` while it does
    /// not watch (hidden, disabled, a fed listing, unreadable).
    watching: Option<(PathBuf, Option<bool>)>,
    throttle: RefreshThrottle,
    changes: PendingChanges,
    /// The listing generation of the reread (live or F2) being read, if any.
    in_flight: Option<u64>,
    /// What the listing shown was, and of which directory: recorded off
    /// the UI thread by every load; checked against the disk when the
    /// watch is in place, and in full when the tab is shown again.
    listing: Option<(PathBuf, ListingSnap)>,
    /// The watch reported `Ready` (with this sequence number) while a
    /// listing was loading: check once it lands.
    pending_ready: Option<u64>,
    /// The next `Ready` check compares the whole listing with the disk:
    /// the tab was hidden, and anything may have happened meanwhile.
    full_check: bool,
    /// The watch reported a change of the watched directory itself (it
    /// was removed, renamed or replaced): once a reread finds a directory
    /// there again, the watch is pointed at that one.
    rewatch: bool,
    /// `(dev, ino)` of the directory the watch is on, from its `Ready`. A
    /// listing of a different one means the directory was replaced --
    /// which inotify does not report while anything (a shell's working
    /// directory) still holds the old one -- and the watch is re-pointed.
    watched_id: Option<(u64, u64)>,
    /// The directory found unreadable or unreachable; not watched again
    /// until the tab navigates.
    denied: Option<PathBuf>,
    /// The directory whose rows are shown as they were: reading it again
    /// failed (an I/O error, a mount gone bad, permission taken away).
    /// The footer says so until a listing of it succeeds or the tab
    /// navigates, and the notice is given once per spell.
    stale: Option<PathBuf>,
    /// The vanished directory being walked up from, if any.
    relocating: Option<PathBuf>,
    /// When the free-space figure was last refreshed by a live reread.
    volume_refreshed: Option<Instant>,
    /// The window, for the notices live refresh shows.
    window: Option<AnyWindowHandle>,
    /// Live rereads started -- for the debug log and the tests.
    rereads: u64,
    /// When each live reread started (executor clock).
    #[cfg(test)]
    reread_times: Vec<Instant>,
    /// The last notice live refresh showed.
    #[cfg(test)]
    last_notice: Option<String>,
    #[cfg(test)]
    last_kind: Option<Notice>,
    /// Failures of the shown folder's listing or watch handled so far
    /// ([`FileTable::listing_failed`]), said or not.
    #[cfg(test)]
    failures_handled: u64,
}

/// T-5.3.7's "feed to panel": a tab showing search results. Each entry is
/// named by its path *relative to* `location` (the search root), e.g.
/// `src/main.rs`, so every `location.join(name)` in this crate -- F5/F6/
/// F8, Enter, F3, Ctrl+Q, the clipboard, "Open With", Shift+F6 -- resolves
/// a fed entry exactly as it resolves a listed one, with no second code
/// path. What differs is only what would re-list the directory:
///
/// - a reread (Ctrl+R, or the refresh after a finished job) re-stats the
///   fed entries in place, dropping the ones that are gone, instead of
///   replacing them with `location`'s listing ([`FileTable::reread_current_dir`]);
/// - `..`/Backspace return to `location`'s own listing rather than its
///   parent (Total Commander's behaviour), and any other navigation leaves
///   the fed listing the ordinary way ([`FileTable::navigate_to`]).
///
/// T-6.1.13's branch view (Ctrl+B) is a fed listing too, of every file
/// below `location`, streamed in by a walk ([`FedKind::Branch`]); see
/// `file_table/branch.rs`.
#[derive(Debug, Clone)]
pub(crate) struct FedListing {
    /// What the panel header says the listing is, e.g. `*.rs` or
    /// `*.rs containing "todo"`. Empty for a branch view.
    pub(crate) label: String,
    pub(crate) kind: FedKind,
}

/// The rows of a [`FedListing`], sorted by `sort`. For many of them this
/// takes too long for the UI thread.
pub(crate) fn fed_model<'a>(
    entries: impl Iterator<Item = (String, &'a duet_types::Metadata)>,
    sort: SortOptions,
) -> DirectoryModel {
    let mut model = DirectoryModel::new();
    for (name, metadata) in entries {
        model.entries_mut().push(&name, metadata);
    }
    model.set_sort_options(sort);
    model
}

/// What a [`FedListing`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FedKind {
    /// Search results fed to the panel (T-5.3.7).
    Search,
    /// The branch view (T-6.1.13): every file below `location`.
    Branch,
}

/// A place in a tab's history.
#[derive(Debug, Clone)]
struct Visited {
    place: PanelLocation,
    /// The entry the cursor was on when the tab left it.
    cursor: Option<String>,
    /// Which file that was, and what the user had not chosen about it.
    unchosen: Unchosen,
}

impl Visited {
    /// The cursor for the folder's own listing, after search results or a
    /// branch view of it.
    fn back(self) -> NextCursor {
        match self.cursor {
            Some(name) => NextCursor::Named(vec![name], self.unchosen),
            None => NextCursor::Parent,
        }
    }
}

/// What a navigation does to the tab's history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum History {
    /// An ordinary step: the place left goes onto the back history and the
    /// forward one is cleared, browser-style.
    Push,
    /// Not a step (a toggle in place, a place that vanished).
    Keep,
    /// To the last entry of the back history.
    Back,
    /// To the last entry of the forward history.
    Forward,
}

/// `dir` is where the locked tab's navigation attempt was headed;
/// `Rc`, not `Box`, because [`FileTable::navigate_to`] clones it out of
/// `self` before calling it (so the call itself doesn't hold `self`
/// borrowed) -- a `Box` can't be cheaply cloned, an `Rc` can.
pub(crate) type LockedNavigationHandler = Rc<dyn Fn(PanelLocation, &mut Window, &mut App)>;

/// T-4.3.8's middle-click "open in a new tab" gesture (this codebase's
/// own reasonable default -- `design.md` gives no guidance on this
/// specific mouse gesture, flagged as such in the PR). Takes the clicked
/// entry's *name*, not a full `PathBuf` like [`LockedNavigationHandler`]
/// -- `FileTableDelegate` (where the click is actually detected, inside
/// `render_tr`) deliberately doesn't know `location` (see
/// `has_parent_row`'s doc comment), so `Panel::add_tab_entry`'s handler
/// resolves the name against the table's *current* `location` itself,
/// read fresh at click time through a captured `WeakEntity<FileTable>`
/// -- not whatever directory the tab happened to be showing when the
/// handler was first installed.
pub(crate) type NewTabHandler = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// Fired by [`FileTable::navigate_to`] once `location` actually changes
/// -- deliberately *not* fired by ordinary cursor movement, selection, or
/// sort/loading-state changes, all of which also call `cx.notify()` for
/// their own reasons but don't represent "this tab is now showing a
/// different directory." T-4.3.2's `Panel` (the per-side tab container)
/// subscribes to exactly this event per tab so it knows when to
/// eagerly persist `session.json` -- without a narrowly-scoped event to
/// key off, the only alternative would be re-persisting on every
/// keystroke that moves the cursor, which is wasteful I/O for a change
/// this frequent. Cursor position and sort *are* part of what gets
/// persisted (T-4.3.7), just not through this event -- `workspace.rs`'s
/// periodic save (`SESSION_PERIODIC_SAVE_INTERVAL`) covers those instead,
/// deliberately eventually-consistent rather than instrumenting every
/// cursor-moving/sort-changing call site individually.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTableEvent {
    DirectoryChanged,
    /// T-4.2.5: the tab switched view mode -- persisted per tab in
    /// `session.json` exactly like a directory change.
    ViewModeChanged,
    /// FR-NAV-03: the locked directory of a tab locked with directory
    /// changes allowed (`lock_root`) vanished while the tab showed it,
    /// and the walk up moved it ([`FileTable::lock_root`]); `Panel` moves
    /// the tab's lock base.
    LockRootMoved,
}

impl EventEmitter<FileTableEvent> for FileTable {}

/// What a freshly-created tab seeds its very first directory load with,
/// beyond the directory itself -- T-4.3.7's session-restore inputs (a
/// `Panel` reconstructing tabs from `session.json`) and the closely
/// related "sort persists across ordinary navigation, not just
/// restarts" fix ([`FileTable::navigate_to`] reads the *current* sort
/// back out of this same shape rather than resetting to the default on
/// every directory change). `Default`'s `sort: (SortColumn::Name, true)`
/// matches `duet_index::SortOptions::default()`; `cursor_name: None`
/// simply means "land on row 0", [`FileTableDelegate::set_model`]'s own
/// default when there's no specific entry to restore onto.
#[derive(Clone)]
pub(crate) struct TabRestore {
    pub cursor_name: Option<String>,
    /// Whether the user had put the cursor there.
    pub unchosen: Unchosen,
    /// `cursor_name` is what a search found ([`NextCursor::Found`]).
    pub found: bool,
    pub sort: (SortColumn, bool),
    /// T-4.2.5: the view mode to open in.
    pub view: ViewMode,
}

impl Default for TabRestore {
    fn default() -> Self {
        Self {
            cursor_name: None,
            unchosen: Unchosen::default(),
            found: false,
            sort: (SortColumn::Name, true),
            view: ViewMode::Full,
        }
    }
}

impl TabRestore {
    fn next_cursor(&self) -> NextCursor {
        match &self.cursor_name {
            Some(name) if self.found => NextCursor::Found(name.clone()),
            name => NextCursor::restored(name.clone(), self.unchosen.clone()),
        }
    }
}

/// FR-SEL-06: which mouse gesture selects a row -- `windows` (plain
/// left-click selects, matching Explorer) or `norton` (plain left-click
/// only moves the cursor; right-click both toggles selection and shows
/// the context menu, TC's own "Norton Commander" convention), or `none`
/// (mouse never changes selection at all, only the keyboard does).
/// Shift+click/Ctrl+click range/toggle-select and double-click-to-enter
/// behave identically in every mode -- only the *plain*, unmodified
/// click's effect on selection depends on this (T-4.3.8).
///
/// Read once from `settings.toml`'s `[selection] mouse_mode`
/// (`duet_config::settings::Selection::mouse_mode`) by
/// `workspace::file_table_settings` and threaded down through
/// `Panel`/`FileTable::new` to every `FileTableDelegate` in the
/// workspace -- there is no live-reload path yet (same as
/// `splitter_ratio`'s initial value), so this is fixed for the process's
/// lifetime once read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum MouseMode {
    #[default]
    Windows,
    Norton,
    None,
}

impl MouseMode {
    /// Parses `settings.toml`'s raw `mouse_mode` string. An unrecognized
    /// value (a hand-edited file, or one written by a newer build) falls
    /// back to `Windows` -- `Settings::default()`'s own documented
    /// default -- logged once rather than failing startup, same
    /// tolerance-over-strictness policy `duet-config`'s `#[serde(default)]`
    /// fields already apply throughout.
    pub(crate) fn from_settings_str(value: &str) -> Self {
        match value {
            "windows" => Self::Windows,
            "norton" => Self::Norton,
            "none" => Self::None,
            other => {
                tracing::warn!(
                    target: "duet_ui::file_table",
                    "unknown selection.mouse_mode {other:?}, defaulting to windows"
                );
                Self::Windows
            }
        }
    }
}

/// FR-NAV-07/FR-NAV-13: the two regimes a quick-search session can be in.
/// `Jump` moves the cursor to the best fuzzy match on every keystroke
/// (fuzzy *subsequence*, not prefix, matching per FR-NAV-13); `Filter`
/// hides non-matching rows instead of moving the cursor
/// (`FilterSpec::quick_filter`'s existing case-insensitive substring
/// match, not fuzzy -- neither FR-NAV-07 nor FR-NAV-13 requires filter
/// mode to be fuzzy, and reusing `FilterSpec` as-is needs no
/// `duet_index` changes at all).
///
/// Which one *plain* typing starts is `settings.toml`'s own
/// `navigation.quick_search_mode`; `Ctrl+P` (`QuickFilterToggle`)
/// explicitly switches the *active* session between the two regardless
/// of that default, preserving the query buffer across the switch --
/// this codebase's own resolution (in direct consultation, not a
/// TC-verified convention) of FR-NAV-07's underspecified "a
/// modifier-prefixed mode filters the panel instead of jumping": Shift
/// can't be the modifier (queries need uppercase letters), and
/// `docs/keymap-tc.csv`'s own guess at a chord is tagged "uncertain"
/// confidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum QuickSearchMode {
    #[default]
    Jump,
    Filter,
}

impl QuickSearchMode {
    /// Parses `settings.toml`'s raw `navigation.quick_search_mode`
    /// string. Same tolerance-over-strictness policy as
    /// [`MouseMode::from_settings_str`].
    pub(crate) fn from_settings_str(value: &str) -> Self {
        match value {
            "jump" => Self::Jump,
            "filter" => Self::Filter,
            other => {
                tracing::warn!(
                    target: "duet_ui::file_table",
                    "unknown navigation.quick_search_mode {other:?}, defaulting to jump"
                );
                Self::Jump
            }
        }
    }

    /// `Ctrl+P`'s effect on an already-active (or about-to-start) session.
    fn toggled(self) -> Self {
        match self {
            Self::Jump => Self::Filter,
            Self::Filter => Self::Jump,
        }
    }
}

/// `Jump` mode's current best match -- what the indicator ("find: rmr
/// (2/5)") and the matched row's character-highlighting both read. Only
/// ever `Some` on a [`QuickSearchState`] whose `mode` is `Jump`.
#[derive(Debug, Clone)]
struct JumpMatch {
    /// 1-based rank among every entry that matched at all, ordered by
    /// score (descending), ties broken by distance from the cursor's row
    /// *before this keystroke* (ascending) -- FR-NAV-13's literal
    /// tiebreak rule ("entries physically nearer the current cursor row
    /// breaking ties in favour of the smaller visual jump").
    ordinal: usize,
    total: usize,
    /// The matched entry's *model*-row index (`model.order()` space, not
    /// display-row) -- `render_tr`/`render_td` translate as needed, same
    /// as every other model-row-space field on this delegate.
    model_row: usize,
    /// Character indices into the entry's name that `nucleo_matcher`
    /// scored as part of the match, sorted and deduplicated (raw
    /// `Pattern::indices` output isn't -- see that method's own doc
    /// comment) -- what `render_td` highlights in the Name cell.
    indices: Vec<u32>,
}

/// Transient per-tab quick-search/quick-filter session state (design.md
/// §9.2: "A small piece of transient state on the tab... not part of
/// `DirectoryModel` itself since it's UI-session state, not data").
/// [`FileTableDelegate::quick_search`] is `None` whenever no regime is
/// active -- the common case; the whole struct is dropped (not reset
/// field-by-field) on every exit condition (Escape, idle timeout,
/// jump-mode cursor movement, focus loss), which is also what clears
/// `DirectoryModel`'s filter back to `None` in `Filter` mode -- see
/// `FileTable`'s `exit_quick_search`.
#[derive(Debug, Clone)]
struct QuickSearchState {
    mode: QuickSearchMode,
    /// Characters typed so far this session.
    query: String,
    /// Bumped on every keystroke and on regime start; the idle-timeout
    /// timer captures the generation it was scheduled for and no-ops if
    /// it's since changed, so a stale timer from an earlier keystroke can
    /// never cancel a session a newer keystroke kept alive.
    generation: u64,
    /// `Jump` mode's current best match, `None` if the query currently
    /// matches nothing. Always `None` while `mode` is `Filter`.
    jump_match: Option<JumpMatch>,
    /// How many entries match in `Filter` mode, without the folders it
    /// shows all the same. Always `None` while `mode` is `Jump`.
    filter_match_count: Option<usize>,
    /// Where the cursor was before the filter moved it
    /// ([`FileTableDelegate::leave_quick_search`]); `None` once the user
    /// has put it somewhere.
    before: Option<targets::Before>,
}

/// `settings.toml` values read once by `Workspace::new` and passed down
/// unchanged to every `FileTable` a `Panel` creates -- bundled together
/// (rather than three more `FileTable::new` parameters, which would push
/// it well past a readable arg count) since they're always read/threaded
/// as a group and share the same "no live-reload path yet" story.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FileTableSettings {
    pub(crate) mouse_mode: MouseMode,
    pub(crate) quick_search_default_mode: QuickSearchMode,
    pub(crate) quick_search_idle_timeout: Duration,
    /// T-4.2.5: `panels.default_view`, the mode a tab opens in when its
    /// session has none (or `remember_view_per_tab` is off).
    pub(crate) default_view: ViewMode,
    /// `panels.remember_view_per_tab`: whether a restored tab keeps the
    /// mode it was closed in.
    pub(crate) remember_view_per_tab: bool,
    /// T-6.1.13: `navigation.branch_view_show_hidden`, whether the branch
    /// view lists dot-files and descends into dot-directories.
    pub(crate) branch_show_hidden: bool,
    /// T-6.1.13: `navigation.branch_view_cross_filesystems`.
    pub(crate) branch_cross_filesystems: bool,
    /// T-6.1.13: `navigation.branch_view_max_entries`.
    pub(crate) branch_max_entries: u64,
    /// T-3.2.5: `panels.auto_refresh`, whether the visible tab follows
    /// changes other programs make to its directory.
    pub(crate) auto_refresh: bool,
}

/// FR-NAV-06: `settings.toml`'s `panels.sort_directories_first`,
/// `panels.natural_sort` and `panels.case_sensitive_sort`, the part of a
/// table's sort that is a preference rather than per-tab state (the
/// column and direction are the tab's, and persist in `session.json`).
///
/// A GPUI global: [`SortPrefs::install`] puts the defaults in at startup,
/// reads the file on the core runtime and watches it for edits; each
/// `Panel` observes the global and re-sorts its visible tab when it
/// changes (hidden tabs catch up when shown), and every directory load
/// reads it when it sorts. Before the first read
/// lands (or in a test that never installs it) the defaults apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SortPrefs {
    pub(crate) dirs_first: bool,
    pub(crate) natural: bool,
    pub(crate) case_sensitive: bool,
}

impl gpui::Global for SortPrefs {}

impl Default for SortPrefs {
    fn default() -> Self {
        Self::of(SortOptions::default())
    }
}

impl SortPrefs {
    /// The preference part of `options`.
    pub(crate) fn of(options: SortOptions) -> Self {
        SortPrefs {
            dirs_first: options.dirs_first,
            natural: options.natural,
            case_sensitive: options.case_sensitive,
        }
    }

    fn from_settings(settings: &duet_config::Settings) -> Self {
        SortPrefs {
            dirs_first: settings.panels.sort_directories_first,
            natural: settings.panels.natural_sort,
            case_sensitive: settings.panels.case_sensitive_sort,
        }
    }

    /// The installed preferences, or the defaults when none are.
    pub(crate) fn current(cx: &App) -> Self {
        cx.try_global::<Self>().copied().unwrap_or_default()
    }

    /// These preferences with a tab's own column and direction.
    pub(crate) fn options(self, column: SortColumn, ascending: bool) -> SortOptions {
        SortOptions {
            column,
            ascending,
            dirs_first: self.dirs_first,
            natural: self.natural,
            case_sensitive: self.case_sensitive,
        }
    }

    /// [`Self::install_from`] for the real `settings.toml`, with the
    /// watcher kept in a process-lifetime static: it is never dropped, so
    /// quitting does not wait for the watch thread to notice a stop flag
    /// (`ConfigWatcher`'s drop joins it, up to its 200 ms poll).
    pub(crate) fn install(cx: &mut App, tokio_handle: &tokio::runtime::Handle) {
        static WATCHER: OnceLock<std::sync::Mutex<duet_config::ConfigWatcher>> = OnceLock::new();
        let path = duet_config::paths::settings_path().ok();
        Self::install_from(cx, tokio_handle, path, |watcher| {
            let _ = WATCHER.set(std::sync::Mutex::new(watcher));
        });
    }

    /// Installs the defaults, then, on the core runtime's blocking pool
    /// (the UI thread does no I/O): creates `path`'s directory if needed
    /// (`duet_config::watch` watches the directory, so the file may be
    /// created later), starts a `duet_config::watch` on `path`, and only
    /// then reads it, so an edit made during startup is not missed. The
    /// watcher goes to `keep`. The first read and every later edit
    /// arrive over a channel; the global is replaced only when the three
    /// values actually changed, so Duet's own writes to the file
    /// (splitter ratio, column layout) do not re-sort anything. A missing
    /// file keeps the defaults; a malformed edit keeps the values in
    /// effect, and a notice says so ([`SettingsNotice`]).
    pub(crate) fn install_from(
        cx: &mut App,
        tokio_handle: &tokio::runtime::Handle,
        path: Option<PathBuf>,
        keep: impl FnOnce(duet_config::ConfigWatcher) + Send + 'static,
    ) {
        cx.set_global(Self::default());
        let Some(path) = path else {
            return;
        };
        // Whether it is the first read, and what it gave.
        type Read = (bool, Result<SortPrefs, duet_config::ConfigError>);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Read>();
        let of = path.clone();
        tokio_handle.spawn_blocking(move || {
            if let Some(dir) = path.parent()
                && let Err(err) = std::fs::create_dir_all(dir)
            {
                tracing::warn!(
                    target: "duet_ui::file_table",
                    dir = %dir.display(),
                    "could not create the config directory: {err}"
                );
            }
            let (on_change, on_error) = (tx.clone(), tx.clone());
            let watched = duet_config::watch::<duet_config::Settings>(
                path.clone(),
                duet_config::MigrationRegistry::settings(),
                duet_config::settings::SETTINGS_SCHEMA_VERSION,
                move |settings| {
                    let _ = on_change.send((false, Ok(Self::from_settings(&settings))));
                },
                move |err| {
                    tracing::warn!(
                        target: "duet_ui::file_table",
                        "settings.toml reload failed, sort settings unchanged: {err}"
                    );
                    let _ = on_error.send((false, Err(err)));
                },
            );
            match watched {
                Ok(watcher) => keep(watcher),
                Err(err) => tracing::warn!(
                    target: "duet_ui::file_table",
                    "sort settings will not follow edits to settings.toml: {err}"
                ),
            }
            let read = duet_config::settings::load(&path).and_then(|file| file.typed());
            if let Err(err) = &read {
                tracing::info!(
                    target: "duet_ui::file_table",
                    "using default sort settings (settings.toml not loaded: {err})"
                );
            }
            let _ = tx.send((true, read.map(|settings| Self::from_settings(&settings))));
        });
        cx.spawn(async move |cx| {
            while let Some((first, read)) = rx.recv().await {
                let applied = cx.update(|cx| {
                    SettingsNotice::was_read(&of, first, read.as_ref().err(), cx);
                    if let Ok(prefs) = read
                        && Self::current(cx) != prefs
                    {
                        cx.set_global(prefs);
                    }
                });
                if applied.is_err() {
                    break;
                }
            }
        })
        .detach();
    }
}

impl FileTable {
    /// Starts listing `dir` in the background and returns immediately with
    /// an empty, `loading` table -- `spawn_directory_load` populates it
    /// once the listing completes. Also starts a separate, independent
    /// background query for the volume's free/total space
    /// (`spawn_volume_stats_load`) -- kept as two separate background
    /// tasks rather than one combined round-trip so a slow `statvfs` (an
    /// unusual but possible stall on some remote-backed or heavily
    /// loaded filesystems) can never delay the directory listing itself
    /// from appearing.
    ///
    /// `width_seed`: see `FileTableDelegate::responsive_seed`'s doc
    /// comment -- `Some((widths, available))` from an already-measured
    /// sibling tab in the same `Panel` skips this table's first-frame
    /// narrow-column flash; `None` (a brand-new panel, nothing to copy
    /// from yet) falls back to the ordinary narrow-then-corrects default.
    ///
    /// `restore`: see [`TabRestore`] -- applied to this table's very
    /// first directory load only (subsequent navigation reads sort back
    /// out of the live model instead, per `navigate_to`'s doc comment).
    ///
    /// `mouse_mode`: FR-SEL-06, see [`MouseMode`]'s doc comment -- read
    /// once from `settings.toml` by `workspace::file_table_settings` and
    /// passed down unchanged from every tab-creating call in `Panel`.
    ///
    /// `pub(crate)`, not `pub`: only `Panel::add_tab_entry` ever
    /// constructs a `FileTable` now (T-4.3.2 made `Panel` the sole owner
    /// of tab lifecycle) -- taking `TabRestore` (itself `pub(crate)`) as
    /// a parameter here would otherwise leak a private type through a
    /// public signature.
    // Eight parameters: T-4.2.4 added the shared layout store to an already
    // full signature. Every one is a distinct per-tab input `Panel` really
    // has to supply; bundling them into a struct would just move the same
    // eight names one level down.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        location: PanelLocation,
        tokio_handle: tokio::runtime::Handle,
        width_seed: Option<f32>,
        layout_store: Entity<ColumnLayoutStore>,
        restore: TabRestore,
        settings: FileTableSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_view = restore.view;
        let mut delegate = FileTableDelegate::new(DirectoryModel::new());
        delegate.set_layout_store(layout_store.downgrade());
        delegate.apply_layout(layout_store.read(cx).full().clone());
        if let Some(available) = width_seed {
            delegate.seed_available_width(available);
        }
        delegate.set_mouse_mode(settings.mouse_mode);
        delegate.set_icon_tables(cx.try_global::<IconCache>().and_then(IconCache::tables));
        delegate.set_quick_search_default_mode(settings.quick_search_default_mode);
        let focus_handle = cx.focus_handle();
        delegate.set_table_focus(focus_handle.clone());
        let first_cursor = restore.next_cursor();
        delegate.next_cursor = first_cursor.clone();
        let state = cx.new(|cx| TableState::new(delegate, window, cx));
        // T-4.2.4: follow the shared layout. `apply_layout` is a no-op for
        // the echo of this table's own publish (same layout already
        // adopted), so only *other* tables' changes cost a `refresh()`.
        cx.observe(&layout_store, |this, store, cx| {
            let layout = store.read(cx).full().clone();
            this.state.update(cx, |state, cx| {
                if state.delegate_mut().apply_layout(layout) {
                    state.refresh(cx);
                }
            });
        })
        .detach();
        let first_sort = restore.sort;
        match &location {
            PanelLocation::Local(dir) => {
                load_folder(dir, &tokio_handle, &state, first_sort, 0, cx);
            }
            PanelLocation::Virtual(_) => state.update(cx, |state, cx| {
                let options = SortPrefs::current(cx).options(first_sort.0, first_sort.1);
                state.delegate_mut().model_mut().set_sort_options(options);
            }),
        }

        // `duet_widgets::table::TableState` has its own built-in
        // click-to-select row/column tracking (`selected_row`/
        // `selected_col`, set by an unconditional `on_click` handler
        // baked into the widget itself -- `on_row_left_click` calls
        // `set_selected_row` with no gate, confirmed by reading
        // `gpui-component-0.5.1/src/table/state.rs`), completely separate
        // from `FileTableDelegate::cursor_row`/`model.selection()`. Left
        // alone, a click paints its own persistent highlight
        // (`table_active`) on top of this delegate's own cursor/selection
        // rendering -- a confusing "second cursor" -- so every event still
        // clears it straight back out, same as before T-4.3.8: real
        // click-driven cursor movement is [`FileTable::handle_left_click`]
        // now, reading `event`/`window.modifiers()` itself rather than
        // anything `TableState` tracked.
        //
        // `subscribe_in`, not `subscribe`: `DoubleClickedRow` needs
        // `window` (`enter_cursor_directory` navigates), and unlike the
        // cross-entity callbacks this module documents elsewhere
        // (`locked_navigation`, stored and invoked far later with no
        // `window` of its own), this one runs synchronously inside
        // `TableState`'s own event emission -- `window` is simply
        // threaded straight through, no `Window::spawn` dance needed.
        cx.subscribe_in(
            &state,
            window,
            |this, state, event, window, cx| match event {
                TableEvent::SelectRow(row_ix) => {
                    let row_ix = *row_ix;
                    state.update(cx, |state, cx| state.clear_selection(cx));
                    this.handle_left_click(row_ix, window.modifiers(), cx);
                }
                TableEvent::DoubleClickedRow(row_ix) => {
                    this.move_cursor_to(*row_ix, cx);
                    this.enter_cursor_directory(window, cx);
                }
                TableEvent::SelectColumn(_) => {
                    state.update(cx, |state, cx| state.clear_selection(cx));
                }
                TableEvent::ColumnWidthsChanged(widths) => {
                    // T-4.2.4 drag-resize: emitted once, on mouse-up.
                    let widths: Vec<f32> = widths.iter().map(|w| f32::from(*w)).collect();
                    state.update(cx, |state, cx| {
                        state.delegate_mut().record_column_widths(&widths, cx);
                    });
                }
                TableEvent::MoveColumn(..) => {} // handled in the delegate's `move_column`
            },
        )
        .detach();

        // FR-NAV-13: "panel losing focus" is one of quick-search's exit
        // conditions. `window.on_focus_out` (not a builder method chained
        // onto a `div()` -- it's `Window`'s own subscription API) fires
        // whenever `focus_handle` or a descendant of it loses focus; its
        // listener only gets `&mut Window`/`&mut App`, not this entity's
        // own `Context`, so reaching back in goes through a captured
        // `WeakEntity` + `update`, same as every other cross-entity
        // callback in this module. `.detach()` keeps the `Subscription`
        // alive for the table's whole lifetime, same as every other
        // `cx.subscribe(...).detach()` here.
        let weak_this = cx.entity().downgrade();
        window
            .on_focus_out(&focus_handle, cx, move |_event, _window, cx| {
                let searched = weak_this.update(cx, |this, cx| {
                    let search = this.state.read(cx).delegate().quick_search_mode();
                    this.exit_quick_search(cx);
                    search.is_some()
                });
                // This runs while the frame is being finished, when a `notify`
                // draws no other one: the list would stay as filtered as it was.
                if searched.unwrap_or(false) {
                    let weak_this = weak_this.clone();
                    cx.defer(move |cx| {
                        let _ = weak_this.update(cx, |this, cx| {
                            this.state.update(cx, |_, cx| cx.notify());
                            cx.notify();
                        });
                    });
                }
            })
            .detach();

        let mut this = Self {
            state,
            focus_handle,
            location,
            volume_stats: None,
            tokio_handle,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            mount: None,
            opening: None,
            opening_seq: 0,
            archive_stamp: ArchiveStamp::default(),
            told_reading: None,
            archive_stale: false,
            locked_navigation: None,
            lock_root: None,
            quick_search_idle_timeout: settings.quick_search_idle_timeout,
            view_mode: ViewMode::Full,
            list_mode: ViewMode::Full,
            viewport: Size::default(),
            viewport_origin: gpui::Point::default(),
            keyboard_menu: None,
            thumb_scroll: UniformListScrollHandle::new(),
            brief_scroll: ScrollHandle::new(),
            tree: None,
            grid_scrolled_cursor: None,
            cut_sync: (u64::MAX, PanelLocation::Local(PathBuf::new()), false),
            fed: None,
            branch: None,
            branch_show_hidden: settings.branch_show_hidden,
            branch_cross_filesystems: settings.branch_cross_filesystems,
            branch_max_entries: settings.branch_max_entries,
            dir_size_queue: None,
            launch_pause: Pause::default(),
            live: LiveState {
                enabled: settings.auto_refresh,
                window: Some(window.window_handle()),
                ..LiveState::default()
            },
            unlisted: None,
        };
        this.set_view_mode(initial_view, cx);
        if let PanelLocation::Virtual(at) = this.location.clone() {
            let on_failure = match first_cursor {
                NextCursor::Found(_) => archive::OnFailure::AsFarAsPossible(at.clone()),
                _ => archive::OnFailure::Beside(this.location.clone()),
            };
            this.travel(
                archive::Trip {
                    to: crate::archives::Destination::Place(at),
                    history: History::Keep,
                    next_cursor: first_cursor,
                    on_failure,
                    after: None,
                    in_place: true,
                },
                window,
                cx,
            );
        }
        this
    }

    /// T-4.2.5: the current view mode.
    pub(crate) fn view_mode(&self) -> ViewMode {
        self.view_mode
    }

    /// The table body's last measured size -- see the `viewport` field.
    #[cfg(test)]
    pub(crate) fn viewport(&self) -> Size<Pixels> {
        self.viewport
    }

    #[cfg(test)]
    pub(crate) fn tree_for_test(&self) -> Option<Entity<TreeView>> {
        self.tree.clone()
    }

    /// Switches the view mode. Entering `Tree` builds the tree on first
    /// use and reveals the current directory in it; leaving it goes back
    /// to whichever list mode was active before. Emits
    /// [`FileTableEvent::ViewModeChanged`] so the session is saved.
    pub(crate) fn set_view_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        if self.view_mode == mode {
            return;
        }
        // The tree shows folders on disk only: a tab inside an archive is
        // never in it ([`Self::toggle_tree`] says so to the user).
        if mode == ViewMode::Tree && self.location.is_virtual() {
            return;
        }
        if mode.is_list() {
            self.list_mode = mode;
        }
        self.view_mode = mode;
        self.grid_scrolled_cursor = None;
        if mode == ViewMode::Tree {
            self.ensure_tree(cx);
            if let Some(tree) = &self.tree
                && let Some(dir) = self.location.local_dir()
            {
                tree.update(cx, |tree, cx| {
                    tree.reset();
                    tree.reveal(dir, cx);
                });
            }
        }
        cx.emit(FileTableEvent::ViewModeChanged);
        cx.notify();
    }

    /// `Ctrl+F10`: Tree on, or back to the list.
    pub(crate) fn toggle_tree(&mut self, cx: &mut Context<Self>) {
        if self.view_mode == ViewMode::Tree {
            self.set_view_mode(self.list_mode, cx);
        } else {
            self.set_view_mode(ViewMode::Tree, cx);
        }
    }

    fn ensure_tree(&mut self, cx: &mut Context<Self>) {
        if self.tree.is_some() {
            return;
        }
        let weak = cx.weak_entity();
        // Enter on a tree node: back to the list mode, showing that
        // directory. `navigate_to` runs the same locked-tab checks a
        // listing navigation does.
        let on_enter: EnterHandler = Rc::new(move |path: PathBuf, window, app| {
            let _ = weak.update(app, |this, cx| {
                let back = this.list_mode;
                this.set_view_mode(back, cx);
                this.navigate_to(path.into(), History::Push, NextCursor::First, window, cx);
            });
        });
        let tokio_handle = self.tokio_handle.clone();
        let tree = cx.new(|_| TreeView::new(PathBuf::from("/"), tokio_handle, on_enter));
        cx.observe(&tree, |_, _, cx| cx.notify()).detach();
        self.tree = Some(tree);
    }

    /// `menu.context` (Shift+F10, the Menu key): opens the row context
    /// menu for the cursor row -- the same items the right-click menu
    /// builds ([`FileTableDelegate::row_menu_items`]), acting on this
    /// table's panel, anchored below the cursor row rather than at the
    /// mouse. Up/Down/Enter work inside it (it takes the focus), and Esc
    /// closes it with the focus back on this table (its action context).
    ///
    /// Nothing opens on the ".." row (the right-click menu has nothing
    /// there either), in the Tree view, or over a menu already open. A
    /// running quick search ends first, as a right-click ends it.
    pub(crate) fn open_context_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.keyboard_menu.is_some() {
            return;
        }
        if self.view_mode == ViewMode::Tree {
            window.push_notification(toast::info("No menu in Tree view."), cx);
            return;
        }
        self.exit_quick_search(cx);
        let Some(row) = self.state.read(cx).delegate().display_row() else {
            return;
        };
        // The menu hangs below the cursor row: bring that row into view
        // first (the wheel can have scrolled it away).
        match self.view_mode {
            ViewMode::Full => self
                .state
                .update(cx, |state, cx| state.scroll_to_row(row, cx)),
            _ => self.grid_scrolled_cursor = None,
        }
        let state = self.state.clone();
        let menu = PopupMenu::build(window, cx, move |menu, window, cx| {
            state.update(cx, |state, cx| {
                state.delegate_mut().menu_for_row(row, menu, window, cx)
            })
        });
        if menu.read(cx).is_empty() {
            return;
        }
        let menu_focus = menu.focus_handle(cx);
        let dismissed = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.keyboard_menu = None;
            cx.notify();
        });
        let focus_left = cx.on_focus_out(&menu_focus, window, |this, _, _, cx| {
            this.keyboard_menu = None;
            cx.notify();
        });
        window.focus(&menu_focus);
        self.keyboard_menu = Some(KeyboardMenu {
            menu,
            _closers: [dismissed, focus_left],
            anchored_to: None,
        });
        cx.notify();
    }

    /// The keyboard-opened row menu as drawn: over a window-sized layer
    /// that takes the mouse (a click outside closes the menu, as
    /// `gpui_component`'s right-click `ContextMenu` does), anchored by
    /// [`keyboard_menu_anchor`] and kept inside the window. The anchor
    /// uses the cursor row's bounds from the last paint; when this
    /// frame's paint finds them different, [`Self::menu_anchor_moved`]
    /// asks for one more frame.
    fn render_keyboard_menu(&mut self, window: &Window, cx: &App) -> Option<AnyElement> {
        // The focus went elsewhere (a click into another surface, a
        // dialog opened from code): the menu is done. Backs up the
        // focus-out subscription, which only hears changes GPUI reports
        // between two painted frames.
        if let Some(keyboard_menu) = &self.keyboard_menu
            && !keyboard_menu
                .menu
                .focus_handle(cx)
                .contains_focused(window, cx)
        {
            self.keyboard_menu = None;
        }
        let keyboard_menu = self.keyboard_menu.as_mut()?;
        let delegate = self.state.read(cx).delegate();
        let probed = delegate.cursor_bounds.get();
        keyboard_menu.anchored_to = probed;
        let anchor = keyboard_menu_anchor(
            probed,
            delegate.display_row().unwrap_or(0),
            self.viewport_origin,
        );
        let window_size = window.bounds().size;
        Some(
            gpui::deferred(
                gpui::anchored().position(point(px(0.), px(0.))).child(
                    div()
                        .w(window_size.width)
                        .h(window_size.height)
                        .occlude()
                        .child(
                            gpui::anchored()
                                .position(anchor)
                                .snap_to_window_with_margin(px(8.))
                                .child(
                                    div()
                                        .debug_selector(|| "file-table-keyboard-menu".into())
                                        .child(keyboard_menu.menu.clone()),
                                ),
                        ),
                ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// Asked after the body painted (the measuring canvas): whether the
    /// cursor row now sits somewhere other than where the open menu was
    /// anchored, which takes another frame for the menu to follow it.
    fn menu_anchor_moved(&self, cx: &App) -> bool {
        let probed = self.state.read(cx).delegate().cursor_bounds.get();
        self.keyboard_menu
            .as_ref()
            .is_some_and(|menu| probed != menu.anchored_to)
    }

    /// The open keyboard menu, if any.
    #[cfg(test)]
    pub(crate) fn keyboard_menu(&self) -> Option<Entity<PopupMenu>> {
        self.keyboard_menu.as_ref().map(|km| km.menu.clone())
    }

    /// The listing's top edge in the window, as last painted.
    #[cfg(test)]
    pub(crate) fn viewport_origin_y(&self) -> f32 {
        f32::from(self.viewport_origin.y)
    }

    /// The cursor row's painted bounds, if the probe saw it.
    #[cfg(test)]
    pub(crate) fn cursor_row_bounds(&self, cx: &App) -> Option<(usize, Bounds<Pixels>)> {
        self.state.read(cx).delegate().cursor_bounds.get()
    }

    /// The measuring canvas's report -- see the `viewport` field. Whether the
    /// size is a new one.
    fn record_viewport(&mut self, bounds: Bounds<Pixels>) -> bool {
        self.viewport_origin = bounds.origin;
        let size = bounds.size;
        let is_new = (self.viewport.width - size.width).abs() >= px(1.0)
            || (self.viewport.height - size.height).abs() >= px(1.0);
        if is_new {
            self.viewport = size;
            self.grid_scrolled_cursor = None;
        }
        is_new
    }

    fn brief_geometry(&self, cx: &App) -> BriefGeometry {
        let count = self.state.read(cx).delegate().painted_rows_count();
        BriefGeometry::new(count, f32::from(self.viewport.height))
    }

    fn grid_geometry(&self, cx: &App) -> GridGeometry {
        let count = self.state.read(cx).delegate().painted_rows_count();
        GridGeometry::new(count, f32::from(self.viewport.width))
    }

    /// How many rows PageUp/PageDown move in the current mode.
    fn page_size(&self, cx: &App) -> usize {
        match self.view_mode {
            ViewMode::Full => self.state.read(cx).visible_range().rows().len().max(1),
            ViewMode::Brief => self.brief_geometry(cx).page(f32::from(self.viewport.width)),
            ViewMode::Thumbnails => self.grid_geometry(cx).page(f32::from(self.viewport.height)),
            ViewMode::Tree => TreeView::page(f32::from(self.viewport.height)),
        }
    }

    /// Keeps the cursor visible in the Brief/Thumbnails views: called
    /// from their render, once per cursor change (the table's own
    /// `scroll_to_row` covers Full). Covers every way the cursor moves
    /// -- keys, clicks, quick-search jumps, a restored position -- without
    /// each site knowing about the grid.
    fn scroll_grid_to_cursor(&mut self, cx: &App) {
        let cursor = self.state.read(cx).delegate().display_row();
        if self.grid_scrolled_cursor == Some(cursor) {
            return;
        }
        self.grid_scrolled_cursor = Some(cursor);
        let Some(row) = cursor else {
            return;
        };
        match self.view_mode {
            ViewMode::Thumbnails => {
                let grid = self.grid_geometry(cx);
                self.thumb_scroll
                    .scroll_to_item(grid.row_of(row), ScrollStrategy::Top);
            }
            ViewMode::Brief => {
                let geometry = self.brief_geometry(cx);
                let offset = self.brief_scroll.offset();
                if let Some(x) = geometry.offset_to_reveal(
                    f32::from(offset.x),
                    f32::from(self.viewport.width),
                    row,
                ) {
                    self.brief_scroll.set_offset(point(px(x), px(0.0)));
                }
            }
            _ => {}
        }
    }

    /// Left/Right: a column in Brief, a cell in Thumbnails, collapse/
    /// expand in Tree, nothing in Full (TC's own default).
    fn cursor_horizontal(&mut self, direction: i64, cx: &mut Context<Self>) {
        match self.view_mode {
            ViewMode::Full => {}
            ViewMode::Brief => {
                let rows = self.brief_geometry(cx).rows as i64;
                self.move_cursor_rows(direction * rows, cx);
            }
            ViewMode::Thumbnails => self.move_cursor_rows(direction, cx),
            ViewMode::Tree => {
                if let Some(tree) = &self.tree {
                    tree.update(cx, |tree, cx| {
                        if direction < 0 {
                            tree.collapse_cursor(cx);
                        } else {
                            tree.expand_cursor(cx);
                        }
                    });
                }
            }
        }
    }

    /// The Brief/Thumbnails body -- see `view_mode.rs` for the layouts.
    fn render_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.view_mode {
            ViewMode::Full => Table::new(&self.state)
                .stripe(true)
                .bordered(true)
                .scrollbar_visible(true, self.state.read(cx).delegate().scrolls_sideways())
                .into_any_element(),
            ViewMode::Brief => self.render_brief(window, cx),
            ViewMode::Thumbnails => self.render_thumbnails(window, cx),
            ViewMode::Tree => {
                self.ensure_tree(cx);
                self.tree
                    .clone()
                    .expect("ensure_tree just built it")
                    .into_any_element()
            }
        }
    }

    fn render_brief(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.scroll_grid_to_cursor(cx);
        let count = self.state.read(cx).delegate().painted_rows_count();
        let inert = self.state.read(cx).delegate().left_rows.is_some();
        let geometry = self.brief_geometry(cx);
        let viewport_w = f32::from(self.viewport.width);
        // GPUI would do this as it lays the columns out, after they were
        // chosen here by the old offset.
        let offset = f32::from(self.brief_scroll.offset().x);
        let offset_x = geometry.offset_within(offset, viewport_w);
        if offset_x != offset {
            self.brief_scroll.set_offset(point(px(offset_x), px(0.0)));
        }
        let columns = geometry.visible_columns(offset_x, viewport_w);
        let content_w = geometry.content_width().max(viewport_w);
        let this = cx.weak_entity();
        let state = self.state.clone();
        let rows: Vec<AnyElement> = (0..geometry.rows)
            .map(|r| {
                let cells: Vec<(usize, gpui::Stateful<gpui::Div>)> =
                    state.update(cx, |state, cx| {
                        columns
                            .clone()
                            .filter_map(|c| {
                                let ix = geometry.index_at(c, r);
                                (ix < count).then(|| {
                                    (
                                        ix,
                                        state.delegate_mut().painted().list_cell(
                                            ix,
                                            CellStyle::Brief,
                                            window,
                                            cx,
                                        ),
                                    )
                                })
                            })
                            .collect()
                    });
                let mut row = h_flex()
                    .h(px(BRIEF_ROW_HEIGHT))
                    .w(px(content_w))
                    .flex_none();
                if columns.start > 0 {
                    row = row.child(
                        div()
                            .flex_none()
                            .w(px(columns.start as f32 * BRIEF_COLUMN_WIDTH)),
                    );
                }
                row.children(cells.into_iter().map(|(ix, cell)| match inert {
                    true => cell.into_any_element(),
                    false => attach_cell_handlers(cell, ix, &this, &state),
                }))
                .into_any_element()
            })
            .collect();
        div()
            .id("brief-view")
            .size_full()
            .overflow_x_scroll()
            .track_scroll(&self.brief_scroll)
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _window, cx| {
                // A plain wheel scrolls the columns sideways, like TC.
                let delta = event.delta.pixel_delta(px(BRIEF_ROW_HEIGHT));
                if delta.x == px(0.0) && delta.y != px(0.0) {
                    let offset = this.brief_scroll.offset();
                    let max = this.brief_scroll.max_offset().width;
                    let x = (offset.x + delta.y).clamp(-max, px(0.0));
                    this.brief_scroll.set_offset(point(x, offset.y));
                    cx.notify();
                }
            }))
            .child(v_flex().h_full().w(px(content_w)).children(rows))
            .into_any_element()
    }

    fn render_thumbnails(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.scroll_grid_to_cursor(cx);
        let count = self.state.read(cx).delegate().painted_rows_count();
        let inert = self.state.read(cx).delegate().left_rows.is_some();
        let grid = self.grid_geometry(cx);
        let this = cx.weak_entity();
        let state = self.state.clone();
        uniform_list(
            "thumbnails-view",
            grid.rows,
            move |range: std::ops::Range<usize>, window: &mut Window, cx: &mut App| {
                let cells: Vec<Vec<(usize, gpui::Stateful<gpui::Div>)>> =
                    state.update(cx, |state, cx| {
                        range
                            .clone()
                            .map(|row| {
                                (0..grid.columns)
                                    .filter_map(|c| {
                                        let ix = row * grid.columns + c;
                                        (ix < count).then(|| {
                                            (
                                                ix,
                                                state.delegate_mut().painted().list_cell(
                                                    ix,
                                                    CellStyle::Thumbnail,
                                                    window,
                                                    cx,
                                                ),
                                            )
                                        })
                                    })
                                    .collect()
                            })
                            .collect()
                    });
                cells
                    .into_iter()
                    .map(|row| {
                        h_flex()
                            .h(px(THUMB_CELL_HEIGHT))
                            .w_full()
                            .children(row.into_iter().map(|(ix, cell)| match inert {
                                true => cell.into_any_element(),
                                false => attach_cell_handlers(cell, ix, &this, &state),
                            }))
                    })
                    .collect::<Vec<_>>()
            },
        )
        .size_full()
        .track_scroll(self.thumb_scroll.clone())
        .into_any_element()
    }

    /// Whether navigating here opens a new tab instead.
    pub(crate) fn is_locked(&self) -> bool {
        self.locked_navigation.is_some()
    }

    /// See the `locked_navigation` field's doc comment. `Panel` calls this
    /// with `Some(..)` when a tab is locked without `lock_dir_change`, and
    /// with `None` to unlock it (or to allow in-place navigation again
    /// under `lock_dir_change`).
    pub(crate) fn set_locked_navigation(&mut self, handler: Option<LockedNavigationHandler>) {
        self.locked_navigation = handler;
    }

    pub(crate) fn lock_root(&self) -> Option<&PanelLocation> {
        self.lock_root.as_ref()
    }

    /// See the `lock_root` field's doc comment.
    pub(crate) fn set_lock_root(&mut self, root: Option<PanelLocation>) {
        self.lock_root = root;
    }

    /// See [`NewTabHandler`]'s doc comment. `Panel::add_tab_entry` calls
    /// this once, right after constructing the table -- the handler it
    /// builds captures this same table's own `WeakEntity` (to resolve a
    /// click's target name against `location` at click time), so it
    /// can only be built once the table already exists.
    pub(crate) fn set_new_tab_handler(
        &mut self,
        handler: Option<NewTabHandler>,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, _cx| {
            state.delegate_mut().set_new_tab_handler(handler);
        });
    }

    /// Exposes the underlying table state -- e.g. for
    /// `workspace::panel_footer` (T-4.2.7) to reach
    /// `TableState::delegate().model()` from outside this view.
    pub fn state(&self) -> &Entity<TableState<FileTableDelegate>> {
        &self.state
    }

    /// The directory this panel is currently showing. See the field's doc
    /// comment.
    pub(crate) fn location(&self) -> &PanelLocation {
        &self.location
    }

    /// That a running job has files here which are not listed: a folder that
    /// looks empty may not be. (Not for a branch view, which has another
    /// listing.)
    pub(crate) fn unfinished_text(&self) -> Option<String> {
        let (listed, snap) = self.live.listing.as_ref()?;
        if self.branch.is_some() || self.location != *listed {
            return None;
        }
        match snap.unfinished {
            0 => None,
            1 => Some("1 unfinished file of a running job is not shown".to_string()),
            n => Some(format!(
                "{n} unfinished files of running jobs are not shown"
            )),
        }
    }

    /// Which folder the listing of `dir` shown here is of; `None` if that is not
    /// known, or it shows another.
    pub(crate) fn shown_folder(&self, dir: &Path) -> Option<duet_ops::ShownFolder> {
        let (listed, snap) = self.live.listing.as_ref()?;
        let (dev, ino) = snap.dir_id.filter(|_| listed == dir)?;
        Some(duet_ops::ShownFolder {
            dev,
            ino,
            created: snap.dir_created.map(Into::into),
            mount: snap.dir_mount,
        })
    }

    /// [`PanelLocation::local_dir`] of [`Self::location`]: `None` inside an
    /// archive.
    pub(crate) fn local_dir(&self) -> Option<&Path> {
        self.location.local_dir()
    }

    /// The folder on disk this panel shows, for tests that never leave the
    /// disk.
    #[cfg(test)]
    pub(crate) fn current_dir(&self) -> &Path {
        self.local_dir().expect("the panel is inside an archive")
    }

    /// What TC's `cm_TransferLeft`/`cm_TransferRight` open in a panel:
    /// the directory under the cursor (the tree's cursor node in Tree
    /// view), or this panel's own directory when the cursor is on a file
    /// or on `..`.
    pub(crate) fn transfer_dir(&self, cx: &App) -> PanelLocation {
        if self.view_mode == ViewMode::Tree
            && let Some(tree) = &self.tree
        {
            return tree.read(cx).cursor_path().into();
        }
        self.state
            .read(cx)
            .delegate()
            .cursor_dir_name()
            .and_then(|name| self.location.join(&name))
            .unwrap_or_else(|| self.location.clone())
    }

    /// Whether that is the folder under the cursor, by its name.
    pub(crate) fn transfers_by_name(&self, cx: &App) -> bool {
        let delegate = self.state.read(cx).delegate();
        self.view_mode != ViewMode::Tree && delegate.cursor_dir_name().is_some()
    }

    /// FR-NAV-02: tells the table whether its panel is the active one,
    /// which decides how its cursor row is drawn (a fill, or a
    /// frame -- see `CursorPaint`). The workspace calls this for both
    /// panels' visible tabs on every render; it repaints only on a
    /// change.
    pub(crate) fn set_panel_active(&mut self, active: bool, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            if delegate.panel_active != active {
                delegate.panel_active = active;
                cx.notify();
            }
        });
        if let Some(tree) = &self.tree {
            tree.update(cx, |tree, cx| tree.set_panel_active(active, cx));
        }
    }

    /// See [`Self::set_panel_active`].
    #[cfg(test)]
    pub(crate) fn panel_active(&self, cx: &App) -> bool {
        self.state.read(cx).delegate().panel_active
    }

    /// The columns as drawn: key and width.
    #[cfg(test)]
    pub(crate) fn drawn_columns(&self, cx: &App) -> Vec<(&'static str, f32)> {
        let shown = &self.state.read(cx).delegate().shown;
        shown.iter().map(|c| (c.kind.key(), c.width)).collect()
    }

    /// The columns as the user set them.
    #[cfg(test)]
    pub(crate) fn column_layout(&self, cx: &App) -> ColumnLayout {
        self.state.read(cx).delegate().layout().clone()
    }

    /// See `FileTableDelegate::responsive_seed`.
    pub(crate) fn responsive_seed(&self, cx: &App) -> Option<f32> {
        self.state.read(cx).delegate().responsive_seed()
    }

    /// See `FileTableDelegate::cursor_entry_name` -- T-4.3.7's
    /// `Panel::snapshot`/`ClosedTab` use this to capture what to restore
    /// the cursor onto later.
    pub(crate) fn cursor_entry_name(&self, cx: &App) -> Option<String> {
        self.state.read(cx).delegate().cursor_entry_name()
    }

    /// What finds it again: see `FileTableDelegate::cursor_key`.
    pub(crate) fn cursor_key(&self, cx: &App) -> Option<String> {
        self.state.read(cx).delegate().cursor_key()
    }

    /// What the user did not choose about it, for the same purpose.
    pub(crate) fn unchosen(&self, cx: &App) -> Unchosen {
        let delegate = self.state.read(cx).delegate();
        let unchosen = delegate.unchosen();
        // Which do not come along.
        if delegate.has_visible_marks() {
            unchosen.without_the_marks()
        } else {
            unchosen
        }
    }

    /// The cursor entry's name when it is a file (anything but a
    /// directory or the ".." row) -- what F3 views (T-5.3.6).
    pub(crate) fn cursor_file_name(&self, cx: &App) -> Option<String> {
        let (name, kind, _) = self.state.read(cx).delegate().cursor_entry_info()?;
        (kind != EntryKind::Directory).then_some(name)
    }

    /// The table widget's state entity: it is what notifies on every
    /// cursor move (this entity does not), so T-5.3.8's quick view
    /// observes it to follow the cursor.
    pub(crate) fn state_entity(&self) -> Entity<TableState<FileTableDelegate>> {
        self.state.clone()
    }

    /// See `FileTableDelegate::file_names`.
    pub(crate) fn sibling_file_names(&self, cx: &App) -> Vec<String> {
        self.state.read(cx).delegate().file_names()
    }

    /// What this panel's commands act on now, and how that was chosen.
    pub(crate) fn file_targets(&self, cx: &App) -> FileTargets {
        let targets = self.state.read(cx).delegate().file_targets();
        targets.with_marks_to_come(self.marks_to_come())
    }

    /// See `FileTableDelegate::cursor_why`.
    pub(crate) fn cursor_why(&self, cx: &App) -> Vec<String> {
        self.state.read(cx).delegate().cursor_why()
    }

    /// The entry under the cursor, whatever is marked.
    pub(crate) fn cursor_target(&self, cx: &App) -> Option<TargetFile> {
        self.state.read(cx).delegate().cursor_target()
    }

    /// When the listing shown was read.
    pub(crate) fn listed_since(&self, cx: &App) -> Timestamp {
        self.state.read(cx).delegate().listed_since
    }

    /// See `FileTableDelegate::expect_next`.
    pub(crate) fn expect_next(&mut self, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, _| state.delegate_mut().expect_next());
    }

    /// See `FileTableDelegate::expect_nothing`.
    pub(crate) fn expect_nothing(&mut self, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, _| state.delegate_mut().expect_nothing());
    }

    /// Whether a command on the marked files, or on the cursor's, or
    /// (`cursor_only`) on the cursor's in any case, has to be refused
    /// because a name is not valid UTF-8: what it is listed under is not
    /// its name, and may be another file's. What to say.
    pub(crate) fn refuse_lossy_names(&self, cursor_only: bool, cx: &App) -> Option<String> {
        let delegate = self.state.read(cx).delegate();
        let lossy = if cursor_only {
            delegate
                .cursor_name_is_lossy()
                .then(|| delegate.cursor_entry_name())?
        } else {
            let mut lossy = self.file_targets(cx).files.into_iter().filter(|f| f.lossy);
            lossy.next().map(|file| file.name)
        };
        Some(refused_name(&lossy?))
    }

    /// [`Self::refuse_lossy_names`], said. Whether the command is refused.
    pub(crate) fn tell_lossy_names(
        &self,
        cursor_only: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let message = self.refuse_lossy_names(cursor_only, cx);
        if let Some(message) = &message {
            window.push_notification(toast::warning(message.clone()), cx);
        }
        message.is_some()
    }

    /// The user has the file under the cursor shown: they chose it.
    pub(crate) fn accept_cursor(&mut self, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, _| state.delegate_mut().accept_cursor());
    }

    /// The user confirmed what a job is to do to `targets`: if that is the
    /// file under the cursor, the cursor is where they want it.
    pub(crate) fn accept_cursor_on(&mut self, targets: &[VPath], cx: &mut Context<Self>) {
        let ([target], Some(dir)) = (targets, self.local_dir()) else {
            return;
        };
        let on_it = self
            .cursor_key(cx)
            .is_some_and(|name| local_vpath(&dir.join(name)).is_ok_and(|path| path == *target));
        if on_it {
            self.accept_cursor(cx);
        }
    }

    /// Moves the cursor onto `name` and scrolls to it: the viewer keeps
    /// the panel cursor on the file it shows (T-5.3.6).
    pub(crate) fn select_file_by_name(&mut self, name: &str, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            if let Some(row) = state.delegate_mut().select_row_by_name_row(name) {
                state.scroll_to_row(row, cx);
            }
            cx.notify();
        });
    }

    /// See `FileTableDelegate::quick_search_indicator_text`'s doc
    /// comment.
    pub(crate) fn quick_search_indicator_text(&self, cx: &App) -> Option<String> {
        self.state.read(cx).delegate().quick_search_indicator_text()
    }

    /// What is typed in the quick search as `fits` allows: its end, where
    /// there is no room for all. After `marks`, if there is something to say of
    /// them, which stays as it is; the hint is left out then.
    pub(crate) fn quick_search_text_that(
        &self,
        marks: Option<&str>,
        fits: impl Fn(&SharedString) -> bool,
        cx: &App,
    ) -> Option<(SharedString, bool)> {
        let delegate = self.state.read(cx).delegate();
        let mut forms = (0..).map_while(|n| {
            let typed = delegate.quick_search_text(n, marks.is_none())?;
            Some(SharedString::from(match marks {
                Some(marks) => format!("{marks} \u{b7} {typed}"),
                None => typed,
            }))
        });
        let mut last = forms.next()?;
        while !fits(&last) {
            let Some(next) = forms.next() else {
                return Some((last, false));
            };
            last = next;
        }
        Some((last, true))
    }

    /// The tab's current sort column + direction -- T-4.3.7's
    /// `Panel::snapshot`/`ClosedTab`/`new_tab` (inherit the active tab's
    /// sort into a freshly created sibling) all read this.
    pub(crate) fn sort_state(&self, cx: &App) -> (SortColumn, bool) {
        let options = self.state.read(cx).delegate().model().sort_options();
        (options.column, options.ascending)
    }

    /// The order of the listing in words, for the footer, when no column
    /// header has the arrow: its column is not shown (Ext and Attr are not
    /// by default) or left out for want of room, there is none (Ctrl+F7), or the view has no headers.
    /// By name, A to Z, there is nothing to say.
    pub(crate) fn unseen_order_text(&self, cx: &App) -> Option<&'static str> {
        let delegate = self.state.read(cx).delegate();
        let options = delegate.model().sort_options();
        let order = (options.column, options.ascending);
        let drawn = &delegate.shown;
        let has_arrow = self.view_mode == ViewMode::Full
            && drawn.iter().any(|c| c.kind.sort_column() == order.0);
        if has_arrow || self.view_mode == ViewMode::Tree {
            return None;
        }
        order_text(order)
    }

    /// FR-NAV-06's sort keys (`sort.by_name` and its siblings): sorts by
    /// `column` per [`next_sort`], the same rule as a header click. The cursor
    /// stays on its entry and is scrolled into view.
    pub(crate) fn sort_by_key(&mut self, column: SortColumn, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            let options = delegate.model().sort_options();
            let (column, ascending) = next_sort((options.column, options.ascending), column);
            delegate.apply_sort(SortOptions {
                column,
                ascending,
                ..options
            });
            if let Some(row) = delegate.display_row() {
                state.scroll_to_row(row, cx);
            }
            state.refresh(cx);
        });
        cx.notify();
    }

    /// Re-sorts with the installed [`SortPrefs`] if they differ from the
    /// ones the listing was sorted with. `Panel` calls it for its visible
    /// tab when the global changes and for a tab when it is shown.
    pub(crate) fn apply_sort_prefs(&mut self, cx: &mut Context<Self>) {
        let prefs = SortPrefs::current(cx);
        self.state.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            let options = delegate.model().sort_options();
            if SortPrefs::of(options) == prefs {
                return;
            }
            delegate.apply_sort(prefs.options(options.column, options.ascending));
            if let Some(row) = delegate.display_row() {
                state.scroll_to_row(row, cx);
            }
            state.refresh(cx);
        });
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_volume_stats(&mut self, stats: duet_vfs::VolumeStats) {
        self.volume_stats = Some(stats);
    }

    /// The volume's free/total space as of the last successful query, or
    /// `None` before the first one completes. See the field's doc comment.
    /// `None` inside an archive, where the figure of the folder shown
    /// before says nothing, and where the filesystem has no figure (it says
    /// 0 of 0 then).
    pub fn volume_stats(&self) -> Option<duet_vfs::VolumeStats> {
        self.volume_stats
            .filter(|stats| stats.total_bytes > 0 && !self.location.is_virtual())
    }

    /// Moves the cursor by `delta` rows and scrolls it into view if (and
    /// only if) the move actually took it outside the currently visible
    /// range -- an in-view move (the common case while holding an arrow
    /// key) never forces a scroll, since `TableState::scroll_to_row`'s
    /// only placement option is `ScrollStrategy::Top`, which would
    /// otherwise jump the list on every single keystroke instead of only
    /// when the cursor is actually about to leave the viewport.
    /// Up/Down by `delta` *lines*: a row in Full/Brief, a grid row (one
    /// cell per column) in Thumbnails, a node in Tree.
    fn move_cursor(&mut self, delta: i64, cx: &mut Context<Self>) {
        match self.view_mode {
            ViewMode::Tree => {
                if let Some(tree) = &self.tree {
                    tree.update(cx, |tree, cx| tree.move_cursor(delta, cx));
                }
            }
            ViewMode::Thumbnails => {
                let columns = self.grid_geometry(cx).columns as i64;
                self.move_cursor_rows(delta * columns, cx);
            }
            _ => self.move_cursor_rows(delta, cx),
        }
    }

    /// Moves the listing cursor by `delta` display rows, whatever the
    /// mode draws them as.
    fn move_cursor_rows(&mut self, delta: i64, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            if let Some(row) = state.delegate_mut().move_cursor_by(delta) {
                if !state.visible_range().rows().contains(&row) {
                    state.scroll_to_row(row, cx);
                }
                cx.notify();
            }
        });
    }

    /// PgUp/PgDn: same in-view-check as [`Self::move_cursor`], just with
    /// the delta computed from the table's own currently visible row
    /// count instead of a fixed ±1 -- `visible_range()` has to be read
    /// before the move (not after, like the in-view check), so this can't
    /// simply call `move_cursor` with a precomputed delta.
    fn move_cursor_by_page(&mut self, direction: i64, cx: &mut Context<Self>) {
        // T-4.2.5: the page is the mode's (see `page_size`), read before
        // the move for the reason above.
        let page = self.page_size(cx) as i64;
        if self.view_mode == ViewMode::Tree {
            if let Some(tree) = &self.tree {
                tree.update(cx, |tree, cx| tree.move_cursor(direction * page, cx));
            }
            return;
        }
        self.move_cursor_rows(direction * page, cx);
    }

    /// Home/Ctrl+Home (`row = 0`) and End/Ctrl+End (`row = usize::MAX`,
    /// clamped by `move_cursor_to` to the last row) both always scroll --
    /// jumping to either end is definitionally leaving the current view
    /// unless the whole listing already fits on screen, in which case
    /// `scroll_to_row` is a harmless no-op.
    pub(crate) fn move_cursor_to(&mut self, row: usize, cx: &mut Context<Self>) {
        if self.view_mode == ViewMode::Tree {
            if let Some(tree) = &self.tree {
                tree.update(cx, |tree, cx| {
                    if row == 0 {
                        tree.cursor_home(cx);
                    } else {
                        tree.cursor_end(cx);
                    }
                });
            }
            return;
        }
        self.state.update(cx, |state, cx| {
            if let Some(row) = state.delegate_mut().move_cursor_to(row) {
                state.scroll_to_row(row, cx);
                cx.notify();
            }
        });
    }

    /// Toggles the cursor entry's selection in place, nothing else: the
    /// mouse's Ctrl+click and Windows-mode click. Space is
    /// [`Self::toggle_selection_and_size`].
    fn toggle_selection(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.delegate_mut().toggle_cursor_selection();
            cx.notify();
        });
    }

    /// Space (`sel.toggle_and_size`, FR-SEL-02): toggles the cursor
    /// entry's selection in place and, when that just selected a
    /// directory, computes its recursive size (deselecting does not walk
    /// again). The walk is queued on this panel's worker
    /// ([`DirSizeQueue`]), which reports through a oneshot channel --
    /// nothing waits parked -- and the result applies only if it is still
    /// the pending request for that entry. Meanwhile the size cell reads
    /// "computing…". Navigation, a reread, Esc or closing the tab cancels
    /// it. A failed walk puts `<DIR>` back and says why in a notice; a walk
    /// that had to skip unreadable subdirectories shows "≥ size" and says
    /// so.
    fn toggle_selection_and_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tell_still_reading(window, cx) {
            return;
        }
        let dir = self.local_dir().map(Path::to_path_buf);
        let target = self.state.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            delegate.toggle_cursor_selection();
            // The size walk works on paths: inside an archive Space selects
            // and nothing more.
            let target = dir
                .is_some()
                .then(|| delegate.begin_cursor_dir_size())
                .flatten();
            cx.notify();
            target
        });
        let (Some(DirSizeRequest { name, request }), Some(dir)) = (target, dir) else {
            return;
        };
        let path = dir.join(&name);
        if let Err(err) = self.dir_size_queue() {
            self.state.update(cx, |state, cx| {
                state.delegate_mut().finish_dir_size(request, None);
                cx.notify();
            });
            window.push_notification(
                toast::error(format!(
                    "Could not compute the size of \u{201c}{name}\u{201d}: {err}"
                )),
                cx,
            );
            return;
        }
        let Some(queue) = &self.dir_size_queue else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let cancel = queue.submit(path, move |outcome| {
            let _ = tx.send(outcome);
        });
        self.state.update(cx, |state, _| {
            state.delegate_mut().attach_dir_size_cancel(request, cancel);
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.await.unwrap_or(SizeOutcome::Cancelled);
            let _ = this.update_in(cx, |this, window, cx| {
                this.dir_size_landed(request, &name, outcome, window, cx);
            });
        })
        .detach();
    }

    /// This panel's size worker, started on first use.
    fn dir_size_queue(&mut self) -> std::io::Result<&DirSizeQueue> {
        if self.dir_size_queue.is_none() {
            self.dir_size_queue = Some(DirSizeQueue::new()?);
        }
        Ok(self.dir_size_queue.as_ref().expect("just set"))
    }

    /// Occupies this panel's size worker until the returned sender is
    /// dropped or sent to, so a test can see a Space walk still queued.
    #[cfg(test)]
    pub(crate) fn hold_dir_size_worker(&mut self) -> std::sync::mpsc::Sender<()> {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        self.dir_size_queue().expect("size worker").submit(
            PathBuf::from("/nonexistent-duet-test-hold"),
            move |_| {
                let _ = rx.recv();
            },
        );
        tx
    }

    /// A Space walk's outcome is back on the UI thread: applies it if it
    /// is still wanted (see `FileTableDelegate::finish_dir_size`) and
    /// tells the user about a failed or partial one.
    fn dir_size_landed(
        &mut self,
        request: u64,
        name: &str,
        outcome: SizeOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let size = match &outcome {
            SizeOutcome::Done(size) => Some(*size),
            SizeOutcome::Cancelled | SizeOutcome::Error(_) => None,
        };
        let applied = self.state.update(cx, |state, cx| {
            let applied = state.delegate_mut().finish_dir_size(request, size);
            if applied
                && size.is_some()
                && let Some(row) = state.delegate().display_row()
            {
                state.scroll_to_row(row, cx);
            }
            cx.notify();
            applied
        });
        if !applied {
            return;
        }
        match outcome {
            SizeOutcome::Done(size) if size.unreadable > 0 => {
                let mut bytes = String::new();
                write_byte_count(&mut bytes, size.bytes);
                let message = if size.unreadable == 1 {
                    format!(
                        "\u{201c}{name}\u{201d} is at least {bytes}: 1 folder inside it \
                         could not be read."
                    )
                } else {
                    format!(
                        "\u{201c}{name}\u{201d} is at least {bytes}: {} folders inside it \
                         could not be read.",
                        size.unreadable
                    )
                };
                window.push_notification(toast::warning(message), cx);
            }
            SizeOutcome::Error(err) => {
                tracing::warn!(
                    target: "duet_ui::file_table",
                    err = ?err.to_string(),
                    "directory size of {name:?} not computed"
                );
                window.push_notification(
                    toast::error(format!(
                        "Could not compute the size of \u{201c}{name}\u{201d}: {err}"
                    )),
                    cx,
                );
            }
            SizeOutcome::Done(_) | SizeOutcome::Cancelled => {}
        }
    }

    /// Stops every directory size Space started in this listing and puts
    /// their cells back (FR-SEL-02: cancelled on navigation, a reread and
    /// Esc). Returns whether there were any.
    fn cancel_dir_sizes(&mut self, cx: &mut Context<Self>) -> bool {
        self.state.update(cx, |state, cx| {
            let cancelled = state.delegate_mut().cancel_dir_sizes();
            if cancelled {
                cx.notify();
            }
            cancelled
        })
    }

    /// Esc in the panel: ends a quick search if one runs, else stops
    /// opening an archive, else cancels the directory sizes being computed
    /// (FR-SEL-02). Otherwise it is the workspace's, which gives up a paste
    /// that is being prepared, or else takes the notices down: an error stays
    /// until then.
    fn escape(&mut self, cx: &mut Context<Self>) {
        if self.state.read(cx).delegate().quick_search.is_some() {
            self.leave_quick_search(cx);
        // T-6.1.13: Esc first stops a branch view still listing.
        } else if (self.goes_on_after_esc() || !self.cancel_opening(cx))
            && !self.stop_branch_walk(cx)
            && !self.cancel_dir_sizes(cx)
        {
            cx.propagate();
        }
    }

    /// Ins: toggle the cursor entry's selection, then advance -- the
    /// "mark and move on" gesture TC's own Ins key does.
    fn toggle_selection_and_advance(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.delegate_mut().toggle_cursor_selection();
            if let Some(row) = state.delegate_mut().move_cursor_by(1)
                && !state.visible_range().rows().contains(&row)
            {
                state.scroll_to_row(row, cx);
            }
            cx.notify();
        });
    }

    /// Runs `f` against the delegate and notifies -- the shared shape
    /// behind invert/select-all/deselect-all/same-extension, none of
    /// which move the cursor or need a scroll-into-view check.
    /// The mask dialog keys bubble to the workspace, which opens the
    /// dialog -- except in the tree view, which has no listing to select
    /// in, where they are swallowed.
    fn propagate_unless_tree(&mut self, cx: &mut Context<Self>) {
        if self.view_mode != ViewMode::Tree {
            cx.propagate();
        }
    }

    /// Top-row `+` / `-`: while a quick search or filter is running the
    /// character goes into the query (names contain dashes, a filter may
    /// want `2024+`). Otherwise it opens the mask dialog like the keypad
    /// key. Swallowed in the tree view.
    fn type_into_quick_search_or_propagate(&mut self, c: char, cx: &mut Context<Self>) {
        if self.view_mode == ViewMode::Tree {
            return;
        }
        if self.state.read(cx).delegate().quick_search.is_some() {
            self.push_quick_search_char(c, cx);
        } else {
            cx.propagate();
        }
    }

    /// The mask dialog's confirm (FR-SEL-03): selects (`select`) or
    /// unselects the entries matching `mask`. Matching a 1M-entry listing
    /// takes 120-200 ms (`benches/benches/mask_select.rs`), so only the
    /// copy of the visible names happens here; the regex runs on the core
    /// runtime and the matching ids, sorted, come back to be applied.
    /// The receiver yields how many entries changed, or `None` when the
    /// listing was re-read, re-sorted or re-filtered in between (the ids
    /// would no longer mean what the user saw), in which case nothing is
    /// applied.
    pub(crate) fn apply_mask(
        &mut self,
        mask: NameMask,
        include_dirs: bool,
        select: bool,
        cx: &mut Context<Self>,
    ) -> tokio::sync::oneshot::Receiver<Option<u64>> {
        let snapshot = self.state.read(cx).delegate().model().visible_names();
        let generation = snapshot.generation();
        // The model's own generation restarts with every listing, so a
        // reread (a live refresh, T-3.2.5) landing while the match runs
        // could carry the same number: the listing generation tells them
        // apart.
        let listing = self.state.read(cx).delegate().nav_generation();
        let (matched_tx, matched_rx) = tokio::sync::oneshot::channel();
        self.tokio_handle.spawn_blocking(move || {
            let _ = matched_tx.send(mask_matches(&snapshot, &mask, include_dirs));
        });
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        cx.spawn(async move |this, cx| {
            let applied = match matched_rx.await {
                Ok(ids) => this
                    .update(cx, |this, cx| {
                        this.state.update(cx, |state, cx| {
                            if state.delegate().nav_generation() != listing {
                                return None;
                            }
                            let delegate = state.delegate_mut();
                            let current = delegate.model().generation() == generation;
                            let changed = delegate.change_selection(!select, |model| {
                                current.then(|| model.set_selected_ids(select, &ids))
                            })?;
                            cx.notify();
                            Some(changed)
                        })
                    })
                    .ok()
                    .flatten(),
                Err(_) => None,
            };
            let _ = result_tx.send(applied);
        })
        .detach();
        result_rx
    }

    pub(crate) fn with_selection(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut FileTableDelegate),
    ) {
        self.state.update(cx, |state, cx| {
            f(state.delegate_mut());
            cx.notify();
        });
    }

    /// Shift+Up/Down: range-select by one row, same in-view scroll check
    /// as plain cursor movement.
    fn extend_selection(&mut self, delta: i64, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            let Some(len) = Some(delegate.model().order().len()).filter(|&len| len > 0) else {
                return;
            };
            let current = delegate.cursor_row().map_or(-1, |row| row as i64);
            if current < 0 && delta < 0 {
                return; // on "..": nothing above it
            }
            let target = (current + delta).clamp(0, len as i64 - 1) as usize;
            delegate.extend_selection_to(target);
            if !state.visible_range().rows().contains(&target) {
                state.scroll_to_row(target, cx);
            }
            cx.notify();
        });
    }

    /// Shift+PgUp/PgDn: same page-size-aware delta as
    /// [`Self::move_cursor_by_page`], applied to range-select instead of
    /// plain movement.
    fn extend_selection_by_page(&mut self, direction: i64, cx: &mut Context<Self>) {
        // Reads `page` through a non-exclusive borrow that ends before
        // `extend_selection` opens its own `self.state.update` -- calling
        // that from inside an outer `self.state.update` closure here
        // would double-borrow the same entity.
        let page = self.page_size(cx) as i64;
        self.extend_selection(direction * page, cx);
    }

    /// Shift+Home/End: range-select to either end, always scrolling --
    /// same reasoning as `move_cursor_to`'s doc comment.
    fn extend_selection_to_edge(&mut self, row: usize, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            if state.delegate().model().order().is_empty() {
                return;
            }
            state.delegate_mut().extend_selection_to(row);
            let row = state.delegate().cursor_row().expect("just set, non-empty");
            state.scroll_to_row(row, cx);
            cx.notify();
        });
    }

    /// T-4.3.8 (FR-SEL-06): a real left click's full effect, built entirely
    /// out of the same primitives the keyboard already uses -- there's
    /// nothing mouse-specific about *how* selection changes, only about
    /// *when* each existing method fires. `row_ix` is a display-row index
    /// (see [`FileTableDelegate::model_row`]'s doc comment); `modifiers`
    /// is read live from `window.modifiers()` at the call site, since
    /// `TableEvent::SelectRow` itself carries none.
    ///
    /// Shift+click (range-select) and Ctrl+click (toggle) behave the same
    /// under every [`MouseMode`] -- only a *plain*, unmodified click's
    /// effect on selection depends on it: `Windows` selects just this row
    /// (Explorer's convention), `Norton`/`None` move the cursor only,
    /// leaving selection for the right-click menu (Norton) or the
    /// keyboard alone (`None`) to handle -- see `MouseMode`'s own doc
    /// comment. Clicking the synthetic ".." row only ever moves the
    /// cursor onto it, regardless of modifiers: there's no entry there to
    /// select (`cursor_row` is `None` while the cursor is on it).
    fn handle_left_click(&mut self, row_ix: usize, modifiers: Modifiers, cx: &mut Context<Self>) {
        // FR-NAV-13's exit list explicitly includes "mouse click".
        let row_ix = self.state.update(cx, |state, cx| {
            cx.notify();
            state.delegate_mut().end_quick_search_at(row_ix)
        });
        let Some(model_row) = self.state.read(cx).delegate().model_row(row_ix) else {
            self.move_cursor_to(row_ix, cx);
            return;
        };
        if modifiers.shift {
            self.extend_selection_to_edge(model_row, cx);
            return;
        }
        self.move_cursor_to(row_ix, cx);
        if modifiers.control {
            self.toggle_selection(cx);
            return;
        }
        if self.state.read(cx).delegate().mouse_mode() == MouseMode::Windows {
            self.with_selection(cx, |delegate| delegate.deselect_all());
            self.toggle_selection(cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn click_row_for_test(&mut self, row: usize, cx: &mut Context<Self>) {
        self.handle_left_click(row, Modifiers::none(), cx);
    }

    /// FR-NAV-07/FR-NAV-13: clears the active quick-search/quick-filter
    /// session, if any -- the single exit path every exit condition
    /// (Escape, idle timeout, jump-mode cursor movement, mouse click,
    /// navigation, focus loss) funnels through. A no-op if no session is
    /// active, so every caller can invoke this unconditionally rather
    /// than checking first. See `FileTableDelegate::clear_quick_search`
    /// for the actual state-clearing logic this wraps with `cx.notify()`.
    pub(crate) fn exit_quick_search(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.delegate_mut().clear_quick_search();
            cx.notify();
        });
    }

    /// The user gives the search up: see
    /// [`FileTableDelegate::leave_quick_search`].
    fn leave_quick_search(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            delegate.leave_quick_search();
            if let Some(row) = delegate.display_row() {
                state.scroll_to_row(row, cx);
            }
            cx.notify();
        });
    }

    /// The "non-search cursor movement" half of FR-NAV-13's exit list
    /// (arrows, Home/End, PgUp/PgDn) -- unlike [`Self::exit_quick_search`],
    /// this only exits an active *jump*-mode session. Filter mode is
    /// deliberately *not* exited by cursor movement -- this codebase's
    /// own judgment call (design.md doesn't say either way): every
    /// mainstream type-ahead filter (Explorer, VS Code's Quick Open, ...)
    /// lets you arrow through the already-filtered results without
    /// cancelling the filter, and cancelling it here would make filter
    /// mode useless for anything beyond a single keystroke.
    fn exit_quick_search_if_jump(&mut self, cx: &mut Context<Self>) {
        let is_jump =
            self.state.read(cx).delegate().quick_search_mode() == Some(QuickSearchMode::Jump);
        if is_jump {
            self.exit_quick_search(cx);
        }
    }

    /// FR-NAV-07/FR-NAV-13: appends `c` to the active session's query
    /// buffer, starting a new one (in `quick_search_default_mode`) if
    /// none is active yet. The `on_key_down` listener in [`Self::render`]
    /// is this method's only caller -- see that listener's own doc
    /// comment for why raw keystroke capture is even safe to add without
    /// double-handling any of this view's already-bound actions.
    fn push_quick_search_char(&mut self, c: char, cx: &mut Context<Self>) {
        if self.state.read(cx).delegate().awaiting_listing() {
            return; // no rows to search yet
        }
        let generation = self.state.update(cx, |state, _cx| {
            let default_mode = state.delegate().quick_search_default_mode();
            let delegate = state.delegate_mut();
            let session = delegate
                .quick_search
                .get_or_insert_with(|| QuickSearchState {
                    mode: default_mode,
                    query: String::new(),
                    generation: 0,
                    jump_match: None,
                    filter_match_count: None,
                    before: None,
                });
            session.query.push(c);
            session.generation += 1;
            session.generation
        });
        self.apply_quick_search(cx);
        self.schedule_quick_search_idle_timeout(generation, cx);
    }

    /// UAT: Backspace is `nav.open_parent_and_select`'s own binding (see
    /// `navigate_to_parent`'s doc comment), and GPUI's bubble-phase
    /// `on_key_down` listener that feeds `push_quick_search_char` only
    /// ever sees a keystroke nothing else already claimed (again, see
    /// that listener's own doc comment in [`Self::render`]) -- so a bound
    /// action always wins over raw capture, and Backspace mid-query was
    /// silently navigating away instead of editing the typed text. Routed
    /// through its own `NavigateParentBackspace` action/handler
    /// (`handle_backspace`, below) rather than added to the raw listener,
    /// since the raw listener never gets a chance to run for a bound key
    /// at all.
    ///
    /// This codebase's own judgment call, same footing as
    /// `QuickSearchMode`'s Ctrl+P behavior (design.md doesn't specify
    /// quick-search text editing at all): removes the last character:
    /// if that empties the query, the whole session exits outright
    /// (nothing left to search/filter for -- same end state as never
    /// having started one) rather than sitting at an empty, no-op query.
    fn pop_quick_search_char(&mut self, cx: &mut Context<Self>) {
        let generation = self.state.update(cx, |state, _cx| {
            let session = state.delegate_mut().quick_search.as_mut()?;
            session.query.pop();
            if session.query.is_empty() {
                None
            } else {
                session.generation += 1;
                Some(session.generation)
            }
        });
        match generation {
            Some(generation) => {
                self.apply_quick_search(cx);
                self.schedule_quick_search_idle_timeout(generation, cx);
            }
            None => self.leave_quick_search(cx),
        }
    }

    /// `NavigateParentBackspace`'s handler -- Backspace does double duty:
    /// edits the active quick-search/quick-filter session's query if one
    /// is active (see [`Self::pop_quick_search_char`]'s doc comment for
    /// why this needs its own action rather than reusing `NavigateParent`
    /// directly), or goes up to the parent directory exactly like
    /// Ctrl+PgUp/Alt+Up otherwise. Deliberately *not* extended to those
    /// two -- they're deliberate chorded gestures, not something typed by
    /// accident mid-query the way a bare Backspace is, so they keep
    /// navigating up unconditionally even while a session is active.
    fn handle_backspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.read(cx).delegate().quick_search_mode().is_some() {
            self.pop_quick_search_char(cx);
        } else {
            self.navigate_to_parent(window, cx);
        }
    }

    /// `Ctrl+P` (`QuickFilterToggle`): starts a fresh session in `Filter`
    /// mode if none is active (this codebase's own choice -- Ctrl+P
    /// always means "filter," regardless of `quick_search_default_mode`,
    /// so its behavior is simple to document even though it's
    /// occasionally redundant with plain typing when the configured
    /// default already is `Filter`), or flips the active session's mode
    /// between `Jump`/`Filter` otherwise -- the query buffer carries over
    /// either way, immediately re-applied under the new mode.
    fn toggle_quick_filter(&mut self, cx: &mut Context<Self>) {
        if self.state.read(cx).delegate().awaiting_listing() {
            return; // no rows to filter yet
        }
        let generation = self.state.update(cx, |state, _cx| {
            let delegate = state.delegate_mut();
            match delegate.quick_search.as_mut() {
                Some(session) => {
                    session.mode = session.mode.toggled();
                    session.generation += 1;
                }
                None => {
                    delegate.quick_search = Some(QuickSearchState {
                        mode: QuickSearchMode::Filter,
                        query: String::new(),
                        generation: 0,
                        jump_match: None,
                        filter_match_count: None,
                        before: None,
                    });
                }
            }
            delegate
                .quick_search
                .as_ref()
                .expect("just set above")
                .generation
        });
        self.apply_quick_search(cx);
        self.schedule_quick_search_idle_timeout(generation, cx);
    }

    /// The wrapper `push_quick_search_char`/`toggle_quick_filter` both
    /// call after touching `self.quick_search` itself -- see
    /// `FileTableDelegate::apply_quick_search`'s own doc comment for the
    /// actual scoring/filtering work.
    fn apply_quick_search(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            // UAT: the cursor was jumping to the best match even when it
            // fell outside the currently visible scroll range, with
            // nothing bringing the viewport along -- always scroll to
            // wherever the cursor actually ends up after each keystroke,
            // same as every other cursor-moving command in this file
            // already does.
            if let Some(row) = state.delegate_mut().apply_quick_search() {
                state.scroll_to_row(row, cx);
            }
            cx.notify();
        });
    }

    /// FR-NAV-13's idle-timeout exit condition: schedules
    /// `exit_quick_search` to run `self.quick_search_idle_timeout` after
    /// this keystroke, unless a newer keystroke (a higher `generation`)
    /// has since landed. `cx.spawn` futures in this codebase have no
    /// exposed cancellation handle (unlike, say,
    /// `Workspace`'s `SESSION_PERIODIC_SAVE_INTERVAL` loop, which polls
    /// indefinitely rather than needing a one-shot reset per keystroke),
    /// so comparing generations after the timer fires is what makes an
    /// earlier keystroke's stale timer a no-op once a newer one has kept
    /// the session alive.
    ///
    /// UAT: `Filter` mode is meant to be *browsed* -- the whole point of
    /// narrowing the listing is to then stop and look at what's left, and
    /// this timer used to cancel the regime out from under the user for
    /// doing exactly that. `Jump` mode has no equivalent "stop and look"
    /// use (it's a one-shot "land on this row" gesture, and a stale
    /// highlighted match left up indefinitely would be confusing), so it
    /// keeps the original auto-cancel. The check reads the *current* mode
    /// when the timer actually fires, not the mode at schedule time --
    /// `Ctrl+P` (`toggle_quick_filter`) can flip a session between the two
    /// mid-session, and this way a Jump session that gets toggled to
    /// Filter before its own timer fires correctly survives, while one
    /// toggled back to Jump correctly doesn't (the toggle itself
    /// reschedules a fresh timer either way, so there's always a
    /// currently-live timer whose fire-time mode check is the one that
    /// matters).
    fn schedule_quick_search_idle_timeout(&mut self, generation: u64, cx: &mut Context<Self>) {
        let timeout = self.quick_search_idle_timeout;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(timeout).await;
            let _ = this.update(cx, |this, cx| {
                let delegate = this.state.read(cx).delegate();
                let still_current = delegate.quick_search_generation() == Some(generation);
                let is_filter = delegate.quick_search_mode() == Some(QuickSearchMode::Filter);
                if still_current && !is_filter {
                    this.exit_quick_search(cx);
                }
            });
        })
        .detach();
    }

    /// The core "change directory" primitive T-4.3.1's other navigation
    /// methods build on: updates `location`, flips the table to its
    /// loading state immediately (visual feedback while the new listing
    /// is in flight, same as the very first load), and re-spawns both
    /// background queries (`spawn_directory_load`/`spawn_volume_stats_load`)
    /// against the new directory.
    ///
    /// `history`: see [`History`]; it changes only when the tab really
    /// goes there.
    ///
    /// `next_cursor`: see [`NextCursor`].
    ///
    /// The new listing sorts by whatever this tab's *current* sort is
    /// (read back out of the live model via `sort_options()`), not a
    /// hardcoded Name-ascending default -- T-4.3.7: sorting by e.g. Size
    /// and then navigating into a subdirectory should keep sorting by
    /// Size, the same way TC itself treats sort as a per-panel/per-tab
    /// setting that survives ordinary navigation, not something each
    /// fresh directory listing resets on its own. This is also what makes
    /// session-restored sort state (`TabRestore::sort`, applied only to
    /// the very first load in `Self::new`) actually stick past the first
    /// navigation after restore, rather than reverting on the next
    /// directory change.
    ///
    /// T-4.3.2's tab lock: if [`Self::locked_navigation`] is set (this
    /// tab is locked *without* `lock_dir_change`), this doesn't navigate
    /// at all -- it hands `dir` to that callback instead, which opens a
    /// new, unlocked tab at `dir` and leaves this tab exactly where it
    /// was, matching TC's real locked-tab behaviour. `window` only exists
    /// on this signature for that redirect (constructing the new tab's
    /// `FileTable` needs a live `Window`, same as this one's own
    /// constructor does) -- the ordinary in-place-navigation path below
    /// never touches it.
    /// T-4.3.5: the directory hotlist's "navigate to the selected
    /// bookmark" entry point -- `navigate_to` itself is private to this
    /// module (every existing caller, `EnterDirectory`/`NavigateParent`/
    /// etc., is `FileTable`'s own `on_action` wiring), but `workspace.rs`'s
    /// hotlist overlay is a sibling module and needs to reach into
    /// whichever panel currently has focus. Thin passthrough: same
    /// `History::Push`/`NextCursor::First` a plain "go to this
    /// directory" gesture already uses (matching `navigate_to_home`'s own
    /// call), same locked-tab redirect and quick-search invalidation
    /// `navigate_to` itself already handles for every other caller.
    pub(crate) fn navigate_to_path(
        &mut self,
        dir: impl Into<PanelLocation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigate_to(dir.into(), History::Push, NextCursor::First, window, cx);
    }

    /// T-5.3.7's "go to file": opens `folder` with the cursor on `name`,
    /// which a search found there. An archive is opened first, and as with a
    /// typed path no key is meant for the rows shown until then. What is
    /// gone meanwhile is said, and the panel goes as far as there is a way.
    pub(crate) fn navigate_to_and_select(
        &mut self,
        folder: PanelLocation,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cursor = NextCursor::Found(name);
        match folder {
            PanelLocation::Virtual(at) if !self.holds(&at) => {
                self.travel(archive::Trip::found(at, cursor, History::Push), window, cx);
            }
            folder => self.navigate_to(folder, History::Push, cursor, window, cx),
        }
    }

    /// Says that what a search found is gone from the folder now shown.
    fn tell_missed(&mut self, cx: &mut Context<Self>) {
        let missed = self
            .state
            .update(cx, |state, _| state.delegate_mut().missed.take());
        if let Some(key) = missed {
            let name = escape_for_display(listed_name(&key));
            let message = if self.state.read(cx).delegate().is_ambiguous(&key) {
                format!(
                    "The name of \u{201c}{name}\u{201d} is not valid text (UTF-8), and others \
                     here look the same, so Duet can\u{2019}t tell which one was found."
                )
            } else {
                format!(
                    "\u{201c}{name}\u{201d} is no longer in \u{201c}{}\u{201d}.",
                    self.location.label()
                )
            };
            self.live_notice(message, Notice::Warning, cx);
        }
    }

    /// Re-lists this table's own `location` in place -- no history
    /// entry (this isn't a navigation, `location` doesn't change), and
    /// deliberately bypasses `navigate_to`'s locked-tab redirect: a
    /// locked tab still needs to reflect what `location` actually
    /// contains right now, since locking only guards against navigating
    /// *elsewhere*, not against seeing real, current content in place.
    /// T-5.2.1: called on both panels once a background copy/move job
    /// finishes (`Workspace::render`'s `pending_panel_refresh` drain), so
    /// a panel showing a directory that job touched picks up what's
    /// really on disk instead of showing stale rows (moved-away sources,
    /// missing new destinations) until the user manually re-navigates.
    /// Shares `navigate_to`'s reload steps (quick-search invalidation,
    /// generation bump, `spawn_directory_load`/`spawn_volume_stats_load`)
    /// but not its `window`/lock-redirect handling -- nothing here needs
    /// a live `Window`.
    ///
    /// FR-SEL-04: the cursor stays on its entry (by name; on the same row
    /// if that entry is gone), and with `keep_selection` the selected
    /// entries that still exist stay selected. The caller decides:
    /// the reread after a job follows
    /// `selection.restore_selection_after_operation`, every other reread
    /// keeps the selection. Computed directory sizes (FR-SEL-02) stay
    /// unless the directory's modification time moved -- the same rule as
    /// a live refresh (T-3.2.5); walks still computing are cancelled. The
    /// fresh listing is swapped in without the loading state
    /// ([`FileTableDelegate::apply_live_listing`]).
    pub(crate) fn reread_current_dir(&mut self, keep_selection: bool, cx: &mut Context<Self>) {
        self.cancel_dir_sizes(cx);
        // The fresh listing shows whatever the watcher had reported.
        self.live.throttle.clear();
        self.live.changes.clear();
        if self.location.is_virtual() {
            self.exit_quick_search(cx);
            self.refresh_archive(keep_selection, true, cx);
            return;
        }
        if self.is_branch_view() {
            self.reread_branch_view(keep_selection, cx);
            return;
        }
        if self.fed.is_some() {
            self.reread_fed_listing(keep_selection, cx);
            return;
        }
        let Some(dir) = self.local_dir().map(Path::to_path_buf) else {
            return;
        };
        self.exit_quick_search(cx);
        cx.emit(FileTableEvent::DirectoryChanged);
        let generation = self
            .state
            .update(cx, |state, _| state.delegate_mut().bump_nav_generation());
        // Holds live refreshes back until it lands: one starting now would
        // supersede it, and with it `keep_selection = false`.
        self.live.in_flight = Some(generation);
        spawn_reread(
            dir.clone(),
            self.tokio_handle.clone(),
            self.state.clone(),
            RereadKind {
                dir: dir.clone(),
                changed: None,
                keep_selection,
                live: false,
            },
            generation,
            cx,
        );
        spawn_volume_stats_load(dir, self.tokio_handle.clone(), generation, cx);
    }

    /// T-3.2.5: whether this is the tab its panel shows. Only the visible
    /// tab points its panel's watch (one inotify watch per panel, not per
    /// tab); a hidden tab ignores changes, and when it is shown again its
    /// listing is checked against the disk once the watch is in place.
    /// Called by `Panel` whenever its active tab may have changed.
    pub(crate) fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.live.visible == visible {
            return;
        }
        self.live.visible = visible;
        if visible {
            self.live.full_check = true;
            self.restart_live_watch(cx);
        } else {
            // The panel's watch is the newly visible tab's now.
            self.live.watching = None;
            self.live.throttle.clear();
            self.live.changes.clear();
        }
    }

    /// T-3.2.5: hands this tab its panel's watch.
    pub(crate) fn set_panel_watch(&mut self, watch: PanelWatch) {
        self.live.panel_watch = Some(watch);
    }

    /// T-3.2.5: stops this tab's live refresh for good -- its tab was
    /// closed, whoever still holds the entity.
    pub(crate) fn stop_live_refresh(&mut self) {
        self.live.enabled = false;
        self.live.watching = None;
        self.live.panel_watch = None;
    }

    /// What the footer says first when reading the folder again failed:
    /// the rows shown are out of date. As an archive that can't be read
    /// again says it ([`Self::archive_status_text`]).
    pub(crate) fn out_of_date_text(&self) -> Option<&'static str> {
        (self.fed.is_none() && self.live.stale.is_some()).then_some("Out of date (F2 retries)")
    }

    /// What the footer says about live refresh (T-3.2.5), if anything:
    /// that it is off, or that this directory is polled (a network or
    /// FUSE mount, or out of inotify watches), so changes made elsewhere
    /// show up seconds late.
    pub(crate) fn live_refresh_marker(&self) -> Option<&'static str> {
        if self.fed.is_some() {
            return None;
        }
        if !self.live.enabled {
            return Some("auto-refresh off");
        }
        match &self.live.watching {
            Some((_, Some(true))) => Some("polling for changes"),
            _ => None,
        }
    }

    /// As if the setting were `on`, for [`Self::live_refresh_marker`].
    #[cfg(test)]
    pub(crate) fn set_auto_refresh_for_test(&mut self, on: bool, cx: &mut Context<Self>) {
        self.live.enabled = on;
        cx.notify();
    }

    /// Live rereads this tab has started (T-3.2.5).
    #[cfg(test)]
    pub(crate) fn live_rereads(&self) -> u64 {
        self.live.rereads
    }

    /// When each live reread started, on the executor's clock (T-3.2.5).
    #[cfg(test)]
    pub(crate) fn live_reread_times(&self) -> &[Instant] {
        &self.live.reread_times
    }

    /// The last notice live refresh showed (T-3.2.5).
    #[cfg(test)]
    pub(crate) fn last_notice_kind_for_test(&self) -> Option<Notice> {
        self.live.last_kind
    }

    #[cfg(test)]
    pub(crate) fn last_live_notice(&self) -> Option<&str> {
        self.live.last_notice.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn forget_live_notice(&mut self) {
        self.live.last_notice = None;
    }

    /// How many failures to list or watch the shown folder this tab has
    /// handled, whether it said anything or not.
    #[cfg(test)]
    pub(crate) fn failures_handled(&self) -> u64 {
        self.live.failures_handled
    }

    /// The directory this tab watches (T-3.2.5) and whether the watch is
    /// in place yet; `None` while it does not watch.
    #[cfg(test)]
    pub(crate) fn watching(&self) -> Option<(&Path, bool)> {
        self.live
            .watching
            .as_ref()
            .map(|(dir, ready)| (dir.as_path(), ready.is_some()))
    }

    /// Whether this tab has a change waiting for a live reread (T-3.2.5).
    #[cfg(test)]
    pub(crate) fn live_refresh_pending(&self) -> bool {
        self.live.throttle.is_dirty()
    }

    /// How long after a look at a changing place the next one comes.
    #[cfg(test)]
    pub(crate) fn live_interval(&self) -> Duration {
        self.live.throttle.interval()
    }

    /// See `RefreshThrottle::longest`.
    #[cfg(test)]
    pub(crate) fn longest_archive_interval(&self) -> Duration {
        self.live.throttle.longest()
    }

    /// Points the panel's watch at `location` -- unless this tab is
    /// hidden, live refresh is off, the tab shows a fed listing, or the
    /// directory was found unreadable -- and forgets changes reported for
    /// whatever was watched before. Its events arrive through
    /// [`Self::live_event`] (routed by `Panel` to its visible tab).
    fn restart_live_watch(&mut self, cx: &mut Context<Self>) {
        self.live.throttle.clear();
        self.live.throttle.forget_cost();
        self.live.changes.clear();
        self.live.watching = None;
        self.live.watched_id = None;
        if !self.live.enabled || !self.live.visible || self.fed.is_some() {
            return;
        }
        // For an archive, the folder its file is in ([`Self::live_event`]
        // picks out what concerns the file).
        let Some(dir) = self.location.folder_on_disk() else {
            return;
        };
        if self.live.denied.as_ref() == Some(&dir) {
            return;
        }
        let Some(watch) = &self.live.panel_watch else {
            return;
        };
        watch.point_at(Some(dir.clone()), &self.tokio_handle);
        self.live.watching = Some((dir, None));
        cx.notify();
    }

    /// An event of the panel's watch (T-3.2.5); acted on only if it is
    /// about the directory this tab watches.
    pub(crate) fn live_event(&mut self, event: LiveEvent, cx: &mut Context<Self>) {
        let watched = self.live.watching.as_ref().map(|(dir, _)| dir.clone());
        let archive = self.location.container_on_disk();
        match event {
            LiveEvent::Changed {
                dir,
                update: WatchUpdate::Changed(paths),
            } if Some(&dir) == watched.as_ref()
                && archive
                    .as_ref()
                    .is_some_and(|file| !paths.contains(file) && !paths.contains(&dir)) => {}
            // The folder cannot be watched: the archive itself says whether
            // it is still there.
            LiveEvent::Failed { dir, .. }
                if archive.is_some() && Some(&dir) == watched.as_ref() =>
            {
                self.live_signal(cx);
            }
            LiveEvent::Changed { dir, update } if Some(&dir) == watched.as_ref() => {
                if let WatchUpdate::Changed(paths) = &update
                    && paths.contains(&dir)
                {
                    self.live.rewatch = true;
                }
                self.live.changes.add(&dir, update);
                self.live_signal(cx);
            }
            LiveEvent::Ready {
                dir,
                polling,
                seq,
                dir_id,
            } if Some(&dir) == watched.as_ref() => {
                if let Some((_, ready)) = &mut self.live.watching {
                    *ready = Some(polling);
                }
                self.live.watched_id = dir_id;
                cx.notify();
                // A change made after the listing was read and before the
                // watch was in place would otherwise be missed -- and a
                // tab shown again may show something long gone.
                if self.state.read(cx).delegate().loading {
                    self.live.pending_ready = Some(seq);
                } else {
                    self.ready_check(seq, cx);
                }
            }
            LiveEvent::Failed {
                dir,
                failure: ListFailure::Other,
            } if Some(&dir) == watched.as_ref() => {
                // The watch could not be set up, which by itself says
                // nothing of the rows: one listing, off the UI thread,
                // tells whether the folder can still be read. A listing on
                // its way tells that anyway.
                if !self.state.read(cx).delegate().loading && self.unlisted.is_none() {
                    self.verify_listing(cx);
                }
            }
            LiveEvent::Failed { dir, failure } if Some(&dir) == watched.as_ref() => {
                self.listing_failed(&dir, failure, cx);
            }
            _ => {}
        }
    }

    /// A load of `dir` landed (every load reports here): re-points a
    /// watch whose directory was replaced, and runs a check that was
    /// waiting for it.
    fn listing_loaded(&mut self, dir: PathBuf, snap: ListingSnap, cx: &mut Context<Self>) {
        let current = self.location == dir;
        if current {
            self.tell_missed(cx);
        }
        let was_stale = current && self.live.stale.take().is_some();
        if was_stale {
            // The footer's "out of date" goes.
            cx.notify();
        }
        self.live.listing = Some((dir, snap));
        if current && (self.unlisted.take().is_some() || was_stale) {
            // It can be read after all: follow it again. Also after a
            // failure that was not a denial: the watch may have failed
            // with the listing (`LiveEvent::Failed`), and a footer
            // without "out of date" promises the rows follow the folder.
            self.live.denied = None;
            self.restart_live_watch(cx);
            return;
        }
        let replaced = matches!(
            (snap.dir_id, self.live.watched_id),
            (Some(listed), Some(watched)) if listed != watched
        );
        let rewatch = std::mem::take(&mut self.live.rewatch) || replaced;
        if current && rewatch && self.live.watching.is_some() {
            // `rm -rf d && mkdir d`, or `d` renamed away and made again:
            // the old watch is on a deleted or moved directory.
            self.restart_live_watch(cx);
            return;
        }
        if let Some(seq) = self.live.pending_ready.take() {
            self.ready_check(seq, cx);
        }
    }

    /// The watch is in place (its `Ready` carried `seq`): makes sure no
    /// change slipped in between reading the listing shown and the watch
    /// starting. A listing read after the watch was in place is fine as
    /// it is; otherwise the directory's modification time is compared
    /// with the one taken when that listing began (one `stat`, not a
    /// second listing per navigation), and a tab shown again is compared
    /// entry by entry, since a file may have changed size or time.
    fn ready_check(&mut self, seq: u64, cx: &mut Context<Self>) {
        let full = std::mem::take(&mut self.live.full_check);
        if self.location.is_virtual() {
            // Looking whether its file is still the same is one `stat`.
            self.live_signal(cx);
            return;
        }
        let shown = self
            .live
            .listing
            .as_ref()
            .filter(|(dir, _)| self.location == *dir)
            .map(|(_, snap)| *snap);
        let Some(shown) = shown.filter(|_| !full) else {
            self.verify_listing(cx);
            return;
        };
        if shown.seq > seq {
            return;
        }
        let Some(dir) = self.local_dir().map(Path::to_path_buf) else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let stat_dir = dir.clone();
        self.tokio_handle.spawn_blocking(move || {
            let _ = tx.send(dir_mtime(&stat_dir));
        });
        cx.spawn(async move |this, cx| {
            let Ok(now) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.location != dir || !this.live.visible {
                    return;
                }
                match now {
                    Ok(mtime) if Some(mtime) == shown.dir_mtime => {}
                    Ok(_) => {
                        this.live.changes.add(&dir, WatchUpdate::RescanNeeded);
                        this.live_signal(cx);
                    }
                    Err(err) => this.listing_failed(&dir, ListFailure::of_io(&err), cx),
                }
            });
        })
        .detach();
    }

    /// Lists `location` off the UI thread and compares it with what the
    /// tab shows; a difference is a change (a reread), a vanished or
    /// unreadable directory is handled as such.
    fn verify_listing(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.local_dir().map(Path::to_path_buf) else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let list_dir = dir.clone();
        self.tokio_handle.spawn(async move {
            let result = list_directory(list_dir)
                .await
                .map(|(entries, unfinished)| (ListingFingerprint::of(&entries), unfinished));
            let _ = tx.send(result);
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.location != dir || !this.live.visible {
                    return;
                }
                match result {
                    Ok(fingerprint) => {
                        let shown = this
                            .live
                            .listing
                            .as_ref()
                            .filter(|(at, _)| *at == dir)
                            .map(|(_, snap)| (snap.fingerprint, snap.unfinished));
                        if shown != Some(fingerprint) {
                            this.live.changes.add(&dir, WatchUpdate::RescanNeeded);
                            this.live_signal(cx);
                        } else if this.live.stale.take().is_some() {
                            // It can be read, and the rows are what it
                            // holds: they are no longer out of date, and
                            // the folder is followed again, as after a
                            // listing that recovers ([`Self::listing_loaded`]).
                            this.live.denied = None;
                            this.restart_live_watch(cx);
                            cx.notify();
                        }
                    }
                    Err(err) => this.listing_failed(&dir, err.failure, cx),
                }
            });
        })
        .detach();
    }

    /// Listing `dir`, which this tab shows, failed. With rows of `dir` to
    /// keep, see [`Self::listing_failed`]; without (it was being opened, or
    /// failed before), there is nothing to show but the reason.
    fn load_failed(&mut self, dir: &Path, failure: ListFailure, cx: &mut Context<Self>) {
        let unlisted = self.unlisted.is_some() || self.state.read(cx).delegate().awaiting_listing();
        if failure == ListFailure::Gone || !unlisted || self.location != *dir {
            self.listing_failed(dir, failure, cx);
            return;
        }
        let name = display_name(dir);
        let message = if failure == ListFailure::Denied {
            format!(
                "\u{201c}{name}\u{201d} cannot be read: you do not have permission to list \
                 this folder."
            )
        } else {
            format!("\u{201c}{name}\u{201d} cannot be read: listing this folder failed.")
        };
        self.show_unlisted(dir, message, cx);
    }

    /// Leaves the panel at `dir` with no rows but `..`, saying why.
    fn show_unlisted(&mut self, dir: &Path, message: String, cx: &mut Context<Self>) {
        self.clear_unlisted(dir.parent().is_some(), cx);
        self.stop_following(dir, cx);
        self.live_notice(message, Notice::Error, cx);
    }

    /// No rows but `..`, and the footer says so.
    fn clear_unlisted(&mut self, has_parent: bool, cx: &mut Context<Self>) {
        self.unlisted = Some("This folder cannot be read. F2 tries again");
        // No rows are left to be out of date.
        self.live.stale = None;
        self.state.update(cx, |state, cx| {
            state.delegate_mut().listing_unavailable(has_parent);
            state.refresh(cx);
            cx.notify();
        });
    }

    /// The footer's word on a folder whose rows are not here: still being
    /// read, or unreadable.
    pub(crate) fn no_rows_text(&self, cx: &App) -> Option<&'static str> {
        if self.state.read(cx).delegate().awaiting_listing() {
            return Some("Reading this folder\u{2026}");
        }
        self.unlisted
    }

    /// `dir`, which this tab shows, could not be listed or watched.
    fn listing_failed(&mut self, dir: &Path, failure: ListFailure, cx: &mut Context<Self>) {
        if self.location != *dir {
            return;
        }
        #[cfg(test)]
        {
            self.live.failures_handled += 1;
        }
        match failure {
            ListFailure::Gone => self.directory_gone(cx),
            ListFailure::Denied => {
                if self.live.denied.as_deref() == Some(dir) {
                    return;
                }
                self.stop_following(dir, cx);
                if self.state.read(cx).delegate().awaiting_listing() {
                    // Only the watch failed so far; the listing on its way
                    // decides what the panel shows and says.
                    return;
                }
                self.live.stale = Some(dir.to_path_buf());
                let name = display_name(dir);
                self.live_notice(
                    format!(
                        "\u{201c}{name}\u{201d} can no longer be read; the panel shows it as it \
                         was and stops following its changes."
                    ),
                    Notice::Error,
                    cx,
                );
                cx.notify();
            }
            ListFailure::Other => {
                if self.unlisted.is_some() || self.state.read(cx).delegate().awaiting_listing() {
                    // No rows of `dir` to keep: the listing on its way, or
                    // the one that failed, says what there is to say.
                    return;
                }
                // EIO from a damaged folder, a mount whose server is gone:
                // the rows stay as they were, marked out of date in the
                // footer, and live refresh goes on, so the folder shows
                // again by itself once it can be read. Said once per
                // spell, not at every change the watch reports meanwhile.
                let told = self.live.stale.as_deref() == Some(dir);
                self.live.stale = Some(dir.to_path_buf());
                if !told {
                    let name = display_name(dir);
                    self.live_notice(
                        format!(
                            "\u{201c}{name}\u{201d} can\u{2019}t be read now; the list may be out \
                             of date. F2 tries again."
                        ),
                        Notice::Warning,
                        cx,
                    );
                }
                cx.notify();
            }
        }
    }

    /// A reread of `dir` failed. One the user asked for (F2, Ctrl+R) or a
    /// job's is answered even when the folder was found unreadable
    /// before -- denied or failing -- as the footer's "F2 retries"
    /// promises; a live one only once per spell ([`Self::listing_failed`]).
    fn reread_failed(
        &mut self,
        dir: &Path,
        failure: ListFailure,
        asked: bool,
        cx: &mut Context<Self>,
    ) {
        if asked && self.live.stale.as_deref() == Some(dir) {
            self.live.stale = None;
            if failure == ListFailure::Denied {
                // Still denied: `listing_failed` says so again (and the
                // watch, stopped already, stays stopped).
                self.live.denied = None;
            }
        }
        self.load_failed(dir, failure, cx);
    }

    /// TC's behaviour when the shown directory is deleted, renamed away or
    /// replaced: walk up, off the UI thread, to the nearest ancestor that
    /// can be listed and show it, and say so in a notice. The cursor is on
    /// `..`, on no entry: a key pressed for a file of the vanished
    /// directory just as the panel moves must not reach anything in the
    /// ancestor -- not even an entry of the vanished name, which is
    /// another one, made since (a clean build, a git checkout).
    fn directory_gone(&mut self, cx: &mut Context<Self>) {
        let Some(gone) = self.local_dir().map(Path::to_path_buf) else {
            return;
        };
        if self.live.relocating.as_ref() == Some(&gone) {
            return;
        }
        self.live.relocating = Some(gone.clone());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let walk_from = gone.clone();
        self.tokio_handle.spawn_blocking(move || {
            let found = walk_from
                .ancestors()
                .skip(1)
                .find(|dir| std::fs::read_dir(dir).is_ok())
                .map(Path::to_path_buf);
            let _ = tx.send(found);
        });
        cx.spawn(async move |this, cx| {
            let found = rx.await.ok().flatten();
            let _ = this.update(cx, |this, cx| {
                // A walk for a directory the tab has since left decides
                // nothing, and must not clear a newer walk's mark.
                if this.location != gone {
                    return;
                }
                this.live.relocating = None;
                let Some(target) = found else {
                    // Not even `/` can be listed: keep what is shown and
                    // stop following it, as for an unreadable directory.
                    if this.state.read(cx).delegate().awaiting_listing() {
                        let name = display_name(&gone);
                        let message = format!("\u{201c}{name}\u{201d} can\u{2019}t be reached.");
                        this.show_unlisted(&gone, message, cx);
                        return;
                    }
                    this.stop_following(&gone, cx);
                    let message = format!(
                        "\u{201c}{}\u{201d} can\u{2019}t be reached; the panel shows it as it \
                         was and stopped following it.",
                        gone.display()
                    );
                    this.live_notice(message, Notice::Error, cx);
                    return;
                };
                // FR-NAV-03: a tab locked with directory changes allowed
                // whose locked directory vanished is locked where the
                // walk landed (owner decision, G3 review), so going back
                // to the base cannot land on a missing directory again.
                let base_moved = this.lock_root.as_ref().is_some_and(|root| *root == gone);
                let message = if base_moved {
                    format!(
                        "Folder \u{201c}{}\u{201d} no longer exists; showing \u{201c}{}\u{201d}; \
                         this tab\u{2019}s locked folder is now \u{201c}{}\u{201d}.",
                        gone.display(),
                        target.display(),
                        target.display()
                    )
                } else {
                    format!(
                        "Folder \u{201c}{}\u{201d} no longer exists; showing \u{201c}{}\u{201d}.",
                        gone.display(),
                        target.display()
                    )
                };
                if base_moved {
                    this.lock_root = Some(target.clone().into());
                    cx.emit(FileTableEvent::LockRootMoved);
                }
                this.keeping_opening(cx, |this, cx| {
                    this.navigate_in_place(target.into(), History::Keep, NextCursor::Parent, cx);
                });
                this.live_notice(message, Notice::Info, cx);
            });
        })
        .detach();
    }

    /// Stops watching `dir` until the tab navigates; the listing stays.
    fn stop_following(&mut self, dir: &Path, cx: &mut Context<Self>) {
        self.live.denied = Some(dir.to_path_buf());
        self.live.watching = None;
        self.live.throttle.clear();
        // A hidden tab (e.g. one sent back to its locked directory as it
        // was left, FR-NAV-03) does not hold the panel's watch: the shown
        // tab does, and keeps it.
        if self.live.visible
            && let Some(watch) = &self.live.panel_watch
        {
            watch.point_at(None, &self.tokio_handle);
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn no_reread_in_flight(&self) -> bool {
        self.live.in_flight.is_none()
    }

    /// Starts [`Self::directory_gone`]'s walk up for the shown directory,
    /// as if it had vanished.
    #[cfg(test)]
    pub(crate) fn relocate_for_test(&mut self, cx: &mut Context<Self>) {
        self.directory_gone(cx);
    }

    /// Keeps `message` for the tests.
    #[cfg_attr(not(test), allow(unused_variables, clippy::unused_self))]
    fn record_notice(&mut self, message: &str) {
        #[cfg(test)]
        {
            self.live.last_notice = Some(message.to_string());
        }
    }

    /// Shows `message` as a non-modal notice in this tab's window.
    fn live_notice(&mut self, message: String, kind: Notice, cx: &mut Context<Self>) {
        if matches!(self.location, PanelLocation::Local(_)) {
            tracing::info!(target: "duet_ui::file_table", "{message}");
        }
        self.archive_notice(message, kind, cx);
    }

    /// The same, for what may have a name out of an archive in it: those can
    /// be encrypted, so the log does not get it.
    fn archive_notice(&mut self, message: String, kind: Notice, cx: &mut Context<Self>) {
        self.record_notice(&message);
        #[cfg(test)]
        {
            self.live.last_kind = Some(kind);
        }
        let Some(window) = self.live.window else {
            return;
        };
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| {
                // One live-refresh notice at a time: a newer one replaces it
                // rather than stacking. An error, which stays until it is
                // dismissed, gives way only to the next error.
                let notification = match kind {
                    Notice::Info => toast::info(message).id::<LiveRefreshNotice>(),
                    Notice::Warning => toast::warning(message).id::<LiveRefreshNotice>(),
                    Notice::Error => toast::error(message).id::<LiveErrorNotice>(),
                };
                window.push_notification(notification, cx);
            });
        });
    }

    /// Whether the panel's folder is still being read, or left for a path
    /// just entered ([`Self::is_leaving`]); then a key that
    /// needs an entry does nothing, and this says so. Once per key: a key
    /// held down does not say it over and over.
    pub(crate) fn tell_still_reading(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let message = if self.is_leaving() {
            "Still going to the folder you asked for; nothing was done."
        } else if self.state.read(cx).delegate().awaiting_listing() {
            "Still reading this folder; nothing was done."
        } else {
            return false;
        };
        let now = cx.background_executor().now();
        let last = self.told_reading.replace(now);
        if last.is_none_or(|last| now.saturating_duration_since(last) > KEY_HELD) {
            self.record_notice(message);
            window.push_notification(toast::info(message).id::<StillReadingNotice>(), cx);
        }
        true
    }

    /// [`Self::with_selection`] for a key, which needs the rows.
    fn select_by_key(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut FileTableDelegate),
    ) {
        if !self.tell_still_reading(window, cx) {
            self.with_selection(cx, f);
        }
    }

    /// Something changed in `location`: reread now or later, per the
    /// throttle.
    fn live_signal(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let blocked = self.live_blocked(cx);
        let step = self.live.throttle.signal(now, blocked);
        self.live_step(step, cx);
    }

    fn live_step(&mut self, step: ThrottleStep, cx: &mut Context<Self>) {
        match step {
            ThrottleStep::Idle => {}
            ThrottleStep::Refresh => self.live_reread(cx),
            ThrottleStep::WaitUntil(at) => {
                let delay = at.saturating_duration_since(cx.background_executor().now());
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = this.update(cx, |this, cx| {
                        let now = cx.background_executor().now();
                        let blocked = this.live_blocked(cx);
                        let step = this.live.throttle.fired(now, blocked);
                        this.live_step(step, cx);
                    });
                })
                .detach();
            }
        }
    }

    /// Whether a live reread now would disrupt something: a quick search
    /// (its match and filter belong to this listing; the reread waits
    /// until it ends), a listing already loading (navigation -- it shows
    /// the change anyway, or the next reread does), or a reread still
    /// reading.
    fn live_blocked(&self, cx: &App) -> bool {
        let delegate = self.state.read(cx).delegate();
        delegate.quick_search.is_some()
            || delegate.loading
            || self.live.in_flight == Some(delegate.nav_generation())
    }

    /// T-3.2.5's reread: lists `location` again off the UI thread and
    /// swaps the fresh listing in without the loading state, keeping the
    /// selection, the cursor and directory sizes by name
    /// ([`FileTableDelegate::apply_live_listing`]). Unlike
    /// [`Self::reread_current_dir`] it ends no quick search (it never runs
    /// during one), cancels no size walk, and is no `DirectoryChanged`
    /// (nothing to persist). The free-space figure follows at most every
    /// few seconds.
    fn live_reread(&mut self, cx: &mut Context<Self>) {
        if !self.live.visible || self.fed.is_some() {
            return;
        }
        if self.location.is_virtual() {
            self.live.changes.take();
            self.live.rereads += 1;
            self.refresh_archive(true, false, cx);
            return;
        }
        let Some(dir) = self.local_dir().map(Path::to_path_buf) else {
            return;
        };
        let changed = self.live.changes.take();
        let generation = self
            .state
            .update(cx, |state, _| state.delegate_mut().bump_nav_generation());
        self.live.in_flight = Some(generation);
        self.live.rereads += 1;
        let now = cx.background_executor().now();
        #[cfg(test)]
        self.live.reread_times.push(now);
        tracing::debug!(
            target: "duet_ui::file_table",
            changed = changed.as_ref().map_or(-1, |names| names.len() as i64),
            "live refresh of {}",
            dir.display()
        );
        spawn_reread(
            dir.clone(),
            self.tokio_handle.clone(),
            self.state.clone(),
            RereadKind {
                dir: dir.clone(),
                changed,
                keep_selection: true,
                live: true,
            },
            generation,
            cx,
        );
        let volume_due = self
            .live
            .volume_refreshed
            .is_none_or(|at| now >= at + VOLUME_REFRESH_INTERVAL);
        if volume_due {
            self.live.volume_refreshed = Some(now);
            spawn_volume_stats_load(dir, self.tokio_handle.clone(), generation, cx);
        }
    }

    /// The reread of `generation` is over; `cost` is what applying a live
    /// one took on the UI thread (`None`: not live, failed or superseded).
    fn live_reread_done(&mut self, generation: u64, cost: Option<Duration>) {
        if self.live.in_flight == Some(generation) {
            self.live.in_flight = None;
        }
        if let Some(cost) = cost {
            self.live.throttle.record_cost(cost);
        }
    }

    /// T-5.3.7's "feed to panel": shows `model` -- search hits named by
    /// their path relative to `root`, from [`fed_model`] -- as this tab's listing, with `root`
    /// as `location` (see [`FedListing`]). A navigation like any other:
    /// the previous directory goes onto the history and a quick search
    /// ends. A locked tab is `Panel::feed_listing`'s business (it opens a
    /// new tab first), so this does not consult `locked_navigation`.
    pub(crate) fn show_fed_listing(
        &mut self,
        root: PathBuf,
        label: String,
        mut model: DirectoryModel,
        cx: &mut Context<Self>,
    ) {
        // As `navigate_in_place` does: an archive being opened no longer
        // takes the tab, and one it was in is closed.
        self.forget_opening(cx);
        self.mount = None;
        self.archive_stale = false;
        self.cancel_dir_sizes(cx);
        self.exit_quick_search(cx);
        if self.view_mode == ViewMode::Tree {
            let back = self.list_mode;
            self.set_view_mode(back, cx);
        }
        let from = self.leaving(cx);
        self.history_back.push(from);
        self.history_forward.clear();
        self.location = root.clone().into();
        self.unlisted = None;
        self.fed = Some(FedListing {
            label,
            kind: FedKind::Search,
        });
        self.branch = None;
        // A fed listing is not `root`'s own: nothing to watch.
        self.restart_live_watch(cx);
        cx.emit(FileTableEvent::DirectoryChanged);
        let generation = self.state.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            let generation = delegate.bump_nav_generation();
            let sort = delegate.model().sort_options();
            // (Sorting takes long, and is mostly done already.)
            if model.sort_options() != sort {
                model.set_sort_options(sort);
            }
            delegate.set_model(model);
            delegate.set_has_parent_row(true);
            delegate.set_loading(false);
            if let Some(row) = delegate.display_row() {
                state.scroll_to_row(row, cx);
            }
            state.refresh(cx);
            cx.notify();
            generation
        });
        spawn_volume_stats_load(root, self.tokio_handle.clone(), generation, cx);
    }

    /// T-5.3.7: the fed listing this tab shows, if it shows one.
    pub(crate) fn fed_listing(&self) -> Option<&FedListing> {
        self.fed.as_ref()
    }

    /// [`Self::reread_current_dir`] for a fed listing: every entry is
    /// re-stat'ed off the UI thread; the ones that are gone (moved,
    /// deleted) drop out, the rest get fresh metadata. The cursor stays
    /// on the same entry -- or, if that one went, on the same row -- and
    /// surviving selected entries stay selected, so deleting a few hits
    /// out of a long result list does not lose the user's place.
    fn reread_fed_listing(&mut self, keep_selection: bool, cx: &mut Context<Self>) {
        // The entries are checked with `lstat`, which knows no archive.
        let Some(root) = self.local_dir().map(Path::to_path_buf) else {
            return;
        };
        self.exit_quick_search(cx);
        let (generation, names) = self.state.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            let generation = delegate.bump_nav_generation();
            let model = delegate.model();
            let entries = model.entries();
            let names: Vec<String> = model
                .full_order()
                .iter()
                .map(|&ix| EntryId::new(ix))
                // Cannot be looked up again by that name.
                .filter(|&id| !entries.flags(id).name_lossy())
                .map(|id| entries.name(id).to_string())
                .collect();
            delegate.set_loading(true);
            cx.notify();
            (generation, names)
        });
        let (tx, rx) = tokio::sync::oneshot::channel();
        let dir = root.clone();
        self.tokio_handle.spawn_blocking(move || {
            let mut numbers = duet_search::FileNumbers::default();
            let fresh: Vec<(String, duet_types::Metadata)> = names
                .into_iter()
                .filter_map(|name| {
                    let path = root.join(&name);
                    let meta = std::fs::symlink_metadata(&path).ok()?;
                    Some((name, numbers.metadata(&path, &meta)))
                })
                .collect();
            let _ = tx.send(fresh);
        });
        let state = self.state.clone();
        let tokio = self.tokio_handle.clone();
        cx.spawn(async move |_this, cx| {
            let Ok(fresh) = rx.await else {
                return;
            };
            let named = fresh.iter().map(|(name, now)| (name.as_str(), now));
            let own = jobs_removed(&state, &dir, named, keep_selection, &tokio, cx).await;
            let _ = state.update(cx, |state, cx| {
                let delegate = state.delegate_mut();
                if delegate.nav_generation() != generation {
                    return;
                }
                // Now, not when the entries began to be checked: what the
                // user did meanwhile counts.
                let place = delegate.keep_place(&own);
                let selected = if keep_selection {
                    delegate.selected_names()
                } else {
                    HashSet::new()
                };
                let sort = delegate.model().sort_options();
                let mut model = DirectoryModel::new();
                let mut keep = Vec::new();
                for (name, metadata) in &fresh {
                    let id = model.entries_mut().push(name, metadata);
                    if selected.contains(name) {
                        keep.push(id);
                    }
                }
                model.set_sort_options(sort);
                model.select_many(keep);
                delegate.keep_quick_filter(&mut model);
                delegate.set_model(model);
                delegate.set_has_parent_row(true);
                delegate.put_back(place, &own);
                delegate.refresh_quick_search();
                delegate.set_loading(false);
                if let Some(row) = delegate.display_row() {
                    state.scroll_to_row(row, cx);
                }
                state.refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn navigate_to(
        &mut self,
        location: PanelLocation,
        history: History,
        next_cursor: NextCursor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let PanelLocation::Virtual(at) = &location
            && !self.holds(at)
        {
            // Another archive: opened first, whatever the lock says about
            // where it is then shown.
            let on_failure = match history {
                History::Push | History::Keep => archive::OnFailure::Stay,
                // Staying would leave the history stuck on this entry.
                History::Back | History::Forward => archive::OnFailure::Beside(location.clone()),
            };
            self.travel(
                archive::Trip {
                    to: crate::archives::Destination::Place(at.clone()),
                    history,
                    next_cursor,
                    on_failure,
                    after: None,
                    in_place: false,
                },
                window,
                cx,
            );
            return;
        }
        if let Some(handler) = self.locked_navigation.clone() {
            handler(location, window, cx);
            return;
        }
        self.navigate_in_place(location, history, next_cursor, cx);
    }

    /// [`Self::navigate_to`] without the locked-tab redirect: also what
    /// leaving a vanished directory uses (T-3.2.5), where a lock cannot
    /// keep the tab on a directory that is gone.
    ///
    /// Inside an archive it goes only to a place in the archive the tab has
    /// open; another one needs [`Self::travel`].
    fn navigate_in_place(
        &mut self,
        location: PanelLocation,
        history: History,
        next_cursor: NextCursor,
        cx: &mut Context<Self>,
    ) {
        match location {
            PanelLocation::Local(dir) => {
                self.forget_opening(cx);
                // Leaving an archive closes it, here if this tab was its
                // last user (the table does the work off the UI thread).
                self.mount = None;
                self.archive_stale = false;
                let (generation, sort) =
                    self.begin_navigation(dir.clone().into(), history, next_cursor, cx);
                let state = self.state.clone();
                let tokio = self.tokio_handle.clone();
                load_folder(&dir, &tokio, &state, sort, generation, cx);
            }
            PanelLocation::Virtual(at) => {
                if !self.holds(&at) {
                    debug_assert!(false, "{at} is not in the archive this tab has open");
                    return;
                }
                self.forget_opening(cx);
                let (generation, sort) =
                    self.begin_navigation(PanelLocation::Virtual(at), history, next_cursor, cx);
                self.load_from_archive(sort, generation, cx);
            }
        }
    }

    /// What every navigation does before its listing is there: moves the
    /// tab to `location` and `history` with it, ends what belonged to the
    /// old listing, and says which listing is awaited and how it is sorted.
    /// `next_cursor`: where the cursor goes once it is there.
    fn begin_navigation(
        &mut self,
        location: PanelLocation,
        history: History,
        next_cursor: NextCursor,
        cx: &mut Context<Self>,
    ) -> (u64, (SortColumn, bool)) {
        // Up to a folder on the way here (a breadcrumb, Ctrl+\, `cd ..`):
        // onto the entry that leads back, as with Backspace.
        let from = self.leaving(cx);
        let next_cursor = match next_cursor {
            // Out of search results or a branch view.
            NextCursor::First if self.fed.is_some() && location == self.location => {
                from.clone().back()
            }
            NextCursor::First => NextCursor::named(self.location.child_towards(&location)),
            next => next,
        };
        let next_cursor = match history {
            History::Push | History::Keep => self.as_last_seen(&location, next_cursor),
            History::Back | History::Forward => next_cursor,
        };
        let next_cursor = self.out_of_a_flat_listing(&location, next_cursor, cx);
        // T-5.3.7: any navigation replaces a fed listing with a real one;
        // T-6.1.13: dropping a branch view's walk stops it.
        self.fed = None;
        self.branch = None;
        self.cancel_dir_sizes(cx);
        // A quick-search session's `JumpMatch`/filter both refer to
        // *this* listing -- navigating away invalidates them outright
        // (this is also the single choke point every other navigation
        // method funnels through, so this alone covers Enter/Backspace/
        // Ctrl+\/Alt+Home/Alt+Left/Alt+Right too, not just this call
        // site).
        self.exit_quick_search(cx);
        match history {
            History::Push => {
                self.history_back.push(from);
                self.history_forward.clear();
            }
            History::Keep => {}
            History::Back => {
                self.history_back.pop();
                self.history_forward.push(from);
            }
            History::Forward => {
                self.history_forward.pop();
                self.history_back.push(from);
            }
        }
        self.location = location;
        if self.location.is_virtual() && self.view_mode == ViewMode::Tree {
            let back = self.list_mode;
            self.set_view_mode(back, cx);
        }
        self.launch_pause = Pause::begun();
        self.unlisted = None;
        self.live.denied = None;
        self.live.stale = None;
        self.live.listing = None;
        self.live.pending_ready = None;
        self.live.full_check = false;
        self.live.rewatch = false;
        self.live.relocating = None;
        self.restart_live_watch(cx);
        cx.emit(FileTableEvent::DirectoryChanged);
        let (generation, sort_options) = self.state.update(cx, |state, cx| {
            let generation = state.delegate_mut().bump_nav_generation();
            let sort_options = state.delegate().model().sort_options();
            state.delegate_mut().leave_listing(next_cursor);
            cx.notify();
            (generation, sort_options)
        });
        (generation, (sort_options.column, sort_options.ascending))
    }

    /// Enter (`nav.enter_dir`; Ctrl+PgDn on a directory): descends into the directory
    /// under the cursor, or -- if the cursor is on the synthetic ".." row
    /// (T-4.3.1) -- goes up instead, same as Backspace. A no-op if the
    /// cursor isn't on either. Following a symlink into its target
    /// directory (`nav.follow_symlink`) and opening/executing a file (the
    /// other half of plain Enter's real TC behaviour, `nav.open_or_enter`)
    /// are both out of scope here; see the module doc comment.
    fn enter_cursor_directory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.view_mode == ViewMode::Tree {
            // Read the node here rather than going through the tree's
            // `on_enter` callback: that callback updates this entity, and
            // this is already inside an update of it (the mouse path,
            // from the tree's own click listener, uses the callback).
            let Some(path) = self.tree.as_ref().map(|tree| tree.read(cx).cursor_path()) else {
                return;
            };
            let back = self.list_mode;
            self.set_view_mode(back, cx);
            self.navigate_to(path.into(), History::Push, NextCursor::First, window, cx);
            return;
        }
        if self.tell_still_reading(window, cx) {
            return;
        }
        if self.state.read(cx).delegate().cursor_on_parent() {
            self.navigate_to_parent(window, cx);
            return;
        }
        let name = self.state.read(cx).delegate().cursor_dir_name();
        if self.tell_lossy_names(true, window, cx) {
            return;
        }
        if let Some(name) = name {
            let Some(target) = self.location.join(&name) else {
                return;
            };
            self.accept_cursor(cx);
            self.navigate_to(target, History::Push, NextCursor::First, window, cx);
        } else {
            self.open_cursor_file(window, cx);
        }
    }

    /// The cursor entry's full path when it is a file (anything but a
    /// directory or the ".." row) -- what Enter acts on.
    #[cfg(test)]
    pub(crate) fn cursor_file_path(&self, cx: &App) -> Option<PathBuf> {
        let (name, kind, _) = self.state.read(cx).delegate().cursor_entry_info()?;
        (kind != EntryKind::Directory).then(|| self.current_dir().join(name))
    }

    /// What "Open"/"Open With" act on: [`Self::file_targets`] without
    /// the directories, as a launch opens files; nothing inside an archive.
    pub(crate) fn open_targets(&self, cx: &App) -> Vec<OpenTarget> {
        let Some(dir) = self.local_dir() else {
            return Vec::new();
        };
        self.file_targets(cx)
            .files
            .into_iter()
            .filter(|file| file.kind != EntryKind::Directory)
            .map(|file| OpenTarget {
                path: dir.join(file.name),
                executable: file.mode.is_some_and(|m| m & 0o111 != 0),
            })
            .collect()
    }

    /// T-5.3.3: what Ctrl+C / Ctrl+X put on the clipboard -- the selection
    /// when there is one, else the cursor entry; directories included,
    /// the ".." row never. Nothing inside an archive, whose entries are no
    /// files another program could open.
    pub(crate) fn clipboard_targets(&self, cx: &App) -> Vec<PathBuf> {
        self.clipboard_locations(cx)
            .iter()
            .filter_map(|location| location.local_dir().map(Path::to_path_buf))
            .collect()
    }

    /// The same entries for copying their names or paths as text, which
    /// works inside an archive too.
    pub(crate) fn clipboard_locations(&self, cx: &App) -> Vec<PanelLocation> {
        self.file_targets(cx)
            .files
            .into_iter()
            .filter_map(|file| self.location.join(&file.name))
            .collect()
    }

    /// T-5.3.4: Enter on a file -- the cursor file only, whatever is
    /// selected (Total Commander's rule for Enter).
    pub(crate) fn open_cursor_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((name, kind, mode)) = self.state.read(cx).delegate().cursor_entry_info() else {
            return;
        };
        if self.tell_lossy_names(true, window, cx) {
            return;
        }
        if kind == EntryKind::Directory {
            return;
        }
        let may_start = self.launch_pause.takes_a_press(cx);
        if self.enter_named_archive(&name, mode, may_start, window, cx) {
            return;
        }
        let Some(dir) = require_local(&self.location, LocalAction::Open, window, cx) else {
            return;
        };
        if !may_start {
            return;
        }
        self.accept_cursor(cx);
        let target = OpenTarget {
            path: dir.join(&name),
            executable: mode.is_some_and(|m| m & 0o111 != 0),
        };
        self.open_files(vec![target], window, cx);
    }

    /// "Open" (`file.open_default`): the selection or the cursor file --
    /// see [`Self::open_targets`].
    pub(crate) fn open_selection_or_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if require_local(&self.location, LocalAction::Open, window, cx).is_none() {
            return;
        }
        if self.tell_still_reading(window, cx) || self.tell_lossy_names(false, window, cx) {
            return;
        }
        if self.tell_marks_left_out(window, cx) {
            return;
        }
        if !self.launch_pause.takes_a_press(cx) {
            return;
        }
        let targets = self.open_targets(cx);
        self.open_files(targets, window, cx);
    }

    /// For a command without a dialog: says which marked files it leaves
    /// out. Whether that is all of them, and there is nothing to do.
    pub(crate) fn tell_marks_left_out(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let targets = self.file_targets(cx);
        let nothing = targets.why_nothing();
        let message = match nothing {
            Some(why) => why.to_string(),
            None => targets.left_out().join(" "),
        };
        if !message.is_empty() {
            self.record_notice(&message);
            window.push_notification(toast::info(message).id::<MarksLeftOutNotice>(), cx);
        }
        nothing.is_some()
    }

    /// Resolves and launches `targets` on the Tokio runtime
    /// (`launcher::open_default_many`: MIME lookup, overrides,
    /// executables, the association database, grouping per
    /// application), and toasts whatever could not be started. The
    /// listing itself is untouched.
    fn open_files(
        &mut self,
        targets: Vec<OpenTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        self.launch_pause = Pause::begun();
        cx.notify();
        let overrides = LaunchSettings::overrides(cx);
        let source = launcher::TablesSource::current(cx);
        let archives = crate::archives::Archives::current(&self.tokio_handle, cx);
        let (tx, rx) = tokio::sync::oneshot::channel::<(Vec<String>, Vec<String>)>();
        self.tokio_handle.spawn(async move {
            // A file no program opens may still be an archive: say how to
            // look inside.
            if let [target] = targets.as_slice()
                && launcher::is_unassociated(source.clone(), &overrides, target)
                && let Ok(file) = crate::archives::container_path(&target.path)
                && archives.is_archive(&file).await
            {
                let name = display_name(&target.path);
                let hint = format!(
                    "No application is associated with \u{201c}{name}\u{201d}. Press Ctrl+PgDn \
                     to open it as a folder."
                );
                let _ = tx.send((Vec::new(), vec![hint]));
                return;
            }
            let _ = tx.send(launcher::open_default_many(source, &overrides, &targets));
        });
        cx.spawn_in(window, async move |this, cx| {
            let (labels, errors) = rx
                .await
                .unwrap_or_else(|_| (Vec::new(), vec![launcher::NOT_STARTED.to_string()]));
            let _ = this.update_in(cx, |this, window, cx| {
                if !labels.is_empty() {
                    tracing::info!(target: "duet_ui::launcher", "opened with {}", labels.join(", "));
                }
                if !errors.is_empty() {
                    let message = errors.join("\n");
                    this.record_notice(&message);
                    window.push_notification(toast::error(message), cx);
                }
            });
        })
        .detach();
    }

    /// Ctrl+PgUp/Alt+Up, and Backspace via [`Self::handle_backspace`]
    /// (`nav.open_parent_and_select`): goes up one level, then -- once
    /// the parent's listing loads -- moves the cursor onto the directory
    /// just left ("the detail that makes navigation feel right" per this
    /// task's own AC). A no-op already at the root (`Path::parent()`
    /// returns `None`).
    pub(crate) fn navigate_to_parent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // T-6.1.13: `..` in a branch view is Ctrl+B: back to the folder's
        // own listing, the history untouched, the cursor on the folder.
        if self.is_branch_view() {
            self.toggle_branch_view(cx);
            return;
        }
        // T-5.3.7: `..` in a fed listing leads back to the search root's
        // own listing (see `FedListing`).
        if self.fed.is_some() {
            let root = self.location.clone();
            self.navigate_to(root, History::Push, NextCursor::First, window, cx);
            return;
        }
        let Some((parent, child_name)) = self.location.up() else {
            return;
        };
        self.navigate_to(
            parent,
            History::Push,
            NextCursor::named(child_name),
            window,
            cx,
        );
    }

    /// Ctrl+\ (`nav.root`): jumps to `/`. "Root of the *active drive*"
    /// once real multi-mount navigation exists (a later task); today
    /// there's only ever the one filesystem, so this simplifies to the
    /// filesystem root outright.
    ///
    /// In a tab locked with directory changes allowed it goes to the
    /// tab's locked directory instead (`lock_root`), as TC's "\" does
    /// there (TC history.txt, 02.12.16, fixed a case where "click on
    /// "\" didn't go to locked dir").
    pub(crate) fn navigate_to_root(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(base) = &self.lock_root
            && self.fed.is_none()
            && self.location == *base
        {
            // Already at the locked directory: nothing to do (no
            // history entry, no relist).
            return;
        }
        let root = self
            .lock_root
            .clone()
            .unwrap_or_else(|| PathBuf::from("/").into());
        self.navigate_to(root, History::Push, NextCursor::First, window, cx);
    }

    /// `nav.home`: jumps to `$HOME`, a no-op if it isn't set. Bound to
    /// Alt+Home -- unlike every other binding in this module,
    /// `docs/keymap-tc.csv` has *no row at all* for `nav.home` (TC
    /// predates "home directory" being as central a concept as it is on
    /// Unix), so this chord is my own reasonable-default choice, not a
    /// verified TC binding. Implemented anyway (rather than left
    /// unreachable, the call T-4.2.3's `select_same_name` made) because
    /// this task's own AC names "home" as one of the four required
    /// navigation capabilities, unlike that one.
    pub(crate) fn navigate_to_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(home) = std::env::var_os("HOME") {
            self.navigate_to(
                PathBuf::from(home).into(),
                History::Push,
                NextCursor::First,
                window,
                cx,
            );
        }
    }

    /// Alt+Left (`nav.history_back`): moves to the previous directory in
    /// this panel's own history, if any.
    pub(crate) fn navigate_history_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prev) = self.history_back.last().cloned() else {
            return;
        };
        let next = self.cursor_back_at(&prev);
        self.navigate_to(prev.place, History::Back, next, window, cx);
    }

    /// Alt+Right (`nav.history_forward`): the redo half of
    /// [`Self::navigate_history_back`].
    pub(crate) fn navigate_history_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(next) = self.history_forward.last().cloned() else {
            return;
        };
        let cursor = self.cursor_back_at(&next);
        self.navigate_to(next.place, History::Forward, cursor, window, cx);
    }

    /// Where the cursor goes when the history leads to `visited`: onto what
    /// it was on there, else onto the entry on the way to where the tab is
    /// now, else onto `..`.
    fn cursor_back_at(&self, visited: &Visited) -> NextCursor {
        let child = self.location.child_towards(&visited.place);
        let names = visited.cursor.iter().cloned().chain(child).collect();
        NextCursor::Named(names, visited.unchosen.clone())
    }

    /// `next`, for `place`: which file its entry was when the cursor was last
    /// on it there, as when the tab goes up from the folder it had entered.
    fn as_last_seen(&self, place: &PanelLocation, next: NextCursor) -> NextCursor {
        let NextCursor::Named(names, unchosen) = &next else {
            return next;
        };
        if *unchosen != Unchosen::default() {
            return next;
        }
        let latest_first = self.history_back.iter().rev();
        let seen = latest_first
            .chain(self.history_forward.iter().rev())
            .find(|visited| visited.place == *place && visited.cursor.as_ref() == names.first());
        match seen {
            // Going up to the folder is for the whole of it.
            Some(visited) if !visited.unchosen.is_above() => {
                NextCursor::Named(names.clone(), visited.unchosen.clone())
            }
            _ => next,
        }
    }

    /// The cursor to remember for a copy of the tab, for one to be opened
    /// again and for the next start.
    pub(crate) fn remembered_cursor(&self, cx: &App) -> (Option<String>, Unchosen) {
        if self.fed.is_none() {
            return (self.cursor_key(cx), self.unchosen(cx));
        }
        // They show the folder's own listing.
        let left = self.leaving(cx);
        (left.cursor, left.unchosen)
    }

    /// `next`, for `place`: out of a branch view, or search results, up to a
    /// folder that has all of them in it the cursor goes to an entry that is
    /// far more than the file it was on.
    fn out_of_a_flat_listing(
        &self,
        place: &PanelLocation,
        next: NextCursor,
        cx: &App,
    ) -> NextCursor {
        if self.fed.is_none() {
            return next;
        }
        let on = self.state.read(cx).delegate().cursor_key();
        match (next, self.location.child_towards(place), on) {
            (NextCursor::Named(names, unchosen), Some(way), Some(on))
                if names.first() == Some(&way) =>
            {
                NextCursor::Named(names, unchosen.above(format!("{way}/{on}")))
            }
            (next, ..) => next,
        }
    }

    /// The place the tab is in, for its history.
    fn leaving(&self, cx: &App) -> Visited {
        let delegate = self.state.read(cx).delegate();
        let (cursor, unchosen) = match &delegate.next_cursor {
            // Not listed yet: what the listing was to put the cursor on.
            NextCursor::Named(names, unchosen) => (names.first().cloned(), unchosen.clone()),
            NextCursor::Found(name) => (Some(name.clone()), Unchosen::default()),
            NextCursor::Restored(name, unchosen) => (name.clone(), unchosen.clone()),
            _ => (delegate.cursor_key(), self.unchosen(cx)),
        };
        // Search results and a branch view name entries by their path; the
        // history leads to the folder's own listing, and there to what the
        // entry is in, which nobody chose.
        let (cursor, unchosen) = match cursor {
            Some(path) if self.fed.is_some() => {
                let top = top_of(&path);
                let unchosen = if top == path {
                    unchosen
                } else {
                    unchosen.above(path)
                };
                (Some(top), unchosen)
            }
            Some(name) => (Some(name), unchosen),
            None => (None, unchosen.of_the_marks()),
        };
        Visited {
            place: self.location.clone(),
            cursor,
            unchosen,
        }
    }
}

impl Focusable for FileTable {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for FileTable {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Not before the rows are there.
        if !self.state.read(cx).delegate().awaiting_listing() {
            Pause::drawn(self, |this| &mut this.launch_pause, cx);
        }
        // T-4.2.6: rows listed before the icon tables finished loading get
        // their icons on the first frame after (a flag check per frame,
        // one pass over the rows once).
        self.state.update(cx, |state, cx| {
            if state.delegate_mut().resolve_pending_icons() {
                cx.notify();
            }
        });
        // T-5.3.3: re-sync the cut-name set when the marks or the
        // directory changed (one comparison per frame otherwise).
        let cut_generation = CutMarks::generation(cx);
        let fed = self.fed.is_some();
        if self.cut_sync.0 != cut_generation
            || self.cut_sync.1 != self.location
            || self.cut_sync.2 != fed
        {
            self.cut_sync = (cut_generation, self.location.clone(), fed);
            // A fed listing (T-5.3.7) names entries relative to
            // `location`, so its cut marks come from the whole subtree.
            // Nothing inside an archive can be cut.
            let names = match self.location.local_dir() {
                None => None,
                Some(dir) if fed => CutMarks::relative_names_under(cx, dir),
                Some(dir) => CutMarks::names_for(cx, dir),
            };
            self.state
                .update(cx, |state, _| state.delegate_mut().set_cut_names(names));
        }
        let state = self.state.clone();
        let this = cx.weak_entity();
        let body = self.render_body(window, cx);
        let keyboard_menu = self.render_keyboard_menu(window, cx);
        // Runs before the body's prepaint: the cursor row's probe sets the
        // slot again only if that row is painted this frame, so a row
        // scrolled out of view never leaves stale bounds behind.
        let clear_probe = {
            let slot = self.state.read(cx).delegate().cursor_bounds.clone();
            gpui::canvas(move |_, _, _| slot.set(None), |_, _, _, _| {})
                .absolute()
                .top_0()
                .left_0()
                .size_0()
        };
        div()
            .relative()
            .size_full()
            .key_context("FileTable")
            .track_focus(&self.focus_handle)
            .child(clear_probe)
            // `.track_focus()` only *registers* this div against
            // `focus_handle` -- it doesn't grab focus on click by itself,
            // and nothing else in the render tree does either (confirmed
            // by reading `gpui-component-0.5.1/src/table/state.rs`:
            // `TableState` has its own unused `focus_handle` field, never
            // `track_focus`ed anywhere, so it was never a focus target to
            // begin with). Without this, clicking the panel after focus
            // had moved elsewhere (Tab to the command line, say) left
            // focus right where it was -- explaining the reported "cursor
            // doesn't move with arrow keys after clicking the panel":
            // every `CursorUp`/`CursorDown`/etc. action above only fires
            // while this div's "FileTable" key context is actually
            // active, which requires focus to be somewhere in this
            // subtree. `on_mouse_down` (not `on_click`, which only fires
            // after a matching mouse-up) so focus moves immediately on
            // press, matching how clicking into any other focusable
            // widget behaves.
            // FR-NAV-07/FR-NAV-13's quick-search/quick-filter character
            // capture. GPUI's action-binding system is chord-based (one
            // exact keystroke string per `KeyBinding`) -- there's no way
            // to bind "any printable character," so this raw listener is
            // the only mechanism available for it. It's safe to add
            // without risking a double-handled keystroke: `Escape`,
            // `Ctrl+P`, the arrow keys, and every other bound chord in
            // this file are all matched *actions*, and GPUI's own
            // `Window::dispatch_key_event` sets `propagate_event = false`
            // ("Actions stop propagation by default during the bubble
            // phase") the moment a bound action is dispatched, *before*
            // the raw key-down listeners below it in the dispatch order
            // ever run (confirmed by reading `gpui-0.2.2/src/window.rs`)
            // -- so this listener only ever sees keystrokes nothing else
            // already claimed.
            // T-5.2.1 (post-UAT, hover suppression): a capture-phase
            // listener sees *every* keydown reaching this table,
            // unconditionally -- unlike the bubble-phase `on_key_down`
            // just below, which (per its own doc comment) only ever
            // fires for a keystroke nothing else already claimed. Bound
            // actions (`CursorUp`/`CursorDown`/etc.) stop bubble-phase
            // propagation before that listener would ever see them, but
            // the capture phase runs *first*, before any of that -- the
            // one real choke point that covers every keyboard-driven row
            // action without needing a call sprinkled into each of the
            // dozen or so `on_action` handlers below individually. See
            // `duet_widgets::theme::suppress_row_hover`'s own doc
            // comment for what this fixes and why the counterpart
            // (`unsuppress_row_hover`, on real mouse movement) is on this
            // same root div rather than per-row.
            .capture_key_down(|_event, _window, cx| {
                suppress_row_hover(cx);
            })
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if this.view_mode == ViewMode::Tree {
                    return; // the tree has no quick-search
                }
                // Not while a row menu (drawn inside this table) has
                // the keyboard: typing there must not search.
                if !this.focus_handle.is_focused(window) {
                    return;
                }
                let modifiers = &event.keystroke.modifiers;
                if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
                    return;
                }
                let Some(key_char) = event.keystroke.key_char.as_deref() else {
                    return;
                };
                let mut chars = key_char.chars();
                let Some(c) = chars.next() else {
                    return;
                };
                if chars.next().is_some() {
                    return;
                }
                this.push_quick_search_char(c, cx);
            }))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _event, window, _cx| {
                    window.focus(&this.focus_handle);
                }),
            )
            // A right-click activates the panel too, as in TC: the row
            // menu it opens acts on this panel, so this panel is the one
            // the header, the command line and every command dispatched
            // afterwards should name. The menu itself is built a frame
            // later (`ContextMenu` defers it), with this table focused.
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(|this, _event, window, _cx| {
                    window.focus(&this.focus_handle);
                }),
            )
            // Any click gives the keyboard to the table widget inside, whose
            // Up and Down go by a row of its own.
            .on_mouse_down(
                gpui::MouseButton::Middle,
                cx.listener(|this, _event, window, _cx| {
                    window.focus(&this.focus_handle);
                }),
            )
            // The other half of the hover-suppression fix above: any real
            // mouse movement anywhere within this table (not just over a
            // specific row -- `Div::on_mouse_move` fires whenever the
            // pointer is within *this* element's own hitbox, which
            // encloses every row) means the mouse is genuinely back in
            // use, so hover feedback should resume immediately.
            .on_mouse_move(|_event, _window, cx| {
                unsuppress_row_hover(cx);
            })
            .on_action(cx.listener(|this, _: &CursorUp, _window, cx| {
                this.exit_quick_search_if_jump(cx);
                this.move_cursor(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &CursorDown, _window, cx| {
                this.exit_quick_search_if_jump(cx);
                this.move_cursor(1, cx);
            }))
            .on_action(cx.listener(|this, _: &CursorLeft, _window, cx| {
                this.exit_quick_search_if_jump(cx);
                this.cursor_horizontal(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &CursorRight, _window, cx| {
                this.exit_quick_search_if_jump(cx);
                this.cursor_horizontal(1, cx);
            }))
            .on_action(cx.listener(|this, _: &ViewFull, _window, cx| {
                this.set_view_mode(ViewMode::Full, cx);
            }))
            .on_action(cx.listener(|this, _: &ViewBrief, _window, cx| {
                this.set_view_mode(ViewMode::Brief, cx);
            }))
            .on_action(cx.listener(|this, _: &ViewThumbnails, _window, cx| {
                this.set_view_mode(ViewMode::Thumbnails, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTree, window, cx| {
                if require_local(&this.location, LocalAction::TreeView, window, cx).is_some() {
                    this.toggle_tree(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SortByName, _window, cx| {
                this.sort_by_key(SortColumn::Name, cx);
            }))
            .on_action(cx.listener(|this, _: &SortByExtension, _window, cx| {
                this.sort_by_key(SortColumn::Extension, cx);
            }))
            .on_action(cx.listener(|this, _: &SortByDate, _window, cx| {
                this.sort_by_key(SortColumn::Modified, cx);
            }))
            .on_action(cx.listener(|this, _: &SortBySize, _window, cx| {
                this.sort_by_key(SortColumn::Size, cx);
            }))
            .on_action(cx.listener(|this, _: &SortUnsorted, _window, cx| {
                this.sort_by_key(SortColumn::Unsorted, cx);
            }))
            .on_action(cx.listener(|this, _: &CursorHome, _window, cx| {
                this.exit_quick_search_if_jump(cx);
                this.move_cursor_to(0, cx);
            }))
            .on_action(cx.listener(|this, _: &CursorEnd, _window, cx| {
                this.exit_quick_search_if_jump(cx);
                this.move_cursor_to(usize::MAX, cx);
            }))
            .on_action(cx.listener(|this, _: &CursorPageUp, _window, cx| {
                this.exit_quick_search_if_jump(cx);
                this.move_cursor_by_page(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &CursorPageDown, _window, cx| {
                this.exit_quick_search_if_jump(cx);
                this.move_cursor_by_page(1, cx);
            }))
            .on_action(cx.listener(|this, _: &QuickSearchCancel, _window, cx| {
                this.escape(cx);
            }))
            .on_action(cx.listener(|this, _: &QuickFilterToggle, _window, cx| {
                this.toggle_quick_filter(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleBranchView, _window, cx| {
                this.toggle_branch_view(cx);
            }))
            .on_action(cx.listener(|this, _: &OpenContextMenu, window, cx| {
                this.open_context_menu(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &ToggleSelectionAndAdvance, window, cx| {
                    if !this.tell_still_reading(window, cx) {
                        this.toggle_selection_and_advance(cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleSelection, window, cx| {
                this.toggle_selection_and_size(window, cx);
            }))
            .on_action(cx.listener(|this, _: &Reread, _window, cx| {
                this.reread_current_dir(true, cx);
            }))
            .on_action(cx.listener(|this, _: &InvertSelection, window, cx| {
                this.select_by_key(window, cx, FileTableDelegate::invert_selection);
            }))
            .on_action(cx.listener(|this, _: &SelectAll, window, cx| {
                this.select_by_key(window, cx, FileTableDelegate::select_all);
            }))
            .on_action(cx.listener(|this, _: &DeselectAll, window, cx| {
                this.select_by_key(window, cx, FileTableDelegate::deselect_all);
            }))
            .on_action(cx.listener(|this, _: &SelectSameExtension, window, cx| {
                this.select_by_key(window, cx, FileTableDelegate::select_same_extension);
            }))
            .on_action(cx.listener(|this, _: &UnselectSameExtension, window, cx| {
                this.select_by_key(window, cx, FileTableDelegate::unselect_same_extension);
            }))
            .on_action(cx.listener(|this, _: &SelectSameName, window, cx| {
                this.select_by_key(window, cx, FileTableDelegate::select_same_name);
            }))
            .on_action(cx.listener(|this, _: &SelectGroup, _window, cx| {
                this.propagate_unless_tree(cx);
            }))
            .on_action(cx.listener(|this, _: &SelectGroupFlipped, _window, cx| {
                this.propagate_unless_tree(cx);
            }))
            .on_action(cx.listener(|this, _: &UnselectGroup, _window, cx| {
                this.propagate_unless_tree(cx);
            }))
            .on_action(cx.listener(|this, _: &TopRowPlus, _window, cx| {
                this.type_into_quick_search_or_propagate('+', cx);
            }))
            .on_action(cx.listener(|this, _: &TopRowMinus, _window, cx| {
                this.type_into_quick_search_or_propagate('-', cx);
            }))
            .on_action(cx.listener(|this, _: &ExtendSelectionUp, _window, cx| {
                this.extend_selection(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &ExtendSelectionDown, _window, cx| {
                this.extend_selection(1, cx);
            }))
            .on_action(cx.listener(|this, _: &ExtendSelectionToTop, _window, cx| {
                // Not `extend_selection_to_edge`: a no-op on "..".
                this.extend_selection(i64::MIN / 2, cx);
            }))
            .on_action(
                cx.listener(|this, _: &ExtendSelectionToBottom, _window, cx| {
                    this.extend_selection_to_edge(usize::MAX, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &ExtendSelectionPageUp, _window, cx| {
                this.extend_selection_by_page(-1, cx);
            }))
            .on_action(
                cx.listener(|this, _: &ExtendSelectionPageDown, _window, cx| {
                    this.extend_selection_by_page(1, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &EnterDirectory, window, cx| {
                this.enter_cursor_directory(window, cx);
            }))
            .on_action(cx.listener(|this, _: &EnterArchive, window, cx| {
                this.enter_archive(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NavigateParent, window, cx| {
                this.navigate_to_parent(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &NavigateParentBackspace, window, cx| {
                    this.handle_backspace(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &NavigateRoot, window, cx| {
                this.navigate_to_root(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NavigateHome, window, cx| {
                this.navigate_to_home(window, cx);
            }))
            .on_action(cx.listener(|this, _: &HistoryBack, window, cx| {
                this.navigate_history_back(window, cx);
            }))
            .on_action(cx.listener(|this, _: &HistoryForward, window, cx| {
                this.navigate_history_forward(window, cx);
            }))
            // 20% smaller than `gpui-component`'s 16px default, scoped to
            // just this panel (cascades into `Table`'s header/row text) --
            // not a global theme change, so the command line, status bar,
            // and function-key bar keep their own sizes.
            .text_size(px(12.8))
            // Flexbox's default `min-width: auto` would otherwise let
            // `Table`'s declared column widths act as this view's intrinsic
            // minimum content size, which could in principle grow the
            // resizable splitter's panel past what its ratio actually asks
            // for. The splitter should always dictate the available width,
            // never the other way around; pinning `min_w` to zero here
            // rules that out regardless of how wide any column gets.
            .min_w(px(0.))
            // T-4.3.8: mouse wheel scrolling needs no code here at all --
            // `Table`'s rows are a `gpui-component` `TableState` built on
            // top of GPUI's own `uniform_list`, which wires up wheel
            // scroll natively through its `UniformListScrollHandle`
            // (confirmed by reading `gpui-component-0.5.1/src/table/
            // state.rs`'s `vertical_scroll_handle` field and
            // `.track_scroll(...)` call). Verified end-to-end with a live
            // launch over a 60-entry directory (more than fits one
            // screen) rather than a synthetic `ScrollWheelEvent` test --
            // simulating one accurately would mean hardcoding
            // `gpui-component`'s internal row-height/hitbox geometry into
            // this codebase's own tests, the exact coupling this task's
            // click-handling tests (`panel.rs`) were deliberately built
            // to avoid.
            // Not in the flow: whatever the size of what a view draws -- the
            // Brief view's rows are as many as last had room -- it never
            // makes the panel larger, which that size is measured by.
            .child(div().absolute().inset_0().overflow_hidden().child(body))
            .child(
                // Measures the panel's real width every frame (the same
                // canvas-based idiom `gpui-component`'s own
                // `ResizablePanelGroup` uses for
                // `adjust_to_container_size`, see
                // `gpui-component-0.5.1/src/resizable/panel.rs`) and feeds
                // it to `FileTableDelegate::apply_responsive_widths`. A
                // width change takes effect on the next frame, which it has
                // to ask for once this one is done: gpui drops a
                // `cx.notify()` made while it draws. It also takes
                // `TableState::refresh`: another frame alone
                // only repaints with whatever `col_groups` already holds.
                // `TableState` computes `col_groups` (the column layout it
                // actually renders from) once at construction and caches
                // it there permanently; `refresh()` is the only thing that
                // re-derives it from `TableDelegate::column()`, per that
                // method's own doc comment ("When we update columns or
                // rows, we need to refresh the table"). Skipping this call
                // silently strands every later width change -- confirmed
                // the hard way: this delegate's own `columns` field was
                // updating correctly all along, but the table kept
                // painting whatever `columns` looked like at construction.
                gpui::canvas(
                    move |bounds, window, cx| {
                        // T-4.2.5: the grid views size themselves from this.
                        let is_new = this.update(cx, |this, cx| {
                            this.record_viewport(bounds) | this.menu_anchor_moved(cx)
                        });
                        let refits = state.update(cx, |state, cx| {
                            let width = f32::from(bounds.size.width);
                            let refits = state.delegate_mut().apply_responsive_widths(width);
                            if refits {
                                state.refresh(cx);
                            }
                            refits
                        });
                        // Also for the path above, which has the same width.
                        if refits || is_new.unwrap_or(false) {
                            window.defer(cx, |window, _| window.refresh());
                        }
                    },
                    |_, _, _, _| {},
                )
                // Pinned to the corner: an absolute box with no inset
                // sits where the flow would have put it (below the body),
                // which gave the right size but not the right origin.
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .children(keyboard_menu)
    }
}

/// Lists `dir` on the core's Tokio runtime (never the GPUI/UI thread),
/// then applies the result to `state` through GPUI's foreground executor --
/// see the struct doc comment. The cursor lands where the delegate's
/// `next_cursor` says. `sort`: applied to the
/// freshly-loaded model before anything else reads it, so the very first
/// paint already shows the right order -- see `FileTable::navigate_to`'s
/// doc comment for why this is never just a hardcoded default.
/// `generation`: the `FileTableDelegate::nav_generation` this load was
/// started for -- see that field's doc comment for why the result is
/// silently discarded (not applied) if a newer navigation has started by
/// the time this completes. The table hears of the listing's fingerprint
/// (T-3.2.5), and of a directory that turned out not to exist.
fn spawn_directory_load(
    dir: PathBuf,
    tokio_handle: tokio::runtime::Handle,
    state: Entity<TableState<FileTableDelegate>>,
    sort: (SortColumn, bool),
    generation: u64,
    cx: &mut Context<FileTable>,
) {
    // Computed up front, before `dir` moves into the tokio task below --
    // `Path::parent()` is a pure path-string operation, no I/O, so there's
    // no reason to thread a `has_parent: bool` parameter through every
    // call site when the callee can just derive it from `dir` itself.
    let has_parent = dir.parent().is_some();
    let rx = spawn_listing(dir.clone(), &tokio_handle);

    cx.spawn(async move |this, cx| {
        let (entries, snap) = match rx.await {
            Ok(Ok(listing)) => listing,
            Ok(Err(err)) => {
                tracing::warn!(
                    target: "duet_ui::file_table",
                    err = ?err.message,
                    "directory listing failed"
                );
                let _ = this.update(cx, |this, cx| {
                    if this.state.read(cx).delegate().nav_generation() == generation {
                        this.load_failed(&dir, err.failure, cx);
                    }
                });
                return;
            }
            Err(_) => {
                tracing::warn!(
                    target: "duet_ui::file_table",
                    "directory-load task was dropped before completing"
                );
                let _ = this.update(cx, |this, cx| {
                    if this.state.read(cx).delegate().nav_generation() == generation {
                        this.load_failed(&dir, ListFailure::Other, cx);
                    }
                });
                return;
            }
        };

        let entry_count = entries.len();
        let updated = cx.update(|cx| {
            show_listing(
                &state,
                entries,
                has_parent,
                sort,
                generation,
                cx,
            )
        });

        match updated {
            Ok(true) => {
                tracing::info!(
                    target: "duet_ui::file_table",
                    "directory listing loaded: {entry_count} entries"
                );
                let _ = this.update(cx, |this, cx| this.listing_loaded(dir, snap, cx));
            }
            Ok(false) => {}
            Err(_) => {
                tracing::warn!(
                    target: "duet_ui::file_table",
                    "directory listing finished ({entry_count} entries) after the table view was dropped"
                );
            }
        }
    })
    .detach();
}

/// Puts a fresh listing into the table, unless `generation` is over (then
/// `false`). `sort` and the cursor: as for [`spawn_directory_load`].
fn show_listing(
    state: &Entity<TableState<FileTableDelegate>>,
    entries: Vec<DirEntry>,
    has_parent: bool,
    sort: (SortColumn, bool),
    generation: u64,
    cx: &mut App,
) -> bool {
    let mut model = DirectoryModel::new();
    for entry in entries {
        model.entries_mut().push(&entry.name, &entry.metadata);
    }
    // FR-NAV-06: the settings in effect now, not when the load
    // started, so an edit that lands mid-load is not lost.
    model.set_sort_options(SortPrefs::current(cx).options(sort.0, sort.1));
    state.update(cx, |state, cx| {
        if state.delegate().nav_generation() != generation {
            tracing::debug!(
                target: "duet_ui::file_table",
                generation,
                current = state.delegate().nav_generation(),
                "discarding stale directory listing (a newer navigation has since started)"
            );
            return false;
        }
        let delegate = state.delegate_mut();
        delegate.set_model(model);
        delegate.set_has_parent_row(has_parent);
        delegate.set_loading(false);
        // UAT: navigating up (Backspace) correctly moved the cursor back
        // onto the child directory just left (`next_cursor`), but never
        // scrolled the viewport to follow -- if that entry sat below the
        // fold in the parent's (often much longer) listing, the cursor
        // looked like it vanished off the bottom, the exact same class of
        // bug T-4.3.3's own quick-search jump had. Scrolling here
        // unconditionally (not just when it found something)
        // also covers an ordinary fresh load landing on row 0, which is a
        // no-op if the view is already scrolled to the top.
        if let Some(row) = delegate.display_row() {
            state.scroll_to_row(row, cx);
        }
        // The header's sort arrow is rebuilt from the loaded model's sort
        // by `set_model`; `refresh()` is what makes the widget pick the
        // rebuilt columns up (see `FileTable::render`).
        state.refresh(cx);
        cx.notify();
        true
    })
}

/// Starts what a tab shows once it is at the folder `dir`: the listing
/// ([`spawn_directory_load`]) and the volume's free space
/// ([`spawn_volume_stats_load`]).
fn load_folder(
    dir: &Path,
    tokio_handle: &tokio::runtime::Handle,
    state: &Entity<TableState<FileTableDelegate>>,
    sort: (SortColumn, bool),
    generation: u64,
    cx: &mut Context<FileTable>,
) {
    spawn_directory_load(
        dir.to_path_buf(),
        tokio_handle.clone(),
        state.clone(),
        sort,
        generation,
        cx,
    );
    spawn_volume_stats_load(dir.to_path_buf(), tokio_handle.clone(), generation, cx);
}

/// A listing and what live refresh needs to know about it, or why there
/// is none.
type Listing = Result<(Vec<DirEntry>, ListingSnap), ListError>;

/// What live refresh (T-3.2.5) keeps about the listing a tab shows.
#[derive(Debug, Clone, Copy)]
struct ListingSnap {
    fingerprint: ListingFingerprint,
    /// [`crate::live_refresh::next_seq`] when the read began.
    seq: u64,
    /// The directory's modification time when the read began.
    dir_mtime: Option<(i64, i64)>,
    /// The directory's `(dev, ino)` when the read began.
    dir_id: Option<(u64, u64)>,
    /// When the directory was made, where the filesystem says: one made
    /// again can get the inode number of the one deleted (ext4 does that).
    dir_created: Option<SystemTime>,
    /// How many files of a running job were left out.
    unfinished: usize,
    /// The mount the directory is on, see [`duet_ops::ShownFolder::mount`].
    dir_mount: Option<u64>,
}

impl ListingSnap {
    /// Whether the listing `next`, of the same path, is of another
    /// directory: this one was deleted or renamed away, and one made or
    /// moved in its place. Unknown counts as the same.
    fn replaced_by(&self, next: &Self) -> bool {
        fn differ<T: PartialEq>(a: Option<T>, b: Option<T>) -> bool {
            matches!((a, b), (Some(a), Some(b)) if a != b)
        }
        differ(self.dir_id, next.dir_id) || differ(self.dir_created, next.dir_created)
    }
}

/// Marks the notices live refresh shows, so a newer one replaces the last.
struct LiveRefreshNotice;

/// The same for errors.
struct LiveErrorNotice;

/// Marks what [`FileTable::tell_marks_left_out`] shows.
struct MarksLeftOutNotice;

/// Marks what [`FileTable::tell_still_reading`] shows.
struct StillReadingNotice;

/// Presses closer together than this are one key held down.
pub(crate) const KEY_HELD: Duration = Duration::from_secs(1);

/// How a notice of [`FileTable::live_notice`] looks and how long it stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Notice {
    Info,
    Warning,
    /// Something the user asked for failed: stays until dismissed.
    Error,
}

/// `dir`'s modification time, seconds and nanoseconds.
fn dir_mtime(dir: &Path) -> std::io::Result<(i64, i64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(dir)?;
    Ok((meta.mtime(), meta.mtime_nsec()))
}

/// A directory's modification time: seconds and nanoseconds.
type DirMtime = (i64, i64);

/// A directory's identity: `(dev, ino)`.
type DirId = (u64, u64);

/// `dir`'s modification time, `(dev, ino)` and creation time.
fn dir_stamp(dir: &Path) -> (Option<DirMtime>, Option<DirId>, Option<SystemTime>) {
    use std::os::unix::fs::MetadataExt as _;
    match std::fs::metadata(dir) {
        Ok(meta) => (
            Some((meta.mtime(), meta.mtime_nsec())),
            Some((meta.dev(), meta.ino())),
            meta.created().ok(),
        ),
        Err(_) => (None, None, None),
    }
}

/// The mount `dir` is on, if it is the directory `id` still.
async fn dir_mount(dir: &Path, id: Option<DirId>) -> Option<u64> {
    let on = LocalFs.device_of(&local_vpath(dir).ok()?).await.ok()?;
    on.mount_id.filter(|_| on.dev == id.map(|(dev, _)| dev))
}

/// Lists `dir` on the core runtime and fingerprints it there, noting
/// when the read began and the directory's modification time then.
fn spawn_listing(
    dir: PathBuf,
    tokio_handle: &tokio::runtime::Handle,
) -> tokio::sync::oneshot::Receiver<Listing> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio_handle.spawn(async move {
        #[cfg(test)]
        if listing_gate::pass(&dir).await == listing_gate::Pass::Lost {
            return;
        }
        let seq = crate::live_refresh::next_seq();
        let (dir_mtime, dir_id, dir_created) = dir_stamp(&dir);
        let dir_mount = dir_mount(&dir, dir_id).await;
        let result = list_directory(dir).await.map(|(entries, unfinished)| {
            let snap = ListingSnap {
                fingerprint: ListingFingerprint::of(&entries),
                seq,
                dir_mtime,
                dir_id,
                dir_created,
                unfinished,
                dir_mount,
            };
            (entries, snap)
        });
        let _ = tx.send(result);
    });
    rx
}

/// Holds back the listing of a folder, so a test can act in the window
/// between a navigation and the arrival of the new rows.
#[cfg(test)]
pub(crate) mod listing_gate {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use tokio::sync::Semaphore;

    static HELD: Mutex<Vec<(PathBuf, Arc<Semaphore>)>> = Mutex::new(Vec::new());

    /// What [`hold`] takes to keep back the answer to opening the archive
    /// `file`, or a typed path, instead of a listing. For an archive in an
    /// archive on disk: the latter's path with the former's name.
    pub(crate) fn opening(file: &Path) -> PathBuf {
        file.join("\0opening")
    }

    /// Listings of the folder wait until this is dropped.
    pub(crate) struct Held(Arc<Semaphore>);

    pub(crate) fn hold(dir: &Path) -> Held {
        let gate = Arc::new(Semaphore::new(0));
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        held.push((dir.to_path_buf(), gate.clone()));
        Held(gate)
    }

    impl Drop for Held {
        fn drop(&mut self) {
            let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
            held.retain(|(_, gate)| !Arc::ptr_eq(gate, &self.0));
            self.0.close();
        }
    }

    impl Held {
        /// Its listings end without a result, as if their task had died.
        pub(crate) fn lose(&self) {
            self.0.add_permits(1);
        }
    }

    #[derive(PartialEq)]
    pub(crate) enum Pass {
        Go,
        Lost,
    }

    pub(crate) async fn pass(dir: &Path) -> Pass {
        let gate = {
            let held = HELD.lock().unwrap_or_else(|e| e.into_inner());
            held.iter().find(|(d, _)| d == dir).map(|(_, g)| g.clone())
        };
        if let Some(gate) = gate {
            // Ends when the gate closes, or with a permit from `lose`.
            if gate.acquire().await.is_ok() {
                return Pass::Lost;
            }
        }
        Pass::Go
    }

    /// A folder whose listings fail, with what, and how many did.
    type FailingEntry = (PathBuf, i32, Arc<AtomicUsize>);

    static FAILING: Mutex<Vec<FailingEntry>> = Mutex::new(Vec::new());

    /// Listings of the folder fail with the OS error `errno` (`EIO` from
    /// a damaged folder, say) until this is dropped. The folder itself is
    /// left alone.
    pub(crate) struct Failing(Arc<AtomicUsize>);

    pub(crate) fn fail(dir: &Path, errno: i32) -> Failing {
        let mut failing = FAILING.lock().unwrap_or_else(|e| e.into_inner());
        let count = Arc::new(AtomicUsize::new(0));
        failing.push((dir.to_path_buf(), errno, count.clone()));
        Failing(count)
    }

    impl Failing {
        /// How many listings failed so far, so that a test can wait for
        /// one that leaves nothing else to see.
        pub(crate) fn failed(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl Drop for Failing {
        fn drop(&mut self) {
            let mut failing = FAILING.lock().unwrap_or_else(|e| e.into_inner());
            // This guard's entry only: another guard on the same folder
            // still has its listings fail.
            if let Some(i) = failing
                .iter()
                .position(|(_, _, count)| Arc::ptr_eq(count, &self.0))
            {
                failing.remove(i);
            }
        }
    }

    /// The error listings of `dir` are to fail with, if any; counted as
    /// failed.
    pub(crate) fn failure(dir: &Path) -> Option<i32> {
        let failing = FAILING.lock().unwrap_or_else(|e| e.into_inner());
        let (_, errno, count) = failing.iter().find(|(d, _, _)| d == dir)?;
        count.fetch_add(1, Ordering::SeqCst);
        Some(*errno)
    }
}

/// How the free-space figure follows a directory under constant change:
/// at most this often (T-3.2.5).
const VOLUME_REFRESH_INTERVAL: Duration = Duration::from_secs(3);

/// What a reread ([`spawn_reread`]) keeps and reports.
struct RereadKind {
    /// The folder read; empty in an archive, which no job changes.
    dir: PathBuf,
    /// The entries a watcher named as changed, `None` when unknown (and
    /// for F2): see [`FileTableDelegate::apply_live_listing`].
    changed: Option<HashSet<String>>,
    keep_selection: bool,
    /// A live refresh (T-3.2.5): its cost paces the next one.
    live: bool,
}

/// Re-lists `dir` (the directory the table shows) on the core runtime and
/// swaps the result in with [`FileTableDelegate::apply_live_listing`] --
/// no loading state; selection, cursor, range anchor and directory sizes
/// kept by name -- unless a newer listing generation started meanwhile.
/// The view follows the cursor only if the cursor was in view before and
/// the swap moved it; otherwise the entry at the top of the view stays at
/// the top. A live reread tells the table how long the swap took on the
/// UI thread, which paces the next one; every reread reports the new
/// listing's fingerprint, or a directory that is gone or unreadable.
fn spawn_reread(
    dir: PathBuf,
    tokio_handle: tokio::runtime::Handle,
    state: Entity<TableState<FileTableDelegate>>,
    reread: RereadKind,
    generation: u64,
    cx: &mut Context<FileTable>,
) {
    let has_parent = dir.parent().is_some();
    let rx = spawn_listing(dir.clone(), &tokio_handle);
    cx.spawn(async move |this, cx| {
        let listing = match rx.await {
            Ok(Ok(listing)) => Some(listing),
            Ok(Err(err)) => {
                tracing::debug!(
                    target: "duet_ui::file_table",
                    ?dir,
                    err = ?err.message,
                    "reread failed"
                );
                let _ = this.update(cx, |this, cx| {
                    if this.state.read(cx).delegate().nav_generation() == generation {
                        this.reread_failed(&dir, err.failure, !reread.live, cx);
                    }
                });
                None
            }
            Err(_) => {
                // The task ended without an answer.
                let _ = this.update(cx, |this, cx| {
                    if this.state.read(cx).delegate().nav_generation() == generation {
                        this.reread_failed(&dir, ListFailure::Other, !reread.live, cx);
                    }
                });
                None
            }
        };
        let own = match &listing {
            Some((entries, _)) => {
                let named = entries.iter().map(|e| (e.name.as_str(), &e.metadata));
                let keep = reread.keep_selection;
                jobs_removed(&state, &reread.dir, named, keep, &tokio_handle, cx).await
            }
            None => OwnRemovals::default(),
        };
        let started = Instant::now();
        let mut snap = None;
        let applied = listing.and_then(|(entries, listed)| {
            snap = Some(listed);
            let replaced = this
                .read_with(cx, |this, _| {
                    this.live
                        .listing
                        .as_ref()
                        .is_some_and(|(at, shown)| *at == dir && shown.replaced_by(&listed))
                })
                .unwrap_or(false);
            let replaced = if replaced {
                Replaced::Folder
            } else {
                Replaced::No
            };
            cx.update(|cx| {
                swap_listing(
                    &state, entries, &own, &reread, replaced, has_parent, generation, cx,
                )
            })
            .ok()
        });
        let cost = (applied == Some(true)).then(|| started.elapsed());
        let _ = this.update(cx, |this, cx| {
            if applied == Some(true)
                && let Some(snap) = snap
            {
                this.listing_loaded(dir, snap, cx);
            }
            this.live_reread_done(generation, cost.filter(|_| reread.live));
        });
    })
    .detach();
}

/// What the user's jobs removed from `dir` since the listing `state` shows
/// was read, if [`FileTableDelegate::put_back`] will ask, for the entries
/// `named` there are now.
async fn jobs_removed<'a>(
    state: &Entity<TableState<FileTableDelegate>>,
    dir: &Path,
    named: impl Iterator<Item = (&'a str, &'a duet_types::Metadata)>,
    keep_marks: bool,
    tokio: &tokio::runtime::Handle,
    cx: &mut gpui::AsyncApp,
) -> OwnRemovals {
    let jobs = cx.update(|cx| {
        let delegate = state.read(cx).delegate();
        delegate
            .asks_what_jobs_removed(named, keep_marks)
            .then(|| OwnJobs::since(delegate.listed_since, dir, state.entity_id(), cx))
    });
    match jobs {
        Ok(Some(jobs)) => jobs.removals(tokio).await,
        _ => OwnRemovals::default(),
    }
}

/// Whether a reread found something else under the name that was shown.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Replaced {
    No,
    Folder,
    Archive,
}

/// Swaps a fresh listing of the place shown in with
/// [`FileTableDelegate::apply_live_listing`] -- see [`spawn_reread`].
/// `replaced`: it is another folder, or another archive, under the same
/// name: nothing marked, no range and no open menu carries over.
#[allow(clippy::too_many_arguments)]
fn swap_listing(
    state: &Entity<TableState<FileTableDelegate>>,
    entries: Vec<DirEntry>,
    own: &OwnRemovals,
    reread: &RereadKind,
    replaced: Replaced,
    has_parent: bool,
    generation: u64,
    cx: &mut App,
) -> bool {
    state.update(cx, |state, cx| {
        let visible = state.visible_range().rows().clone();
        let delegate = state.delegate_mut();
        if delegate.nav_generation() != generation {
            return false;
        }
        let sort = delegate.model().sort_options();
        let first_listing = delegate.awaiting_listing();
        let cursor_before = delegate.display_row();
        let cursor_was_visible = cursor_before.is_some_and(|row| visible.contains(&row));
        let top_before = (!visible.is_empty())
            .then(|| delegate.display_row_key(visible.start))
            .flatten();
        delegate.apply_live_listing(
            entries,
            reread.changed.as_ref(),
            reread.keep_selection && replaced == Replaced::No,
            sort,
            has_parent,
            own,
        );
        if replaced != Replaced::No {
            // Another folder or archive under the same name: nothing
            // marked, no range and no open menu carries over. In a folder
            // the cursor is not left on a file nobody pointed at either;
            // in an archive, where nothing can be changed, it keeps its
            // name.
            delegate.range_anchor = None;
            delegate.listing_epoch += 1;
            if replaced == Replaced::Folder {
                delegate.move_cursor_to(0);
            }
        }
        delegate.set_loading(false);
        let cursor_after = delegate.display_row();
        let top_after = top_before.and_then(|name| delegate.display_row_of(&name));
        if cursor_was_visible || first_listing {
            if cursor_after != cursor_before
                && let Some(row) = cursor_after
            {
                state.scroll_to_row(row, cx);
            }
        } else if let Some(row) = top_after
            && Some(row) != Some(visible.start)
        {
            state
                .vertical_scroll_handle
                .scroll_to_item_strict(row, ScrollStrategy::Top);
        }
        state.refresh(cx);
        cx.notify();
        true
    })
}

/// Why [`list_directory`] failed: the message for the log, and what kind
/// of failure it is for live refresh.
#[derive(Debug)]
struct ListError {
    failure: ListFailure,
    message: String,
}

impl ListError {
    fn other(message: String) -> Self {
        ListError {
            failure: ListFailure::Other,
            message,
        }
    }
}

/// The last component of `dir`, or the whole path for `/`.
fn display_name(dir: &Path) -> String {
    dir.file_name().map_or_else(
        || dir.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Why no command works with an entry listed as `name`, which is not its name.
/// In a flat listing that is its path.
pub(crate) fn refused_name(name: &str) -> String {
    let broken = |part: &&str| part.contains(char::REPLACEMENT_CHARACTER);
    if !broken(&base_name(name))
        && let Some(folder) = name.split('/').find(broken)
    {
        return format!(
            "The name of the folder \u{201c}{}\u{201d} is not valid text (UTF-8), so Duet \
             can\u{2019}t work with what is in it; nothing was done. Rename it in a terminal \
             first.",
            escape_for_display(folder)
        );
    }
    format!(
        "The name of \u{201c}{}\u{201d} is not valid text (UTF-8), so Duet can\u{2019}t work \
         with it; nothing was done. Rename it in a terminal first.",
        escape_for_display(name)
    )
}

/// Why the folder listed as `name`, which is not its name, is not opened.
pub(crate) fn refused_folder(name: &str) -> String {
    format!(
        "The name of the folder \u{201c}{}\u{201d} is not valid text (UTF-8), so Duet can\u{2019}t \
         open it. Rename it in a terminal first.",
        escape_for_display(name)
    )
}

/// Converts `dir` into a local `VPath` -- the shared first step every
/// `LocalFs` call this module makes off the UI thread needs. `pub(crate)`
/// (not just used within this module any more) -- `copy_move_dialog.rs`
/// (T-5.2.1) needs the exact same conversion for its `sources`/`dest_dir`
/// `VPath`s and there's no reason to duplicate this one-liner.
pub(crate) fn local_vpath(dir: &std::path::Path) -> Result<VPath, String> {
    let path_str = dir
        .to_str()
        .ok_or_else(|| "directory path is not valid UTF-8".to_string())?;
    UnixPathBuf::new(path_str)
        .map(VPath::local)
        .map_err(|e| format!("invalid path {path_str:?}: {e}"))
}

/// What a panel asks of a listing. All of it comes with one `statx` per
/// entry, and `EntryStore` keeps each in a column of its own: `MODE` for the
/// Attributes column (T-4.2.4); the identity (device, inode, birth time) to
/// notice another file under the same name (FR-SEL-04).
const PANEL_FIELDS: ListFields = ListFields::MODIFIED
    .union(ListFields::MODE)
    .union(ListFields::INODE)
    .union(ListFields::CREATED);

/// Lists `dir` through the real local VFS backend (`duet_vfs::LocalFs`),
/// requesting [`PANEL_FIELDS`] on top of the always-cheap `size`/`kind` (design.md
/// §9.1's `ListFields`) so the Modified column has real data, not a
/// placeholder. Collects the whole (chunked) stream before returning --
/// fine for a single local directory listing of the size this view targets;
/// a panel over a directory with hundreds of thousands of live entries
/// would want to apply chunks incrementally instead (a future refinement,
/// not required by this task's AC).
///
/// What a running job of this Duet is still writing is left out
/// ([`duet_vfs::unfinished`]), so that nothing the panel shows, counts, marks
/// or filters has it, but for how many there are. A reread after the job shows
/// what it left.
async fn list_directory(dir: PathBuf) -> Result<(Vec<DirEntry>, usize), ListError> {
    #[cfg(test)]
    if let Some(errno) = listing_gate::failure(&dir) {
        let e = duet_types::VfsError::from_io(std::io::Error::from_raw_os_error(errno));
        return Err(ListError {
            failure: ListFailure::of_vfs(e.kind()),
            message: format!("read_dir: {e}"),
        });
    }
    let vpath = local_vpath(&dir).map_err(ListError::other)?;

    let fs = LocalFs;
    let opts = ListOpts {
        fields: PANEL_FIELDS,
        follow_symlinks: false,
    };
    let mut stream = fs.read_dir(&vpath, opts);
    let (mut entries, mut unfinished) = (Vec::new(), 0);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ListError {
            failure: ListFailure::of_vfs(e.kind()),
            message: format!("read_dir: {e}"),
        })?;
        let count = chunk.len();
        let before = entries.len();
        let is_whole = |entry: &DirEntry| !duet_vfs::unfinished::is_in_use(&entry.name);
        entries.extend(chunk.into_iter().filter(is_whole));
        unfinished += count - (entries.len() - before);
    }
    Ok((entries, unfinished))
}

/// Starts a background query (T-4.2.7) for the volume's free/total space
/// backing `dir`, applying the result to `FileTable::volume_stats` once it
/// completes -- see `FileTable::new`'s doc comment for why this is a
/// separate task from the directory listing rather than combined with it.
fn spawn_volume_stats_load(
    dir: PathBuf,
    tokio_handle: tokio::runtime::Handle,
    generation: u64,
    cx: &mut Context<FileTable>,
) {
    let (tx, rx) = tokio::sync::oneshot::channel();

    tokio_handle.spawn(async move {
        let result = volume_stats_for(dir).await;
        let _ = tx.send(result);
    });

    cx.spawn(async move |this, cx| {
        let stats = match rx.await {
            Ok(Ok(stats)) => stats,
            Ok(Err(err)) => {
                tracing::warn!(
                    target: "duet_ui::file_table",
                    err = ?err.to_string(),
                    "volume-stats query failed"
                );
                return;
            }
            Err(_) => {
                tracing::warn!(
                    target: "duet_ui::file_table",
                    "volume-stats task was dropped before completing"
                );
                return;
            }
        };

        // See `FileTableDelegate::nav_generation`'s doc comment: a stale
        // result from a superseded navigation is silently discarded
        // rather than overwriting a newer one's stats.
        let _ = this.update(cx, |this, cx| {
            if this.state.read(cx).delegate().nav_generation() != generation {
                tracing::debug!(
                    target: "duet_ui::file_table",
                    generation,
                    "discarding stale volume-stats result (a newer navigation has since started)"
                );
                return;
            }
            this.volume_stats = Some(stats);
            cx.notify();
        });
    })
    .detach();
}

async fn volume_stats_for(dir: PathBuf) -> Result<duet_vfs::VolumeStats, String> {
    let vpath = local_vpath(&dir)?;
    LocalFs
        .volume_stats(&vpath)
        .await
        .map_err(|e| format!("volume_stats: {e}"))
}

#[cfg(test)]
mod tests {
    use duet_types::{EntryKind, Metadata, Timestamp};

    use super::*;

    /// FR-NAV-02: only the active panel fills its cursor row; the other
    /// panel frames it; a non-cursor row is never painted as one.
    #[test]
    fn cursor_is_filled_only_in_the_active_panel() {
        assert_eq!(CursorPaint::for_row(true, true), CursorPaint::Filled);
        assert_eq!(CursorPaint::for_row(true, false), CursorPaint::Frame);
        assert_eq!(CursorPaint::for_row(false, true), CursorPaint::None);
        assert_eq!(CursorPaint::for_row(false, false), CursorPaint::None);
    }

    #[test]
    fn char_indices_to_byte_ranges_merges_adjacent_characters() {
        // "gamma.txt", matched at char indices 0,1,2 (contiguous "gam")
        // -- must merge into one range, not three.
        let ranges = char_indices_to_byte_ranges("gamma.txt", &[0, 1, 2]);
        assert_eq!(ranges, vec![0..3]);
    }

    #[test]
    fn char_indices_to_byte_ranges_keeps_non_adjacent_characters_separate() {
        // "gamma.txt", matched at 0 ('g') and 4 ('a', the second one) --
        // two disjoint single-character ranges.
        let ranges = char_indices_to_byte_ranges("gamma.txt", &[0, 4]);
        assert_eq!(ranges, vec![0..1, 4..5]);
    }

    #[test]
    fn char_indices_to_byte_ranges_accounts_for_multi_byte_characters() {
        // "café.txt" -- 'é' is 2 bytes in UTF-8, so the char *after* it
        // ('.') must start at byte 5, not byte 4.
        let name = "café.txt";
        assert_eq!(name.len(), 9); // 8 chars, 'é' costs 2 bytes
        let ranges = char_indices_to_byte_ranges(name, &[3, 4]); // 'é', '.'
        assert_eq!(ranges, vec![3..6]); // 'é' (2 bytes) + '.' (1 byte)
    }

    #[test]
    fn char_indices_to_byte_ranges_tolerates_unsorted_and_duplicate_input() {
        let ranges = char_indices_to_byte_ranges("gamma.txt", &[2, 0, 1, 1]);
        assert_eq!(ranges, vec![0..3]);
    }

    #[test]
    fn quick_filter_highlight_range_finds_a_case_insensitive_match() {
        assert_eq!(quick_filter_highlight_range("gamma.txt", "AMM"), Some(1..4));
    }

    #[test]
    fn quick_filter_highlight_range_is_none_when_the_query_does_not_occur() {
        assert_eq!(quick_filter_highlight_range("gamma.txt", "zzz"), None);
    }

    #[test]
    fn quick_filter_highlight_range_is_none_for_an_empty_query() {
        assert_eq!(quick_filter_highlight_range("gamma.txt", ""), None);
    }

    #[test]
    fn quick_filter_highlight_range_finds_the_first_occurrence() {
        // "aa.txt" contains "a" twice -- the highlight should land on the
        // first one, matching `ascii_icontains`'s own leftmost-match
        // semantics (a `str::windows` scan in occurrence order).
        assert_eq!(quick_filter_highlight_range("aa.txt", "a"), Some(0..1));
    }

    fn meta(kind: EntryKind, size: u64, mtime_secs: i64) -> Metadata {
        let mut m = Metadata::minimal(kind);
        m.size = size;
        m.modified = Some(Timestamp::new(mtime_secs, 0));
        m
    }

    fn sample_model() -> DirectoryModel {
        let mut model = DirectoryModel::new();
        model
            .entries_mut()
            .push("b_dir", &meta(EntryKind::Directory, 0, 1_700_000_000));
        model
            .entries_mut()
            .push("a_file.txt", &meta(EntryKind::File, 2048, 1_700_000_060));
        model.sort_by(SortColumn::Name, true);
        model
    }

    /// `columns_count`/`rows_count` (the `TableDelegate` trait methods)
    /// just return `self.columns.len()`/`self.model.order().len()` -- see
    /// their impls above -- so this asserts the same facts directly on the
    /// delegate's own state rather than constructing a real `App` (which
    /// needs a running GPUI platform, unavailable under plain `cargo
    /// test`) purely to satisfy those methods' `&App` parameter.
    #[test]
    fn delegate_reads_row_count_and_columns_from_the_real_model() {
        let delegate = FileTableDelegate::new(sample_model());
        assert_eq!(delegate.columns.len(), 3);
        assert_eq!(delegate.model().order().len(), 2);
    }

    /// Five files named so name-ascending order is `f0, f1, f2, f3, f4` --
    /// plain, predictable row positions for the cursor-movement tests.
    fn five_file_model() -> DirectoryModel {
        let mut model = DirectoryModel::new();
        for n in 0..5 {
            model
                .entries_mut()
                .push(&format!("f{n}"), &meta(EntryKind::File, n as u64, 0));
        }
        model.sort_by(SortColumn::Name, true);
        model
    }

    #[test]
    fn new_delegate_starts_cursor_at_row_zero_unless_empty() {
        let delegate = FileTableDelegate::new(five_file_model());
        assert_eq!(delegate.cursor_row(), Some(0));
        assert_eq!(
            delegate.model().cursor(),
            Some(EntryId::new(delegate.model().order()[0]))
        );

        let empty = FileTableDelegate::new(DirectoryModel::new());
        assert_eq!(empty.cursor_row(), None);
        assert!(empty.model().cursor().is_none());
    }

    #[test]
    fn move_cursor_by_steps_and_clamps_at_both_ends() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        assert_eq!(delegate.move_cursor_by(1), Some(1));
        assert_eq!(delegate.move_cursor_by(2), Some(3));
        assert_eq!(
            delegate.move_cursor_by(10),
            Some(4),
            "clamps at the last row rather than going out of bounds"
        );
        assert_eq!(delegate.move_cursor_by(-100), Some(0), "clamps at row 0");
    }

    #[test]
    fn move_cursor_by_keeps_model_cursor_in_lock_step() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.move_cursor_by(2);
        let row = delegate.cursor_row().unwrap();
        assert_eq!(
            delegate.model().cursor(),
            Some(EntryId::new(delegate.model().order()[row])),
            "model's EntryId-based cursor must always match the cached row"
        );
    }

    #[test]
    fn move_cursor_to_jumps_directly_and_clamps_usize_max_to_last_row() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        assert_eq!(delegate.move_cursor_to(3), Some(3));
        assert_eq!(
            delegate.move_cursor_to(usize::MAX),
            Some(4),
            "End/Ctrl+End pass usize::MAX; must clamp to the last row"
        );
        assert_eq!(delegate.move_cursor_to(0), Some(0));
    }

    #[test]
    fn display_rows_count_adds_one_when_parent_row_showing() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        assert_eq!(delegate.display_rows_count(), 5);
        delegate.set_has_parent_row(true);
        assert_eq!(delegate.display_rows_count(), 6);
        delegate.set_has_parent_row(false);
        assert_eq!(delegate.display_rows_count(), 5);
    }

    #[test]
    fn move_cursor_by_steps_onto_and_off_the_parent_row() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.set_has_parent_row(true);

        // Row 0 (real) is display row 1 while the ".." row is showing.
        assert_eq!(delegate.display_row(), Some(1));
        assert!(!delegate.cursor_on_parent());

        // Moving up from there lands on the ".." row (display row 0),
        // not off the front of the listing.
        assert_eq!(delegate.move_cursor_by(-1), Some(0));
        assert!(delegate.cursor_on_parent());
        assert_eq!(
            delegate.cursor_row(),
            None,
            "on .. the cursor is on no entry, for every consumer"
        );

        // A further move up is clamped -- ".." is the top, same as row 0
        // ordinarily would be.
        assert_eq!(delegate.move_cursor_by(-1), Some(0));
        assert!(delegate.cursor_on_parent());

        // Moving back down leaves the pseudo-row and re-lands on real row 0.
        assert_eq!(delegate.move_cursor_by(1), Some(1));
        assert!(!delegate.cursor_on_parent());
        assert_eq!(delegate.cursor_row(), Some(0));
    }

    #[test]
    fn a_folder_made_again_is_another_one_even_with_the_same_inode() {
        let at = |secs| Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
        let snap = |dir_id, dir_created| ListingSnap {
            fingerprint: ListingFingerprint::of(&[]),
            seq: 0,
            dir_mtime: None,
            dir_id,
            dir_created,
            unfinished: 0,
            dir_mount: None,
        };
        let shown = snap(Some((1, 7)), at(100));
        assert!(!shown.replaced_by(&shown));
        assert!(shown.replaced_by(&snap(Some((1, 8)), at(100))));
        assert!(shown.replaced_by(&snap(Some((1, 7)), at(200))));
        assert!(!shown.replaced_by(&snap(Some((1, 7)), None)));
        assert!(!shown.replaced_by(&snap(None, None)));
    }

    /// At `/`, where there is no `..`, a panel that moved up by itself has
    /// no cursor; a reread must not put it on the first entry.
    #[test]
    fn a_reread_does_not_invent_a_cursor() {
        let entries = || {
            vec![DirEntry {
                name: "f1".into(),
                metadata: meta(EntryKind::File, 1, 0),
            }]
        };
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.next_cursor = NextCursor::Parent;
        delegate.set_model(five_file_model());
        delegate.set_has_parent_row(false);
        let sort = SortOptions::default();
        delegate.apply_live_listing(entries(), None, true, sort, false, &OwnRemovals::default());
        assert_eq!(delegate.cursor_entry_name(), None);
        assert_eq!(delegate.move_cursor_by(1), Some(0));
        assert_eq!(delegate.cursor_entry_name().as_deref(), Some("f1"));
    }

    #[test]
    fn move_cursor_to_0_with_parent_row_lands_on_parent() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.set_has_parent_row(true);
        delegate.move_cursor_to(3);
        assert!(!delegate.cursor_on_parent());

        assert_eq!(delegate.move_cursor_to(0), Some(0));
        assert!(delegate.cursor_on_parent());

        assert_eq!(delegate.move_cursor_to(1), Some(1));
        assert!(!delegate.cursor_on_parent());
        assert_eq!(delegate.cursor_row(), Some(0));
    }

    #[test]
    fn cursor_dir_name_is_none_while_cursor_on_parent() {
        let mut model = DirectoryModel::new();
        model
            .entries_mut()
            .push("adir", &meta(EntryKind::Directory, 0, 0));
        model.sort_by(SortColumn::Name, true);
        let mut delegate = FileTableDelegate::new(model);
        delegate.set_has_parent_row(true);

        delegate.move_cursor_to(0); // the ".." row
        assert!(delegate.cursor_on_parent());
        assert_eq!(
            delegate.cursor_dir_name(),
            None,
            "must not report a directory name while parked on the pseudo-row"
        );
    }

    #[test]
    fn set_has_parent_row_false_clears_cursor_on_parent() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.set_has_parent_row(true);
        delegate.move_cursor_to(0);
        assert!(delegate.cursor_on_parent());

        // Navigating to the filesystem root turns the parent row off --
        // there's nowhere left to park the cursor, so it must fall back
        // to a real row rather than pointing at a row that no longer
        // exists.
        delegate.set_has_parent_row(false);
        assert!(!delegate.cursor_on_parent());
        assert_eq!(delegate.display_rows_count(), 5);
    }

    #[test]
    fn set_model_resets_cursor_on_parent_even_when_a_parent_row_is_still_showing() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.set_has_parent_row(true);
        delegate.move_cursor_to(0);
        assert!(delegate.cursor_on_parent());

        // A fresh listing (e.g. Enter on a subdirectory while parked on
        // "..") must start on real row 0, not silently reopen on its own
        // ".." row just because the new directory also has a parent.
        delegate.set_model(five_file_model());
        assert!(!delegate.cursor_on_parent());
        assert_eq!(delegate.cursor_row(), Some(0));
    }

    #[test]
    fn cursor_movement_on_an_empty_model_is_a_no_op() {
        let mut delegate = FileTableDelegate::new(DirectoryModel::new());
        assert_eq!(delegate.move_cursor_by(1), None);
        assert_eq!(delegate.move_cursor_to(0), None);
        assert!(delegate.cursor_row().is_none());
    }

    #[test]
    fn sort_re_derives_cursor_row_to_follow_the_same_entry() {
        // `TableDelegate::perform_sort` needs a live `Window`/`Context`
        // (unavailable under plain `cargo test`, same reason the module
        // doc comment on `delegate_reads_row_count_and_columns_from_the_
        // real_model` gives) -- this drives the same two calls
        // `perform_sort`'s body makes directly instead, exercising
        // `sync_cursor_row_from_model` without needing the trait method's
        // GPUI-only parameters.
        let mut delegate = FileTableDelegate::new(five_file_model());
        // Name-ascending puts "f4" last; move the cursor onto it, remember
        // which entry that is, then reverse the sort order.
        delegate.move_cursor_to(4);
        let entry_on_cursor = delegate.model().cursor();
        assert_eq!(
            delegate
                .model()
                .entries()
                .name(entry_on_cursor.unwrap())
                .to_string(),
            "f4"
        );

        delegate.model.sort_by(SortColumn::Name, false);
        delegate.sync_cursor_row_from_model();

        assert_eq!(
            delegate.model().cursor(),
            entry_on_cursor,
            "the EntryId under the cursor doesn't change just because order() did"
        );
        assert_eq!(
            delegate.cursor_row(),
            Some(0),
            "f4 is now first in name-descending order, so its row must follow"
        );
    }

    #[test]
    fn cursor_dir_name_returns_name_only_for_directories() {
        let mut model = DirectoryModel::new();
        model
            .entries_mut()
            .push("adir", &meta(EntryKind::Directory, 0, 0));
        model
            .entries_mut()
            .push("bfile.txt", &meta(EntryKind::File, 10, 0));
        model.sort_by(SortColumn::Name, true);
        let mut delegate = FileTableDelegate::new(model);

        delegate.move_cursor_to(0); // "adir"
        assert_eq!(delegate.cursor_dir_name(), Some("adir".to_string()));

        delegate.move_cursor_to(1); // "bfile.txt"
        assert_eq!(delegate.cursor_dir_name(), None);
    }

    #[test]
    fn cursor_dir_name_is_none_on_empty_listing() {
        let delegate = FileTableDelegate::new(DirectoryModel::new());
        assert_eq!(delegate.cursor_dir_name(), None);
    }

    #[test]
    fn select_row_by_name_finds_and_moves_cursor() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.move_cursor_to(0);
        assert!(delegate.select_row_by_name("f3"));
        assert_eq!(delegate.cursor_row(), Some(3));
    }

    /// Regression: `select_row_by_name` computes `row` in *model*-space
    /// but must land on the matching *display* row -- with the ".." row
    /// showing (`has_parent_row`, true for every directory but the
    /// filesystem root), those differ by `parent_offset()`. Caught by
    /// T-4.3.7's session-restore work: every previous test of this method
    /// used a delegate with no parent row at all, so a one-row-too-early
    /// bug here went uncaught until a real directory (which always has a
    /// parent) exercised it.
    #[test]
    fn select_row_by_name_accounts_for_the_parent_row_offset() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.set_has_parent_row(true);
        delegate.move_cursor_to(0); // lands on ".." (display row 0)

        assert!(delegate.select_row_by_name("f3"));
        // "f3" is model row 3; with the ".." row ahead of it, that's
        // display row 4, i.e. still model row 3 -- `cursor_row()` (model-
        // space) must read back exactly what it did with no parent row.
        assert_eq!(delegate.cursor_row(), Some(3));
        assert!(!delegate.cursor_on_parent());
    }

    #[test]
    fn select_row_by_name_returns_false_and_leaves_cursor_when_not_found() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.move_cursor_to(2);
        assert!(!delegate.select_row_by_name("does-not-exist"));
        assert_eq!(delegate.cursor_row(), Some(2), "cursor stays put on a miss");
    }

    #[test]
    fn mouse_mode_parses_the_three_documented_settings_toml_values() {
        assert_eq!(MouseMode::from_settings_str("windows"), MouseMode::Windows);
        assert_eq!(MouseMode::from_settings_str("norton"), MouseMode::Norton);
        assert_eq!(MouseMode::from_settings_str("none"), MouseMode::None);
    }

    #[test]
    fn mouse_mode_falls_back_to_windows_for_an_unrecognized_value() {
        assert_eq!(MouseMode::from_settings_str("bogus"), MouseMode::Windows);
        assert_eq!(MouseMode::default(), MouseMode::Windows);
    }

    #[test]
    fn quick_search_mode_parses_the_two_documented_settings_toml_values() {
        assert_eq!(
            QuickSearchMode::from_settings_str("jump"),
            QuickSearchMode::Jump
        );
        assert_eq!(
            QuickSearchMode::from_settings_str("filter"),
            QuickSearchMode::Filter
        );
    }

    #[test]
    fn quick_search_mode_falls_back_to_jump_for_an_unrecognized_value() {
        assert_eq!(
            QuickSearchMode::from_settings_str("bogus"),
            QuickSearchMode::Jump
        );
        assert_eq!(QuickSearchMode::default(), QuickSearchMode::Jump);
    }

    #[test]
    fn quick_search_mode_toggled_flips_between_jump_and_filter() {
        assert_eq!(QuickSearchMode::Jump.toggled(), QuickSearchMode::Filter);
        assert_eq!(QuickSearchMode::Filter.toggled(), QuickSearchMode::Jump);
    }

    #[test]
    fn file_table_delegate_defaults_to_windows_mouse_mode_until_set() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        assert_eq!(delegate.mouse_mode(), MouseMode::Windows);
        delegate.set_mouse_mode(MouseMode::Norton);
        assert_eq!(delegate.mouse_mode(), MouseMode::Norton);
    }

    #[test]
    fn context_menu_row_prep_moves_the_cursor_to_the_right_clicked_row() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.set_has_parent_row(true);

        assert!(delegate.prepare_context_menu_row(3)); // display row 3 = model row 2 = f2
        assert_eq!(delegate.cursor_row(), Some(2));
        assert!(!delegate.cursor_on_parent());
    }

    #[test]
    fn keyboard_menu_row_prep_leaves_cursor_and_selection_alone() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.set_has_parent_row(true);
        delegate.set_mouse_mode(MouseMode::Norton);
        delegate.move_cursor_to(2);

        assert!(delegate.prepare_keyboard_menu_row(2));
        assert_eq!(delegate.cursor_row(), Some(1));
        assert!(!delegate.cursor_is_selected(), "no Norton-style select");
        assert!(!delegate.prepare_keyboard_menu_row(0), "no menu on \"..\"");
    }

    #[test]
    fn keyboard_menu_anchors_below_the_cursor_row_or_at_the_listing() {
        let row = Bounds::new(point(px(500.), px(200.)), gpui::size(px(400.), px(20.)));
        let origin = point(px(500.), px(60.));
        assert_eq!(
            keyboard_menu_anchor(Some((4, row)), 4, origin),
            point(px(524.), px(220.)),
            "just below the row, a little in from its left edge"
        );
        let narrow = Bounds::new(point(px(10.), px(0.)), gpui::size(px(30.), px(20.)));
        assert_eq!(
            keyboard_menu_anchor(Some((1, narrow)), 1, origin),
            point(px(25.), px(20.)),
            "the inset never passes the middle of a narrow cell"
        );
        assert_eq!(
            keyboard_menu_anchor(Some((3, row)), 4, origin),
            point(px(524.), px(84.)),
            "bounds painted for another row are stale: the listing's corner"
        );
        assert_eq!(
            keyboard_menu_anchor(None, 0, origin),
            point(px(524.), px(84.))
        );
    }

    #[test]
    fn context_menu_row_prep_on_the_parent_row_is_a_no_op() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.set_has_parent_row(true);
        delegate.move_cursor_to(2); // land on a real row first (model row 1)

        assert!(!delegate.prepare_context_menu_row(0)); // ".."
        assert_eq!(
            delegate.cursor_row(),
            Some(1),
            "right-clicking \"..\" must not move the cursor"
        );
        assert!(!delegate.cursor_on_parent());
    }

    #[test]
    fn context_menu_row_prep_selects_in_norton_mode_only() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.set_has_parent_row(true);
        delegate.set_mouse_mode(MouseMode::Norton);

        assert!(delegate.prepare_context_menu_row(2)); // model row 1 = f1
        let id = EntryId::new(delegate.model().order()[1]);
        assert!(
            delegate.model().is_selected(id),
            "Norton mode: right-click both moves the cursor and selects the row"
        );

        assert!(delegate.prepare_context_menu_row(2)); // right-click it again
        assert!(
            delegate.model().is_selected(id),
            "a right-click on a selected row keeps it selected: the menu acts on it"
        );
    }

    #[test]
    fn context_menu_row_prep_does_not_touch_selection_outside_norton_mode() {
        for mode in [MouseMode::Windows, MouseMode::None] {
            let mut delegate = FileTableDelegate::new(five_file_model());
            delegate.set_has_parent_row(true);
            delegate.set_mouse_mode(mode);

            assert!(delegate.prepare_context_menu_row(2));
            assert!(
                delegate.model().selection().is_empty(),
                "{mode:?}: right-click must only move the cursor, never select"
            );
        }
    }

    #[test]
    fn quick_search_indicator_text_is_none_when_no_session_active() {
        let delegate = FileTableDelegate::new(five_file_model());
        assert_eq!(delegate.quick_search_indicator_text(), None);
    }

    #[test]
    fn quick_search_indicator_text_shows_jump_ordinal() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.quick_search = Some(QuickSearchState {
            mode: QuickSearchMode::Jump,
            query: "rmr".to_string(),
            generation: 1,
            jump_match: Some(JumpMatch {
                ordinal: 2,
                total: 5,
                model_row: 0,
                indices: vec![],
            }),
            filter_match_count: None,
            before: None,
        });
        assert_eq!(
            delegate.quick_search_indicator_text(),
            Some("find: rmr (2/5)".to_string())
        );
    }

    #[test]
    fn quick_search_indicator_text_shows_no_match_for_jump_with_nothing_found() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.quick_search = Some(QuickSearchState {
            mode: QuickSearchMode::Jump,
            query: "zzz".to_string(),
            generation: 1,
            jump_match: None,
            filter_match_count: None,
            before: None,
        });
        assert_eq!(
            delegate.quick_search_indicator_text(),
            Some("find: zzz (no match)".to_string())
        );
    }

    #[test]
    fn quick_search_indicator_text_shows_filter_match_count() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.quick_search = Some(QuickSearchState {
            mode: QuickSearchMode::Filter,
            query: "f".to_string(),
            generation: 1,
            jump_match: None,
            filter_match_count: Some(3),
            before: None,
        });
        assert_eq!(
            delegate.quick_search_indicator_text(),
            Some("filter: f (3 matches) (Esc to exit)".to_string())
        );
    }

    /// UAT regression: `apply_quick_search_jump` moved the cursor but
    /// nothing brought the viewport along, leaving the cursor jumping to
    /// matches outside the visible scroll range. `FileTable::
    /// apply_quick_search` fixes this by scrolling to whatever row this
    /// method returns -- this test is the delegate-level half of that
    /// fix: the row it returns must actually be the winner's *display*
    /// row (accounting for the synthetic ".." row), not its model row.
    #[test]
    fn apply_quick_search_jump_returns_the_winners_display_row() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.set_has_parent_row(true);
        delegate.quick_search = Some(QuickSearchState {
            mode: QuickSearchMode::Jump,
            query: "f3".to_string(),
            generation: 1,
            jump_match: None,
            filter_match_count: None,
            before: None,
        });

        let row = delegate.apply_quick_search_jump("f3");

        // "f3" is model row 3; with the ".." row ahead of it, that's
        // display row 4 -- the exact translation `select_row_by_name`'s
        // own regression test (T-4.3.7) already established elsewhere in
        // this file.
        assert_eq!(row, Some(4));
        assert_eq!(delegate.cursor_row(), Some(3));
    }

    /// UAT regression: narrowing the listing routinely filters out
    /// whatever entry the cursor was previously on, which used to leave
    /// `cursor_row` at `None` entirely -- no cursor highlighted, nothing
    /// for Enter/arrow keys to act on, even though the match count shown
    /// was already correct.
    #[test]
    fn apply_quick_search_filter_resets_cursor_to_row_zero_when_previous_entry_is_filtered_out() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.move_cursor_to(2); // land on "f2"
        delegate.quick_search = Some(QuickSearchState {
            mode: QuickSearchMode::Filter,
            query: String::new(),
            generation: 1,
            jump_match: None,
            filter_match_count: None,
            before: None,
        });

        // Only "f4" matches -- "f2" (the cursor's entry) is filtered out.
        let row = delegate.apply_quick_search_filter("f4");

        assert_eq!(
            row,
            Some(0),
            "cursor must reset to the first remaining visible row"
        );
        assert_eq!(delegate.cursor_row(), Some(0));
        assert_eq!(delegate.model().order().len(), 1);
    }

    #[test]
    fn nav_generation_starts_at_zero_and_increments() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        assert_eq!(delegate.nav_generation(), 0);
        assert_eq!(delegate.bump_nav_generation(), 1);
        assert_eq!(delegate.nav_generation(), 1);
        assert_eq!(delegate.bump_nav_generation(), 2);
        assert_eq!(delegate.nav_generation(), 2);
    }

    fn selected_names(delegate: &FileTableDelegate) -> Vec<String> {
        delegate
            .model()
            .order()
            .iter()
            .filter(|&&ix| delegate.model().is_selected(EntryId::new(ix)))
            .map(|&ix| {
                delegate
                    .model()
                    .entries()
                    .name(EntryId::new(ix))
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn toggle_cursor_selection_toggles_only_the_cursor_entry() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.move_cursor_to(2);
        delegate.toggle_cursor_selection();
        assert_eq!(selected_names(&delegate), vec!["f2"]);
        delegate.toggle_cursor_selection();
        assert!(selected_names(&delegate).is_empty());
    }

    #[test]
    fn invert_selection_flips_every_visible_entry() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.move_cursor_to(1);
        delegate.toggle_cursor_selection(); // f1 selected
        delegate.invert_selection();
        assert_eq!(
            selected_names(&delegate),
            vec!["f0", "f2", "f3", "f4"],
            "everything except the previously-selected f1"
        );
        delegate.invert_selection();
        assert_eq!(selected_names(&delegate), vec!["f1"]);
    }

    #[test]
    fn select_all_and_deselect_all() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.select_all();
        assert_eq!(delegate.model().selection_stats().count, 5);
        delegate.deselect_all();
        assert_eq!(delegate.model().selection_stats().count, 0);
    }

    fn mixed_extension_model() -> DirectoryModel {
        let mut model = DirectoryModel::new();
        for name in ["photo.jpg", "photo.png", "notes.txt", "readme"] {
            model.entries_mut().push(name, &meta(EntryKind::File, 1, 0));
        }
        model.sort_by(SortColumn::Name, true);
        model
    }

    #[test]
    fn select_same_extension_matches_only_the_cursor_entrys_extension() {
        let mut delegate = FileTableDelegate::new(mixed_extension_model());
        let jpg_row = delegate
            .model()
            .order()
            .iter()
            .position(|&ix| delegate.model().entries().name(EntryId::new(ix)) == "photo.jpg")
            .unwrap();
        delegate.move_cursor_to(jpg_row);
        delegate.select_same_extension();
        assert_eq!(selected_names(&delegate), vec!["photo.jpg"]);
    }

    #[test]
    fn select_same_extension_is_a_no_op_when_cursor_entry_has_none() {
        let mut delegate = FileTableDelegate::new(mixed_extension_model());
        let no_ext_row = delegate
            .model()
            .order()
            .iter()
            .position(|&ix| delegate.model().entries().name(EntryId::new(ix)) == "readme")
            .unwrap();
        delegate.move_cursor_to(no_ext_row);
        delegate.select_same_extension();
        assert!(selected_names(&delegate).is_empty());
    }

    fn mask_model() -> DirectoryModel {
        let mut model = DirectoryModel::new();
        for name in [
            "photo.jpg",
            "photo.png",
            "IMG_2.JPG",
            "notes.txt",
            "photo.tar.gz",
        ] {
            model
                .entries_mut()
                .push(name, &meta(EntryKind::File, 10, 0));
        }
        for name in ["photo", "jpg.dir"] {
            model
                .entries_mut()
                .push(name, &meta(EntryKind::Directory, 4096, 0));
        }
        model.sort_by(SortColumn::Name, true);
        model
    }

    fn mask(text: &str) -> NameMask {
        NameMask::parse_exact(text, false).unwrap()
    }

    fn cursor_on(delegate: &mut FileTableDelegate, name: &str) {
        let row = delegate
            .model()
            .order()
            .iter()
            .position(|&ix| delegate.model().entries().name(EntryId::new(ix)) == name)
            .unwrap();
        delegate.move_cursor_to(row);
    }

    fn sorted(mut names: Vec<String>) -> Vec<String> {
        names.sort();
        names
    }

    #[test]
    fn select_by_mask_selects_matching_files_case_insensitively() {
        let mut delegate = FileTableDelegate::new(mask_model());
        assert_eq!(delegate.select_by_mask(&mask("*.jpg"), false), 2);
        assert_eq!(
            sorted(selected_names(&delegate)),
            ["IMG_2.JPG", "photo.jpg"],
            "files only: the jpg.dir directory is left alone"
        );
    }

    #[test]
    fn select_by_mask_takes_several_masks_and_exclusions() {
        let mut delegate = FileTableDelegate::new(mask_model());
        delegate.select_by_mask(&mask("*.* | *.png *.gz"), false);
        assert_eq!(
            sorted(selected_names(&delegate)),
            ["IMG_2.JPG", "notes.txt", "photo.jpg"]
        );
    }

    #[test]
    fn select_by_mask_includes_directories_only_when_asked() {
        let mut delegate = FileTableDelegate::new(mask_model());
        delegate.select_by_mask(&mask("*jpg*"), true);
        assert_eq!(
            sorted(selected_names(&delegate)),
            ["IMG_2.JPG", "jpg.dir", "photo.jpg"]
        );
        let stats = delegate.model().selection_stats();
        assert_eq!((stats.dirs, stats.total_bytes), (1, 20));
    }

    #[test]
    fn unselect_by_mask_removes_only_matches_and_respects_the_directory_rule() {
        let mut delegate = FileTableDelegate::new(mask_model());
        delegate.select_all();
        assert_eq!(delegate.unselect_by_mask(&mask("photo*"), false), 3);
        assert_eq!(
            sorted(selected_names(&delegate)),
            ["IMG_2.JPG", "jpg.dir", "notes.txt", "photo"],
            "the photo directory stays selected with directories excluded"
        );
        assert_eq!(delegate.unselect_by_mask(&mask("*.*"), true), 4);
        assert!(selected_names(&delegate).is_empty());
    }

    #[test]
    fn select_by_mask_matches_a_fed_search_results_base_name() {
        let mut model = DirectoryModel::new();
        for name in ["src/main.rs", "rs/readme.md"] {
            model.entries_mut().push(name, &meta(EntryKind::File, 1, 0));
        }
        model.sort_by(SortColumn::Name, true);
        let mut delegate = FileTableDelegate::new(model);
        delegate.select_by_mask(&mask("*.rs"), false);
        assert_eq!(selected_names(&delegate), ["src/main.rs"]);
    }

    #[test]
    fn select_by_mask_over_a_quick_filter_touches_only_visible_rows() {
        let mut delegate = FileTableDelegate::new(mask_model());
        delegate.quick_search = Some(QuickSearchState {
            mode: QuickSearchMode::Filter,
            query: String::new(),
            generation: 1,
            jump_match: None,
            filter_match_count: None,
            before: None,
        });
        delegate.apply_quick_search_filter("png");
        delegate.select_by_mask(&mask("*.*"), false);
        assert_eq!(delegate.model().selection_stats().count, 1);
    }

    #[test]
    fn select_by_mask_takes_a_word_without_wildcards_as_the_exact_name() {
        let mut delegate = FileTableDelegate::new(mask_model());
        assert_eq!(delegate.select_by_mask(&mask("photo"), true), 1);
        assert_eq!(
            selected_names(&delegate),
            ["photo"],
            "not photo.jpg, photo.png, photo.tar.gz: selecting too much before F8 is the risk"
        );
    }

    #[test]
    fn unselect_same_extension_removes_only_the_cursor_entrys_extension() {
        let mut delegate = FileTableDelegate::new(mask_model());
        delegate.select_all();
        cursor_on(&mut delegate, "photo.jpg");
        delegate.unselect_same_extension();
        assert_eq!(
            sorted(selected_names(&delegate)),
            ["jpg.dir", "notes.txt", "photo", "photo.png", "photo.tar.gz"],
            "IMG_2.JPG goes too: extensions compare case-insensitively"
        );
    }

    #[test]
    fn select_same_name_selects_files_sharing_the_cursor_files_stem() {
        let mut delegate = FileTableDelegate::new(mask_model());
        cursor_on(&mut delegate, "photo.jpg");
        delegate.select_same_name();
        assert_eq!(
            sorted(selected_names(&delegate)),
            ["photo.jpg", "photo.png"],
            "not photo.tar.gz (stem photo.tar), not the photo directory"
        );
    }

    #[test]
    fn select_same_name_from_a_directory_pairs_directories() {
        let mut delegate = FileTableDelegate::new(mask_model());
        cursor_on(&mut delegate, "photo");
        delegate.select_same_name();
        assert_eq!(selected_names(&delegate), ["photo"]);
    }

    #[test]
    fn select_same_name_is_a_no_op_without_a_cursor_entry() {
        let mut delegate = FileTableDelegate::new(DirectoryModel::new());
        delegate.select_same_name();
        assert!(selected_names(&delegate).is_empty());
    }

    #[test]
    fn name_stem_keeps_a_leading_dot_and_drops_only_the_last_extension() {
        assert_eq!(name_stem("photo.jpg"), "photo");
        assert_eq!(name_stem("a.tar.gz"), "a.tar");
        assert_eq!(name_stem(".bashrc"), ".bashrc");
        assert_eq!(name_stem("Makefile"), "Makefile");
    }

    #[test]
    fn entries_in_view_counts_files_and_directories_apart() {
        let delegate = FileTableDelegate::new(mask_model());
        assert_eq!(delegate.entries_in_view(), (5, 2));
        assert_eq!(delegate.total_bytes_in_view(), 50);
    }

    #[test]
    fn extend_selection_to_grows_and_shrinks_a_range_from_a_fixed_anchor() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.move_cursor_to(1); // anchor will be row 1
        delegate.extend_selection_to(3);
        assert_eq!(selected_names(&delegate), vec!["f1", "f2", "f3"]);

        // Shrinking back must deselect exactly what this same session
        // added, not just whatever's now outside the new endpoint.
        delegate.extend_selection_to(2);
        assert_eq!(selected_names(&delegate), vec!["f1", "f2"]);

        delegate.extend_selection_to(1);
        assert_eq!(
            selected_names(&delegate),
            vec!["f1"],
            "shrinking all the way back to the anchor leaves just the anchor row"
        );
    }

    #[test]
    fn extend_selection_to_does_not_touch_unrelated_prior_selection() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.move_cursor_to(4);
        delegate.toggle_cursor_selection(); // f4 selected by other means

        delegate.move_cursor_to(0);
        delegate.extend_selection_to(1);

        assert_eq!(
            selected_names(&delegate),
            vec!["f0", "f1", "f4"],
            "the range-extend session must not disturb f4's selection"
        );
    }

    #[test]
    fn plain_cursor_movement_ends_a_range_select_session() {
        let mut delegate = FileTableDelegate::new(five_file_model());
        delegate.move_cursor_to(1);
        delegate.extend_selection_to(3); // anchor = 1, selects f1..f3
        assert!(delegate.range_anchor.is_some());

        delegate.move_cursor_by(1); // plain movement, not a Shift+ variant
        assert!(
            delegate.range_anchor.is_none(),
            "plain movement must end the range-select session"
        );
        assert_eq!(
            selected_names(&delegate),
            vec!["f1", "f2", "f3"],
            "but must not itself change the selection made so far"
        );

        // A fresh Shift+extend now starts from the new cursor position
        // (row 4), not the old anchor.
        delegate.extend_selection_to(4);
        assert_eq!(selected_names(&delegate), vec!["f1", "f2", "f3", "f4"]);
    }

    #[test]
    fn total_bytes_in_view_sums_files_and_excludes_directories() {
        let mut model = DirectoryModel::new();
        model
            .entries_mut()
            .push("a", &meta(EntryKind::File, 100, 0));
        model
            .entries_mut()
            .push("dir", &meta(EntryKind::Directory, 4096, 0));
        model
            .entries_mut()
            .push("b", &meta(EntryKind::File, 250, 0));
        model.sort_by(SortColumn::Name, true);

        let delegate = FileTableDelegate::new(model);
        assert_eq!(
            delegate.total_bytes_in_view(),
            350,
            "100 + 250, the directory's stored size must not count"
        );
    }

    fn size_test_delegate() -> FileTableDelegate {
        let mut delegate = FileTableDelegate::new(size_test_model());
        delegate.set_loading(false);
        delegate
    }

    fn size_test_model() -> DirectoryModel {
        let mut model = DirectoryModel::new();
        model
            .entries_mut()
            .push("a", &meta(EntryKind::File, 100, 0));
        model
            .entries_mut()
            .push("dir", &meta(EntryKind::Directory, 4096, 0));
        model
            .entries_mut()
            .push("other", &meta(EntryKind::Directory, 4096, 0));
        model.sort_by(SortColumn::Name, true);
        model
    }

    /// Space's toggle followed by its size request, as
    /// `FileTable::toggle_selection_and_size` does it.
    fn space(delegate: &mut FileTableDelegate) -> Option<DirSizeRequest> {
        delegate.toggle_cursor_selection();
        delegate.begin_cursor_dir_size()
    }

    fn done(bytes: u64, unreadable: u64) -> Option<DirSize> {
        Some(DirSize { bytes, unreadable })
    }

    /// FR-SEL-02's size cell: "computing…" while Space's walk runs, the
    /// computed size once it lands (counted in the panel total), back to
    /// what it was if cancelled, "≥" when partial.
    #[test]
    fn a_directory_size_cell_goes_computing_then_computed() {
        let mut delegate = size_test_delegate();
        assert!(delegate.select_row_by_name("dir"));

        let req = space(&mut delegate).expect("Space selected a directory");
        assert_eq!(req.name, "dir");
        assert_eq!(
            delegate.size_cell("dir").as_deref(),
            Some(DIR_SIZE_COMPUTING)
        );

        assert!(delegate.finish_dir_size(req.request, done(2048, 0)));
        assert_eq!(delegate.size_cell("dir").as_deref(), Some("2.0 KB"));
        assert_eq!(delegate.total_bytes_in_view(), 2148);
        assert_eq!(delegate.model().selection_stats().total_bytes, 2048);

        // Space on the selected directory deselects it and does not walk.
        assert!(space(&mut delegate).is_none());
        assert_eq!(delegate.size_cell("dir").as_deref(), Some("2.0 KB"));
        assert_eq!(delegate.model().selection_stats().total_bytes, 0);

        // Selecting it again walks afresh; the new size replaces the old
        // one in the total, and a partial result reads "≥".
        let req = space(&mut delegate).expect("selected again");
        assert!(delegate.finish_dir_size(req.request, done(1024, 2)));
        assert_eq!(
            delegate.size_cell("dir").as_deref(),
            Some("\u{2265} 1.0 KB")
        );
        assert_eq!(delegate.total_bytes_in_view(), 1124);

        // Cancelled (navigation, Esc): back to what it showed before, and
        // the token handed to the walk is cancelled.
        delegate.toggle_cursor_selection();
        let req = space(&mut delegate).expect("selected again");
        let cancel = duet_index::DirSizeQueue::new()
            .unwrap()
            .submit(PathBuf::from("/nonexistent-duet-test"), |_| {});
        delegate.attach_dir_size_cancel(req.request, cancel.clone());
        assert!(delegate.cancel_dir_sizes());
        assert!(cancel.is_cancelled());
        assert_eq!(
            delegate.size_cell("dir").as_deref(),
            Some("\u{2265} 1.0 KB")
        );
        // Its result, arriving late, is dropped.
        assert!(!delegate.finish_dir_size(req.request, done(9999, 0)));
        assert_eq!(delegate.total_bytes_in_view(), 1124);

        // Space on a file computes nothing.
        assert!(delegate.select_row_by_name("a"));
        assert!(space(&mut delegate).is_none());
        assert_eq!(delegate.size_cell("a").as_deref(), Some("100 B"));
    }

    /// A result applies only to the request that started it: not after
    /// the listing was replaced (a reread), even if the new listing has an
    /// entry at the same index, and no size is requested while a listing
    /// loads.
    #[test]
    fn a_stale_size_result_never_lands_on_another_listing() {
        let mut delegate = size_test_delegate();
        assert!(delegate.select_row_by_name("dir"));
        let req = space(&mut delegate).expect("a directory");

        delegate.set_model(size_test_model());
        delegate.set_loading(true);
        assert_eq!(delegate.dir_sizes_in_flight(), 0);
        assert!(!delegate.finish_dir_size(req.request, done(5000, 0)));
        let dir_id = |delegate: &FileTableDelegate| {
            delegate
                .model()
                .ordered_names()
                .find(|(_, name)| *name == "dir")
                .map(|(id, _)| id)
                .expect("the listing has dir")
        };
        assert_eq!(delegate.model().dir_size(dir_id(&delegate)), None);

        // While loading, Space still toggles but asks for no size.
        assert!(delegate.select_row_by_name("dir"));
        assert!(space(&mut delegate).is_none());
        assert!(delegate.model().is_selected(dir_id(&delegate)));

        // Loaded: a new request, and the old one still does not match it.
        delegate.set_loading(false);
        delegate.toggle_cursor_selection();
        let fresh = space(&mut delegate).expect("a directory");
        assert_ne!(fresh.request, req.request);
        assert!(!delegate.finish_dir_size(req.request, done(5000, 0)));
        assert!(delegate.finish_dir_size(fresh.request, done(7, 0)));
        assert_eq!(delegate.model().dir_size(dir_id(&delegate)), Some(7));
    }

    /// Sorted by Size, a landing size moves its directory into place and
    /// the cursor stays on it.
    #[test]
    fn a_landing_size_resorts_when_sorted_by_size() {
        let mut delegate = size_test_delegate();
        delegate.model_mut().sort_by(SortColumn::Size, false);
        delegate.rebuild_row_text();
        delegate.sync_cursor_row_from_model();
        assert!(delegate.select_row_by_name("other"));
        let req = space(&mut delegate).expect("a directory");
        assert!(delegate.finish_dir_size(req.request, done(1_000_000, 0)));
        let order: Vec<&str> = delegate.model().ordered_names().map(|(_, n)| n).collect();
        assert_eq!(order[0], "other");
        assert_eq!(delegate.cursor_entry_name().as_deref(), Some("other"));
        assert_eq!(delegate.size_cell("other").as_deref(), Some("976.6 KB"));
    }

    // -- T-3.2.5: `apply_live_listing` ---------------------------------------

    fn entry(name: &str, kind: EntryKind, mtime: i64) -> DirEntry {
        DirEntry::new(name, meta(kind, 100, mtime))
    }

    /// `size_test_model`'s listing read again, optionally with changes.
    fn relisted(extra: &[(&str, EntryKind, i64)], without: &[&str]) -> Vec<DirEntry> {
        let mut entries: Vec<DirEntry> = [
            ("a", EntryKind::File, 0),
            ("dir", EntryKind::Directory, 0),
            ("other", EntryKind::Directory, 0),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .filter(|(name, _, _)| !without.contains(name))
        .map(|(name, kind, mtime)| entry(name, kind, mtime))
        .collect();
        // A size of 100 for the directories too: `meta`'s, like the
        // original's 4096, only has to be the same in both listings.
        for e in &mut entries {
            if e.metadata.kind == EntryKind::Directory {
                e.metadata.size = 4096;
            }
            if e.name == "a" {
                e.metadata.size = 100;
            }
        }
        entries
    }

    fn name_sort() -> SortOptions {
        SortOptions {
            column: SortColumn::Name,
            ..SortOptions::default()
        }
    }

    fn size_of(delegate: &FileTableDelegate, name: &str) -> Option<u64> {
        let id = delegate
            .model()
            .ordered_names()
            .find(|(_, n)| *n == name)
            .map(|(id, _)| id)?;
        delegate.model().dir_size(id)
    }

    /// Computed sizes survive a live swap unless the watcher named the
    /// directory or its modification time moved; a partial ("≥") size
    /// stays partial.
    #[test]
    fn a_live_swap_keeps_sizes_unless_invalidated() {
        let mut delegate = size_test_delegate();
        assert!(delegate.select_row_by_name("dir"));
        let req = space(&mut delegate).unwrap();
        assert!(delegate.finish_dir_size(req.request, done(2048, 3)));
        assert!(delegate.select_row_by_name("other"));
        let req = space(&mut delegate).unwrap();
        assert!(delegate.finish_dir_size(req.request, done(512, 0)));

        delegate.apply_live_listing(
            relisted(&[], &[]),
            None,
            true,
            name_sort(),
            false,
            &OwnRemovals::default(),
        );
        assert_eq!(size_of(&delegate, "dir"), Some(2048));
        assert_eq!(size_of(&delegate, "other"), Some(512));
        assert_eq!(
            delegate.size_cell("dir").as_deref(),
            Some("\u{2265} 2.0 KB")
        );

        let named: HashSet<String> = ["other".to_string()].into();
        delegate.apply_live_listing(
            relisted(&[], &[]),
            Some(&named),
            true,
            name_sort(),
            false,
            &OwnRemovals::default(),
        );
        assert_eq!(size_of(&delegate, "dir"), Some(2048));
        assert_eq!(size_of(&delegate, "other"), None, "named by the watcher");

        let mut touched = relisted(&[], &[]);
        touched
            .iter_mut()
            .find(|e| e.name == "dir")
            .unwrap()
            .metadata
            .modified = Some(Timestamp::new(99, 0));
        delegate.apply_live_listing(
            touched,
            None,
            true,
            name_sort(),
            false,
            &OwnRemovals::default(),
        );
        assert_eq!(size_of(&delegate, "dir"), None, "its mtime moved");
    }

    /// A walk still computing survives the swap: its result, matched by
    /// request id, lands on the directory's new entry. A walk of a
    /// directory that is gone is cancelled.
    #[test]
    fn a_live_swap_carries_running_walks_and_cancels_orphans() {
        let mut delegate = size_test_delegate();
        assert!(delegate.select_row_by_name("dir"));
        let kept = space(&mut delegate).unwrap();
        assert!(delegate.select_row_by_name("other"));
        let orphan = space(&mut delegate).unwrap();
        let queue = duet_index::DirSizeQueue::new().unwrap();
        let orphan_cancel = queue.submit(PathBuf::from("/nonexistent-duet-test"), |_| {});
        delegate.attach_dir_size_cancel(orphan.request, orphan_cancel.clone());

        // A new entry sorts before "dir", so ids and rows all move.
        delegate.apply_live_listing(
            relisted(&[("0new", EntryKind::File, 0)], &["other"]),
            None,
            true,
            name_sort(),
            false,
            &OwnRemovals::default(),
        );
        assert!(orphan_cancel.is_cancelled());
        assert_eq!(delegate.dir_sizes_in_flight(), 1);
        assert_eq!(
            delegate.size_cell("dir").as_deref(),
            Some(DIR_SIZE_COMPUTING)
        );
        assert!(delegate.finish_dir_size(kept.request, done(4096, 0)));
        assert_eq!(size_of(&delegate, "dir"), Some(4096));
        assert!(!delegate.finish_dir_size(orphan.request, done(1, 0)));
    }

    /// The selection is kept by name (or dropped when asked), the cursor
    /// stays on its entry or, if that is gone, on its neighbour, and the
    /// Shift range anchor follows its entry to its new row.
    #[test]
    fn a_live_swap_keeps_selection_cursor_and_range_anchor() {
        let sorted = |delegate: &FileTableDelegate| {
            let mut names: Vec<_> = delegate.selected_names().into_iter().collect();
            names.sort();
            names
        };
        let mut delegate = size_test_delegate();
        // Directories first: dir, other, a. Shift+Down from "dir": the
        // anchor on "dir", the cursor on "other".
        assert!(delegate.select_row_by_name("dir"));
        delegate.extend_selection_to(delegate.display_row_of("other").unwrap());
        assert_eq!(delegate.cursor_entry_name().as_deref(), Some("other"));

        // A new directory sorts first: every row moves down by one.
        let with_new = || relisted(&[("0dir", EntryKind::Directory, 0)], &[]);
        delegate.apply_live_listing(
            with_new(),
            None,
            true,
            name_sort(),
            false,
            &OwnRemovals::default(),
        );
        assert_eq!(sorted(&delegate), ["dir", "other"]);
        assert_eq!(delegate.cursor_entry_name().as_deref(), Some("other"));
        // The anchor is still "dir": extending to "a" adds "a", not "0dir".
        delegate.extend_selection_to(delegate.display_row_of("a").unwrap());
        assert_eq!(sorted(&delegate), ["a", "dir", "other"]);

        // The cursor's entry ("a", the last row) vanishes: the one before
        // it; and without keep_selection nothing stays selected.
        let row = delegate.display_row().unwrap();
        let without_a = relisted(&[("0dir", EntryKind::Directory, 0)], &["a"]);
        delegate.apply_live_listing(
            without_a,
            None,
            false,
            name_sort(),
            false,
            &OwnRemovals::default(),
        );
        assert_eq!(delegate.display_row(), Some(row - 1));
        assert_eq!(delegate.cursor_entry_name().as_deref(), Some("other"));
        assert!(delegate.selected_names().is_empty());
    }

    #[test]
    fn apply_responsive_widths_updates_columns_and_dedupes_repeat_calls() {
        let mut delegate = FileTableDelegate::new(sample_model());
        assert!(delegate.apply_responsive_widths(500.0));
        assert_eq!(delegate.columns.len(), 3, "room for all three");
        let narrow_name = delegate.columns[0].width;

        assert!(
            !delegate.apply_responsive_widths(500.3),
            "sub-pixel jitter should not trigger a rebuild"
        );
        assert_eq!(delegate.columns[0].width, narrow_name);

        assert!(
            delegate.apply_responsive_widths(1000.0),
            "a real width change should trigger a rebuild"
        );
        assert!(
            delegate.columns[0].width > narrow_name,
            "Name grows back once the panel widens"
        );
        let fixed: f32 = delegate.columns[1..]
            .iter()
            .map(|c| f32::from(c.width))
            .sum();
        assert_eq!(
            f32::from(delegate.columns[0].width) + fixed,
            1000.0 - TABLE_CHROME_RESERVE,
            "Name takes exactly what the fixed columns leave"
        );
    }

    fn drawn_columns(delegate: &FileTableDelegate) -> Vec<(ColumnKind, f32)> {
        delegate.shown.iter().map(|c| (c.kind, c.width)).collect()
    }

    /// In a narrow panel the widget's indices and widths are those of the
    /// drawn columns, not the layout's.
    #[gpui::test]
    fn dragging_a_header_in_a_narrow_panel_leaves_the_other_columns_as_set(
        cx: &mut gpui::TestAppContext,
    ) {
        use ColumnKind::*;
        cx.update(duet_widgets::init);
        let (state, vcx) = cx.add_window_view(|window, cx| {
            let mut delegate = FileTableDelegate::new(sample_model());
            delegate.apply_layout(ColumnLayout::from_kinds([Attributes, Name, Modified, Size]));
            delegate.seed_available_width(425.0 + TABLE_CHROME_RESERVE);
            TableState::new(delegate, window, cx)
        });
        let width_of = |delegate: &FileTableDelegate, kind| {
            let layout = delegate.layout();
            layout.columns()[layout.index_of(kind).unwrap()].width
        };
        state.update_in(vcx, |state, window, cx| {
            let delegate = state.delegate_mut();
            assert_eq!(
                drawn_columns(delegate),
                [(Name, 160.0), (Modified, 155.0), (Size, 110.0)]
            );
            assert!(!delegate.is_drawn(Attributes), "left out, not removed");

            // The narrowed date is not what the user dragged.
            delegate.record_column_widths(&[160.0, 155.0, 105.0], cx);
            assert_eq!(width_of(delegate, Size), 105.0);
            assert_eq!(width_of(delegate, Modified), 170.0);
            assert_eq!(width_of(delegate, Attributes), 110.0);
            // Now 160 px, all there is: no wider, and still as the user set it.
            assert_eq!(delegate.shown[1].width, 160.0);
            delegate.record_column_widths(&[160.0, 230.0, 105.0], cx);
            assert_eq!(width_of(delegate, Modified), 170.0);
            // 55 px more for Size: as far as nothing has to go, and back.
            delegate.record_column_widths(&[160.0, 160.0, 160.0], cx);
            assert_eq!(width_of(delegate, Size), 115.0);
            assert_eq!(
                drawn_columns(delegate),
                [(Name, 160.0), (Modified, 150.0), (Size, 115.0)]
            );
            // No narrower than their usual values are.
            delegate.record_column_widths(&[160.0, 150.0, 40.0], cx);
            assert_eq!(width_of(delegate, Size), 104.0);
            assert_eq!(delegate.shown[1].width, 161.0);
            delegate.record_column_widths(&[160.0, 45.0, 104.0], cx);
            assert_eq!(width_of(delegate, Modified), 150.0);

            // Where only Size is left beside the name, too.
            delegate.seed_available_width(290.0 + TABLE_CHROME_RESERVE);
            assert_eq!(drawn_columns(delegate), [(Name, 186.0), (Size, 104.0)]);
            delegate.record_column_widths(&[186.0, 150.0], cx);
            assert_eq!(drawn_columns(delegate), [(Name, 160.0), (Size, 130.0)]);
            delegate.record_column_widths(&[160.0, 110.0], cx);
            assert_eq!(drawn_columns(delegate), [(Name, 180.0), (Size, 110.0)]);
            delegate.seed_available_width(425.0 + TABLE_CHROME_RESERVE);

            delegate.move_column(2, 1, window, cx);
            let kinds: Vec<_> = delegate.layout().columns().iter().map(|c| c.kind).collect();
            assert_eq!(kinds, [Attributes, Name, Size, Modified]);
            delegate.seed_available_width(1000.0);
            assert_eq!(delegate.shown.len(), 4);
        });
    }

    fn column_keys(delegate: &FileTableDelegate) -> Vec<String> {
        delegate.columns.iter().map(|c| c.key.to_string()).collect()
    }

    #[test]
    fn apply_layout_changes_the_column_set_and_materialises_ext_and_attr_text() {
        let mut model = DirectoryModel::new();
        let mut with_mode = meta(EntryKind::File, 10, 0);
        with_mode.mode = Some(0o100644);
        model.entries_mut().push("notes.txt", &with_mode);
        model
            .entries_mut()
            .push("Makefile", &meta(EntryKind::File, 20, 0));
        model.sort_by(SortColumn::Name, true);
        let mut delegate = FileTableDelegate::new(model);
        assert_eq!(column_keys(&delegate), ["name", "size", "modified"]);
        assert!(
            delegate
                .row_text
                .iter()
                .all(|r| r.ext.is_empty() && r.attrs.is_empty()),
            "no Ext/Attr column shown, so no text is materialised"
        );

        assert!(delegate.apply_layout(ColumnLayout::from_kinds(ColumnKind::ALL)));
        assert_eq!(
            column_keys(&delegate),
            ["name", "ext", "size", "modified", "attrs"]
        );
        let by_name = |name: &str| {
            delegate
                .row_text
                .iter()
                .find(|r| r.name.as_ref() == name)
                .unwrap()
                .clone()
        };
        assert_eq!(by_name("notes.txt").ext.as_ref(), "txt");
        assert_eq!(by_name("notes.txt").attrs.as_ref(), "-rw-r--r--");
        assert_eq!(by_name("Makefile").ext.as_ref(), "");
        assert_eq!(by_name("Makefile").attrs.as_ref(), "-", "mode unknown");

        assert!(
            !delegate.apply_layout(ColumnLayout::from_kinds(ColumnKind::ALL)),
            "same layout again is a no-op"
        );

        let mut reordered = ColumnLayout::from_kinds(ColumnKind::ALL);
        reordered.move_column(4, 1);
        assert!(delegate.apply_layout(reordered));
        assert_eq!(
            column_keys(&delegate),
            ["name", "attrs", "ext", "size", "modified"]
        );
        assert_eq!(delegate.columns[1].name.as_ref(), "Attr");
    }

    #[test]
    fn icon_slots_are_interned_per_key_and_resolved_when_tables_arrive() {
        use crate::icons::IconTables;
        use duet_meta::{IconResolver, MimeDb};
        let mut model = DirectoryModel::new();
        for name in ["a.txt", "b.txt", "Makefile", "README", "LICENSE"] {
            model.entries_mut().push(name, &meta(EntryKind::File, 1, 0));
        }
        model
            .entries_mut()
            .push("sub", &meta(EntryKind::Directory, 0, 0));
        model.sort_by(SortColumn::Name, true);
        let mut delegate = FileTableDelegate::new(model);
        assert_eq!(
            delegate.row_icon_slot(0),
            Some(ICON_NONE),
            "icons off by default"
        );

        let cell: Arc<OnceLock<IconTables>> = Arc::new(OnceLock::new());
        delegate.set_icon_tables(Some(cell.clone()));
        assert_eq!(delegate.row_icon_slot(0), Some(ICON_UNRESOLVED));
        assert!(!delegate.resolve_pending_icons(), "tables not loaded yet");

        let mut mime = MimeDb::default();
        mime.parse_globs2("50:text/plain:*.txt\n50:text/x-makefile:Makefile\n");
        assert!(
            cell.set(IconTables::from_parts(
                mime,
                IconResolver::new("none", Vec::new())
            ))
            .is_ok()
        );
        assert!(delegate.resolve_pending_icons());
        assert!(!delegate.resolve_pending_icons(), "only once");

        let slot = |name: &str| {
            let row = delegate
                .row_text
                .iter()
                .position(|r| r.name.as_ref() == name)
                .unwrap();
            delegate.row_icon_slot(row).unwrap()
        };
        assert_eq!(slot("a.txt"), slot("b.txt"), "one slot per extension");
        assert_ne!(slot("a.txt"), slot("sub"));
        assert_ne!(
            slot("Makefile"),
            slot("README"),
            "a whole-name MIME rule gets its own slot"
        );
        assert_eq!(
            slot("README"),
            slot("LICENSE"),
            "other extension-less names share the generic slot"
        );
        assert_eq!(
            delegate.icon_slot_count(),
            4,
            "txt, folder, makefile, generic"
        );
        assert!(delegate.row_text.iter().all(|r| r.icon < ICON_UNRESOLVED));

        delegate.set_icon_tables(None);
        assert!(delegate.row_text.iter().all(|r| r.icon == ICON_NONE));
    }

    #[test]
    fn built_columns_carry_the_models_sort_arrow_and_name_is_not_resizable() {
        let layout = ColumnLayout::from_kinds(ColumnKind::ALL);
        let shown = layout.fitted(Some(1000.0));
        let columns = build_columns(&shown, (SortColumn::Size, false));
        assert_eq!(columns[2].key.as_ref(), "size");
        assert_eq!(columns[2].sort, Some(ColumnSort::Descending));
        assert!(
            columns
                .iter()
                .enumerate()
                .filter(|(ix, _)| *ix != 2)
                .all(|(_, c)| c.sort == Some(ColumnSort::Default)),
            "every other sortable column shows the neutral indicator"
        );
        assert!(!columns[0].resizable, "Name is elastic, not draggable");
        assert!(columns[1..].iter().all(|c| c.resizable));

        let ascending = build_columns(&shown, (SortColumn::Extension, true));
        assert_eq!(ascending[1].sort, Some(ColumnSort::Ascending));
    }

    #[test]
    fn header_click_flips_the_current_column_and_starts_others_in_their_natural_direction() {
        assert_eq!(
            next_sort((SortColumn::Name, true), SortColumn::Name),
            (SortColumn::Name, false)
        );
        assert_eq!(
            next_sort((SortColumn::Name, false), SortColumn::Name),
            (SortColumn::Name, true)
        );
        // Size and date start largest / newest first...
        assert_eq!(
            next_sort((SortColumn::Name, false), SortColumn::Size),
            (SortColumn::Size, false)
        );
        assert_eq!(
            next_sort((SortColumn::Name, true), SortColumn::Modified),
            (SortColumn::Modified, false)
        );
        // ...and still flip on a second press.
        assert_eq!(
            next_sort((SortColumn::Size, false), SortColumn::Size),
            (SortColumn::Size, true)
        );
        assert_eq!(
            next_sort((SortColumn::Size, true), SortColumn::Attributes),
            (SortColumn::Attributes, true)
        );
        assert_eq!(
            next_sort((SortColumn::Size, false), SortColumn::Extension),
            (SortColumn::Extension, true)
        );
    }

    #[test]
    fn unsorted_is_idempotent() {
        for current in [
            (SortColumn::Name, false),
            (SortColumn::Unsorted, true),
            (SortColumn::Unsorted, false),
        ] {
            assert_eq!(
                next_sort(current, SortColumn::Unsorted),
                (SortColumn::Unsorted, true)
            );
        }
    }

    #[test]
    fn row_text_cache_matches_order_and_is_stable_until_generation_changes() {
        let mut delegate = FileTableDelegate::new(sample_model());
        assert_eq!(delegate.row_text.len(), 2);
        // `SortOptions::default()` is name-ascending with `dirs_first: true`
        // (see `duet_index::sort::SortOptions`), so the directory sorts
        // first despite "b_dir" > "a_file.txt" lexically.
        assert_eq!(delegate.row_text[0].name.as_ref(), "b_dir");
        assert_eq!(delegate.row_text[0].size.as_ref(), "<DIR>");
        assert_eq!(delegate.row_text[1].name.as_ref(), "a_file.txt");
        assert_eq!(delegate.row_text[1].size.as_ref(), "2.0 KB");

        let gen_before = delegate.cached_generation;
        delegate.rebuild_row_text();
        assert_eq!(
            delegate.cached_generation, gen_before,
            "no-op rebuild must not bump the cached generation redundantly"
        );
    }

    #[test]
    fn write_size_formats_bytes_and_directories() {
        let mut buf = String::new();
        write_size(&mut buf, EntryKind::File, 0);
        assert_eq!(buf, "0 B");

        buf.clear();
        write_size(&mut buf, EntryKind::File, 2048);
        assert_eq!(buf, "2.0 KB");

        buf.clear();
        write_size(&mut buf, EntryKind::Directory, 999_999);
        assert_eq!(buf, "<DIR>");
    }

    #[test]
    fn write_date_formats_unix_seconds() {
        let mut buf = String::new();
        write_date(&mut buf, 1_700_000_000);
        assert_eq!(buf, "2023-11-14 22:13");

        buf.clear();
        write_date(&mut buf, 0);
        assert_eq!(buf, "-");
    }

    /// T-5.2.8: `unix_from_civil` is only useful if it is *exactly* the
    /// inverse of the `civil_from_unix` this table already displays with --
    /// otherwise the attributes dialog would pre-fill a timestamp field
    /// with one instant and write back a different one.
    #[test]
    fn civil_time_round_trips_through_its_own_inverse() {
        for secs in [
            0i64,           // the epoch itself
            1_700_000_000,  // 2023-11-14 22:13, the case above
            951_782_400,    // 2000-02-29, a leap day in a leap century
            4_107_542_400,  // 2100-03-01, just past a *non*-leap century
            981_173_100,    // 2001-02-03 04:05
            -1_000_000_000, // pre-epoch: 1938-04-24
            2_147_483_647,  // the 32-bit time_t rollover
        ] {
            // Truncate to the minute first: the format itself has no
            // seconds field, so that is the finest granularity the pair
            // can possibly round-trip.
            let secs = secs - secs.rem_euclid(60);
            let (y, m, d, hh, mm) = civil_from_unix(secs);
            assert_eq!(
                unix_from_civil(y, m, d, hh, mm),
                secs,
                "{y:04}-{m:02}-{d:02} {hh:02}:{mm:02} did not round-trip"
            );
            // ... and the other direction: parts -> seconds -> parts.
            assert_eq!(
                civil_from_unix(unix_from_civil(y, m, d, hh, mm)),
                (y, m, d, hh, mm)
            );
        }
    }

    /// The specific behaviour `attributes_dialog::parse_date_time` relies
    /// on to reject an impossible date without a month-length table:
    /// `unix_from_civil` normalises rather than erroring, so a day that
    /// doesn't exist comes back as a *different* date.
    #[test]
    fn an_impossible_date_normalises_rather_than_erroring() {
        let secs = unix_from_civil(2023, 2, 30, 0, 0);
        assert_eq!(
            civil_from_unix(secs),
            (2023, 3, 2, 0, 0),
            "February 30th rolls forward -- which is exactly how a caller detects it"
        );
    }
}
