// SPDX-License-Identifier: MIT
//! Per-side tab container (T-4.3.2, FR-NAV-03): each of the workspace's
//! two panels hosts N independent [`FileTable`] tabs, of which exactly one
//! (`active`) is rendered at a time. Total Commander tab semantics:
//! new/close/next/prev/duplicate/lock/lock_dir_change/close_others/
//! move_left/move_right/reopen_closed. Commands with a real
//! `docs/keymap-tc.csv` binding (`Ctrl+T`/`Ctrl+W`/`Ctrl+Tab`/
//! `Ctrl+Shift+Tab`/`Ctrl+Shift+T`) are wired up as GPUI actions in
//! [`bind_panel_keys`]; the rest (`tab.duplicate`, `tab.lock`,
//! `tab.lock_dir_change`, `tab.goto_locked_dir`, `tab.close_others`,
//! `tab.move_left`, `tab.move_right`) have no keymap-tc.csv row at all --
//! same as T-4.3.1's `nav.open_parent_and_select` -- so they're
//! implemented as plain public methods, reached through the command
//! palette (T-4.3.6); the lock commands are also on a tab header's
//! right-click menu. The lock states and what each does are on
//! [`TabLock`].

use std::path::PathBuf;
use std::rc::Rc;

use duet_config::{SessionPanel, SessionSortColumn, SessionTab};
use duet_index::SortColumn;
use duet_widgets::{
    layout::{WindowExt as _, h_flex, v_flex},
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    theme::TokenPalette,
    toast,
};
use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, KeyBinding, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, actions, div, px,
};

use crate::columns::ColumnLayoutStore;
use crate::entry_key::{is_lossy, listed_name};
use crate::file_table::{
    FedKind, FileTable, FileTableEvent, FileTableSettings, LockedNavigationHandler, TabRestore,
    Unchosen, refused_name,
};
use crate::live_refresh::PanelWatch;
use crate::location::PanelLocation;
use crate::view_mode::ViewMode;

/// `duet_config::SessionSortColumn` (plus `SessionTab::unsorted`) ->
/// `duet_index::SortColumn`, for restoring a tab's sort from
/// `session.json`.
fn sort_column_from_session(column: SessionSortColumn, unsorted: bool) -> SortColumn {
    if unsorted {
        return SortColumn::Unsorted;
    }
    match column {
        SessionSortColumn::Name => SortColumn::Name,
        SessionSortColumn::Size => SortColumn::Size,
        SessionSortColumn::Modified => SortColumn::Modified,
        SessionSortColumn::Extension => SortColumn::Extension,
        SessionSortColumn::Attributes => SortColumn::Attributes,
    }
}

/// The inverse of [`sort_column_from_session`], for [`Panel::snapshot`].
/// `SortColumn::Kind` is a real variant but unreachable through any
/// column `FileTableDelegate` actually renders (see
/// `SessionSortColumn`'s own doc comment) -- falls back to `Name`.
/// `Unsorted` is `(Name, true)`: the flag is `SessionTab::unsorted`, and
/// `Name` is what a build without that field shows instead.
fn sort_column_to_session(column: SortColumn) -> (SessionSortColumn, bool) {
    match column {
        SortColumn::Size => (SessionSortColumn::Size, false),
        SortColumn::Modified => (SessionSortColumn::Modified, false),
        SortColumn::Extension => (SessionSortColumn::Extension, false),
        SortColumn::Attributes => (SessionSortColumn::Attributes, false),
        SortColumn::Unsorted => (SessionSortColumn::Name, true),
        SortColumn::Name | SortColumn::Kind => (SessionSortColumn::Name, false),
    }
}

// T-4.3.2's tab commands with a real default binding (see the module doc
// comment for the rest). Scoped to whichever `Panel` currently contains
// keyboard focus: `Panel::render`'s root element carries
// `.key_context("Panel")`, and GPUI resolves a `KeyBinding`'s context
// against the *whole* ancestor chain of the focused element (confirmed
// already by `workspace.rs`'s `ResizeSplitterLeft`/`Right`, scoped to
// `"Workspace"` yet firing while a `FileTable` two levels deeper holds
// actual focus) -- so `Ctrl+T` on the right panel opens a tab in the
// right panel specifically, never both, with no explicit "which panel is
// active" plumbing needed: only one `Panel` is ever an ancestor of the
// currently-focused element at a time.
actions!(
    duet_panel,
    [TabNew, TabClose, TabNext, TabPrev, TabReopenClosed]
);

/// Registers [`Panel`]'s own keybindings. Called once from
/// `workspace::run`, before any window opens -- see
/// `file_table::bind_file_table_keys`'s doc comment for the identical
/// pattern this mirrors.
pub fn bind_panel_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-t", TabNew, Some("Panel && !PopupMenu")),
        KeyBinding::new("ctrl-w", TabClose, Some("Panel && !PopupMenu")),
        KeyBinding::new("ctrl-tab", TabNext, Some("Panel && !PopupMenu")),
        KeyBinding::new("ctrl-shift-tab", TabPrev, Some("Panel && !PopupMenu")),
        // `inferred`, not `known`, in keymap-tc.csv (plausible by browser
        // convention, chord not hand-verified against real TC) -- bound
        // anyway since it's low-risk and this is otherwise the only way
        // to exercise `reopen_closed` at all before T-4.3.6 exists.
        KeyBinding::new("ctrl-shift-t", TabReopenClosed, Some("Panel && !PopupMenu")),
    ]);
}

/// A tab's lock state, Total Commander's three tab options (FR-NAV-03;
/// TC 11's `cm_SetTabOptionNormal`/`cm_SetTabOptionPathLocked`/
/// `cm_SetTabOptionPathResets`):
///
/// - `Unlocked`: a normal tab.
/// - `Locked` ("Lock tab"): the tab never leaves its directory; any
///   navigation opens a new, unlocked tab instead
///   ([`Panel::apply_lock_state`]).
/// - `DirChangesAllowed` ("Locked, but directory changes allowed"): the
///   tab navigates in place, but keeps `base`, its locked directory, and
///   goes back to it when the user switches to another tab
///   ([`Panel::leave_tab`]), clicks its header while it is active, runs
///   `tab.goto_locked_dir`, or presses `Ctrl+\` (`nav.root`) in it. A
///   restart restores it at `base` ([`Panel::snapshot`]). See design.md
///   Appendix A, A.4, for the TC sources.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TabLock {
    Unlocked,
    Locked,
    DirChangesAllowed { base: PanelLocation },
}

impl TabLock {
    /// The state `session.json`'s two flags describe for a tab saved at
    /// `dir`. `lock_dir_change` alone (only a hand-edited file has it
    /// without `locked`) still means the directory-changes kind, the
    /// same "it implies locked" rule [`Panel::toggle_lock_dir_change`]
    /// follows. The base is `dir`: [`Panel::snapshot`] writes a
    /// directory-changes tab at its base, and a file from a build that
    /// had no base wrote the directory the tab was locked in, or one the
    /// user went to afterwards -- either is a usable base.
    fn from_flags(locked: bool, lock_dir_change: bool, dir: &std::path::Path) -> Self {
        match (locked, lock_dir_change) {
            (_, true) => Self::DirChangesAllowed { base: dir.into() },
            (true, false) => Self::Locked,
            (false, false) => Self::Unlocked,
        }
    }

    /// `session.json`'s `(locked, lock_dir_change)` pair.
    fn flags(&self) -> (bool, bool) {
        match self {
            Self::Unlocked => (false, false),
            Self::Locked => (true, false),
            Self::DirChangesAllowed { .. } => (true, true),
        }
    }

    /// The locked directory of a "directory changes allowed" tab.
    fn base(&self) -> Option<&PanelLocation> {
        match self {
            Self::DirChangesAllowed { base } => Some(base),
            Self::Unlocked | Self::Locked => None,
        }
    }
}

/// One tab: its own independent [`FileTable`] plus its TC lock state
/// (design.md FR-NAV-03). `locked_navigation`'s callback and the
/// table's lock root (installed on `table` whenever `lock` changes --
/// see [`Panel::apply_lock_state`]) are what enforce it; `lock` is the
/// source of truth both are recomputed from, and what
/// `docs/commands.md`'s `tab.lock`/`tab.lock_dir_change` toggle.
struct TabEntry {
    table: Entity<FileTable>,
    lock: TabLock,
}

impl TabEntry {
    /// Locked, of either kind.
    #[cfg(test)]
    fn locked(&self) -> bool {
        self.lock.flags().0
    }

    /// Locked with directory changes allowed.
    #[cfg(test)]
    fn lock_dir_change(&self) -> bool {
        self.lock.flags().1
    }

    /// Whether a "directory changes allowed" tab shows something other
    /// than its locked directory: another directory, or a fed search
    /// result (T-5.3.7) even when that result's root is the base.
    /// `false` for the other two lock states.
    fn away_from_base(&self, cx: &App) -> bool {
        let Some(base) = self.lock.base() else {
            return false;
        };
        let table = self.table.read(cx);
        table.location() != base || table.fed_listing().is_some()
    }

    /// The directory and cursor entry to remember for this tab when it is
    /// saved to `session.json` or closed: a "directory changes allowed"
    /// tab is remembered at its locked directory (TC restores it there
    /// after a restart), with no cursor entry when it was elsewhere --
    /// that name belongs to another directory's listing.
    /// With what the user had not chosen about the cursor.
    fn remembered_place(&self, cx: &App) -> (PanelLocation, Option<String>, Unchosen) {
        let table = self.table.read(cx);
        match self.lock.base() {
            Some(base) if self.away_from_base(cx) => (base.clone(), None, Unchosen::default()),
            _ => {
                let (cursor, unchosen) = table.remembered_cursor(cx);
                (table.location().clone(), cursor, unchosen)
            }
        }
    }
}

/// What [`Panel::reopen_closed`] needs to recreate a tab exactly as it was
/// when [`Panel::close_active`]/[`Panel::close_others`] removed it --
/// directory, lock state, and (T-4.3.7) cursor position + sort, mirroring
/// `duet_config::session::SessionTab`'s own fields (native
/// `duet_index::SortColumn` here rather than `SessionSortColumn`, since
/// this never gets serialized -- it only ever feeds back into a
/// [`TabRestore`]). A "directory changes allowed" tab is remembered at
/// its locked directory, as for a restart ([`TabEntry::remembered_place`]):
/// closing it is leaving it.
struct ClosedTab {
    location: PanelLocation,
    lock: TabLock,
    cursor_name: Option<String>,
    unchosen: Unchosen,
    sort: (SortColumn, bool),
    view: ViewMode,
}

/// The per-side tab container. See the module doc comment.
pub struct Panel {
    tabs: Vec<TabEntry>,
    /// Index into `tabs` of the tab currently rendered/focused-into.
    /// Always in range whenever `tabs` is non-empty -- `Panel` is never
    /// constructed with zero tabs (see [`Panel::new`]'s doc comment) and
    /// every method that removes a tab immediately re-clamps this.
    active: usize,
    /// LIFO stack of tabs closed by [`Panel::close_active`]/
    /// [`Panel::close_others`], for [`Panel::reopen_closed`]
    /// (`tab.reopen_closed`, Ctrl+Shift+T).
    closed_stack: Vec<ClosedTab>,
    tokio_handle: tokio::runtime::Handle,
    /// See `file_table::FileTableSettings`'s doc comment -- read once by
    /// `Workspace::new` and passed down unchanged to every tab this panel
    /// creates.
    file_table_settings: FileTableSettings,
    /// T-4.2.4: the workspace-wide column layout store every tab's
    /// `FileTable` observes -- see `columns.rs`.
    layout_store: Entity<ColumnLayoutStore>,
    /// T-3.2.5: this panel's one directory watch, for its whole life;
    /// the visible tab points it, and its events go to the visible tab.
    watch: PanelWatch,
}

impl Panel {
    #[cfg(test)]
    pub(crate) fn layout_store_for_test(&self) -> Entity<ColumnLayoutStore> {
        self.layout_store.clone()
    }

    /// What the tab strip shows, without the headers' own truncation.
    #[cfg(test)]
    pub(crate) fn tab_labels_for_test(&self, cx: &App) -> Vec<SharedString> {
        self.tabs.iter().map(|tab| tab_label(tab, cx)).collect()
    }

    /// Builds a panel from `tabs` (as loaded from `session.json`, or a
    /// single synthetic entry at the process's cwd on first launch / a
    /// corrupt session -- see `workspace.rs`'s session-loading code).
    /// `tabs` must be non-empty; every caller in this codebase guarantees
    /// that (there is no real TC state where a panel has zero tabs), so
    /// this asserts rather than silently substituting a default, per this
    /// project's "trust internal callers, validate only at real
    /// boundaries" convention.
    ///
    /// `pub(crate)`, not `pub`: only `workspace::Workspace::new` ever
    /// constructs a `Panel` (no external caller exists) -- `pub` would
    /// leak `MouseMode` (`pub(crate)`, same reasoning as `TabRestore`)
    /// through a public signature.
    pub(crate) fn new(
        tabs: Vec<SessionTab>,
        active: usize,
        tokio_handle: tokio::runtime::Handle,
        file_table_settings: FileTableSettings,
        layout_store: Entity<ColumnLayoutStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        debug_assert!(!tabs.is_empty(), "Panel must be constructed with >=1 tab");
        let (watch, mut live_events) = PanelWatch::new();
        // Ends when the watch is gone (the panel and its tabs dropped).
        cx.spawn(async move |panel, cx| {
            while let Some(event) = live_events.recv().await {
                let routed = panel.update(cx, |panel, cx| {
                    let table = panel.active_table().clone();
                    table.update(cx, |table, cx| table.live_event(event, cx));
                });
                if routed.is_err() {
                    break;
                }
            }
        })
        .detach();
        let mut panel = Self {
            tabs: Vec::new(),
            active: 0,
            closed_stack: Vec::new(),
            tokio_handle,
            file_table_settings,
            layout_store,
            watch,
        };
        for tab in tabs {
            let restore = TabRestore {
                cursor_name: tab.cursor_name,
                unchosen: Unchosen::from_session(tab.cursor_moved_from),
                found: false,
                sort: (
                    sort_column_from_session(tab.sort_column, tab.unsorted),
                    tab.sort_ascending,
                ),
                // T-4.2.5: `panels.remember_view_per_tab` decides whether
                // the saved mode or `panels.default_view` wins.
                view: if panel.file_table_settings.remember_view_per_tab {
                    ViewMode::from_settings_str(&tab.view)
                } else {
                    panel.file_table_settings.default_view
                },
            };
            let lock = TabLock::from_flags(tab.locked, tab.lock_dir_change, &tab.dir);
            panel.add_tab_entry(tab.dir.into(), lock, restore, window, cx);
        }
        panel.active = active.min(panel.tabs.len().saturating_sub(1));
        // FR-NAV-06: a change to the sort settings re-sorts the visible
        // tab now; hidden tabs catch up when shown (`focus_active_tab`),
        // so a settings edit never costs a re-sort of every open tab.
        cx.observe_global::<crate::file_table::SortPrefs>(|panel, cx| {
            let table = panel.active_table().clone();
            table.update(cx, |table, cx| table.apply_sort_prefs(cx));
        })
        .detach();
        panel.sync_visibility(cx);
        panel
    }

    /// T-3.2.5: tells every tab whether it is the one shown, so that only
    /// the active tab points the panel's watch. Hidden tabs first, so the
    /// shown one is the last to touch it. Called whenever the active tab
    /// may have changed (`focus_active_tab`) and once at construction.
    fn sync_visibility(&self, cx: &mut App) {
        for (ix, tab) in self.tabs.iter().enumerate() {
            if ix != self.active {
                tab.table
                    .update(cx, |table, cx| table.set_visible(false, cx));
            }
        }
        self.active_table()
            .clone()
            .update(cx, |table, cx| table.set_visible(true, cx));
    }

    /// Creates a real, independent `FileTable` at `location`, subscribes to
    /// its `FileTableEvent::DirectoryChanged` (so this panel re-notifies
    /// -- and therefore `workspace.rs`'s `cx.observe` persists
    /// `session.json` -- whenever any tab's directory actually changes,
    /// not on every cursor keystroke; see that event's doc comment),
    /// installs the lock-redirect callback if applicable, appends it, and
    /// returns its index. The one place every tab-creating command
    /// (`new_tab`, `duplicate_active`, `reopen_closed`, the locked-nav
    /// redirect itself, and this constructor) funnels through.
    fn add_tab_entry(
        &mut self,
        location: PanelLocation,
        lock: TabLock,
        restore: TabRestore,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        // Seeds the new tab's column widths from an already-measured
        // sibling in this same panel, if one exists -- see
        // `FileTable::responsive_seed`'s doc comment. Every tab in a
        // `Panel` renders at the same panel width, so any existing tab's
        // answer is exactly right for a new one too; this is what stops a
        // tab opened mid-session (Ctrl+T, a tab-strip click, ...) from
        // visibly flashing a too-narrow Name column for one frame before
        // some unrelated later action happens to trigger the repaint that
        // would otherwise be the first thing to reveal the corrected
        // width (UAT: "defaults to a much narrower name column... resizes
        // immediately after whatever navigation action").
        let width_seed = self
            .tabs
            .get(self.active)
            .and_then(|t| t.table.read(cx).responsive_seed(cx));
        let table = cx.new(|cx| {
            FileTable::new(
                location,
                self.tokio_handle.clone(),
                width_seed,
                self.layout_store.clone(),
                restore,
                self.file_table_settings,
                window,
                cx,
            )
        });
        cx.subscribe(
            &table,
            |this, table, event: &FileTableEvent, cx| match event {
                FileTableEvent::DirectoryChanged | FileTableEvent::ViewModeChanged => cx.notify(),
                // FR-NAV-03: the tab's locked directory vanished and the
                // walk up moved it (`FileTable::directory_gone`).
                FileTableEvent::LockRootMoved => {
                    let base = table.read(cx).lock_root().cloned();
                    if let Some(base) = base
                        && let Some(tab) = this.tabs.iter_mut().find(|t| t.table == table)
                        && let TabLock::DirChangesAllowed { base: old } = &mut tab.lock
                    {
                        *old = base;
                    }
                    cx.notify();
                }
            },
        )
        .detach();

        // T-4.3.8's middle-click "open in a new tab" -- see
        // `NewTabHandler`'s doc comment for why this captures the
        // table's own `WeakEntity` (to resolve the click's target name
        // against `location` fresh, at click time) alongside
        // `weak_panel`. Reuses `open_redirected_tab` outright -- the
        // "make a new, unlocked tab active at this directory, inheriting
        // the current sort" behaviour it already gives the locked-tab
        // redirect is exactly what a middle-click should do here too.
        // Same `window.spawn`/`update_in` dance as `apply_lock_state`'s
        // handler, for the same reason (neither `Window` nor
        // `Context<FileTable>` implements `VisualContext`).
        let weak_table = table.downgrade();
        let weak_panel = cx.entity().downgrade();
        table.update(cx, |table, cx| {
            table.set_new_tab_handler(
                Some(Rc::new(
                    move |key: String, window: &mut Window, app: &mut App| {
                        let weak_table = weak_table.clone();
                        let weak_panel = weak_panel.clone();
                        window
                            .spawn(app, async move |cx| {
                                // The key is from the row as it was
                                // painted: the panel may have left that
                                // folder since.
                                let Ok(Some(location)) = weak_table.update(cx, |table, cx| {
                                    let listed =
                                        table.state().read(cx).delegate().has_directory(&key);
                                    listed.then(|| table.location().join(listed_name(&key)))
                                }) else {
                                    return;
                                };
                                if is_lossy(&key) {
                                    let _ = cx.update(|window, cx| {
                                        let message = refused_name(listed_name(&key));
                                        window.push_notification(toast::warning(message), cx);
                                    });
                                    return;
                                }
                                let Some(location) = location else {
                                    return;
                                };
                                let _ =
                                    weak_panel.update_in(cx, |panel: &mut Panel, window, cx| {
                                        panel.open_redirected_tab(location, window, cx);
                                    });
                            })
                            .detach();
                    },
                )),
                cx,
            );
        });

        let watch = self.watch.clone();
        table.update(cx, |table, _| table.set_panel_watch(watch));
        self.tabs.push(TabEntry { table, lock });
        let ix = self.tabs.len() - 1;
        self.apply_lock_state(ix, cx);
        ix
    }

    /// Pushes tab `ix`'s lock state into its `FileTable`: a redirect
    /// callback for a plain lock (`TabLock::Locked`, the one state that
    /// blocks in-place navigation), and the lock root `Ctrl+\` goes to
    /// for `TabLock::DirChangesAllowed`. Called after every change of
    /// `lock`, and once at tab creation.
    fn apply_lock_state(&mut self, ix: usize, cx: &mut Context<Self>) {
        let tab = &self.tabs[ix];
        let lock_root = tab.lock.base().cloned();
        let handler: Option<LockedNavigationHandler> = if tab.lock == TabLock::Locked {
            let weak_panel = cx.entity().downgrade();
            // Neither `Window` nor `Context<FileTable>` (what `navigate_to`
            // actually holds when it calls this) implements `VisualContext`
            // -- only `AsyncWindowContext` does (confirmed by reading
            // `gpui-0.2.2`'s `app/async_context.rs`) -- so reaching another
            // entity's `update_in` from here has to go through
            // `Window::spawn`, same as every cross-entity update in
            // `gpui-component` itself does (e.g. `dock/mod.rs`'s
            // `subscribe_panel`). The `spawn`ed future starts running on
            // GPUI's own executor as soon as it's next polled -- for all
            // practical purposes immediate, not a user-visible delay.
            Some(Rc::new(
                move |location: PanelLocation, window: &mut Window, app: &mut App| {
                    let weak_panel = weak_panel.clone();
                    window
                        .spawn(app, async move |cx| {
                            let _ = weak_panel.update_in(cx, |panel: &mut Panel, window, cx| {
                                panel.open_redirected_tab(location, window, cx);
                            });
                        })
                        .detach();
                },
            ) as LockedNavigationHandler)
        } else {
            None
        };
        let table = self.tabs[ix].table.clone();
        table.update(cx, |table, _cx| {
            table.set_locked_navigation(handler);
            table.set_lock_root(lock_root);
        });
    }

    /// Sends tab `ix` back to its locked directory if it is a
    /// "directory changes allowed" tab showing something else; otherwise
    /// a no-op. A real navigation: the directory it was in goes onto the
    /// tab's back history.
    fn return_to_base(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        if !tab.away_from_base(cx) {
            return;
        }
        let Some(base) = tab.lock.base().cloned() else {
            return;
        };
        let table = tab.table.clone();
        table.update(cx, |table, cx| table.navigate_to_path(base, window, cx));
    }

    /// Makes `ix` the active tab and moves focus to it. Every command
    /// that changes the active tab goes through here (closing one goes
    /// through [`ClosedTab`] instead), because of TC's "Return to locked
    /// tab root directory on tab change" (on by default,
    /// `DirTabRevert=1`): a "directory changes allowed" tab the user
    /// leaves goes back to its locked directory, so it is there when the
    /// user returns. TC's option to turn this off is not offered (see
    /// `documentation/known_issues.md`).
    ///
    /// The outgoing tab goes back only after it is hidden
    /// (`focus_active_tab` -> `sync_visibility`), so the panel's one
    /// live-refresh watch (T-3.2.5) moves straight to the newly shown
    /// tab: the hidden tab reloads its base without watching it, and
    /// points the watch there, checking its listing in full, when it is
    /// shown again (`FileTable::set_visible`).
    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let outgoing = self.active;
        self.active = ix;
        self.focus_active_tab(window, cx);
        if outgoing != ix {
            self.return_to_base(outgoing, window, cx);
        }
        cx.notify();
    }

    /// `tab.goto_locked_dir` (TC's `cm_GoToLockedDir`, no default key),
    /// and a click on the active tab's header: a "directory changes
    /// allowed" tab goes back to its locked directory. A no-op on any
    /// other tab, and when already there.
    pub fn go_to_locked_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.return_to_base(self.active, window, cx);
    }

    /// Opens a fresh, unlocked tab at `location` and makes it active -- what a
    /// locked tab's blocked navigation attempt redirects into (TC's real
    /// locked-tab behaviour: the locked tab itself never moves). Inherits
    /// the locked tab's current sort (it *is* `self.active` at the moment
    /// its own navigation attempt triggered this -- the user was
    /// interacting with it), as `new_tab` does.
    fn open_redirected_tab(
        &mut self,
        location: PanelLocation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_redirected_tab_on(location, None, window, cx);
    }

    /// The same, with the cursor on `found`.
    fn open_redirected_tab_on(
        &mut self,
        location: PanelLocation,
        found: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let from = self.active_table().read(cx);
        let restore = TabRestore {
            found: found.is_some(),
            // Up from the locked tab: the entry on the way back to it.
            cursor_name: found.or_else(|| from.location().child_towards(&location)),
            unchosen: Unchosen::default(),
            sort: from.sort_state(cx),
            view: from.view_mode(),
        };
        let ix = self.add_tab_entry(location, TabLock::Unlocked, restore, window, cx);
        self.activate(ix, window, cx);
    }

    /// Enter on a search result: the active tab, focused, goes to `folder`
    /// with the cursor on `name`; a locked one stays, and a new tab does.
    pub(crate) fn go_to_found(
        &mut self,
        folder: PanelLocation,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs[self.active].lock == TabLock::Locked {
            self.open_redirected_tab_on(folder, Some(name), window, cx);
        } else {
            let table = self.active_table().clone();
            table.update(cx, |table, cx| {
                table.navigate_to_and_select(folder, name, window, cx);
            });
        }
        self.focus_active_tab(window, cx);
        cx.notify();
    }

    /// T-5.3.7's "feed to panel": shows a search result set
    /// (`file_table::fed_model`, named relative to `root`) in the active tab, which then has keyboard
    /// focus. A locked tab is not changed: the results open in a new tab,
    /// the same redirect its navigation would get.
    pub(crate) fn feed_listing(
        &mut self,
        root: PathBuf,
        label: String,
        model: duet_index::DirectoryModel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs[self.active].lock == TabLock::Locked {
            self.open_redirected_tab(root.clone().into(), window, cx);
        }
        let table = self.active_table().clone();
        table.update(cx, |table, cx| {
            table.show_fed_listing(root, label, model, cx);
        });
        self.focus_active_tab(window, cx);
        cx.notify();
    }

    /// Ctrl+T (`tab.new`): opens a new, unlocked tab at the *active* tab's
    /// current directory (`docs/keymap-tc.csv`'s own description: "a new
    /// tab (duplicate of current directory)") and switches to it. Always
    /// unlocked regardless of the active tab's own lock state -- TC's
    /// "new tab" is a plain new tab, not a clone of the source tab's lock
    /// flags (that's `tab.duplicate`'s job, below). Inherits the active
    /// tab's current sort (continuing to browse the same directory sorted
    /// the same way is the expected feel) but starts at row 0, not the
    /// source tab's cursor position -- a genuinely new tab, not a clone.
    pub fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let location = self.active_table().read(cx).location().clone();
        let restore = TabRestore {
            cursor_name: None,
            unchosen: Unchosen::default(),
            found: false,
            sort: self.active_table().read(cx).sort_state(cx),
            view: self.active_table().read(cx).view_mode(),
        };
        let ix = self.add_tab_entry(location, TabLock::Unlocked, restore, window, cx);
        self.activate(ix, window, cx);
    }

    /// `tab.duplicate` (no default key -- see the module doc comment):
    /// opens a new tab at the active tab's directory *and* copies its
    /// lock state (a "directory changes allowed" copy keeps the same
    /// locked directory), cursor position, and sort -- unlike `tab.new`,
    /// this is a literal clone. The source tab is left, so it goes back
    /// to its own locked directory ([`Self::activate`]).
    pub fn duplicate_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = &self.tabs[self.active];
        let location = active.table.read(cx).location().clone();
        let lock = active.lock.clone();
        let (cursor_name, unchosen) = active.table.read(cx).remembered_cursor(cx);
        let restore = TabRestore {
            cursor_name,
            unchosen,
            found: false,
            sort: active.table.read(cx).sort_state(cx),
            view: active.table.read(cx).view_mode(),
        };
        let ix = self.add_tab_entry(location, lock, restore, window, cx);
        self.activate(ix, window, cx);
    }

    /// What `closed_stack` keeps of a tab being closed.
    fn closed_tab(tab: &TabEntry, cx: &App) -> ClosedTab {
        let (location, cursor_name, unchosen) = tab.remembered_place(cx);
        let table = tab.table.read(cx);
        ClosedTab {
            location,
            lock: tab.lock.clone(),
            cursor_name,
            unchosen,
            sort: table.sort_state(cx),
            view: table.view_mode(),
        }
    }

    /// Ctrl+W (`tab.close`): closes the active tab, remembering it on
    /// `closed_stack` for `reopen_closed`. A no-op on the last remaining
    /// tab -- matches `docs/commands.md`'s own context predicate
    /// (`panel && tab.count > 1`); TC never lets a panel drop to zero
    /// tabs.
    pub fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() <= 1 {
            return;
        }
        let closed = self.tabs.remove(self.active);
        closed
            .table
            .update(cx, |table, _| table.stop_live_refresh());
        self.closed_stack.push(Self::closed_tab(&closed, cx));
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        self.focus_active_tab(window, cx);
        cx.notify();
    }

    /// `tab.close_others` (no default key): closes every tab except the
    /// active one, pushing each onto `closed_stack` in closing order (so
    /// `reopen_closed` brings the most-recently-active-before-closing one
    /// back first).
    pub fn close_others(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() <= 1 {
            return;
        }
        let keep = self.tabs.remove(self.active);
        let removed: Vec<TabEntry> = std::mem::take(&mut self.tabs);
        for t in removed {
            t.table.update(cx, |table, _| table.stop_live_refresh());
            self.closed_stack.push(Self::closed_tab(&t, cx));
        }
        self.tabs.push(keep);
        self.active = 0;
        self.focus_active_tab(window, cx);
        cx.notify();
    }

    /// Ctrl+Shift+T (`tab.reopen_closed`): pops the most recently closed
    /// tab and reopens it with its original directory and lock flags, as
    /// a new tab (not, say, re-inserted at its old position -- matching
    /// the browser convention this binding is borrowed from). A no-op if
    /// nothing has been closed this session.
    pub fn reopen_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(closed) = self.closed_stack.pop() else {
            return;
        };
        let restore = TabRestore {
            cursor_name: closed.cursor_name,
            unchosen: closed.unchosen,
            found: false,
            sort: closed.sort,
            view: closed.view,
        };
        let ix = self.add_tab_entry(closed.location, closed.lock, restore, window, cx);
        self.activate(ix, window, cx);
    }

    /// Ctrl+Tab (`tab.next`): wraps from the last tab to the first.
    pub fn next_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() <= 1 {
            return;
        }
        self.activate((self.active + 1) % self.tabs.len(), window, cx);
    }

    /// Ctrl+Shift+Tab (`tab.prev`): wraps from the first tab to the last.
    pub fn prev_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() <= 1 {
            return;
        }
        let ix = (self.active + self.tabs.len() - 1) % self.tabs.len();
        self.activate(ix, window, cx);
    }

    /// Tab-strip click-to-switch, and also `tab.goto_index`'s
    /// implementation (`docs/commands.md`'s `args_schema: { index: u32 }`
    /// -- no default key, reachable once T-4.3.6 exists). Out-of-range
    /// `ix` is a silent no-op rather than a panic: a stale click (the tab
    /// strip changed between the click starting and landing) is a normal
    /// race, not a bug.
    pub fn switch_to(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.tabs.len() && ix != self.active {
            self.activate(ix, window, cx);
        }
    }

    /// A left click on tab `ix`'s header: switches to it, or, when it is
    /// already the active tab, takes a "directory changes allowed" tab
    /// back to its locked directory (TC's history.txt, 28.01.15: a click
    /// on such a tab's header "returns to base directory of that tab").
    ///
    /// A click on the active tab of the panel that does not have the
    /// focus only focuses it: the first click activates the panel, and
    /// only a click in the focused panel goes back to the base.
    fn click_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix != self.active {
            self.switch_to(ix, window, cx);
        } else if self.active_focus_handle(cx).is_focused(window) {
            self.go_to_locked_dir(window, cx);
        } else {
            self.focus_active_tab(window, cx);
            cx.notify();
        }
    }

    /// Moves real keyboard focus onto the active tab's `FileTable`.
    /// Called after every command that changes which tab is active
    /// (`new_tab`, `close_active`, `next_tab`, the tab strip's click
    /// handler, ...): without this, focus stays on whichever `FileTable`
    /// held it before the switch -- which, for a *closed* or no-longer-
    /// rendered tab, is an element no longer in the dispatch tree at all,
    /// so no key press reaches anything and the panel reads as neither
    /// active nor inactive (T-4.3.2 UAT: "neither panel is active any
    /// more" after switching tabs). `move_active_left`/`_right` don't call
    /// this -- they reorder `tabs` but never change *which* `FileTable`
    /// entity is active, so its focus state is untouched by them.
    /// Focuses the tab that just became active, and brings its sort up
    /// to date with `settings.toml`'s sort settings: a settings change
    /// re-sorts only the visible tab of each panel (see the
    /// `SortPrefs` observer in [`Self::new`]); a hidden one catches up
    /// here, when it is shown (a no-op when it is already current).
    fn focus_active_tab(&self, window: &mut Window, cx: &mut App) {
        self.sync_visibility(cx);
        let table = self.active_table().clone();
        table.update(cx, |table, cx| table.apply_sort_prefs(cx));
        let handle = table.read(cx).focus_handle(cx);
        window.focus(&handle);
    }

    /// `tab.lock` (no default key): toggles "Lock tab". The three lock
    /// states are exclusive, as TC's tab options are (normal / locked /
    /// locked with directory changes allowed), so `tab.lock` and
    /// `tab.lock_dir_change` each switch their own state on, or back to
    /// a normal tab when it is already on. A tab is always locked where
    /// it stands: a "directory changes allowed" tab away from its locked
    /// directory becomes locked in the directory it shows, as in TC
    /// (history.txt, 06.01.20: locking such a tab "permanently" in a
    /// different directory retitles it to that directory).
    pub fn toggle_lock(&mut self, cx: &mut Context<Self>) {
        self.toggle_lock_at(self.active, cx);
    }

    /// [`Self::toggle_lock`] on tab `ix` (the tab strip's context menu
    /// acts on the right-clicked tab, active or not).
    fn toggle_lock_at(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        tab.lock = match tab.lock {
            TabLock::Locked => TabLock::Unlocked,
            TabLock::Unlocked | TabLock::DirChangesAllowed { .. } => TabLock::Locked,
        };
        self.apply_lock_state(ix, cx);
        cx.notify();
    }

    /// `tab.lock_dir_change` (no default key): toggles "Locked, but
    /// directory changes allowed" (see [`Self::toggle_lock`] for how the
    /// two toggles relate). Turning it on makes the directory the tab
    /// shows now its locked directory; turning it off leaves a normal tab
    /// where it stands.
    pub fn toggle_lock_dir_change(&mut self, cx: &mut Context<Self>) {
        self.toggle_lock_dir_change_at(self.active, cx);
    }

    /// [`Self::toggle_lock_dir_change`] on tab `ix`.
    fn toggle_lock_dir_change_at(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let lock = match tab.lock {
            TabLock::Unlocked | TabLock::Locked => TabLock::DirChangesAllowed {
                base: tab.table.read(cx).location().clone(),
            },
            TabLock::DirChangesAllowed { .. } => TabLock::Unlocked,
        };
        self.tabs[ix].lock = lock;
        self.apply_lock_state(ix, cx);
        cx.notify();
    }

    /// `tab.move_left` (no default key): swaps the active tab one
    /// position earlier. A no-op already at the leftmost position.
    pub fn move_active_left(&mut self, cx: &mut Context<Self>) {
        if self.active == 0 {
            return;
        }
        self.tabs.swap(self.active, self.active - 1);
        self.active -= 1;
        cx.notify();
    }

    /// `tab.move_right` (no default key): the mirror of
    /// [`Self::move_active_left`].
    pub fn move_active_right(&mut self, cx: &mut Context<Self>) {
        if self.active + 1 >= self.tabs.len() {
            return;
        }
        self.tabs.swap(self.active, self.active + 1);
        self.active += 1;
        cx.notify();
    }

    /// The active tab's `FileTable` -- what `workspace.rs` renders as this
    /// panel's body, and reads path/footer/volume-stats text from.
    pub fn active_table(&self) -> &Entity<FileTable> {
        &self.tabs[self.active].table
    }

    /// Every tab's table, shown or hidden.
    pub(crate) fn tables(&self) -> impl Iterator<Item = &Entity<FileTable>> {
        self.tabs.iter().map(|tab| &tab.table)
    }

    /// The active tab's real keyboard focus target -- `workspace.rs` uses
    /// this both at startup (focusing the left panel's first tab) and for
    /// `focus.other_panel` (Tab: focusing whichever panel *doesn't*
    /// currently hold it).
    pub fn active_focus_handle(&self, cx: &App) -> FocusHandle {
        self.active_table().read(cx).focus_handle(cx)
    }

    /// Reads every tab's *live* current directory (not whatever it was
    /// when last persisted) plus its lock flags, for `workspace.rs`'s
    /// `persist_session` to write into `session.json`. `App`, not
    /// `Context<Self>`, because this only reads -- callers hold this
    /// panel entity itself borrowed via `.read(cx)` already.
    ///
    /// A "directory changes allowed" tab is written at its locked
    /// directory, wherever it is now ([`TabEntry::remembered_place`]): TC
    /// restores such a tab at its locked directory after a restart, and
    /// that makes `dir` the base [`TabLock::from_flags`] reads back. No
    /// separate base field is needed, and a build that predates this one
    /// reads the file the same way.
    pub fn snapshot(&self, cx: &App) -> SessionPanel {
        SessionPanel {
            tabs: self
                .tabs
                .iter()
                .map(|t| {
                    let table = t.table.read(cx);
                    let (sort_column, sort_ascending) = table.sort_state(cx);
                    let (sort_column, unsorted) = sort_column_to_session(sort_column);
                    let (location, cursor_name, unchosen) = t.remembered_place(cx);
                    let here = location.clone();
                    let inside = here.inside_archive(cursor_name.as_deref());
                    // What the user put behind a password is on the disk
                    // under it only: no name out of there. `here` may be the
                    // folder a tab is locked at, and the table elsewhere.
                    let inside = match table.names_are_confidential(&here) {
                        true => here.archive_name().map(|name| format!("{name}/\u{2026}")),
                        false => inside,
                    };
                    let mut place = location.session_place(cursor_name);
                    // The format holds only paths that are valid text, and
                    // with another one nothing would be saved.
                    if let Some((PanelLocation::Local(above), broken)) =
                        PanelLocation::Local(place.0.clone()).up_to_valid()
                    {
                        place = (above, Some(broken));
                    }
                    // What it says is about the folder the tab is in. From an
                    // archive the cursor goes to the whole of it.
                    let cursor_moved_from = if here == PanelLocation::Local(place.0.clone()) {
                        unchosen.moved_from().map(FileTable::for_the_session)
                    } else {
                        inside
                    };
                    let (dir, cursor_name) = place;
                    let (locked, lock_dir_change) = t.lock.flags();
                    SessionTab {
                        dir,
                        locked,
                        lock_dir_change,
                        cursor_name,
                        cursor_moved_from,
                        sort_column,
                        sort_ascending,
                        unsorted,
                        view: table.view_mode().key().to_string(),
                    }
                })
                .collect(),
            active_tab: self.active,
        }
    }

    fn render_tab_strip(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let tokens = TokenPalette::current(cx);
        let active_ix = self.active;
        let weak_panel = cx.entity().downgrade();
        let panel_id = cx.entity_id();
        h_flex()
            .w_full()
            .gap_px()
            .bg(tokens.color.statusbar_bg)
            .children(self.tabs.iter().enumerate().map(|(ix, tab)| {
                let active = ix == active_ix;
                let label = tab_label(tab, cx);
                let (bg, fg) = if active {
                    (tokens.color.panel_bg_active, tokens.color.panel_fg_active)
                } else {
                    (tokens.color.statusbar_bg, tokens.color.statusbar_fg)
                };
                let menu_state = TabMenuState {
                    lock: tab.lock.clone(),
                    can_go_to_base: active && tab.away_from_base(cx),
                };
                let weak_panel = weak_panel.clone();
                // The slot gives each tab's context menu its own element
                // id scope: `context_menu` names its element
                // "context-menu", the same for every tab.
                div().id(("tab-slot", ix)).child(
                    div()
                        .id(("tab", ix))
                        .px_2()
                        .py_1()
                        .cursor_pointer()
                        .bg(bg)
                        .text_color(fg)
                        .text_size(px(11.))
                        .border_b_2()
                        .border_color(if active {
                            tokens.color.border_focus
                        } else {
                            bg
                        })
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.click_tab(ix, window, cx);
                        }))
                        // A right-click on a tab activates its panel, as in
                        // TC (the active tab stays the active tab); the tab
                        // menu then opens over the active panel.
                        .on_mouse_down(
                            gpui::MouseButton::Right,
                            cx.listener(|this, _event, window, cx| {
                                this.focus_active_tab(window, cx);
                                cx.notify();
                            }),
                        )
                        .debug_selector(move || format!("panel-tab-{panel_id}-{ix}"))
                        .max_w(px(TAB_MAX_WIDTH))
                        .truncate()
                        .child(label)
                        .context_menu(move |menu, _window, cx| {
                            // Focus returns to the panel's table when the
                            // menu closes, rather than staying on the
                            // closed menu.
                            let menu = match weak_panel.upgrade() {
                                Some(panel) => {
                                    menu.action_context(panel.read(cx).active_focus_handle(cx))
                                }
                                None => menu,
                            };
                            tab_menu(menu, ix, &menu_state, &weak_panel)
                        }),
                )
            }))
    }
}

/// What a tab's context menu shows, read when the strip renders.
struct TabMenuState {
    lock: TabLock,
    /// The tab is the active one and away from its locked directory.
    can_go_to_base: bool,
}

/// A tab header's right-click menu: TC's tab menu entries for the lock
/// options, acting on the right-clicked tab (`ix`), which need not be the
/// active one. "Go to locked directory" acts on the active tab only (the
/// other tabs are already at their locked directory, [`Panel::activate`]),
/// so it is enabled only there, and only away from the base.
fn tab_menu(
    menu: PopupMenu,
    ix: usize,
    state: &TabMenuState,
    panel: &WeakEntity<Panel>,
) -> PopupMenu {
    let lock_panel = panel.clone();
    let dir_change_panel = panel.clone();
    let goto_panel = panel.clone();
    menu.item(
        PopupMenuItem::new("Lock tab")
            .checked(state.lock == TabLock::Locked)
            .on_click(move |_, _window, app| {
                let _ = lock_panel.update(app, |panel, cx| panel.toggle_lock_at(ix, cx));
            }),
    )
    .item(
        PopupMenuItem::new("Locked, but directory changes allowed")
            .checked(state.lock.base().is_some())
            .on_click(move |_, _window, app| {
                let _ = dir_change_panel
                    .update(app, |panel, cx| panel.toggle_lock_dir_change_at(ix, cx));
            }),
    )
    .item(
        PopupMenuItem::new("Go to locked directory")
            .disabled(!state.can_go_to_base)
            .on_click(move |_, window, app| {
                let _ = goto_panel.update(app, |panel, cx| {
                    if panel.active == ix {
                        panel.go_to_locked_dir(window, cx);
                    }
                });
            }),
    )
}

/// The tab strip's label for `tab`: its directory's file name (or the
/// full path for a root-like directory with no file name, e.g. `/`),
/// prefixed with a plain-text lock marker -- no icon rendering exists yet
/// anywhere in this app (T-4.2.6 is still pending), so this matches the
/// rest of the UI's current all-text chrome rather than introducing the
/// first icon glyph in a tab label specifically.
///
/// `[L]` marks a locked tab, `[L+]` one locked with directory changes
/// allowed (TC marks both with `*`; Duet tells them apart in text, not by
/// colour). A `[L+]` tab is titled by its locked directory, as in TC;
/// away from it, the label starts with `!` (TC's marker, e.g.
/// `!*windows`) and names where the tab is after a `›`, since TC 11 shows
/// both directories: `![L+] projects › src`.
///
/// The `here` part of an away `[L+]` label is cut to
/// [`TAB_LABEL_HERE_CHARS`] characters with an ellipsis, and the strip
/// also caps each header's width ([`TAB_MAX_WIDTH`]), so a deep
/// directory name cannot push the other tabs off a narrow or stacked
/// panel.
fn tab_label(tab: &TabEntry, cx: &App) -> SharedString {
    let table = tab.table.read(cx);
    let here = match table.fed_listing() {
        // T-5.3.7: a fed search result set.
        Some(fed) if fed.kind == FedKind::Search => format!("Search: {}", fed.label),
        // T-6.1.13: a branch view of the tab's directory.
        Some(_) => format!("Branch: {}", table.location().label()),
        None => table.location().label(),
    };
    match &tab.lock {
        TabLock::Unlocked => here.into(),
        TabLock::Locked => format!("[L] {here}").into(),
        TabLock::DirChangesAllowed { base } if tab.away_from_base(cx) => format!(
            "![L+] {} › {}",
            base.label(),
            ellipsize(&here, TAB_LABEL_HERE_CHARS)
        )
        .into(),
        TabLock::DirChangesAllowed { .. } => format!("[L+] {here}").into(),
    }
}

/// How many characters of the current directory an away `[L+]` label
/// shows before the ellipsis.
const TAB_LABEL_HERE_CHARS: usize = 16;

/// The widest a tab header gets; longer labels end in an ellipsis.
const TAB_MAX_WIDTH: f32 = 220.;

/// `text` cut to `max` characters, the last of them an ellipsis.
fn ellipsize(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

impl Render for Panel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_strip = self.render_tab_strip(cx);
        let active_table = self.active_table().clone();
        v_flex()
            .size_full()
            .key_context("Panel")
            .on_action(cx.listener(|this, _: &TabNew, window, cx| this.new_tab(window, cx)))
            .on_action(cx.listener(|this, _: &TabClose, window, cx| this.close_active(window, cx)))
            .on_action(cx.listener(|this, _: &TabNext, window, cx| this.next_tab(window, cx)))
            .on_action(cx.listener(|this, _: &TabPrev, window, cx| this.prev_tab(window, cx)))
            .on_action(cx.listener(|this, _: &TabReopenClosed, window, cx| {
                this.reopen_closed(window, cx);
            }))
            .child(tab_strip)
            .child(div().flex_1().min_h(px(0.)).child(active_table))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use duet_types::EntryId;
    use duet_widgets::layout::Root;
    use duet_widgets::table::{TableDelegate, TableEvent};
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use tempfile::TempDir;

    use super::*;

    use crate::columns::ColumnLayout;
    use crate::file_table::{CursorDown, EnterDirectory, MouseMode, NavigateRoot, QuickSearchMode};

    fn session_tab(dir: PathBuf, locked: bool, lock_dir_change: bool) -> SessionTab {
        SessionTab {
            dir,
            locked,
            lock_dir_change,
            cursor_name: None,
            cursor_moved_from: None,
            sort_column: SessionSortColumn::Name,
            sort_ascending: true,
            unsorted: false,
            view: "full".to_string(),
        }
    }

    /// Builds a real window (wrapped in `Root`, same as `workspace::run`
    /// does -- `gpui-component` widgets, which `FileTable`'s `TableState`
    /// is one of, panic if the window root isn't one) hosting a real
    /// `Panel`, and hands both it and the `VisualTestContext` needed to
    /// drive it to `f`. Backed by a real (if minimal) multi-thread Tokio
    /// runtime -- `FileTable::new`/`navigate_to` unconditionally call
    /// `tokio_handle.spawn(..)`, which needs one to exist, even though
    /// none of these tests wait for a spawned directory listing to
    /// actually complete (every assertion here is about tab structure --
    /// count/order/active-index/lock-flags/`current_dir` -- all set
    /// synchronously, never about listing contents).
    fn with_panel(
        cx: &mut TestAppContext,
        tabs: Vec<SessionTab>,
        active: usize,
        f: impl FnOnce(Entity<Panel>, &mut VisualTestContext),
    ) {
        with_panel_ext(cx, tabs, active, MouseMode::Windows, f);
    }

    /// [`with_panel`], with an explicit [`MouseMode`] -- T-4.3.8's mouse
    /// tests need to exercise all three; every other (pre-existing) test
    /// is indifferent to it, so `with_panel` itself just fixes it at the
    /// default (`Windows`) rather than making every call site plumb one
    /// through.
    fn with_panel_ext(
        cx: &mut TestAppContext,
        tabs: Vec<SessionTab>,
        active: usize,
        mouse_mode: MouseMode,
        f: impl FnOnce(Entity<Panel>, &mut VisualTestContext),
    ) {
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("failed to start a test Tokio runtime");
        let tokio_handle = tokio_rt.handle().clone();

        cx.update(|cx| {
            duet_widgets::init(cx);
            // `TokenPalette::current` (used by `render_tab_strip`) panics
            // if no palette was ever installed -- every real window-open
            // path installs one via `theme_controller::ThemeController`
            // before building any view; this is that same prerequisite's
            // minimal stand-in for a test with no real desktop theme to
            // follow.
            duet_widgets::theme::TokenPalette::built_in(duet_widgets::theme::ThemeMode::Dark)
                .install(cx);
            crate::file_table::bind_file_table_keys(cx);
            bind_panel_keys(cx);
        });

        let file_table_settings = FileTableSettings {
            mouse_mode,
            quick_search_default_mode: QuickSearchMode::default(),
            quick_search_idle_timeout: Duration::from_millis(1200),
            default_view: ViewMode::Full,
            remember_view_per_tab: true,
            auto_refresh: true,
            branch_show_hidden: false,
            branch_cross_filesystems: false,
            branch_max_entries: 2_000_000,
        };
        let mut panel_cell: Option<Entity<Panel>> = None;
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let layout_store = cx.new(|_| ColumnLayoutStore::new(ColumnLayout::default()));
            let panel = cx.new(|cx| {
                Panel::new(
                    tabs,
                    active,
                    tokio_handle.clone(),
                    file_table_settings,
                    layout_store,
                    window,
                    cx,
                )
            });
            panel_cell = Some(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = panel_cell.expect("the window-build closure always constructs one");

        f(panel, vcx);
    }

    /// Two distinct, really-existing directories -- enough for every test
    /// below that needs more than one real path (`tempfile::tempdir()`
    /// each time would work too, but two independently named ones make
    /// assertions read more clearly than `dir_a`/`dir_a` twice would).
    fn two_dirs() -> (TempDir, TempDir) {
        (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap())
    }

    /// Waits for `condition` to become true, alternating `run_until_parked`
    /// with a short real sleep -- a single `run_until_parked()` call isn't
    /// enough for anything that depends on `spawn_directory_load`'s
    /// result: that work crosses onto a genuinely separate OS thread (the
    /// real, if minimal, Tokio runtime `with_panel` builds), and
    /// `run_until_parked` only guarantees GPUI's own executor has nothing
    /// left to do *right now* -- it can return while the Tokio-side
    /// listing is still in flight, before the oneshot channel it
    /// eventually completes through has been sent. Panics with a clear
    /// message if `condition` never becomes true within the timeout,
    /// rather than hanging a test run indefinitely.
    fn wait_until(
        vcx: &mut VisualTestContext,
        mut condition: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            vcx.run_until_parked();
            if condition(vcx) {
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!("wait_until: condition did not become true within 5s");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[gpui::test]
    fn panel_new_clamps_active_index_into_range(cx: &mut TestAppContext) {
        let (dir_a, dir_b) = two_dirs();
        with_panel(
            cx,
            vec![
                session_tab(dir_a.path().to_path_buf(), false, false),
                session_tab(dir_b.path().to_path_buf(), false, false),
            ],
            99, // out of range -- must clamp, not panic
            |panel, vcx| {
                panel.read_with(vcx, |panel, _| {
                    assert_eq!(panel.active, 1, "clamped to the last real tab");
                    assert_eq!(panel.tabs.len(), 2);
                });
            },
        );
    }

    #[gpui::test]
    fn new_tab_duplicates_active_dir_and_becomes_active(cx: &mut TestAppContext) {
        let (dir_a, _dir_b) = two_dirs();
        with_panel(
            cx,
            vec![session_tab(dir_a.path().to_path_buf(), false, false)],
            0,
            |panel, vcx| {
                panel.update_in(vcx, |panel, window, cx| panel.new_tab(window, cx));
                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(panel.tabs.len(), 2);
                    assert_eq!(panel.active, 1);
                    assert_eq!(
                        panel.tabs[1].table.read(cx).current_dir(),
                        dir_a.path(),
                        "Ctrl+T duplicates the active tab's directory"
                    );
                    assert!(
                        !panel.tabs[1].locked(),
                        "a plain new tab is never locked, even if the source tab was"
                    );
                });
            },
        );
    }

    /// UAT regression: a brand-new tab must start with the *same* column
    /// widths an already-measured sibling in the same panel has, not the
    /// narrow default `FileTableDelegate::new` otherwise starts every
    /// table at. Without seeding, the new tab renders one narrow-Name-
    /// column frame that only self-corrects once some unrelated later
    /// action happens to trigger a repaint (cursor movement, another
    /// navigation, ...) -- exactly what was reported.
    #[gpui::test]
    fn new_tab_seeds_column_widths_from_an_already_measured_sibling(cx: &mut TestAppContext) {
        let (dir_a, _dir_b) = two_dirs();
        with_panel(
            cx,
            vec![session_tab(dir_a.path().to_path_buf(), false, false)],
            0,
            |panel, vcx| {
                // A real paint, so the first tab's canvas-based width
                // measurement actually runs once -- mirrors what happens
                // on the real window's first frame.
                let _ = vcx.update(|window, cx| window.draw(cx));

                let seed_before = panel.read_with(vcx, |panel, cx| {
                    panel.tabs[0].table.read(cx).responsive_seed(cx)
                });
                assert!(
                    seed_before.is_some(),
                    "the first tab must be measured after a real paint"
                );

                panel.update_in(vcx, |panel, window, cx| panel.new_tab(window, cx));

                let (seed_a, seed_b) = panel.read_with(vcx, |panel, cx| {
                    (
                        panel.tabs[0].table.read(cx).responsive_seed(cx),
                        panel.tabs[1].table.read(cx).responsive_seed(cx),
                    )
                });
                assert_eq!(
                    seed_a, seed_b,
                    "the new tab must start seeded with its sibling's already-measured \
                     widths, not the narrow default"
                );
            },
        );
    }

    #[gpui::test]
    fn close_active_removes_tab_and_never_drops_below_one(cx: &mut TestAppContext) {
        let (dir_a, dir_b) = two_dirs();
        with_panel(
            cx,
            vec![
                session_tab(dir_a.path().to_path_buf(), false, false),
                session_tab(dir_b.path().to_path_buf(), false, false),
            ],
            1,
            |panel, vcx| {
                panel.update_in(vcx, |panel, window, cx| panel.close_active(window, cx));
                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(panel.tabs.len(), 1);
                    assert_eq!(panel.tabs[0].table.read(cx).current_dir(), dir_a.path());
                });
                // Closing the last remaining tab must be a no-op.
                panel.update_in(vcx, |panel, window, cx| panel.close_active(window, cx));
                panel.read_with(vcx, |panel, _| {
                    assert_eq!(panel.tabs.len(), 1, "never closes the last tab");
                });
            },
        );
    }

    #[gpui::test]
    fn next_tab_and_prev_tab_wrap_around(cx: &mut TestAppContext) {
        let (dir_a, dir_b) = two_dirs();
        with_panel(
            cx,
            vec![
                session_tab(dir_a.path().to_path_buf(), false, false),
                session_tab(dir_b.path().to_path_buf(), false, false),
            ],
            0,
            |panel, vcx| {
                panel.update_in(vcx, |panel, window, cx| panel.next_tab(window, cx));
                panel.read_with(vcx, |panel, _| assert_eq!(panel.active, 1));
                panel.update_in(vcx, |panel, window, cx| panel.next_tab(window, cx));
                panel.read_with(vcx, |panel, _| {
                    assert_eq!(panel.active, 0, "wraps from the last tab back to the first")
                });
                panel.update_in(vcx, |panel, window, cx| panel.prev_tab(window, cx));
                panel.read_with(vcx, |panel, _| {
                    assert_eq!(panel.active, 1, "wraps from the first tab back to the last")
                });
            },
        );
    }

    /// UAT regression: switching tabs (by any means -- a new tab, closing
    /// one, next/prev, or a tab-strip click) must move real keyboard focus
    /// onto the newly-active tab's `FileTable`. Without that, focus is
    /// left pointing at whichever tab held it before the switch -- for a
    /// tab that's no longer the one being rendered, an element outside the
    /// current dispatch tree, so no key press reaches anything and (per
    /// the report) *neither* panel reads as active any more. Checked via
    /// real `FocusHandle::is_focused`, not just `panel.active`'s index --
    /// the index alone wouldn't have caught this bug at all.
    #[gpui::test]
    fn switching_tabs_moves_real_keyboard_focus_to_the_new_active_tab(cx: &mut TestAppContext) {
        let (dir_a, dir_b) = two_dirs();
        with_panel(
            cx,
            vec![
                session_tab(dir_a.path().to_path_buf(), false, false),
                session_tab(dir_b.path().to_path_buf(), false, false),
            ],
            0,
            |panel, vcx| {
                let first_handle = panel.read_with(vcx, |panel, cx| panel.active_focus_handle(cx));
                vcx.update(|window, _cx| window.focus(&first_handle));
                let _ = vcx.update(|window, cx| window.draw(cx));
                vcx.update(|window, _cx| assert!(first_handle.is_focused(window)));

                panel.update_in(vcx, |panel, window, cx| panel.next_tab(window, cx));
                let _ = vcx.update(|window, cx| window.draw(cx));

                let second_handle = panel.read_with(vcx, |panel, cx| panel.active_focus_handle(cx));
                vcx.update(|window, _cx| {
                    assert!(
                        second_handle.is_focused(window),
                        "the newly-active tab must hold real keyboard focus after switching"
                    );
                    assert!(
                        !first_handle.is_focused(window),
                        "the previous tab must not still hold focus"
                    );
                });

                // And switching back must move focus back, not leave it
                // stranded on the tab that was active in between.
                panel.update_in(vcx, |panel, window, cx| panel.prev_tab(window, cx));
                let _ = vcx.update(|window, cx| window.draw(cx));
                vcx.update(|window, _cx| assert!(first_handle.is_focused(window)));
            },
        );
    }

    #[gpui::test]
    fn duplicate_active_copies_lock_flags(cx: &mut TestAppContext) {
        let (dir_a, _dir_b) = two_dirs();
        with_panel(
            cx,
            vec![session_tab(dir_a.path().to_path_buf(), true, true)],
            0,
            |panel, vcx| {
                panel.update_in(vcx, |panel, window, cx| panel.duplicate_active(window, cx));
                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(panel.tabs.len(), 2);
                    assert_eq!(panel.active, 1);
                    assert!(panel.tabs[1].locked());
                    assert!(panel.tabs[1].lock_dir_change());
                    assert_eq!(panel.tabs[1].table.read(cx).current_dir(), dir_a.path());
                });
            },
        );
    }

    #[gpui::test]
    fn toggle_lock_and_lock_dir_change_semantics(cx: &mut TestAppContext) {
        let (dir_a, _dir_b) = two_dirs();
        with_panel(
            cx,
            vec![session_tab(dir_a.path().to_path_buf(), false, false)],
            0,
            |panel, vcx| {
                panel.update_in(vcx, |panel, _window, cx| panel.toggle_lock(cx));
                panel.read_with(vcx, |panel, _| {
                    assert!(panel.tabs[0].locked());
                    assert!(!panel.tabs[0].lock_dir_change());
                });

                // Turning lock_dir_change on implies locked (TC semantics:
                // it's a kind of locked tab, not independent).
                panel.update_in(vcx, |panel, _window, cx| panel.toggle_lock(cx)); // unlock first
                panel.update_in(vcx, |panel, _window, cx| panel.toggle_lock_dir_change(cx));
                panel.read_with(vcx, |panel, _| {
                    assert!(panel.tabs[0].locked(), "lock_dir_change implies locked");
                    assert!(panel.tabs[0].lock_dir_change());
                });

                // The three states are exclusive: `tab.lock` on a
                // directory-changes tab makes it a plain locked tab ...
                panel.update_in(vcx, |panel, _window, cx| panel.toggle_lock(cx));
                panel.read_with(vcx, |panel, _| {
                    assert_eq!(panel.tabs[0].lock, TabLock::Locked);
                });

                // ... and `tab.lock_dir_change` on a directory-changes tab
                // makes it a normal one.
                panel.update_in(vcx, |panel, _window, cx| panel.toggle_lock_dir_change(cx));
                panel.update_in(vcx, |panel, _window, cx| panel.toggle_lock_dir_change(cx));
                panel.read_with(vcx, |panel, _| {
                    assert!(!panel.tabs[0].locked());
                    assert!(!panel.tabs[0].lock_dir_change());
                });
            },
        );
    }

    /// A real dispatched `EnterDirectory` on the row of `name` in the
    /// active tab, once its listing is in.
    fn enter_dir_named(panel: &Entity<Panel>, vcx: &mut VisualTestContext, name: &str) {
        let table = panel.read_with(vcx, |panel, _| panel.active_table().clone());
        wait_until(vcx, |vcx| {
            table.update(vcx, |table, cx| {
                table.state().update(cx, |state, _| {
                    state.delegate_mut().select_row_by_name_row(name).is_some()
                })
            })
        });
        let handle = panel.read_with(vcx, |panel, cx| panel.active_focus_handle(cx));
        vcx.update(|window, _cx| window.focus(&handle));
        let _ = vcx.update(|window, cx| window.draw(cx));
        vcx.dispatch_action(EnterDirectory);
        vcx.run_until_parked();
    }

    fn current_dir_of(panel: &Entity<Panel>, vcx: &mut VisualTestContext, ix: usize) -> PathBuf {
        panel.read_with(vcx, |panel, cx| {
            panel.tabs[ix].table.read(cx).current_dir().to_path_buf()
        })
    }

    /// FR-NAV-03's last clause: a tab locked with directory changes
    /// allowed navigates in place (no new tab), keeps its locked
    /// directory, and is labelled with it, `!` marking that it is
    /// elsewhere.
    #[gpui::test]
    fn dir_change_locked_tab_navigates_in_place(cx: &mut TestAppContext) {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("sub")).unwrap();
        let base_name = base
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        with_panel(
            cx,
            vec![session_tab(base.path().to_path_buf(), true, true)],
            0,
            |panel, vcx| {
                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(
                        tab_label(&panel.tabs[0], cx).as_ref(),
                        format!("[L+] {base_name}")
                    );
                });
                enter_dir_named(&panel, vcx, "sub");
                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(panel.tabs.len(), 1, "no new tab opens");
                    assert_eq!(
                        panel.tabs[0].lock,
                        TabLock::DirChangesAllowed {
                            base: base.path().to_path_buf().into()
                        }
                    );
                    assert_eq!(
                        tab_label(&panel.tabs[0], cx).as_ref(),
                        format!("![L+] {base_name} › sub")
                    );
                });
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path().join("sub"));
            },
        );
    }

    /// TC's "return to locked tab root directory on tab change": leaving
    /// the tab (Ctrl+Tab, a new tab, a click on another tab) sends it
    /// back to its locked directory.
    #[gpui::test]
    fn dir_change_locked_tab_returns_to_its_base_when_left(cx: &mut TestAppContext) {
        let base = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("sub")).unwrap();
        with_panel(
            cx,
            vec![
                session_tab(base.path().to_path_buf(), true, true),
                session_tab(other.path().to_path_buf(), false, false),
            ],
            0,
            |panel, vcx| {
                enter_dir_named(&panel, vcx, "sub");
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path().join("sub"));

                panel.update_in(vcx, |panel, window, cx| panel.next_tab(window, cx));
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path());

                // Ctrl+T from the locked tab: the new tab opens where the
                // locked tab was, and the locked tab goes back.
                panel.update_in(vcx, |panel, window, cx| panel.switch_to(0, window, cx));
                enter_dir_named(&panel, vcx, "sub");
                panel.update_in(vcx, |panel, window, cx| panel.new_tab(window, cx));
                assert_eq!(current_dir_of(&panel, vcx, 2), base.path().join("sub"));
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path());
            },
        );
    }

    fn nav_generation_of(panel: &Entity<Panel>, vcx: &mut VisualTestContext, ix: usize) -> u64 {
        panel.read_with(vcx, |panel, cx| {
            panel.tabs[ix]
                .table
                .read(cx)
                .state()
                .read(cx)
                .delegate()
                .nav_generation()
        })
    }

    /// `prev_tab` and a tab-strip click leave the tab too.
    #[gpui::test]
    fn dir_change_locked_tab_returns_on_prev_tab_and_click_elsewhere(cx: &mut TestAppContext) {
        let base = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("sub")).unwrap();
        with_panel(
            cx,
            vec![
                session_tab(other.path().to_path_buf(), false, false),
                session_tab(base.path().to_path_buf(), true, true),
            ],
            1,
            |panel, vcx| {
                enter_dir_named(&panel, vcx, "sub");
                panel.update_in(vcx, |panel, window, cx| panel.prev_tab(window, cx));
                assert_eq!(current_dir_of(&panel, vcx, 1), base.path());

                panel.update_in(vcx, |panel, window, cx| panel.switch_to(1, window, cx));
                enter_dir_named(&panel, vcx, "sub");
                panel.update_in(vcx, |panel, window, cx| panel.click_tab(0, window, cx));
                assert_eq!(current_dir_of(&panel, vcx, 1), base.path());
            },
        );
    }

    /// Duplicating an away `[L+]` tab: the copy keeps the place and the
    /// locked directory, the source goes back to its base. Closing an
    /// away tab and reopening it brings it back at its base.
    #[gpui::test]
    fn duplicate_and_reopen_of_an_away_dir_change_locked_tab(cx: &mut TestAppContext) {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("sub")).unwrap();
        let locked_at_base = TabLock::DirChangesAllowed {
            base: base.path().to_path_buf().into(),
        };
        with_panel(
            cx,
            vec![session_tab(base.path().to_path_buf(), true, true)],
            0,
            |panel, vcx| {
                enter_dir_named(&panel, vcx, "sub");
                panel.update_in(vcx, |panel, window, cx| panel.duplicate_active(window, cx));
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path());
                assert_eq!(current_dir_of(&panel, vcx, 1), base.path().join("sub"));
                panel.read_with(vcx, |panel, _| {
                    assert_eq!(panel.active, 1);
                    assert_eq!(panel.tabs[1].lock, locked_at_base);
                });

                // The copy is away from its base; close and reopen it.
                panel.update_in(vcx, |panel, window, cx| panel.close_active(window, cx));
                panel.update_in(vcx, |panel, window, cx| panel.reopen_closed(window, cx));
                assert_eq!(current_dir_of(&panel, vcx, 1), base.path());
                panel.read_with(vcx, |panel, _| {
                    assert_eq!(panel.tabs[1].lock, locked_at_base);
                });
            },
        );
    }

    /// The tab menu acts on the right-clicked tab, not the active one.
    #[gpui::test]
    fn tab_menu_lock_toggles_act_on_a_non_active_tab(cx: &mut TestAppContext) {
        let (dir_a, dir_b) = two_dirs();
        with_panel(
            cx,
            vec![
                session_tab(dir_a.path().to_path_buf(), false, false),
                session_tab(dir_b.path().to_path_buf(), false, false),
            ],
            0,
            |panel, vcx| {
                panel.update_in(vcx, |panel, _window, cx| panel.toggle_lock_at(1, cx));
                panel.read_with(vcx, |panel, _| {
                    assert_eq!(panel.tabs[0].lock, TabLock::Unlocked);
                    assert_eq!(panel.tabs[1].lock, TabLock::Locked);
                });
                panel.update_in(vcx, |panel, _window, cx| {
                    panel.toggle_lock_dir_change_at(1, cx)
                });
                panel.read_with(vcx, |panel, _| {
                    assert_eq!(panel.tabs[0].lock, TabLock::Unlocked);
                    assert_eq!(
                        panel.tabs[1].lock,
                        TabLock::DirChangesAllowed {
                            base: dir_b.path().to_path_buf().into()
                        }
                    );
                    assert_eq!(panel.active, 0, "the menu does not switch tabs");
                });
            },
        );
    }

    /// A click on the active tab of an unfocused panel only focuses it;
    /// in the focused panel it goes back to the base. `Ctrl+\` at the
    /// base does nothing (no relist, no history entry).
    #[gpui::test]
    fn header_click_needs_a_focused_panel_and_root_key_at_base_is_a_no_op(cx: &mut TestAppContext) {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("sub")).unwrap();
        with_panel(
            cx,
            vec![session_tab(base.path().to_path_buf(), true, true)],
            0,
            |panel, vcx| {
                enter_dir_named(&panel, vcx, "sub");
                // Nothing focused: the click focuses the panel only.
                vcx.update(|window, _cx| window.blur());
                panel.update_in(vcx, |panel, window, cx| panel.click_tab(0, window, cx));
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path().join("sub"));
                let handle = panel.read_with(vcx, |panel, cx| panel.active_focus_handle(cx));
                vcx.update(|window, _cx| assert!(handle.is_focused(window)));
                panel.update_in(vcx, |panel, window, cx| panel.click_tab(0, window, cx));
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path());

                let before = nav_generation_of(&panel, vcx, 0);
                vcx.dispatch_action(NavigateRoot);
                vcx.run_until_parked();
                assert_eq!(nav_generation_of(&panel, vcx, 0), before, "no relist");
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path());
            },
        );
    }

    /// Owner decision (G3 review): when the locked directory vanishes
    /// while the tab shows it, the walk up moves the base there and the
    /// notice says so -- once, with the tab shown, and when a tab that
    /// was elsewhere is sent back to a base that is gone.
    #[gpui::test]
    fn a_vanished_locked_directory_moves_the_base_up(cx: &mut TestAppContext) {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        let other = root.path().join("other");
        let elsewhere = root.path().join("elsewhere");
        for dir in [&base, &other, &elsewhere] {
            std::fs::create_dir(dir).unwrap();
        }
        let lock_of = |panel: &Entity<Panel>, vcx: &mut VisualTestContext, ix: usize| {
            panel.read_with(vcx, |panel, _| panel.tabs[ix].lock.clone())
        };
        let notice_of = |panel: &Entity<Panel>, vcx: &mut VisualTestContext, ix: usize| {
            panel.read_with(vcx, |panel, cx| {
                panel.tabs[ix]
                    .table
                    .read(cx)
                    .last_live_notice()
                    .map(str::to_string)
            })
        };
        with_panel(
            cx,
            vec![
                session_tab(base.clone(), true, true),
                session_tab(elsewhere.clone(), false, false),
            ],
            0,
            |panel, vcx| {
                // Shown at its base, which vanishes.
                std::fs::remove_dir(&base).unwrap();
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                table.update(vcx, |t, cx| t.relocate_for_test(cx));
                wait_until(vcx, |vcx| {
                    lock_of(&panel, vcx, 0)
                        == TabLock::DirChangesAllowed {
                            base: root.path().to_path_buf().into(),
                        }
                });
                assert_eq!(current_dir_of(&panel, vcx, 0), root.path());
                let notice = notice_of(&panel, vcx, 0).unwrap();
                assert!(
                    notice.ends_with(&format!(
                        "this tab\u{2019}s locked folder is now \u{201c}{}\u{201d}.",
                        root.path().display()
                    )),
                    "{notice}"
                );

                // Sent back on leaving to a base that is gone: lock it at
                // `other` from `root`, step back to `root`, remove
                // `other`, leave.
                panel.update_in(vcx, |panel, _window, cx| {
                    panel.toggle_lock_dir_change(cx); // off
                });
                enter_dir_named(&panel, vcx, "other");
                panel.update_in(vcx, |panel, _window, cx| panel.toggle_lock_dir_change(cx));
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                table.update_in(vcx, |t, window, cx| {
                    t.navigate_to_path(root.path().to_path_buf(), window, cx)
                });
                vcx.run_until_parked();
                std::fs::remove_dir(&other).unwrap();
                panel.update_in(vcx, |panel, window, cx| panel.next_tab(window, cx));
                wait_until(vcx, |vcx| {
                    lock_of(&panel, vcx, 0)
                        == TabLock::DirChangesAllowed {
                            base: root.path().to_path_buf().into(),
                        }
                });
                assert_eq!(current_dir_of(&panel, vcx, 0), root.path());
            },
        );
    }

    /// T-3.2.5 with the return on leaving: the tab sent back to its base
    /// is hidden and does not watch; the shown tab holds the panel's
    /// watch; back on the locked tab, it watches its base.
    #[gpui::test]
    fn dir_change_locked_tab_return_moves_the_live_watch(cx: &mut TestAppContext) {
        let base = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("sub")).unwrap();
        let watching = |panel: &Entity<Panel>, vcx: &mut VisualTestContext, ix: usize| {
            panel.read_with(vcx, |panel, cx| {
                panel.tabs[ix]
                    .table
                    .read(cx)
                    .watching()
                    .map(|(dir, _)| dir.to_path_buf())
            })
        };
        with_panel(
            cx,
            vec![
                session_tab(base.path().to_path_buf(), true, true),
                session_tab(other.path().to_path_buf(), false, false),
            ],
            0,
            |panel, vcx| {
                enter_dir_named(&panel, vcx, "sub");
                assert_eq!(watching(&panel, vcx, 0), Some(base.path().join("sub")));

                panel.update_in(vcx, |panel, window, cx| panel.next_tab(window, cx));
                vcx.run_until_parked();
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path());
                assert_eq!(watching(&panel, vcx, 0), None, "hidden: not watching");
                assert_eq!(watching(&panel, vcx, 1), Some(other.path().to_path_buf()));

                panel.update_in(vcx, |panel, window, cx| panel.prev_tab(window, cx));
                vcx.run_until_parked();
                assert_eq!(watching(&panel, vcx, 0), Some(base.path().to_path_buf()));
                assert_eq!(watching(&panel, vcx, 1), None);
            },
        );
    }

    /// The other ways back: a click on the active tab's header,
    /// `tab.goto_locked_dir`, and `Ctrl+\` (`nav.root`), which goes to
    /// the locked directory rather than `/` in such a tab.
    #[gpui::test]
    fn dir_change_locked_tab_returns_on_click_command_and_root_key(cx: &mut TestAppContext) {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("sub")).unwrap();
        with_panel(
            cx,
            vec![session_tab(base.path().to_path_buf(), true, true)],
            0,
            |panel, vcx| {
                enter_dir_named(&panel, vcx, "sub");
                panel.update_in(vcx, |panel, window, cx| panel.click_tab(0, window, cx));
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path());

                enter_dir_named(&panel, vcx, "sub");
                panel.update_in(vcx, |panel, window, cx| panel.go_to_locked_dir(window, cx));
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path());

                enter_dir_named(&panel, vcx, "sub");
                vcx.dispatch_action(NavigateRoot);
                vcx.run_until_parked();
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path());
                panel.read_with(vcx, |panel, _| assert_eq!(panel.tabs.len(), 1));
            },
        );
    }

    /// Persistence: the session snapshot writes a directory-changes tab
    /// at its locked directory (TC restores it there after a restart),
    /// and a panel built from that snapshot -- the restart -- has the
    /// same lock and base. An unlocked tab keeps where it is.
    #[gpui::test]
    fn dir_change_locked_tab_restores_at_its_base(cx: &mut TestAppContext) {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("sub")).unwrap();
        let mut saved = None;
        with_panel(
            cx,
            vec![session_tab(base.path().to_path_buf(), true, true)],
            0,
            |panel, vcx| {
                enter_dir_named(&panel, vcx, "sub");
                saved = Some(panel.read_with(vcx, |panel, cx| panel.snapshot(cx)));
            },
        );
        let saved = saved.unwrap();
        let tab = &saved.tabs[0];
        assert_eq!(tab.dir, base.path(), "saved at the locked directory");
        assert!(tab.locked && tab.lock_dir_change);
        assert_eq!(
            tab.cursor_name, None,
            "the cursor name was in another directory"
        );

        // The restart: a panel built from what was saved (the file
        // format itself round-trips in `duet-config`'s session tests).
        with_panel(cx, saved.tabs, 0, |panel, vcx| {
            panel.read_with(vcx, |panel, _| {
                assert_eq!(
                    panel.tabs[0].lock,
                    TabLock::DirChangesAllowed {
                        base: base.path().to_path_buf().into()
                    }
                );
            });
            assert_eq!(current_dir_of(&panel, vcx, 0), base.path());
        });
    }

    /// A session written before tabs had a locked directory: its `dir`
    /// (where the tab was when saved) becomes the locked directory, and
    /// `lock_dir_change` without `locked` (only a hand-edited file has
    /// that) still means the directory-changes kind. That the old file
    /// itself parses is `duet-config`'s
    /// `session::a_t_4_3_2_lock_dir_change_tab_still_loads`.
    #[gpui::test]
    fn old_session_tab_with_lock_dir_change_loads_with_dir_as_base(cx: &mut TestAppContext) {
        let (dir_a, dir_b) = two_dirs();
        with_panel(
            cx,
            vec![
                session_tab(dir_a.path().to_path_buf(), true, true),
                session_tab(dir_b.path().to_path_buf(), false, true),
            ],
            0,
            |panel, vcx| {
                panel.read_with(vcx, |panel, _| {
                    for (tab, dir) in panel.tabs.iter().zip([dir_a.path(), dir_b.path()]) {
                        assert_eq!(
                            tab.lock,
                            TabLock::DirChangesAllowed {
                                base: dir.to_path_buf().into()
                            }
                        );
                    }
                });
            },
        );
    }

    /// T-4.3.2's AC, "20 tabs restore correctly after a restart": a panel
    /// of 20 tabs, in all three lock states, saved and rebuilt from the
    /// snapshot (the restart) has the same directories, locks, locked
    /// directories and active tab.
    #[gpui::test]
    fn twenty_tabs_restore_through_a_snapshot(cx: &mut TestAppContext) {
        let root = tempfile::tempdir().unwrap();
        let tabs: Vec<SessionTab> = (0..20)
            .map(|i| {
                let dir = root.path().join(format!("d{i:02}"));
                std::fs::create_dir(&dir).unwrap();
                session_tab(dir, i % 3 != 0, i % 3 == 2)
            })
            .collect();
        let expected = tabs.clone();
        let mut saved = None;
        with_panel(cx, tabs, 13, |panel, vcx| {
            saved = Some(panel.read_with(vcx, |panel, cx| panel.snapshot(cx)));
        });
        let saved = saved.unwrap();
        assert_eq!(saved.active_tab, 13);
        let pairs = |tabs: &[SessionTab]| -> Vec<(PathBuf, bool, bool)> {
            tabs.iter()
                .map(|t| (t.dir.clone(), t.locked, t.lock_dir_change))
                .collect()
        };
        assert_eq!(pairs(&saved.tabs), pairs(&expected));

        with_panel(cx, saved.tabs, saved.active_tab, |panel, vcx| {
            panel.read_with(vcx, |panel, cx| {
                assert_eq!(panel.active, 13);
                assert_eq!(panel.tabs.len(), 20);
                for (tab, want) in panel.tabs.iter().zip(&expected) {
                    assert_eq!(tab.table.read(cx).current_dir(), want.dir);
                    assert_eq!(
                        tab.lock,
                        TabLock::from_flags(want.locked, want.lock_dir_change, &want.dir)
                    );
                }
            });
        });
    }

    /// A plain locked tab is unchanged by the new kind: entering a
    /// directory still opens a new, unlocked tab, and the locked one
    /// never moves (the `NavigateRoot` variant is
    /// `locked_tab_navigation_opens_a_new_unlocked_tab_instead`).
    #[gpui::test]
    fn plain_locked_tab_enter_dir_still_opens_a_new_tab(cx: &mut TestAppContext) {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("sub")).unwrap();
        with_panel(
            cx,
            vec![session_tab(base.path().to_path_buf(), true, false)],
            0,
            |panel, vcx| {
                enter_dir_named(&panel, vcx, "sub");
                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(panel.tabs.len(), 2);
                    assert_eq!(panel.active, 1);
                    assert!(!panel.tabs[1].locked());
                    assert!(tab_label(&panel.tabs[0], cx).starts_with("[L] "));
                });
                assert_eq!(current_dir_of(&panel, vcx, 0), base.path());
                assert_eq!(current_dir_of(&panel, vcx, 1), base.path().join("sub"));
            },
        );
    }

    #[gpui::test]
    fn close_others_then_reopen_closed_round_trips_dir_and_lock_flags(cx: &mut TestAppContext) {
        let (dir_a, dir_b) = two_dirs();
        with_panel(
            cx,
            vec![
                session_tab(dir_a.path().to_path_buf(), true, false),
                session_tab(dir_b.path().to_path_buf(), false, false),
            ],
            1,
            |panel, vcx| {
                panel.update_in(vcx, |panel, window, cx| panel.close_others(window, cx));
                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(panel.tabs.len(), 1);
                    assert_eq!(panel.active, 0);
                    assert_eq!(
                        panel.tabs[0].table.read(cx).current_dir(),
                        dir_b.path(),
                        "the active tab (dir_b) is the one kept"
                    );
                });

                panel.update_in(vcx, |panel, window, cx| panel.reopen_closed(window, cx));
                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(panel.tabs.len(), 2);
                    assert_eq!(panel.active, 1);
                    assert_eq!(panel.tabs[1].table.read(cx).current_dir(), dir_a.path());
                    assert!(
                        panel.tabs[1].locked(),
                        "reopening restores the closed tab's lock flag"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn move_active_left_and_right_reorders_tabs(cx: &mut TestAppContext) {
        let (dir_a, dir_b) = two_dirs();
        with_panel(
            cx,
            vec![
                session_tab(dir_a.path().to_path_buf(), false, false),
                session_tab(dir_b.path().to_path_buf(), false, false),
            ],
            0,
            |panel, vcx| {
                // Already leftmost: a no-op.
                panel.update_in(vcx, |panel, _window, cx| panel.move_active_left(cx));
                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(panel.tabs[0].table.read(cx).current_dir(), dir_a.path());
                    assert_eq!(panel.active, 0);
                });

                panel.update_in(vcx, |panel, _window, cx| panel.move_active_right(cx));
                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(panel.active, 1);
                    assert_eq!(panel.tabs[0].table.read(cx).current_dir(), dir_b.path());
                    assert_eq!(panel.tabs[1].table.read(cx).current_dir(), dir_a.path());
                });

                // Already rightmost: a no-op.
                panel.update_in(vcx, |panel, _window, cx| panel.move_active_right(cx));
                panel.read_with(vcx, |panel, _| assert_eq!(panel.active, 1));
            },
        );
    }

    #[gpui::test]
    fn switch_to_out_of_range_is_a_no_op(cx: &mut TestAppContext) {
        let (dir_a, dir_b) = two_dirs();
        with_panel(
            cx,
            vec![
                session_tab(dir_a.path().to_path_buf(), false, false),
                session_tab(dir_b.path().to_path_buf(), false, false),
            ],
            0,
            |panel, vcx| {
                panel.update_in(vcx, |panel, window, cx| panel.switch_to(50, window, cx));
                panel.read_with(vcx, |panel, _| assert_eq!(panel.active, 0));
                panel.update_in(vcx, |panel, window, cx| panel.switch_to(1, window, cx));
                panel.read_with(vcx, |panel, _| assert_eq!(panel.active, 1));
            },
        );
    }

    /// The end-to-end case: a locked tab (without `lock_dir_change`) that
    /// receives a real dispatched navigation action must not move at all --
    /// instead a brand-new, unlocked tab opens at the target directory and
    /// becomes active. Drives this through a real focused `FileTable` and
    /// a real dispatched `NavigateRoot` action (`Ctrl+\`'s handler), not a
    /// direct method call -- this is specifically what TC's "locked tab"
    /// affordance means, and the part of this feature most worth proving
    /// actually wired up correctly end to end.
    #[gpui::test]
    fn locked_tab_navigation_opens_a_new_unlocked_tab_instead(cx: &mut TestAppContext) {
        let (dir_a, _dir_b) = two_dirs();
        with_panel(
            cx,
            vec![session_tab(dir_a.path().to_path_buf(), true, false)],
            0,
            |panel, vcx| {
                panel.read_with(vcx, |panel, _| assert!(panel.tabs[0].locked()));

                let handle = panel.read_with(vcx, |panel, cx| panel.active_focus_handle(cx));
                vcx.update(|window, _cx| window.focus(&handle));
                let _ = vcx.update(|window, cx| window.draw(cx));

                vcx.dispatch_action(NavigateRoot);
                vcx.run_until_parked();

                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(
                        panel.tabs.len(),
                        2,
                        "the locked tab's navigation attempt must open a new tab, not just \
                         mutate the locked one"
                    );
                    assert_eq!(
                        panel.tabs[0].table.read(cx).current_dir(),
                        dir_a.path(),
                        "the locked tab itself must never move"
                    );
                    assert!(panel.tabs[0].locked(), "the locked tab stays locked");
                    assert_eq!(panel.active, 1, "the new tab becomes active");
                    assert_eq!(
                        panel.tabs[1].table.read(cx).current_dir(),
                        std::path::Path::new("/"),
                        "the new tab lands at the target the locked tab tried to reach"
                    );
                    assert!(
                        !panel.tabs[1].locked(),
                        "the redirected new tab is unlocked"
                    );
                });
            },
        );
    }

    /// T-4.3.7's session-restore path end to end: a tab built from a
    /// `SessionTab` with `cursor_name`/`sort_column`/`sort_ascending` set
    /// must, once its (real, async) directory listing finishes loading,
    /// land the cursor on the named entry and sort by the saved column
    /// and direction -- not just carry those values around unapplied.
    #[gpui::test]
    fn session_restored_cursor_and_sort_apply_once_the_listing_loads(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a_file.txt"), "").unwrap();
        std::fs::write(dir.path().join("b_file.txt"), "").unwrap();
        std::fs::write(dir.path().join("c_file.txt"), "").unwrap();

        with_panel(
            cx,
            vec![SessionTab {
                dir: dir.path().to_path_buf(),
                locked: false,
                lock_dir_change: false,
                cursor_name: Some("b_file.txt".to_string()),
                cursor_moved_from: None,
                sort_column: SessionSortColumn::Name,
                sort_ascending: false,
                unsorted: false,
                view: "full".to_string(),
            }],
            0,
            |panel, vcx| {
                wait_until(vcx, |vcx| {
                    panel.read_with(vcx, |panel, cx| {
                        panel.tabs[0].table.read(cx).cursor_entry_name(cx).is_some()
                    })
                });
                panel.read_with(vcx, |panel, cx| {
                    let table = panel.tabs[0].table.read(cx);
                    assert_eq!(
                        table.cursor_entry_name(cx),
                        Some("b_file.txt".to_string()),
                        "cursor must land on the saved entry once the listing loads"
                    );
                    assert_eq!(
                        table.sort_state(cx),
                        (SortColumn::Name, false),
                        "sort must match what was saved, not the Name-ascending default"
                    );
                });
            },
        );
    }

    /// The graceful-miss half of the same path: a saved cursor name that
    /// no longer exists in the directory (renamed/deleted since the
    /// session was saved) must fall back to row 0, never panic or leave
    /// the cursor unset.
    #[gpui::test]
    fn session_restored_cursor_falls_back_to_row_zero_when_the_named_entry_is_gone(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a_file.txt"), "").unwrap();
        std::fs::write(dir.path().join("z_file.txt"), "").unwrap();

        with_panel(
            cx,
            vec![SessionTab {
                dir: dir.path().to_path_buf(),
                locked: false,
                lock_dir_change: false,
                cursor_name: Some("this_file_no_longer_exists.txt".to_string()),
                cursor_moved_from: None,
                sort_column: SessionSortColumn::Name,
                sort_ascending: true,
                unsorted: false,
                view: "full".to_string(),
            }],
            0,
            |panel, vcx| {
                wait_until(vcx, |vcx| {
                    panel.read_with(vcx, |panel, cx| {
                        panel.tabs[0].table.read(cx).cursor_entry_name(cx).is_some()
                    })
                });
                panel.read_with(vcx, |panel, cx| {
                    let table = panel.tabs[0].table.read(cx);
                    assert_eq!(
                        table.cursor_entry_name(cx),
                        Some("a_file.txt".to_string()),
                        "falls back to row 0 (name-ascending: a_file.txt) rather than \
                         leaving the cursor unset"
                    );
                    // Nobody chose it: delete asks.
                    assert_eq!(
                        table.file_targets(cx).why(),
                        [
                            "\u{201c}this_file_no_longer_exists.txt\u{201d} is gone, so the \
                             cursor moved to this file."
                        ]
                    );
                });
            },
        );
    }

    /// Sort persists across ordinary navigation within a tab, not just
    /// across a restart -- `FileTable::navigate_to` reads the *current*
    /// sort back out of the model instead of resetting to the
    /// Name-ascending default on every directory change (otherwise,
    /// restored sort state would revert the moment the user navigated
    /// anywhere after a restore).
    #[gpui::test]
    fn sort_persists_across_navigation_within_a_tab(cx: &mut TestAppContext) {
        let parent = tempfile::tempdir().unwrap();
        let child = parent.path().join("child");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(child.join("x_file.txt"), "").unwrap();

        with_panel(
            cx,
            vec![session_tab(parent.path().to_path_buf(), false, false)],
            0,
            |panel, vcx| {
                wait_until(vcx, |vcx| {
                    panel.read_with(vcx, |panel, cx| {
                        panel.tabs[0].table.read(cx).cursor_entry_name(cx).is_some()
                    })
                });

                // Sort descending by Size via a real dispatched click-
                // equivalent isn't available headlessly without a real
                // header-click simulation, so drive the same effect
                // `perform_sort` produces directly through the model --
                // this is exercising `navigate_to`'s carry-forward
                // behavior, not header-click dispatch (already covered
                // elsewhere).
                panel.update_in(vcx, |panel, _window, cx| {
                    panel.tabs[0].table.update(cx, |table, cx| {
                        table.state().update(cx, |state, cx| {
                            state
                                .delegate_mut()
                                .model_mut()
                                .sort_by(SortColumn::Size, false);
                            cx.notify();
                        });
                    });
                });
                panel.read_with(vcx, |panel, cx| {
                    assert_eq!(
                        panel.tabs[0].table.read(cx).sort_state(cx),
                        (SortColumn::Size, false)
                    );
                });

                // Navigate into a subdirectory -- the new listing must
                // still be sorted by Size descending, not reset to Name
                // ascending.
                let handle = panel.read_with(vcx, |panel, cx| panel.active_focus_handle(cx));
                vcx.update(|window, _cx| window.focus(&handle));
                let _ = vcx.update(|window, cx| window.draw(cx));
                vcx.dispatch_action(EnterDirectory);
                wait_until(vcx, |vcx| {
                    panel.read_with(vcx, |panel, cx| {
                        panel.tabs[0].table.read(cx).current_dir() == child
                    })
                });

                panel.read_with(vcx, |panel, cx| {
                    let table = panel.tabs[0].table.read(cx);
                    assert_eq!(table.current_dir(), child, "sanity: actually navigated");
                    assert_eq!(
                        table.sort_state(cx),
                        (SortColumn::Size, false),
                        "sort must carry forward across navigation, not reset"
                    );
                });
            },
        );
    }

    // -- T-4.3.8 mouse support -----------------------------------------
    //
    // `FileTable::handle_left_click`/the `TableEvent` subscription it's
    // wired through are private to `file_table.rs` (same-crate,
    // different-module privacy) -- unreachable directly from here. These
    // tests instead emit the exact `TableEvent` a real click would
    // (`Table`'s own `on_row_left_click`/state.rs emits precisely
    // `SelectRow`/`DoubleClickedRow` with a display-row index, confirmed
    // by reading `gpui-component-0.5.1/src/table/state.rs`) straight onto
    // `FileTable::state()` (`pub`), which drives the real production
    // subscription exactly as a genuine click would -- only the upstream
    // library's own pixel-to-row hit-testing goes unexercised, which is
    // its concern, not this codebase's. `vcx.simulate_modifiers_change`
    // sets the *real* `Window::modifiers()` T-4.3.8's click handler reads
    // live (a `TableEvent` itself carries none) through the same
    // `ModifiersChangedEvent` a real keyboard would send.

    fn emit_table_event(table: &Entity<FileTable>, event: TableEvent, vcx: &mut VisualTestContext) {
        let state = table.read_with(vcx, |table, _| table.state().clone());
        state.update(vcx, |_, cx| cx.emit(event));
        vcx.run_until_parked();
    }

    /// Every currently-selected entry's name, in `order()` (display)
    /// order -- `DirectoryModel::selection()`/`is_selected` are both
    /// `pub`, same as every other accessor these tests reach through.
    fn selected_names(table: &FileTable, cx: &App) -> Vec<String> {
        let delegate = table.state().read(cx).delegate();
        let model = delegate.model();
        model
            .order()
            .iter()
            .copied()
            .map(EntryId::new)
            .filter(|&id| model.is_selected(id))
            .map(|id| model.entries().name(id).to_string())
            .collect()
    }

    /// Whether `table`'s current listing has finished loading --
    /// `TableDelegate::loading` (a real trait method, not something
    /// mouse-support-specific) is a more general "is there anything real
    /// to click on yet" signal than `cursor_entry_name(cx).is_some()`,
    /// which stays `None` forever for a directory that loads with no
    /// entries at all (T-4.3.8's empty `child_dir` fixture).
    fn listing_loaded(table: &FileTable, cx: &App) -> bool {
        !table.state().read(cx).delegate().loading(cx)
    }

    /// Three real files, name-ascending order (`a_file.txt`,
    /// `b_file.txt`, `c_file.txt`) -- every mouse test's shared fixture.
    /// With `has_parent_row` (true for any non-root directory), display
    /// rows are `0=".."`, `1=a_file.txt`, `2=b_file.txt`, `3=c_file.txt`.
    fn three_file_dir() -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a_file.txt"), "").unwrap();
        std::fs::write(dir.path().join("b_file.txt"), "").unwrap();
        std::fs::write(dir.path().join("c_file.txt"), "").unwrap();
        dir
    }

    #[gpui::test]
    fn plain_click_in_windows_mode_selects_only_the_clicked_row(cx: &mut TestAppContext) {
        let dir = three_file_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                wait_until(vcx, |vcx| {
                    panel.read_with(vcx, |panel, cx| {
                        panel.tabs[0].table.read(cx).cursor_entry_name(cx).is_some()
                    })
                });
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                vcx.simulate_modifiers_change(Modifiers::default());
                emit_table_event(&table, TableEvent::SelectRow(2), vcx); // b_file.txt

                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.cursor_entry_name(cx), Some("b_file.txt".to_string()));
                    assert_eq!(selected_names(table, cx), vec!["b_file.txt".to_string()]);
                });
            },
        );
    }

    #[gpui::test]
    fn plain_click_in_norton_mode_moves_the_cursor_but_never_selects(cx: &mut TestAppContext) {
        let dir = three_file_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Norton,
            |panel, vcx| {
                wait_until(vcx, |vcx| {
                    panel.read_with(vcx, |panel, cx| {
                        panel.tabs[0].table.read(cx).cursor_entry_name(cx).is_some()
                    })
                });
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                vcx.simulate_modifiers_change(Modifiers::default());
                emit_table_event(&table, TableEvent::SelectRow(3), vcx); // c_file.txt

                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.cursor_entry_name(cx), Some("c_file.txt".to_string()));
                    assert!(
                        selected_names(table, cx).is_empty(),
                        "Norton mode: a plain click never selects"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn plain_click_in_none_mode_moves_the_cursor_but_never_selects(cx: &mut TestAppContext) {
        let dir = three_file_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::None,
            |panel, vcx| {
                wait_until(vcx, |vcx| {
                    panel.read_with(vcx, |panel, cx| {
                        panel.tabs[0].table.read(cx).cursor_entry_name(cx).is_some()
                    })
                });
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                vcx.simulate_modifiers_change(Modifiers::default());
                emit_table_event(&table, TableEvent::SelectRow(1), vcx); // a_file.txt

                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.cursor_entry_name(cx), Some("a_file.txt".to_string()));
                    assert!(selected_names(table, cx).is_empty());
                });
            },
        );
    }

    #[gpui::test]
    fn shift_click_extends_selection_from_the_cursor_to_the_clicked_row(cx: &mut TestAppContext) {
        let dir = three_file_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                wait_until(vcx, |vcx| {
                    panel.read_with(vcx, |panel, cx| {
                        panel.tabs[0].table.read(cx).cursor_entry_name(cx).is_some()
                    })
                });
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.cursor_entry_name(cx),
                        Some("a_file.txt".to_string()),
                        "sanity: a fresh listing starts the cursor on the first entry"
                    );
                });

                vcx.simulate_modifiers_change(Modifiers {
                    shift: true,
                    ..Default::default()
                });
                emit_table_event(&table, TableEvent::SelectRow(3), vcx); // c_file.txt

                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.cursor_entry_name(cx), Some("c_file.txt".to_string()));
                    let mut names = selected_names(table, cx);
                    names.sort();
                    assert_eq!(
                        names,
                        vec![
                            "a_file.txt".to_string(),
                            "b_file.txt".to_string(),
                            "c_file.txt".to_string(),
                        ],
                        "the whole range from the cursor's starting row to the clicked row"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn ctrl_click_toggles_only_the_clicked_row_leaving_other_selections_alone(
        cx: &mut TestAppContext,
    ) {
        let dir = three_file_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                wait_until(vcx, |vcx| {
                    panel.read_with(vcx, |panel, cx| {
                        panel.tabs[0].table.read(cx).cursor_entry_name(cx).is_some()
                    })
                });
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());

                vcx.simulate_modifiers_change(Modifiers::default());
                emit_table_event(&table, TableEvent::SelectRow(2), vcx); // plain click b_file.txt

                vcx.simulate_modifiers_change(Modifiers {
                    control: true,
                    ..Default::default()
                });
                emit_table_event(&table, TableEvent::SelectRow(3), vcx); // ctrl+click c_file.txt

                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.cursor_entry_name(cx), Some("c_file.txt".to_string()));
                    let mut names = selected_names(table, cx);
                    names.sort();
                    assert_eq!(
                        names,
                        vec!["b_file.txt".to_string(), "c_file.txt".to_string()],
                        "ctrl+click adds to the existing selection, it never replaces it"
                    );
                });

                emit_table_event(&table, TableEvent::SelectRow(3), vcx); // ctrl+click c_file.txt again
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        selected_names(table, cx),
                        vec!["b_file.txt".to_string()],
                        "a second ctrl+click on the same row toggles it back off"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn clicking_the_parent_row_moves_the_cursor_and_never_touches_selection(
        cx: &mut TestAppContext,
    ) {
        let dir = three_file_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                wait_until(vcx, |vcx| {
                    panel.read_with(vcx, |panel, cx| {
                        panel.tabs[0].table.read(cx).cursor_entry_name(cx).is_some()
                    })
                });
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());

                vcx.simulate_modifiers_change(Modifiers::default());
                emit_table_event(&table, TableEvent::SelectRow(1), vcx); // select a_file.txt

                vcx.simulate_modifiers_change(Modifiers {
                    control: true,
                    ..Default::default()
                });
                emit_table_event(&table, TableEvent::SelectRow(0), vcx); // ctrl+click ".."

                table.read_with(vcx, |table, cx| {
                    let delegate = table.state().read(cx).delegate();
                    assert!(
                        delegate.cursor_on_parent(),
                        "clicking \"..\" must move the display cursor onto it"
                    );
                    assert_eq!(
                        selected_names(table, cx),
                        vec!["a_file.txt".to_string()],
                        "the \"..\" row has no entry to select -- selection must be untouched"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn double_click_on_a_directory_enters_it(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child_dir");
        std::fs::create_dir(&child).unwrap();

        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));
                emit_table_event(&table, TableEvent::DoubleClickedRow(1), vcx); // the only real entry

                wait_until(vcx, |vcx| {
                    table.read_with(vcx, |table, _| table.current_dir() == child)
                });
                table.read_with(vcx, |table, _| {
                    assert_eq!(
                        table.current_dir(),
                        child,
                        "double-click must descend into it"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn double_click_on_the_parent_row_navigates_up(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child_dir");
        std::fs::create_dir(&child).unwrap();

        with_panel_ext(
            cx,
            vec![session_tab(child.clone(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                // Must wait for the *load* to finish, not just for
                // `current_dir` to already read as `child` (that field is
                // set synchronously by `navigate_to`/`FileTable::new`,
                // before the background listing completes) --
                // `has_parent_row` (what makes row 0 the ".." row at all)
                // is only set once the async load actually applies.
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));
                emit_table_event(&table, TableEvent::DoubleClickedRow(0), vcx); // ".."

                let parent = dir.path().to_path_buf();
                wait_until(vcx, |vcx| {
                    table.read_with(vcx, |table, _| table.current_dir() == parent)
                });
            },
        );
    }

    /// T-4.3.8's middle-click "open in a new tab" -- exercises the real
    /// closure `add_tab_entry` installs (fetched via
    /// `FileTableDelegate::new_tab_handler`, a `#[cfg(test)]`-only
    /// accessor -- see its doc comment for why calling this directly,
    /// rather than simulating a real mouse click at some row's computed
    /// pixel position, is the right level to test this codebase's own
    /// logic at).
    #[gpui::test]
    fn middle_click_handler_opens_the_directorys_own_tab_and_makes_it_active(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("child_dir")).unwrap();

        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                let handler = table.read_with(vcx, |table, cx| {
                    table
                        .state()
                        .read(cx)
                        .delegate()
                        .new_tab_handler()
                        .expect("Panel::add_tab_entry always installs one")
                });
                vcx.update(|window, cx| handler("child_dir".to_string(), window, cx));
                vcx.run_until_parked();

                panel.read_with(vcx, |panel, _| {
                    assert_eq!(
                        panel.tabs.len(),
                        2,
                        "middle-click opens a new tab, it never replaces the current one"
                    );
                    assert_eq!(panel.active, 1, "the new tab becomes active");
                });
                let new_tab = panel.read_with(vcx, |panel, _| panel.tabs[1].table.clone());
                assert_eq!(
                    new_tab.read_with(vcx, |table, _| table.current_dir().to_path_buf()),
                    dir.path().join("child_dir"),
                    "must open the clicked entry's own directory, resolved against \
                     current_dir at click time"
                );
            },
        );
    }

    // -- T-4.3.3 quick search / quick filter ----------------------------

    /// Moves real keyboard focus onto `panel`'s active tab and forces a
    /// render pass -- `dispatch_action`/`simulate_input`/`simulate_keystrokes`
    /// all resolve against whatever the *last drawn frame's* dispatch
    /// tree says has focus, so a bare `window.focus(&handle)` with no
    /// follow-up `window.draw(cx)` isn't reliably picked up (same
    /// pattern `sort_persists_across_navigation_within_a_tab` already
    /// established for `dispatch_action(EnterDirectory)`).
    fn focus_active_table(panel: &Entity<Panel>, vcx: &mut VisualTestContext) {
        let handle = panel.read_with(vcx, |panel, cx| panel.active_focus_handle(cx));
        vcx.update(|window, _cx| window.focus(&handle));
        let _ = vcx.update(|window, cx| window.draw(cx));
    }

    /// Three real files, deliberately named so a fuzzy subsequence query
    /// for "gam" only plausibly matches `gamma.txt`.
    fn three_named_files_dir() -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("alpha.txt"), "").unwrap();
        std::fs::write(dir.path().join("beta.txt"), "").unwrap();
        std::fs::write(dir.path().join("gamma.txt"), "").unwrap();
        dir
    }

    #[gpui::test]
    fn typing_in_jump_mode_moves_the_cursor_to_the_best_fuzzy_match(cx: &mut TestAppContext) {
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_input("gam");

                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.cursor_entry_name(cx), Some("gamma.txt".to_string()));
                    assert_eq!(
                        table.state().read(cx).delegate().quick_search_mode(),
                        Some(QuickSearchMode::Jump)
                    );
                });
            },
        );
    }

    /// Unlike "gam" (only ever matches `gamma.txt`), "a" is a fuzzy
    /// subsequence of all three fixture names -- exercising the actual
    /// score comparison, not just "there was exactly one candidate".
    /// `alpha.txt`'s leading "a" is expected to outscore `beta.txt`'s
    /// (3rd character) and `gamma.txt`'s (2nd character) under nucleo's
    /// own prefix-match bonus.
    #[gpui::test]
    fn typing_in_jump_mode_picks_the_highest_scoring_match_among_several(cx: &mut TestAppContext) {
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_input("a");

                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.cursor_entry_name(cx), Some("alpha.txt".to_string()));
                });
            },
        );
    }

    #[gpui::test]
    fn escape_exits_the_quick_search_regime(cx: &mut TestAppContext) {
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_input("gam");
                table.read_with(vcx, |table, cx| {
                    assert!(
                        table
                            .state()
                            .read(cx)
                            .delegate()
                            .quick_search_mode()
                            .is_some()
                    );
                });

                vcx.simulate_keystrokes("escape");
                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.state().read(cx).delegate().quick_search_mode(), None);
                });
            },
        );
    }

    #[gpui::test]
    fn idle_timeout_exits_the_quick_search_regime(cx: &mut TestAppContext) {
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_input("g");
                table.read_with(vcx, |table, cx| {
                    assert!(
                        table
                            .state()
                            .read(cx)
                            .delegate()
                            .quick_search_mode()
                            .is_some()
                    );
                });

                vcx.executor().advance_clock(Duration::from_millis(1300));
                vcx.run_until_parked();
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.state().read(cx).delegate().quick_search_mode(),
                        None,
                        "1300ms with no further keystroke must exceed the 1200ms default idle timeout"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn idle_timeout_does_not_exit_filter_mode(cx: &mut TestAppContext) {
        // UAT: `Filter` mode is meant to be browsed once narrowed --
        // unlike `Jump` (the previous test), it must survive indefinitely
        // and only exit on `Escape`.
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_keystrokes("ctrl-p");
                vcx.simulate_input("ga");
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.state().read(cx).delegate().quick_search_mode(),
                        Some(QuickSearchMode::Filter)
                    );
                });

                // Far past the 1200ms default idle timeout -- several
                // times over, to also rule out the timer firing late
                // rather than not at all.
                vcx.executor().advance_clock(Duration::from_millis(5000));
                vcx.run_until_parked();
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.state().read(cx).delegate().quick_search_mode(),
                        Some(QuickSearchMode::Filter),
                        "filter mode must not auto-cancel on idle timeout"
                    );
                });

                vcx.simulate_keystrokes("escape");
                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.state().read(cx).delegate().quick_search_mode(), None);
                });
            },
        );
    }

    #[gpui::test]
    fn toggling_to_filter_mode_survives_the_jump_sessions_own_pending_timer(
        cx: &mut TestAppContext,
    ) {
        // The idle timer scheduled for the *jump*-mode keystroke that
        // started the session must not exit it once `Ctrl+P` has since
        // flipped it to filter mode -- `schedule_quick_search_idle_timeout`
        // reads the *current* mode when it actually fires, not whatever
        // mode was active when it was scheduled.
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_input("g"); // starts in Jump (the settings default)
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.state().read(cx).delegate().quick_search_mode(),
                        Some(QuickSearchMode::Jump)
                    );
                });

                vcx.simulate_keystrokes("ctrl-p"); // flips this session to Filter
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.state().read(cx).delegate().quick_search_mode(),
                        Some(QuickSearchMode::Filter)
                    );
                });

                vcx.executor().advance_clock(Duration::from_millis(5000));
                vcx.run_until_parked();
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.state().read(cx).delegate().quick_search_mode(),
                        Some(QuickSearchMode::Filter),
                        "neither the jump keystroke's own stale timer nor the ctrl-p \
                         toggle's fresh one may exit a session now in filter mode"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn a_new_keystroke_resets_the_idle_timer(cx: &mut TestAppContext) {
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_input("g");
                vcx.executor().advance_clock(Duration::from_millis(1000)); // < 1200ms
                vcx.run_until_parked();
                vcx.simulate_input("a"); // resets the timer

                vcx.executor().advance_clock(Duration::from_millis(1000)); // 2000ms since 1st keystroke
                vcx.run_until_parked();
                table.read_with(vcx, |table, cx| {
                    assert!(
                        table
                            .state()
                            .read(cx)
                            .delegate()
                            .quick_search_mode()
                            .is_some(),
                        "the 2nd keystroke's own timer (1000ms elapsed) must still be pending, \
                         even though 2000ms have passed since the 1st keystroke's stale timer \
                         would have fired"
                    );
                });

                vcx.executor().advance_clock(Duration::from_millis(300)); // 1300ms since 2nd
                vcx.run_until_parked();
                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.state().read(cx).delegate().quick_search_mode(), None);
                });
            },
        );
    }

    #[gpui::test]
    fn arrow_key_exits_jump_mode_but_not_filter_mode(cx: &mut TestAppContext) {
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_input("g");
                vcx.dispatch_action(CursorDown);
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.state().read(cx).delegate().quick_search_mode(),
                        None,
                        "jump mode must exit on arrow-key movement (FR-NAV-13)"
                    );
                });

                vcx.simulate_keystrokes("ctrl-p");
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.state().read(cx).delegate().quick_search_mode(),
                        Some(QuickSearchMode::Filter)
                    );
                });
                vcx.dispatch_action(CursorDown);
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.state().read(cx).delegate().quick_search_mode(),
                        Some(QuickSearchMode::Filter),
                        "filter mode must NOT exit on arrow-key movement -- own judgment call, \
                         see QuickSearchMode's doc comment"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn ctrl_p_starts_filter_mode_and_narrows_the_listing(cx: &mut TestAppContext) {
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_keystrokes("ctrl-p");
                vcx.simulate_input("ga");

                table.read_with(vcx, |table, cx| {
                    let delegate = table.state().read(cx).delegate();
                    assert_eq!(
                        delegate.model().order().len(),
                        1,
                        "only gamma.txt contains \"ga\""
                    );
                    assert_eq!(delegate.quick_search_mode(), Some(QuickSearchMode::Filter));
                });

                vcx.simulate_keystrokes("escape");
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.state().read(cx).delegate().model().order().len(),
                        3,
                        "escape must restore the full, unfiltered listing"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn backspace_edits_the_query_instead_of_navigating_up_while_a_session_is_active(
        cx: &mut TestAppContext,
    ) {
        // UAT: Backspace mid-query was being swallowed by
        // `nav.open_parent_and_select`, immediately navigating away
        // instead of editing the typed text.
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_keystrokes("ctrl-p");
                vcx.simulate_input("gax"); // "gax" matches nothing
                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.state().read(cx).delegate().model().order().len(), 0);
                });

                vcx.simulate_keystrokes("backspace"); // back to "ga"
                table.read_with(vcx, |table, cx| {
                    let delegate = table.state().read(cx).delegate();
                    assert_eq!(
                        delegate.model().order().len(),
                        1,
                        "backspace must edit the query (back to \"ga\", matching gamma.txt), \
                         not navigate up"
                    );
                    assert_eq!(delegate.quick_search_mode(), Some(QuickSearchMode::Filter));
                    assert_eq!(
                        table.current_dir(),
                        dir.path(),
                        "must not have navigated up"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn backspacing_the_last_character_of_the_query_exits_the_quick_search_regime(
        cx: &mut TestAppContext,
    ) {
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_input("g");
                table.read_with(vcx, |table, cx| {
                    assert!(
                        table
                            .state()
                            .read(cx)
                            .delegate()
                            .quick_search_mode()
                            .is_some()
                    );
                });

                vcx.simulate_keystrokes("backspace"); // empties the query
                table.read_with(vcx, |table, cx| {
                    assert_eq!(
                        table.state().read(cx).delegate().quick_search_mode(),
                        None,
                        "an emptied query has nothing left to search for -- same end state as \
                         never having started a session"
                    );
                    assert_eq!(
                        table.current_dir(),
                        dir.path(),
                        "must not have navigated up"
                    );
                });
            },
        );
    }

    #[gpui::test]
    fn backspace_navigates_to_parent_when_no_quick_search_session_is_active(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child_dir");
        std::fs::create_dir(&child).unwrap();

        with_panel_ext(
            cx,
            vec![session_tab(child.clone(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_keystrokes("backspace");

                let parent = dir.path().to_path_buf();
                wait_until(vcx, |vcx| {
                    table.read_with(vcx, |table, _| table.current_dir() == parent)
                });
            },
        );
    }

    #[gpui::test]
    fn ctrl_pageup_and_alt_up_still_navigate_to_parent_even_during_a_quick_search_session(
        cx: &mut TestAppContext,
    ) {
        // Deliberately asymmetric with Backspace -- these are chorded
        // gestures a user wouldn't hit by accident mid-query, so they keep
        // navigating up unconditionally (see `FileTable::handle_backspace`'s
        // doc comment).
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child_dir");
        std::fs::create_dir(&child).unwrap();

        with_panel_ext(
            cx,
            vec![session_tab(child.clone(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_input("g");
                table.read_with(vcx, |table, cx| {
                    assert!(
                        table
                            .state()
                            .read(cx)
                            .delegate()
                            .quick_search_mode()
                            .is_some()
                    );
                });

                vcx.simulate_keystrokes("ctrl-pageup");
                let parent = dir.path().to_path_buf();
                wait_until(vcx, |vcx| {
                    table.read_with(vcx, |table, _| table.current_dir() == parent)
                });
            },
        );
    }

    #[gpui::test]
    fn mouse_click_exits_the_quick_search_regime(cx: &mut TestAppContext) {
        let dir = three_named_files_dir();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));

                focus_active_table(&panel, vcx);
                vcx.simulate_input("g");
                emit_table_event(&table, TableEvent::SelectRow(1), vcx);

                table.read_with(vcx, |table, cx| {
                    assert_eq!(table.state().read(cx).delegate().quick_search_mode(), None);
                });
            },
        );
    }

    // `losing_focus_exits_the_quick_search_regime` (FR-NAV-13's "panel
    // losing focus" exit condition) is intentionally not tested here --
    // see `FileTable::new`'s `on_focus_out` wiring for why: `Window`'s
    // real focus-change events only report a non-empty
    // `previous_focus_path` while `window_active` (the OS window's own
    // foreground state) is true, and the only way to simulate that in a
    // test is `TestWindow::simulate_active_status_change`, which is
    // `pub(crate)` *inside gpui itself* -- unreachable from `duet-ui`'s
    // own tests (confirmed by reading `gpui-0.2.2/src/platform/test/
    // window.rs` and `src/app/test_context.rs`; no public wrapper
    // exists). Verified instead that `window.on_focus_out` is the
    // documented, correct API for this exact purpose and that every
    // *other* exit condition (Escape, idle timeout, jump-mode cursor
    // movement, mouse click, Ctrl+P) is both implemented and tested
    // above -- this one is flagged honestly for live UAT instead.

    // -- FR-NAV-06: keyboard sorting and the sort settings ----------------

    /// The listing's names in display order (the model's, without "..").
    fn listed_names(table: &Entity<FileTable>, vcx: &mut VisualTestContext) -> Vec<String> {
        table.read_with(vcx, |table, cx| {
            table
                .state()
                .read(cx)
                .delegate()
                .model()
                .ordered_names()
                .map(|(_, name)| name.to_string())
                .collect()
        })
    }

    #[gpui::test]
    fn ctrl_f3_sorts_by_name_and_repeat_reverses(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        // Name order a, b, c; size order a, c, b.
        std::fs::write(dir.path().join("a.txt"), [0u8; 10]).unwrap();
        std::fs::write(dir.path().join("b.txt"), [0u8; 30]).unwrap();
        std::fs::write(dir.path().join("c.txt"), [0u8; 20]).unwrap();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));
                focus_active_table(&panel, vcx);
                table.update(vcx, |table, cx| table.select_file_by_name("b.txt", cx));

                vcx.simulate_keystrokes("ctrl-f6");
                assert_eq!(
                    table.read_with(vcx, |table, cx| table.sort_state(cx)),
                    (SortColumn::Size, false),
                    "size starts largest first"
                );
                assert_eq!(listed_names(&table, vcx), ["b.txt", "c.txt", "a.txt"]);
                vcx.simulate_keystrokes("ctrl-f6");
                assert_eq!(listed_names(&table, vcx), ["a.txt", "c.txt", "b.txt"]);

                vcx.simulate_keystrokes("ctrl-f3");
                assert_eq!(
                    table.read_with(vcx, |table, cx| table.sort_state(cx)),
                    (SortColumn::Name, true),
                    "another column's key sorts by it ascending"
                );
                assert_eq!(listed_names(&table, vcx), ["a.txt", "b.txt", "c.txt"]);

                vcx.simulate_keystrokes("ctrl-f3");
                assert_eq!(
                    table.read_with(vcx, |table, cx| table.sort_state(cx)),
                    (SortColumn::Name, false),
                    "the active sort's key again reverses it"
                );
                assert_eq!(listed_names(&table, vcx), ["c.txt", "b.txt", "a.txt"]);
                assert_eq!(
                    table.read_with(vcx, |table, cx| table.cursor_entry_name(cx)),
                    Some("b.txt".to_string()),
                    "the cursor stays on its entry through every re-sort"
                );

                vcx.simulate_keystrokes("ctrl-f4");
                assert_eq!(
                    table.read_with(vcx, |table, cx| table.sort_state(cx)),
                    (SortColumn::Extension, true)
                );
                vcx.simulate_keystrokes("ctrl-f5");
                assert_eq!(
                    table.read_with(vcx, |table, cx| table.sort_state(cx)),
                    (SortColumn::Modified, false),
                    "date starts newest first"
                );
                for _ in 0..2 {
                    vcx.simulate_keystrokes("ctrl-f7");
                    assert_eq!(
                        table.read_with(vcx, |table, cx| table.sort_state(cx)),
                        (SortColumn::Unsorted, true),
                        "Ctrl+F7 always means unsorted; it never reverses"
                    );
                }
                assert_eq!(listed_names(&table, vcx).len(), 3);
            },
        );
    }

    #[gpui::test]
    fn sort_settings_are_honoured_on_load_and_followed_when_they_change(cx: &mut TestAppContext) {
        use crate::file_table::SortPrefs;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file10.txt"), "").unwrap();
        std::fs::write(dir.path().join("file2.txt"), "").unwrap();
        std::fs::create_dir(dir.path().join("zdir")).unwrap();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                // As `settings.toml` would set them, before the listing
                // lands: no directories-first, no natural numbers.
                let plain = SortPrefs {
                    dirs_first: false,
                    natural: false,
                    case_sensitive: false,
                };
                vcx.update(|_, cx| cx.set_global(plain));
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));
                assert_eq!(
                    listed_names(&table, vcx),
                    ["file10.txt", "file2.txt", "zdir"]
                );

                // An edit to the settings re-sorts the open listing.
                vcx.update(|_, cx| cx.set_global(SortPrefs::default()));
                vcx.run_until_parked();
                assert_eq!(
                    listed_names(&table, vcx),
                    ["zdir", "file2.txt", "file10.txt"]
                );

                // A sort key keeps the settings: Ctrl+F3 reverses within
                // the file group, directories still first.
                focus_active_table(&panel, vcx);
                vcx.simulate_keystrokes("ctrl-f3");
                assert_eq!(
                    listed_names(&table, vcx),
                    ["zdir", "file10.txt", "file2.txt"]
                );
            },
        );
    }

    /// A one-worker Tokio runtime for the `SortPrefs::install_from` tests.
    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    fn write_settings(path: &std::path::Path, panels: &str) {
        std::fs::write(path, format!("schema_version = 1\n[panels]\n{panels}\n")).unwrap();
    }

    /// Polls `cx` (and real time, for the watch thread and the Tokio
    /// pool) until `condition` holds, for up to 5 s.
    fn wait_for(cx: &mut TestAppContext, mut condition: impl FnMut(&mut TestAppContext) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if condition(cx) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "condition did not hold within 5 s"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[gpui::test]
    fn sort_prefs_install_reads_watches_and_ignores_unchanged_values(cx: &mut TestAppContext) {
        use crate::file_table::SortPrefs;
        use std::sync::{Arc, Mutex};

        let rt = test_runtime();
        let root = tempfile::tempdir().unwrap();
        // The directory does not exist yet: install creates it, so the
        // watch can start before the file is ever written.
        let config_dir = root.path().join("duet");
        let path = config_dir.join("settings.toml");
        let kept: Arc<Mutex<Option<duet_config::ConfigWatcher>>> = Arc::default();
        let changes = Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|cx| {
            let keep = kept.clone();
            SortPrefs::install_from(cx, rt.handle(), Some(path.clone()), move |watcher| {
                *keep.lock().unwrap() = Some(watcher);
            });
            let changes = changes.clone();
            cx.observe_global::<SortPrefs>(move |_| changes.set(changes.get() + 1))
        });
        wait_for(cx, |_| kept.lock().unwrap().is_some());
        assert!(config_dir.is_dir(), "install creates the config directory");
        assert_eq!(cx.update(|cx| SortPrefs::current(cx)), SortPrefs::default());
        assert_eq!(changes.get(), 0, "a missing file changes nothing");

        // An edit arrives through the watch.
        write_settings(&path, "natural_sort = false");
        wait_for(cx, |cx| !cx.update(|cx| SortPrefs::current(cx)).natural);
        assert_eq!(changes.get(), 1);

        // A write that leaves the three sort values alone (Duet's own
        // splitter or column-layout writes look like this) does not
        // replace the global, so nothing re-sorts.
        std::thread::sleep(Duration::from_millis(300));
        write_settings(&path, "natural_sort = false\nsplitter_ratio = 0.3");
        std::thread::sleep(Duration::from_millis(300));
        write_settings(&path, "natural_sort = false\ncase_sensitive_sort = true");
        wait_for(cx, |cx| {
            cx.update(|cx| SortPrefs::current(cx)).case_sensitive
        });
        assert_eq!(changes.get(), 2, "the unchanged write was filtered out");
        assert_eq!(
            cx.update(|cx| SortPrefs::current(cx)),
            SortPrefs {
                dirs_first: true,
                natural: false,
                case_sensitive: true,
            }
        );
    }

    #[gpui::test]
    fn case_sensitive_sort_from_settings_toml_reaches_the_listing(cx: &mut TestAppContext) {
        use crate::file_table::SortPrefs;
        use std::sync::{Arc, Mutex};

        let rt = test_runtime();
        let config = tempfile::tempdir().unwrap();
        let path = config.path().join("settings.toml");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("readme"), "").unwrap();
        std::fs::write(dir.path().join("README"), "").unwrap();
        let kept: Arc<Mutex<Option<duet_config::ConfigWatcher>>> = Arc::default();
        with_panel_ext(
            cx,
            vec![session_tab(dir.path().to_path_buf(), false, false)],
            0,
            MouseMode::Windows,
            |panel, vcx| {
                let table = panel.read_with(vcx, |panel, _| panel.tabs[0].table.clone());
                wait_until(vcx, |vcx| table.read_with(vcx, listing_loaded));
                assert_eq!(
                    listed_names(&table, vcx),
                    ["readme", "README"],
                    "the default: lowercase first"
                );

                write_settings(&path, "case_sensitive_sort = true");
                let keep = kept.clone();
                vcx.update(|_, cx| {
                    SortPrefs::install_from(cx, rt.handle(), Some(path.clone()), move |w| {
                        *keep.lock().unwrap() = Some(w);
                    });
                });
                wait_until(vcx, |vcx| listed_names(&table, vcx) == ["README", "readme"]);
            },
        );
    }

    #[test]
    fn every_reachable_sort_column_round_trips_through_the_session() {
        for column in [
            SortColumn::Name,
            SortColumn::Extension,
            SortColumn::Size,
            SortColumn::Modified,
            SortColumn::Attributes,
            SortColumn::Unsorted,
        ] {
            let (stored, unsorted) = sort_column_to_session(column);
            assert_eq!(sort_column_from_session(stored, unsorted), column);
        }
    }
}
