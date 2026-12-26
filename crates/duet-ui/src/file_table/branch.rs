//! T-6.1.13 (FR-NAV-10): the branch view -- Total Commander's Ctrl+B
//! (`cm_ShowBranch`), every file below the current directory in one flat
//! listing.
//!
//! It is a fed listing ([`FedListing`], [`FedKind::Branch`]): entries are
//! named by their path relative to `location` (`sub/dir/file.txt`), so
//! F3/F4/F5/F6/F8, Enter, the clipboard and "Open With" act on the real
//! files through the same `location.join(name)` every listing uses --
//! with the folders in between checked before any operation is planned
//! (`crate::flat_source`). Like TC's default, only files (and links,
//! devices, ...) are listed; directories are walked into, not shown.
//!
//! The walk ([`duet_vfs::walk::walk`]) runs on the core runtime, on the
//! root's filesystem only unless `navigation.branch_view_cross_filesystems`
//! says otherwise. A coalescing task between it and the UI
//! ([`run_branch_walk`]) hands the table at most [`APPLY_CAP`] entries at a
//! time and at most one batch per [`APPLY_GAP`], so the UI thread's work
//! per batch -- one merge into the sorted order
//! ([`FileTableDelegate::append_streamed`]) -- stays a few milliseconds
//! however big the tree is, with frames drawn between batches. The view is
//! operable the whole time: cursor, selection (by entry id, untouched by
//! growth), sorting (a re-sort of what is there; later batches merge into
//! the new order), quick search and filter. Esc stops the walk and keeps
//! what was listed; `navigation.branch_view_max_entries` stops it too.
//!
//! **Where the cursor goes.** Until the user moves the cursor or scrolls,
//! the view stays at the top with the cursor on the first file, however
//! the list grows. Once they have, the cursor stays on its entry and keeps
//! its place on screen while rows move around it.
//!
//! Leaving the view -- Ctrl+B again, `..`/Backspace (which is Ctrl+B
//! here), any navigation, closing the tab -- drops [`BranchWalk`], which
//! stops the walk at once. A reread (F2, or the refresh after a job) walks
//! the tree again, selecting the entries that were selected and putting
//! the cursor back on its entry as they come back -- but only until the
//! user changes the selection or moves the cursor themselves: a reread
//! never overrides what the user did since. If the cursor's entry is gone
//! (deleted or moved by the job), it goes to the nearest surviving
//! neighbour, as TC does. The tree is not watched: live refresh (T-3.2.5)
//! watches one directory, and a watch per subdirectory of a 200k-file tree
//! is not worth what it costs; F2 rereads.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duet_index::DirectoryModel;
use duet_types::{EntryId, Timestamp, VPath};
use duet_vfs::walk::{SkipReason, WalkEntry, WalkEvent, WalkOptions, WalkSummary};
use duet_vfs::{FileSystem, LocalFs, MountLease};
use gpui::{Context, ScrollStrategy};
use tokio::sync::{mpsc, oneshot};

use crate::location::PanelLocation;
use crate::own_removals::{OwnJobs, OwnRemovals};

use super::targets::Place;
use super::{FedKind, FedListing, FileTable, ViewMode, local_vpath};

/// The most entries the table takes in one batch (small in tests, so a
/// walk of a small tree still fills every queue and waits on the table).
#[cfg(not(test))]
pub(super) const APPLY_CAP: usize = 2048;
#[cfg(test)]
pub(super) const APPLY_CAP: usize = 64;
/// The least time between two batches the table takes: a frame at least.
pub(super) const APPLY_GAP: Duration = Duration::from_millis(16);
/// How long entries wait to be batched before they are handed over.
const APPLY_PACE: Duration = Duration::from_millis(40);
/// Entries per walk batch, and walk batches queued ahead of the
/// coalescer: what bounds the walk's memory ahead of the table.
#[cfg(not(test))]
const WALK_BATCH: usize = 512;
#[cfg(test)]
const WALK_BATCH: usize = 16;
#[cfg(not(test))]
const WALK_QUEUE: usize = 16;
#[cfg(test)]
const WALK_QUEUE: usize = 2;
/// Batches are cut at [`APPLY_CAP`] whatever the walk's batch size; this
/// keeps the two in step so no cut leaves a sliver.
const _: () = assert!(APPLY_CAP.is_multiple_of(WALK_BATCH));

/// Folders the walk did not list, by reason.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Skips {
    unreadable: u64,
    other_filesystem: u64,
    loops: u64,
    undecodable: u64,
}

/// What `entry` is found again by.
fn key(entry: &WalkEntry) -> std::borrow::Cow<'_, str> {
    crate::entry_key::entry_key(&entry.path, entry.metadata.name_is_lossy)
}

impl Skips {
    fn count(&mut self, reason: SkipReason) {
        match reason {
            SkipReason::Unreadable(_) => self.unreadable += 1,
            SkipReason::OtherFilesystem => self.other_filesystem += 1,
            SkipReason::AlreadyVisited => self.loops += 1,
            SkipReason::UndecodableName => self.undecodable += 1,
        }
    }

    fn add(&mut self, other: Skips) {
        self.unreadable += other.unreadable;
        self.other_filesystem += other.other_filesystem;
        self.loops += other.loops;
        self.undecodable += other.undecodable;
    }
}

/// How a branch view's listing ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchEnd {
    /// The whole tree was listed.
    Finished,
    /// The folder itself could not be read.
    Failed,
    /// Esc stopped it.
    Stopped,
    /// It reached `navigation.branch_view_max_entries`.
    Capped,
}

/// What the table looked like when a batch was last applied: anything
/// different at the next batch was the user's doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Left {
    cursor: Option<u32>,
    on_parent: bool,
    selection: u64,
}

/// What a reread of a branch view puts back.
#[derive(Default)]
pub(super) struct Restore {
    /// See [`BranchWalk::restore_selected`].
    selected: HashSet<String>,
    /// See [`BranchWalk::place`].
    place: Place,
    /// See [`BranchWalk::shown_since`].
    shown_since: Option<Timestamp>,
}

/// A running (or finished) branch-view walk. Dropping it stops the walk.
pub(crate) struct BranchWalk {
    /// Never sent: dropping it is the stop signal.
    stop: Option<oneshot::Sender<()>>,
    /// Entries listed so far.
    files: u64,
    /// Folders not listed, by reason.
    skips: Skips,
    /// `None` while listing.
    end: Option<BranchEnd>,
    /// Dot-files are not listed.
    skip_hidden: bool,
    /// `navigation.branch_view_max_entries`.
    max_entries: u64,
    /// A reread's selection, selected again as each entry comes back --
    /// until the user changes the selection.
    restore_selected: HashSet<String>,
    /// Where the cursor was before a reread -- its entry until the user
    /// moves the cursor -- and what was marked, until they change that.
    place: Place,
    /// When the listing that `place` is from was read.
    shown_since: Option<Timestamp>,
    /// The user has not moved the cursor or scrolled yet.
    pristine: bool,
    /// See [`Left`].
    left: Option<Left>,
    /// The walk's own summary once it ended (cancelled or not).
    summary: Arc<Mutex<Option<WalkSummary>>>,
    /// Entries the coalescer has taken from the walk (whether or not the
    /// table has them yet).
    walked: Arc<AtomicU64>,
}

/// What the coalescer hands the table.
#[derive(Default)]
pub(super) struct BranchChunk {
    entries: Vec<WalkEntry>,
    skips: Skips,
    /// `Some` with the last chunk: whether the root could be listed.
    done: Option<bool>,
}

impl FileTable {
    /// Whether this tab shows a branch view.
    pub(crate) fn is_branch_view(&self) -> bool {
        self.fed
            .as_ref()
            .is_some_and(|fed| fed.kind == FedKind::Branch)
    }

    /// Whether this tab shows a branch view that is still listing.
    pub(crate) fn is_branch_listing(&self) -> bool {
        self.branch.as_ref().is_some_and(|b| b.end.is_none())
    }

    /// The panel header for a branch view.
    pub(crate) fn branch_header_text(&self) -> &'static str {
        if self.branch.as_ref().is_some_and(|b| b.skip_hidden) {
            "Branch view (hidden files not listed)"
        } else {
            "Branch view"
        }
    }

    /// Ctrl+B (`panel.branch_view`): shows every file below the current
    /// directory, or, in a branch view, goes back to the directory's own
    /// listing with the cursor on the folder the cursor file was in.
    /// From search results (T-5.3.7) it shows the search root's branch.
    /// Neither direction touches the history: it is the same directory.
    pub(crate) fn toggle_branch_view(&mut self, cx: &mut Context<Self>) {
        if self.is_branch_view() {
            // The top of its path, on which the cursor was if it has no other.
            let next = self.leaving(cx).back();
            let dir = self.location.clone();
            self.navigate_in_place(dir, super::History::Keep, next, cx);
            return;
        }
        self.start_branch_view(Restore::default(), cx);
    }

    /// Esc in a branch view still listing: stops the walk and keeps what
    /// was listed. `false` when there was nothing to stop.
    pub(crate) fn stop_branch_walk(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.is_branch_listing() {
            return false;
        }
        self.absorb_user_actions(cx);
        let Some(branch) = self.branch.as_mut() else {
            return false;
        };
        branch.stop = None;
        branch.end = Some(BranchEnd::Stopped);
        branch.restore_selected.clear();
        // Whatever has not come back is lost, and the cursor may be on what
        // happened to be listed first.
        let place = std::mem::take(&mut branch.place);
        self.state.update(cx, |state, _| {
            let delegate = state.delegate_mut();
            if let Some(name) = place.name.clone() {
                delegate.cursor_moved_from(name);
            }
            delegate.settle_marks(place, &OwnRemovals::default());
        });
        cx.notify();
        true
    }

    /// What did the user do since the last batch? Their own cursor and
    /// selection commands (flags the delegate sets), and anything that
    /// left the cursor entry or the selection different from what the
    /// last batch left, or scrolled away from the top: a reread then stops
    /// restoring that part, and an untouched view stops holding the top.
    fn absorb_user_actions(&mut self, cx: &mut Context<Self>) {
        let (now, top, (moved, selected)) = self.state.update(cx, |state, _| {
            let visible = state.visible_range().rows().clone();
            let delegate = state.delegate_mut();
            let now = Left {
                cursor: delegate.model().cursor().map(EntryId::index),
                on_parent: delegate.cursor_on_parent(),
                selection: delegate.model().selection_revision(),
            };
            (now, visible.start, delegate.take_user_touch())
        });
        let Some(branch) = self.branch.as_mut() else {
            return;
        };
        let (mut moved, mut selected) = (moved, selected);
        if let Some(left) = branch.left {
            moved |= left.cursor != now.cursor || left.on_parent != now.on_parent;
            selected |= left.selection != now.selection;
        }
        if moved {
            branch.place.forget_cursor();
            branch.pristine = false;
        }
        if selected {
            branch.restore_selected.clear();
            branch.place.forget_marks();
        }
        if top != 0 {
            branch.pristine = false;
        }
        branch.left = Some(now);
    }

    /// F2 in a branch view: the walk again, keeping what was selected and
    /// the cursor entry by name, with the entry's neighbours to fall back
    /// on (see the module documentation). A reread while an earlier one
    /// is still refilling (two jobs finishing close together) carries the
    /// earlier one's pending restore over -- the part of the selection and
    /// the cursor entry that had not come back yet -- unless the user has
    /// acted since.
    pub(super) fn reread_branch_view(&mut self, keep_selection: bool, cx: &mut Context<Self>) {
        // First, as in a plain folder: the cursor's entry may be one the
        // quick filter hides.
        self.exit_quick_search(cx);
        self.absorb_user_actions(cx);
        let pending = self.branch.as_mut().filter(|b| b.end.is_none()).map(|b| {
            (
                std::mem::take(&mut b.restore_selected),
                std::mem::take(&mut b.place),
                b.shown_since,
            )
        });
        let root = self.local_dir().map(Path::to_path_buf);
        let delegate = self.state.read(cx).delegate();
        let since = delegate.listed_since;
        let jobs = root.map(|root| OwnJobs::since(since, &root, self.state.entity_id(), cx));
        let mut selected = if keep_selection {
            delegate.selected_names()
        } else {
            HashSet::new()
        };
        // What the jobs removed is looked up when the walk is over.
        let renames = jobs.as_ref().map(OwnJobs::renames).unwrap_or_default();
        let mut place = delegate.keep_place(&renames);
        let mut shown_since = Some(since);
        if let Some((pending_selected, pending_place, pending_since)) = pending {
            if keep_selection {
                selected.extend(pending_selected);
            }
            if place.take_over(pending_place) {
                shown_since = pending_since;
            }
        }
        let restore = Restore {
            selected,
            place,
            shown_since,
        };
        self.start_branch_view(restore, cx);
        self.do_not_wait_for_own_removals(jobs, cx);
    }

    /// Marked files that the user's jobs took away do not come back in the
    /// view being read: no command waits for them.
    fn do_not_wait_for_own_removals(&mut self, jobs: Option<OwnJobs>, cx: &mut Context<Self>) {
        let waits = self.marks_to_come() > 0;
        let Some(jobs) = jobs.filter(|_| waits) else {
            return;
        };
        let generation = self.state.read(cx).delegate().nav_generation();
        let tokio = self.tokio_handle.clone();
        cx.spawn(async move |this, cx| {
            let own = jobs.removals(&tokio).await;
            let _ = this.update(cx, |this, cx| {
                let same = this.state.read(cx).delegate().nav_generation() == generation;
                if same && let Some(branch) = this.branch.as_mut() {
                    branch.restore_selected.retain(|name| !own.has(name));
                }
            });
        })
        .detach();
    }

    /// How many marked files a branch view that is being read again has not
    /// come to yet.
    pub(super) fn marks_to_come(&self) -> usize {
        let reading = self.branch.as_ref().filter(|b| b.end.is_none());
        reading.map_or(0, |b| b.restore_selected.len())
    }

    pub(super) fn start_branch_view(&mut self, restore: Restore, cx: &mut Context<Self>) {
        let Restore {
            selected: restore_selected,
            place,
            shown_since,
        } = restore;
        // What is walked, and through which filesystem: an archive's own
        // tree through the lease that keeps it open.
        let (root, tree) = match (self.location(), self.mount()) {
            (PanelLocation::Local(dir), _) => (local_vpath(dir), Tree::Disk),
            (PanelLocation::Virtual(at), Some(lease)) => {
                (Ok(at.clone()), Tree::Archive(lease.clone()))
            }
            // Still being opened.
            (PanelLocation::Virtual(_), None) => return,
        };
        self.cancel_dir_sizes(cx);
        self.exit_quick_search(cx);
        if self.view_mode == ViewMode::Tree {
            let back = self.list_mode;
            self.set_view_mode(back, cx);
        }
        // A reread with the cursor on ".." leaves it there, not on the
        // first file to arrive. The same when there were no files: ".." is
        // all there was to be on.
        let on_parent = self.is_branch_view() && place.name.is_none() && {
            let delegate = self.state.read(cx).delegate();
            let walked = self.branch.as_ref().is_some_and(|b| b.end.is_some());
            delegate.cursor_on_parent() || (walked && delegate.model().entries().is_empty())
        };
        // A walk still running for an earlier start stops here.
        self.branch = None;
        self.unlisted = None;
        self.fed = Some(FedListing {
            label: String::new(),
            kind: FedKind::Branch,
        });
        // A branch view is not the directory's own listing: no watch.
        self.restart_live_watch(cx);
        cx.emit(super::FileTableEvent::DirectoryChanged);
        let generation = self.state.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            let generation = delegate.bump_nav_generation();
            let sort = delegate.model().sort_options();
            let mut model = DirectoryModel::new();
            model.set_sort_options(sort);
            delegate.set_model(model);
            delegate.set_has_parent_row(true);
            if on_parent {
                delegate.move_cursor_to(0);
            }
            delegate.set_unchosen(place.unchosen());
            delegate.set_loading(false);
            state.scroll_to_row(0, cx);
            state.refresh(cx);
            cx.notify();
            generation
        });

        // What the user changes from here on is theirs to keep.
        let left = self.state.update(cx, |state, _| {
            let delegate = state.delegate_mut();
            delegate.take_user_touch();
            Left {
                cursor: delegate.model().cursor().map(EntryId::index),
                on_parent: delegate.cursor_on_parent(),
                selection: delegate.model().selection_revision(),
            }
        });
        let (stop_tx, stop_rx) = oneshot::channel();
        let (chunk_tx, mut chunk_rx) = mpsc::channel::<BranchChunk>(1);
        let summary = Arc::new(Mutex::new(None));
        let walked = Arc::new(AtomicU64::new(0));
        let skip_hidden = !self.branch_show_hidden;
        self.branch = Some(BranchWalk {
            stop: Some(stop_tx),
            files: 0,
            skips: Skips::default(),
            end: None,
            skip_hidden,
            max_entries: self.branch_max_entries.max(1),
            restore_selected,
            place,
            shown_since,
            pristine: true,
            left: Some(left),
            summary: summary.clone(),
            walked: walked.clone(),
        });
        let options = WalkOptions {
            fields: super::PANEL_FIELDS,
            batch: WALK_BATCH,
            include_dirs: false,
            skip_hidden,
            skip_unfinished: true,
            one_filesystem: !self.branch_cross_filesystems,
        };
        match root {
            Ok(vroot) => {
                self.tokio_handle.spawn(run_branch_walk(
                    tree, vroot, options, stop_rx, chunk_tx, summary, walked,
                ));
            }
            Err(err) => {
                tracing::warn!(target: "duet_ui::file_table", err = ?err.to_string(), "branch view not started");
                drop(chunk_tx);
                if let Some(branch) = self.branch.as_mut() {
                    branch.end = Some(BranchEnd::Failed);
                }
            }
        }
        cx.spawn(async move |this, cx| {
            while let Some(chunk) = chunk_rx.recv().await {
                let jobs = this.update(cx, |this, cx| this.branch_jobs(&chunk, cx));
                let own = match jobs {
                    Ok(Some((jobs, tokio))) => jobs.removals(&tokio).await,
                    _ => OwnRemovals::default(),
                };
                let applied = this
                    .update(cx, |this, cx| {
                        this.apply_branch_chunk(generation, chunk, &own, cx)
                    })
                    .unwrap_or(false);
                if !applied {
                    // Stale or over: dropping `chunk_rx` stops the coalescer.
                    return;
                }
            }
        })
        .detach();
    }

    /// Whether `chunk` is the last one the view takes: the walk is over, or
    /// the entries go past the cap. Reaching it exactly is not yet past it:
    /// the walk may be over with this chunk, which the next (empty, final)
    /// one says.
    fn is_last_chunk(&self, chunk: &BranchChunk) -> bool {
        chunk.done.is_some()
            || self.branch.as_ref().is_some_and(|branch| {
                let room = branch.max_entries.saturating_sub(branch.files);
                chunk.entries.len() as u64 > room
            })
    }

    /// The user's jobs to ask what they removed before `chunk`, if it is the
    /// last one and a reread's cursor or marks may be gone.
    fn branch_jobs(
        &self,
        chunk: &BranchChunk,
        cx: &Context<Self>,
    ) -> Option<(OwnJobs, tokio::runtime::Handle)> {
        let branch = self.branch.as_ref()?;
        let since = branch.shown_since?;
        let asks =
            !branch.place.is_nowhere() || self.state.read(cx).delegate().shows_replaced_files();
        if !self.is_last_chunk(chunk) || !asks {
            return None;
        }
        let jobs = OwnJobs::since(since, self.local_dir()?, self.state.entity_id(), cx);
        Some((jobs, self.tokio_handle.clone()))
    }

    /// Adds `chunk` to the branch view started as listing `generation`;
    /// `false` when that view is gone (left, or started again) or no
    /// longer takes entries (stopped).
    fn apply_branch_chunk(
        &mut self,
        generation: u64,
        mut chunk: BranchChunk,
        own: &OwnRemovals,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.state.read(cx).delegate().nav_generation() != generation {
            return false;
        }
        let Some(branch) = self.branch.as_mut() else {
            return false;
        };
        if branch.end.is_some() {
            return false;
        }
        self.absorb_user_actions(cx);
        let ending = self.is_last_chunk(&chunk);
        let Some(branch) = self.branch.as_mut() else {
            return false;
        };
        // The cap: what would go past it is not listed, and the walk stops.
        let room = branch.max_entries.saturating_sub(branch.files) as usize;
        let capped = chunk.entries.len() > room;
        chunk.entries.truncate(room);

        let restore_selected = std::mem::take(&mut branch.restore_selected);
        let restore_cursor = branch.place.name.clone();
        let restore_id = branch.place.id();
        let place = ending.then(|| std::mem::take(&mut branch.place));
        let pristine = branch.pristine;
        let entries = chunk.entries;
        let (cursor_placed, left) = self.state.update(cx, |state, cx| {
            let visible = state.visible_range().rows().clone();
            let delegate = state.delegate_mut();
            let cursor_before = delegate.display_row();
            let cursor_visible = cursor_before.is_some_and(|row| visible.contains(&row));
            let top_ix = delegate
                .model_row(visible.start)
                .and_then(|row| delegate.model().order().get(row).copied());
            let (start, top_model_row) = delegate.append_streamed(
                entries.iter().map(|e| (e.path.as_str(), &e.metadata)),
                top_ix.filter(|_| !visible.is_empty()),
            );
            // A reread's selection, as its entries come back.
            if !restore_selected.is_empty() {
                for (i, entry) in entries.iter().enumerate() {
                    if restore_selected.contains(key(entry).as_ref()) {
                        delegate.model_mut().select(EntryId::new(start + i as u32));
                    }
                }
            }
            // A reread's cursor entry, when it comes back -- or, once the
            // walk is over without it, its nearest surviving neighbour.
            let mut placed = None;
            let listed = |name: &str| entries.iter().any(|e| key(e) == name);
            if delegate.put_cursor_back_if(listed, own) {
                // Back where the user had left it.
                placed = delegate.cursor_key();
            } else if let Some(name) = restore_cursor.as_deref().filter(|name| listed(name))
                && delegate.put_cursor_on(name)
            {
                delegate.check_cursor(restore_id);
                placed = Some(name.to_string());
            }
            if let Some(mut place) = place {
                place.now(delegate);
                if placed.is_some() {
                    place.forget_cursor();
                }
                if place.name.is_some() {
                    delegate.put_back(place, own);
                    placed = delegate.cursor_key();
                } else {
                    delegate.settle_marks(place, own);
                }
                // The first batches came without knowing.
                delegate.accept_own_files(own);
            }
            let cursor_after = delegate.display_row();
            let parent = delegate.parent_offset();
            if placed.is_some() {
                if let Some(row) = cursor_after {
                    state.scroll_to_row(row, cx);
                }
            } else if pristine {
                // Untouched: the top of the list, the cursor on the first
                // file, however the list grew (or on ".." after a reread
                // from there).
                if !delegate.cursor_on_parent() {
                    delegate.set_display_cursor(Some(parent));
                }
                state
                    .vertical_scroll_handle
                    .scroll_to_item_strict(0, ScrollStrategy::Top);
            } else if cursor_visible
                && let (Some(before), Some(after)) = (cursor_before, cursor_after)
            {
                let offset = before - visible.start;
                let top = after.saturating_sub(offset);
                if top != visible.start {
                    state
                        .vertical_scroll_handle
                        .scroll_to_item_strict(top, ScrollStrategy::Top);
                }
            } else if let Some(row) = top_model_row.map(|row| row + parent)
                && row != visible.start
            {
                state
                    .vertical_scroll_handle
                    .scroll_to_item_strict(row, ScrollStrategy::Top);
            }
            cx.notify();
            let delegate = state.delegate();
            let left = Left {
                cursor: delegate.model().cursor().map(EntryId::index),
                on_parent: delegate.cursor_on_parent(),
                selection: delegate.model().selection_revision(),
            };
            (placed, left)
        });
        let Some(branch) = self.branch.as_mut() else {
            return false;
        };
        branch.left = Some(left);
        if !restore_selected.is_empty() {
            let mut rest = restore_selected;
            for entry in &entries {
                rest.remove(key(entry).as_ref());
            }
            branch.restore_selected = rest;
        }
        if cursor_placed.is_some() {
            // Placed for the user: from now on the cursor follows its entry.
            branch.pristine = false;
            branch.place.forget_cursor();
        }
        branch.files += entries.len() as u64;
        branch.skips.add(chunk.skips);
        if ending {
            branch.end = Some(match chunk.done {
                _ if capped => BranchEnd::Capped,
                Some(true) => BranchEnd::Finished,
                _ => BranchEnd::Failed,
            });
            branch.stop = None;
            branch.restore_selected = HashSet::new();
            let summary = *branch.summary.lock().unwrap_or_else(|p| p.into_inner());
            tracing::info!(
                target: "duet_ui::file_table",
                "branch view listed: {} files ({} walked), {summary:?}",
                branch.files,
                branch.walked.load(Ordering::Relaxed)
            );
        }
        cx.notify();
        !ending
    }

    /// The footer's word on the branch view: its progress while it
    /// streams in, how it ended if not in full, and the folders it did not
    /// list. One whole message per part, ready to become Fluent messages
    /// (T-9.1.14).
    pub(crate) fn branch_status_text(&self) -> Option<String> {
        let branch = self.branch.as_ref()?;
        let mut parts: Vec<String> = Vec::new();
        match branch.end {
            None => parts.push(match branch.files {
                1 => "Listing\u{2026} 1 file".to_string(),
                n => format!("Listing\u{2026} {n} files"),
            }),
            Some(BranchEnd::Failed) => {
                return Some("Cannot read this folder. Press Ctrl+B to go back.".to_string());
            }
            Some(BranchEnd::Stopped) => parts.push("Listing stopped. F2 lists again.".to_string()),
            Some(BranchEnd::Capped) => parts.push(format!(
                "Listing stopped at {} files (navigation.branch_view_max_entries)",
                branch.files
            )),
            Some(BranchEnd::Finished) => {}
        }
        let skips = branch.skips;
        match skips.unreadable {
            0 => {}
            1 => parts.push("1 folder could not be read; its files are not listed".to_string()),
            n => parts.push(format!(
                "{n} folders could not be read; their files are not listed"
            )),
        }
        match skips.other_filesystem {
            0 => {}
            1 => parts.push("1 mounted folder not entered".to_string()),
            n => parts.push(format!("{n} mounted folders not entered")),
        }
        match skips.loops {
            0 => {}
            1 => parts.push("1 folder not entered: already listed under another name".to_string()),
            n => parts.push(format!(
                "{n} folders not entered: already listed under another name"
            )),
        }
        match skips.undecodable {
            0 => {}
            1 => parts.push("1 folder not listed: its name is not valid UTF-8".to_string()),
            n => parts.push(format!(
                "{n} folders not listed: their names are not valid UTF-8"
            )),
        }
        (!parts.is_empty()).then(|| parts.join(" \u{b7} "))
    }

    /// Feeds `entries` to the branch view as if the walk had found them
    /// -- a deterministic stand-in for "more entries streamed in". `done`
    /// ends the listing like the walk's last batch.
    #[cfg(test)]
    pub(crate) fn feed_branch_entries_for_test(
        &mut self,
        entries: Vec<(String, duet_types::Metadata)>,
        done: bool,
        cx: &mut Context<Self>,
    ) {
        let generation = self.state.read(cx).delegate().nav_generation();
        // The real walk (of a small test tree) may be over already.
        if let Some(branch) = self.branch.as_mut() {
            branch.end = None;
        }
        let chunk = BranchChunk {
            entries: entries
                .into_iter()
                .map(|(path, metadata)| WalkEntry { path, metadata })
                .collect(),
            skips: Skips::default(),
            done: done.then_some(true),
        };
        self.apply_branch_chunk(generation, chunk, &OwnRemovals::default(), cx);
    }

    /// Whether the branch view's listing is over (any way).
    #[cfg(test)]
    pub(crate) fn branch_done(&self) -> bool {
        self.branch.as_ref().is_some_and(|b| b.end.is_some())
    }

    /// How many entries the walk has handed over so far, readable without
    /// running the UI's executor.
    #[cfg(test)]
    pub(crate) fn branch_walked_handle(&self) -> Option<Arc<AtomicU64>> {
        self.branch.as_ref().map(|b| b.walked.clone())
    }

    /// The length of the back history.
    #[cfg(test)]
    pub(crate) fn history_back_len_for_test(&self) -> usize {
        self.history_back.len()
    }

    /// The branch view walk's summary once the walk itself has returned
    /// -- also after the view was left (`cancelled`). A handle, so a test
    /// can keep watching after the view is gone.
    #[cfg(test)]
    pub(crate) fn branch_summary_slot(&self) -> Option<Arc<Mutex<Option<WalkSummary>>>> {
        self.branch.as_ref().map(|b| b.summary.clone())
    }

    /// How many selected names and which cursor name a reread still
    /// means to restore.
    #[cfg(test)]
    pub(crate) fn branch_restore_pending(&self) -> (usize, Option<String>) {
        self.branch.as_ref().map_or((0, None), |b| {
            (b.restore_selected.len(), b.place.name.clone())
        })
    }
}

/// Sends `chunk` unless the view stops first; `false` when the coalescer
/// should end.
async fn hand_over(
    stop: &mut oneshot::Receiver<()>,
    out: &mpsc::Sender<BranchChunk>,
    chunk: BranchChunk,
) -> bool {
    tokio::select! {
        _ = stop => false,
        sent = out.send(chunk) => sent.is_ok(),
    }
}

/// What a branch view walks.
enum Tree {
    Disk,
    Archive(MountLease),
}

/// Takes at most [`APPLY_CAP`] entries (and every skip count) off
/// `pending`.
fn cut(pending: &mut BranchChunk) -> BranchChunk {
    let take = pending.entries.len().min(APPLY_CAP);
    let rest = pending.entries.split_off(take);
    BranchChunk {
        entries: std::mem::replace(&mut pending.entries, rest),
        skips: std::mem::take(&mut pending.skips),
        done: None,
    }
}

/// The core-runtime side of a branch view: runs the walk and hands what
/// it finds to the table in batches (see the module documentation).
/// Returns when the walk is over and the last batch was taken, or as soon
/// as `stop`'s sender (the [`BranchWalk`]) or `out`'s receiver (the UI
/// task) is dropped -- which drops the walk's receiver and so stops the
/// walk too.
async fn run_branch_walk(
    tree: Tree,
    root: VPath,
    options: WalkOptions,
    mut stop: oneshot::Receiver<()>,
    out: mpsc::Sender<BranchChunk>,
    summary_slot: Arc<Mutex<Option<WalkSummary>>>,
    walked: Arc<AtomicU64>,
) {
    let (tx, mut rx) = mpsc::channel(WALK_QUEUE);
    let walker = tokio::spawn(async move {
        let fs: &dyn FileSystem = match &tree {
            Tree::Disk => &LocalFs,
            Tree::Archive(lease) => lease.fs().as_ref(),
        };
        let result = duet_vfs::walk::walk(fs, &root, options, tx).await;
        if let Ok(summary) = &result {
            *summary_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(*summary);
        }
        result
    });
    let mut pending = BranchChunk::default();
    let mut first_at: Option<tokio::time::Instant> = None;
    let mut last_sent: Option<tokio::time::Instant> = None;
    loop {
        let now = tokio::time::Instant::now();
        let gap_over = last_sent.is_none_or(|at| now >= at + APPLY_GAP);
        let due = first_at.map(|first| {
            let paced = first + APPLY_PACE;
            last_sent.map_or(paced, |at| paced.max(at + APPLY_GAP))
        });
        if (pending.entries.len() >= APPLY_CAP && gap_over) || due.is_some_and(|due| now >= due) {
            let chunk = cut(&mut pending);
            if pending.entries.is_empty() {
                first_at = None;
            }
            if !hand_over(&mut stop, &out, chunk).await {
                return;
            }
            last_sent = Some(tokio::time::Instant::now());
            continue;
        }
        let room = pending.entries.len() < APPLY_CAP;
        let wake = if room {
            due
        } else {
            last_sent.map(|at| at + APPLY_GAP)
        };
        tokio::select! {
            _ = &mut stop => return,
            event = rx.recv(), if room => match event {
                Some(WalkEvent::Entries(entries)) => {
                    walked.fetch_add(entries.len() as u64, Ordering::Relaxed);
                    first_at.get_or_insert_with(tokio::time::Instant::now);
                    pending.entries.extend(entries);
                }
                Some(WalkEvent::Skipped { reason, .. }) => {
                    first_at.get_or_insert_with(tokio::time::Instant::now);
                    pending.skips.count(reason);
                }
                None => break,
            },
            _ = tokio::time::sleep_until(wake.unwrap_or(now)), if wake.is_some() => {}
        }
    }
    let ok = match walker.await {
        Ok(Ok(_)) => true,
        Ok(Err(err)) => {
            tracing::warn!(target: "duet_ui::file_table", err = ?crate::archives::for_the_log(&err), "branch view walk failed");
            false
        }
        Err(_) => false,
    };
    // What is left, cut at the cap, the last one saying the walk is over.
    loop {
        let mut chunk = cut(&mut pending);
        let last = pending.entries.is_empty();
        if last {
            chunk.done = Some(ok);
        }
        if let Some(at) = last_sent {
            tokio::time::sleep_until(at + APPLY_GAP).await;
        }
        if !hand_over(&mut stop, &out, chunk).await || last {
            return;
        }
        last_sent = Some(tokio::time::Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use duet_index::{SortColumn, SortOptions};
    use duet_types::{EntryKind, Metadata};

    use super::super::FileTableDelegate;
    use super::*;

    fn file(size: u64) -> Metadata {
        let mut meta = Metadata::minimal(EntryKind::File);
        meta.size = size;
        meta
    }

    fn names(delegate: &FileTableDelegate) -> Vec<String> {
        delegate
            .row_text
            .iter()
            .map(|r| r.name.to_string())
            .collect()
    }

    fn streaming_delegate() -> FileTableDelegate {
        let mut model = DirectoryModel::new();
        model.set_sort_options(SortOptions::default());
        let mut delegate = FileTableDelegate::new(model);
        delegate.set_has_parent_row(true);
        delegate.set_loading(false);
        delegate
    }

    #[test]
    fn appended_rows_match_a_full_rebuild_and_keep_cursor_and_selection() {
        let mut delegate = streaming_delegate();
        let first: Vec<(String, Metadata)> = ["m/one.txt", "q.txt", "z/two.rs"]
            .iter()
            .enumerate()
            .map(|(i, n)| (n.to_string(), file(i as u64 * 10)))
            .collect();
        delegate.append_streamed(first.iter().map(|(n, m)| (n.as_str(), m)), None);
        assert_eq!(names(&delegate), ["m/one.txt", "q.txt", "z/two.rs"]);
        // Cursor on q.txt, z/two.rs selected, Shift range anchored on it.
        delegate.move_cursor_to(2);
        let selected = EntryId::new(2);
        delegate.model_mut().select(selected);
        delegate.range_anchor = Some(2);

        let more: Vec<(String, Metadata)> = ["a.txt", "n/x", "r/y", "zz"]
            .iter()
            .map(|n| (n.to_string(), file(1)))
            .collect();
        let (start, tracked) =
            delegate.append_streamed(more.iter().map(|(n, m)| (n.as_str(), m)), Some(1));
        assert_eq!(start, 3);
        let streamed = names(&delegate);
        assert_eq!(
            streamed,
            [
                "a.txt",
                "m/one.txt",
                "n/x",
                "q.txt",
                "r/y",
                "z/two.rs",
                "zz"
            ]
        );
        // The same as formatting every row afresh.
        delegate.cached_generation = u64::MAX;
        delegate.rebuild_row_text();
        assert_eq!(names(&delegate), streamed);
        assert_eq!(tracked, Some(3), "q.txt (id 1) moved to row 3");
        assert_eq!(delegate.cursor_entry_name().as_deref(), Some("q.txt"));
        assert_eq!(delegate.display_row(), Some(4));
        assert!(delegate.model().is_selected(selected));
        assert_eq!(delegate.model().selection().len(), 1);
        assert_eq!(delegate.range_anchor, Some(5));
        assert_eq!(delegate.entries_in_view(), (7, 0));
        assert_eq!(delegate.total_bytes_in_view(), 30 + 4);
    }

    /// Ctrl+F6 while streaming: what is there is re-sorted, and the next
    /// batch merges into the new order, row text included.
    #[test]
    fn a_sort_change_mid_stream_then_another_batch() {
        let mut delegate = streaming_delegate();
        let first = [
            ("b".to_string(), file(30)),
            ("a".to_string(), file(10)),
            ("c".to_string(), file(20)),
        ];
        delegate.append_streamed(first.iter().map(|(n, m)| (n.as_str(), m)), None);
        delegate.apply_sort(SortOptions {
            column: SortColumn::Size,
            ascending: false,
            ..SortOptions::default()
        });
        assert_eq!(names(&delegate), ["b", "c", "a"]);
        let more = [("d".to_string(), file(25)), ("e".to_string(), file(5))];
        delegate.append_streamed(more.iter().map(|(n, m)| (n.as_str(), m)), None);
        let streamed = names(&delegate);
        assert_eq!(streamed, ["b", "d", "c", "a", "e"]);
        delegate.cached_generation = u64::MAX;
        delegate.rebuild_row_text();
        assert_eq!(names(&delegate), streamed);
    }

    #[test]
    fn the_first_batch_puts_the_cursor_on_the_first_entry() {
        let mut delegate = streaming_delegate();
        assert_eq!(delegate.display_row(), None);
        let batch = [("b".to_string(), file(0)), ("a".to_string(), file(0))];
        delegate.append_streamed(batch.iter().map(|(n, m)| (n.as_str(), m)), None);
        assert_eq!(delegate.cursor_entry_name().as_deref(), Some("a"));
    }

    #[test]
    fn a_quick_filter_applies_to_streamed_entries() {
        let mut delegate = streaming_delegate();
        let batch = [
            ("x.rs".to_string(), file(0)),
            ("y.txt".to_string(), file(0)),
        ];
        delegate.append_streamed(batch.iter().map(|(n, m)| (n.as_str(), m)), None);
        delegate.quick_search = Some(super::super::QuickSearchState {
            mode: super::super::QuickSearchMode::Filter,
            query: "rs".into(),
            generation: 0,
            jump_match: None,
            filter_match_count: None,
            before: None,
        });
        delegate.apply_quick_search();
        let more = [
            ("a/b.rs".to_string(), file(0)),
            ("c.md".to_string(), file(0)),
        ];
        delegate.append_streamed(more.iter().map(|(n, m)| (n.as_str(), m)), None);
        assert_eq!(names(&delegate), ["a/b.rs", "x.rs"]);
        assert_eq!(
            delegate.quick_search.as_ref().unwrap().filter_match_count,
            Some(2)
        );
    }

    /// T-6.1.13's measured numbers: the UI thread's cost of taking a
    /// 200k-file branch view in batches, name-sorted, for two arrival
    /// orders -- a walk's (one folder's files after another's, which is
    /// what the walker sends) and a scattered one (every batch spread
    /// over the whole listing, the worst case for the merge) -- and two
    /// batch sizes. Printed with `--nocapture`; under `--release` a
    /// walk-ordered batch of the production size ([`APPLY_CAP`], 2048)
    /// must fit in a 120 Hz frame (8.3 ms).
    #[test]
    fn streaming_200k_files_costs_little_per_batch() {
        const N: usize = 200_000;
        let walk_order: Vec<(String, Metadata)> = (0..N)
            .map(|i| {
                // Folders in no particular order, and each folder's
                // files too, as `getdents` returns them.
                let (dir, f) = ((i / 500) * 263 % 400, (i % 500) * 307 % 500);
                (
                    format!("dir{:03}/sub{}/file_{f:04}.txt", dir, dir % 7),
                    file(i as u64),
                )
            })
            .collect();
        let scattered: Vec<(String, Metadata)> = (0..N)
            .map(|i| {
                (
                    format!(
                        "dir{:03}/sub{:02}/file_{:07}.txt",
                        (i * 7919) % 997,
                        i % 37,
                        (i * 104_729) % N
                    ),
                    file(i as u64),
                )
            })
            .collect();
        let mut production_worst = Duration::ZERO;
        for (label, entries) in [("walk order", &walk_order), ("scattered", &scattered)] {
            for batch in [2048, 4096] {
                let mut delegate = streaming_delegate();
                let mut worst = Duration::ZERO;
                let started = Instant::now();
                for chunk in entries.chunks(batch) {
                    let t = Instant::now();
                    delegate.append_streamed(chunk.iter().map(|(n, m)| (n.as_str(), m)), Some(0));
                    worst = worst.max(t.elapsed());
                }
                let total = started.elapsed();
                assert_eq!(delegate.model().order().len(), N);
                assert_eq!(delegate.row_text.len(), N);
                println!(
                    "branch view, 200k files, {label}, {batch}-entry batches: total {total:?}, \
                     worst batch {worst:?}"
                );
                if label == "walk order" && batch == 2048 {
                    production_worst = worst;
                    let t = Instant::now();
                    delegate.apply_sort(SortOptions {
                        column: SortColumn::Size,
                        ..SortOptions::default()
                    });
                    println!("re-sorting all 200k by size: {:?}", t.elapsed());
                }
            }
        }
        if !cfg!(debug_assertions) {
            assert!(
                production_worst < Duration::from_micros(8300),
                "a batch took {production_worst:?}, more than a 120 Hz frame"
            );
        }
    }
}
