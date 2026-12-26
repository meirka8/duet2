//! [`DirectoryModel`]: the per-tab panel model (design.md §9.2).

use std::cell::Cell;
use std::collections::HashMap;

use duet_types::{EntryId, EntryKind, Metadata};
use roaring::RoaringBitmap;

use crate::diff::DirDiffBatch;
use crate::entry_store::EntryStore;
use crate::filter::FilterSpec;
use crate::sort::{self, SortKeys, SortOptions, Sorter};

pub use crate::sort::SortColumn;

/// Cheap-to-read summary of the current selection (T-3.2.4's AC). Every
/// field is maintained incrementally by [`DirectoryModel`]'s selection
/// methods, so reading this is an `O(1)` struct copy, never a scan over
/// the selected set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SelectionStats {
    /// Selected entries of every kind, directories included.
    pub count: u64,
    /// How many of `count` are directories (FR-SEL-05's footer counts
    /// files and directories separately, as TC does).
    pub dirs: u64,
    /// Summed size of the selected entries. A directory counts only once
    /// its recursive size has been computed ([`DirectoryModel::set_dir_size`],
    /// Space -- FR-SEL-02), as TC counts it: its stored size is its inode's,
    /// not its contents', so until then it adds nothing -- the same rule the
    /// panel's "of y bytes" total follows.
    pub total_bytes: u64,
}

impl SelectionStats {
    /// Selected entries that are not directories.
    pub fn files(&self) -> u64 {
        self.count - self.dirs
    }
}

/// See [`DirectoryModel::visible_names`]: what a worker thread needs to
/// match names without touching the model.
#[derive(Debug, Clone)]
pub struct VisibleNames {
    generation: u64,
    ids: Vec<u32>,
    is_dir: Vec<bool>,
    ends: Vec<usize>,
    bytes: Vec<u8>,
}

impl VisibleNames {
    /// The model's [`DirectoryModel::generation`] when this was taken.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// The ids, ascending, of the entries whose `(name, is_directory)`
    /// satisfies `pred` -- ready for [`DirectoryModel::set_selected_ids`].
    /// Ascending without a sort: the snapshot is taken in id order.
    pub fn matching_ids(&self, mut pred: impl FnMut(&[u8], bool) -> bool) -> Vec<u32> {
        let mut start = 0;
        let mut ids = Vec::new();
        for (i, &end) in self.ends.iter().enumerate() {
            if pred(&self.bytes[start..end], self.is_dir[i]) {
                ids.push(self.ids[i]);
            }
            start = end;
        }
        ids
    }
}

/// The panel model a single tab owns (design.md §9.2):
///
/// ```text
/// DirectoryModel {
///     entries:    EntryStore,      // struct-of-arrays, see EntryStore
///     order:      Vec<u32>,        // sorted+filtered indices -- what the table renders
///     selection:  RoaringBitmap,   // by stable EntryId
///     cursor:     EntryId,
///     generation: u64,             // bumped on every mutation; drives cheap diffing
/// }
/// ```
///
/// One deviation from that sketch: `cursor` is `Option<EntryId>`, not a
/// bare `EntryId`. `EntryId` has no reserved sentinel value that safely
/// means "no cursor" (unlike, say, `u32::MAX` being an obviously-invalid
/// array index, `EntryId(u32::MAX)` is a syntactically valid id an
/// `EntryStore` could legitimately assign at exactly 2^32 entries), and an
/// empty directory is a real, common state (freshly created folder, fully
/// filtered view) that has no entry to point the cursor at. Modeling that
/// as `None` is more honest than picking a magic in-band value and hoping
/// nothing ever collides with it.
///
/// A second deviation, added by T-3.2.2/T-3.2.3: `order` is not stored
/// directly as sketched above. It is derived from `full_order` (every live
/// entry, sorted) by applying the active filter (T-3.2.3). Splitting the
/// two is what lets a filter change recompute `order` (an `O(n)` scan)
/// without re-sorting, and a sort change reuse the same filter without
/// re-deriving it from scratch -- see `sort.rs`'s module doc comment and
/// `filter.rs`'s (T-3.2.3) for the full reasoning.
pub struct DirectoryModel {
    entries: EntryStore,
    sorter: Sorter,
    sort_options: SortOptions,
    /// Precomputed per-column sort keys for `entries`, built for
    /// `sort_options.column`. `None` only before the first sort (a freshly
    /// populated, never-sorted model shows push order via `full_order`
    /// falling back to identity -- see `resort`'s doc comment).
    sort_keys: Option<SortKeys>,
    /// Every live (non-tombstoned) entry, in the active sort order,
    /// filter-independent. T-3.2.3's filtering derives `order` from this
    /// without touching `sort_keys` or re-sorting.
    full_order: Vec<u32>,
    /// The active filter (T-3.2.3), or `None` for "everything visible"
    /// (equivalent to `FilterSpec { show_hidden: true, .. }` but avoids
    /// allocating/evaluating a no-op filter on the hot path).
    filter: Option<FilterSpec>,
    /// Indices into `entries` (equivalently, `EntryId::index()` values),
    /// in the current sorted-and-filtered display order. This is what the
    /// virtualized table renders through; row `r` on screen is
    /// `entries.name(EntryId::new(order[r]))`.
    order: Vec<u32>,
    /// How many of `order` the filter is about ([`FilterSpec::is_about`]).
    found: usize,
    /// Selected entries, keyed by stable `EntryId` rather than display
    /// position, so a re-sort or a filter change doesn't perturb the
    /// selected set (T-3.2.4's AC). `RoaringBitmap` over `EntryId::index()`
    /// values: compressed, so a large contiguous or sparse selection (a
    /// shift-click range, "select all") costs far less than one bit per
    /// live entry.
    selection: RoaringBitmap,
    /// Sum of `entries.size(id)` for every non-directory `id` in
    /// `selection`, plus the computed size (`dir_sizes`) of every selected
    /// directory that has one (see [`SelectionStats::total_bytes`]), maintained
    /// incrementally by every method that mutates `selection` (never
    /// recomputed by scanning the whole selection). This is what makes
    /// [`Self::selection_stats`] an `O(1)` read regardless of selection
    /// size -- T-3.2.4's AC ("selection statistics... update in <= 5ms
    /// after a selection change") is trivial once the running total is
    /// already right there instead of needing a fresh reduction over
    /// (potentially) 500k+ ids on every call.
    selected_bytes: u64,
    /// How many ids in `selection` are directories, maintained alongside
    /// `selected_bytes`.
    selected_dirs: u64,
    /// Recursive sizes computed for directories in this listing
    /// (FR-SEL-02, Space), keyed by `EntryId::index()`. Sparse: only the
    /// directories the user asked about. A fresh listing starts empty.
    dir_sizes: HashMap<u32, u64>,
    cursor: Option<EntryId>,
    /// Bumped whenever the selection changes -- what lets a caller tell
    /// that someone else (the user) changed it since it last looked.
    selection_revision: u64,
    /// [`Self::selected_out_of_view`]'s last answer, with the `generation`
    /// and `selection_revision` it was for.
    out_of_view: Cell<Option<(u64, u64, u64)>>,
    /// Bumped on every mutation (population, sort, filter, watch-driven
    /// update). Cheap diffing and stale-batch detection (see
    /// `DirDiffBatch`) both hinge on this monotonically increasing.
    generation: u64,
}

impl DirectoryModel {
    /// An empty model at generation 0, ready to receive streamed
    /// population (design.md §9.2's chunked `read_dir` application).
    pub fn new() -> Self {
        DirectoryModel {
            entries: EntryStore::new(),
            sorter: Sorter::new(),
            sort_options: SortOptions::default(),
            sort_keys: None,
            full_order: Vec::new(),
            filter: None,
            order: Vec::new(),
            found: 0,
            selection: RoaringBitmap::new(),
            selected_bytes: 0,
            selected_dirs: 0,
            dir_sizes: HashMap::new(),
            cursor: None,
            selection_revision: 0,
            out_of_view: Cell::new(None),
            generation: 0,
        }
    }

    pub fn entries(&self) -> &EntryStore {
        &self.entries
    }

    /// Mutable access to the underlying store, for population/watch-driven
    /// updates. Callers that push/remove entries through this must call
    /// [`Self::sort_by`] (or a future incremental-update path) afterward to
    /// bring `order`/`full_order` back in sync -- this method does not do
    /// so implicitly, since a caller streaming many chunks in (design.md
    /// §9.2's "one flush per frame, max") wants to batch several pushes
    /// before paying for one resort, not resort after every single push.
    pub fn entries_mut(&mut self) -> &mut EntryStore {
        &mut self.entries
    }

    /// The current sorted-and-filtered render order. Length is the
    /// *visible* entry count, which may be less than `entries.len()`
    /// (tombstoned or filtered-out entries are excluded).
    pub fn order(&self) -> &[u32] {
        &self.order
    }

    /// Every live entry in sort order, ignoring the active filter --
    /// exposed mainly so tests (and any future "clear filter" UI path) can
    /// observe that filtering never perturbs it.
    pub fn full_order(&self) -> &[u32] {
        &self.full_order
    }

    pub fn filter(&self) -> Option<&FilterSpec> {
        self.filter.as_ref()
    }

    pub fn selection(&self) -> &RoaringBitmap {
        &self.selection
    }

    /// `O(1)`: count and total byte size of the current selection. See
    /// `selected_bytes`'s field doc comment for why this never scans.
    pub fn selection_stats(&self) -> SelectionStats {
        SelectionStats {
            count: self.selection.len(),
            dirs: self.selected_dirs,
            total_bytes: self.selected_bytes,
        }
    }

    /// How many selected entries the filter hides. `O(1)` without a filter
    /// and as long as nothing changes, so that every frame may ask.
    pub fn selected_out_of_view(&self) -> u64 {
        if self.selection.is_empty() || self.order.len() == self.full_order.len() {
            return 0;
        }
        let now = (self.generation, self.selection_revision);
        if let Some((generation, revision, hidden)) = self.out_of_view.get()
            && (generation, revision) == now
        {
            return hidden;
        }
        let shown = self.order.iter().filter(|&&ix| self.selection.contains(ix));
        let hidden = self.selection.len() - shown.count() as u64;
        self.out_of_view.set(Some((now.0, now.1, hidden)));
        hidden
    }

    /// Changes whenever the selection does (any select, deselect or
    /// clear that changed something).
    pub fn selection_revision(&self) -> u64 {
        self.selection_revision
    }

    pub fn is_selected(&self, id: EntryId) -> bool {
        self.selection.contains(id.index())
    }

    /// Adds `id` to the selection. A no-op (including for `selected_bytes`)
    /// if `id` was already selected.
    pub fn select(&mut self, id: EntryId) {
        if self.selection.insert(id.index()) {
            self.count_in(id);
        }
    }

    /// Removes `id` from the selection. A no-op if it wasn't selected.
    pub fn deselect(&mut self, id: EntryId) {
        if self.selection.remove(id.index()) {
            self.count_out(id);
        }
    }

    fn count_in(&mut self, id: EntryId) {
        self.selection_revision += 1;
        if self.entries.kind(id) == EntryKind::Directory {
            self.selected_dirs += 1;
            self.selected_bytes += self.dir_size(id).unwrap_or(0);
        } else {
            self.selected_bytes += self.entries.size(id);
        }
    }

    fn count_out(&mut self, id: EntryId) {
        self.selection_revision += 1;
        if self.entries.kind(id) == EntryKind::Directory {
            self.selected_dirs -= 1;
            self.selected_bytes -= self.dir_size(id).unwrap_or(0);
        } else {
            self.selected_bytes -= self.entries.size(id);
        }
    }

    pub fn toggle_selection(&mut self, id: EntryId) {
        if self.is_selected(id) {
            self.deselect(id);
        } else {
            self.select(id);
        }
    }

    /// Selects every id in `ids` (e.g. a shift-click range, or "select
    /// all" passing `self.order().iter().copied().map(EntryId::new)`).
    /// `O(k)` in the number of ids given, same as `k` individual `select`
    /// calls but without `k` separate method-call overheads.
    pub fn select_many(&mut self, ids: impl IntoIterator<Item = EntryId>) {
        for id in ids {
            self.select(id);
        }
    }

    /// Selects (`select == true`) or deselects every *visible* entry
    /// (`order()`) for which `pred` holds, and returns how many entries
    /// changed state. Runs on the caller's thread; for a whole-listing
    /// match that must not block the UI (select by mask on a 1M-entry
    /// listing), take a [`Self::visible_names`] snapshot, match it on a
    /// worker and hand the result to [`Self::set_selected_ids`].
    pub fn set_selected_where(
        &mut self,
        select: bool,
        mut pred: impl FnMut(&EntryStore, EntryId) -> bool,
    ) -> u64 {
        let mut ids: Vec<u32> = self
            .order
            .iter()
            .copied()
            .filter(|&ix| pred(&self.entries, EntryId::new(ix)))
            .collect();
        ids.sort_unstable();
        self.set_selected_ids(select, &ids)
    }

    /// Selects or deselects `ids` and returns how many changed state.
    /// `ids` should be ascending: `RoaringBitmap` takes ascending ids
    /// several times faster than scattered ones
    /// (`benches/benches/mask_select.rs`). Ids no longer live (the
    /// listing changed since they were computed) are skipped; callers that
    /// matched against a snapshot should still compare
    /// [`VisibleNames::generation`] with [`Self::generation`] first, since
    /// a re-sort or filter can change what is visible.
    pub fn set_selected_ids(&mut self, select: bool, ids: &[u32]) -> u64 {
        let mut changed = 0;
        for &ix in ids {
            if ix as usize >= self.entries.len() {
                continue;
            }
            let id = EntryId::new(ix);
            if self.entries.is_tombstoned(id) {
                continue;
            }
            if select {
                if self.selection.insert(ix) {
                    changed += 1;
                    self.count_in(id);
                }
            } else if self.selection.remove(ix) {
                changed += 1;
                self.count_out(id);
            }
        }
        changed
    }

    /// An owned copy of the visible entries' names and kinds, to match
    /// against off the UI thread: one contiguous byte buffer plus an end
    /// offset per entry. Walked in id order, which is the order the names
    /// sit in the arena, rather than display order: a 1M-entry listing
    /// copies in a fraction of the time a display-order walk takes
    /// (`benches/benches/mask_select.rs`, `snapshot`), and the matches
    /// come out ascending, as [`Self::set_selected_ids`] wants them.
    pub fn visible_names(&self) -> VisibleNames {
        let total = self.entries.len();
        let mut visible = vec![false; total];
        for &ix in &self.order {
            visible[ix as usize] = true;
        }
        let len = self.order.len();
        let mut snapshot = VisibleNames {
            generation: self.generation,
            ids: Vec::with_capacity(len),
            is_dir: Vec::with_capacity(len),
            ends: Vec::with_capacity(len),
            bytes: Vec::with_capacity(len * 16),
        };
        for (ix, _) in visible.iter().enumerate().filter(|(_, v)| **v) {
            let id = EntryId::new(ix as u32);
            snapshot.ids.push(ix as u32);
            snapshot
                .is_dir
                .push(self.entries.kind(id) == EntryKind::Directory);
            snapshot
                .bytes
                .extend_from_slice(self.entries.name(id).as_bytes());
            snapshot.ends.push(snapshot.bytes.len());
        }
        snapshot
    }

    /// The recursive size computed for directory `id`, if one has been
    /// ([`Self::set_dir_size`]).
    pub fn dir_size(&self, id: EntryId) -> Option<u64> {
        self.dir_sizes.get(&id.index()).copied()
    }

    /// Every computed directory size, in no particular order -- what a
    /// live refresh (T-3.2.5) carries over to the fresh listing.
    pub fn dir_sizes(&self) -> impl Iterator<Item = (EntryId, u64)> + '_ {
        self.dir_sizes
            .iter()
            .map(|(&ix, &size)| (EntryId::new(ix), size))
    }

    /// Records directory `id`'s computed recursive size (FR-SEL-02), and
    /// keeps the selection's byte total right if `id` is selected. A no-op
    /// for an entry that is not a live directory. Like the selection
    /// methods it does not bump `generation` or re-sort, so a caller
    /// showing cached row text can patch the one row; while sorted by
    /// Size, the caller re-sorts ([`Self::sort_by`]) to move it into
    /// place.
    pub fn set_dir_size(&mut self, id: EntryId, size: u64) {
        if id.index() as usize >= self.entries.len()
            || self.entries.is_tombstoned(id)
            || self.entries.kind(id) != EntryKind::Directory
        {
            return;
        }
        let old = self.dir_sizes.insert(id.index(), size).unwrap_or(0);
        if self.is_selected(id) {
            self.selected_bytes = self.selected_bytes - old + size;
        }
    }

    pub fn clear_selection(&mut self) {
        if !self.selection.is_empty() {
            self.selection_revision += 1;
        }
        self.selection.clear();
        self.selected_bytes = 0;
        self.selected_dirs = 0;
    }

    pub fn cursor(&self) -> Option<EntryId> {
        self.cursor
    }

    /// Moves the cursor to `id` directly, or clears it (`None`). This
    /// method has no opinion about display/row position -- like
    /// `select`/`deselect`, it operates purely on the stable `EntryId`; a
    /// caller that thinks in terms of rows (T-4.2.2's keyboard movement)
    /// translates through `order()` itself. Doesn't bump `generation`,
    /// same as every other selection method -- see `selected_bytes`'s doc
    /// comment for why cursor/selection changes are cheap, non-generation
    /// events distinct from population/sort/filter.
    pub fn set_cursor(&mut self, id: Option<EntryId>) {
        self.cursor = id;
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn sort_options(&self) -> SortOptions {
        self.sort_options
    }

    /// Read access to the currently visible names in display order, keyed
    /// by their stable id -- what FR-NAV-13's quick-search regime scores
    /// against on every keystroke (design.md §9.2: "Scoring reuses a
    /// fuzzy-subsequence matcher... run over the current `order` slice's
    /// visible names"). Quick-search's own state (query buffer,
    /// last-keystroke timestamp, active flag) is transient tab/UI state,
    /// not part of this model -- this method is the entire surface
    /// `DirectoryModel` needs to expose for it.
    pub fn ordered_names(&self) -> impl Iterator<Item = (EntryId, &str)> + '_ {
        self.order.iter().map(|&ix| {
            let id = EntryId::new(ix);
            (id, self.entries.name(id))
        })
    }

    /// Re-sorts (and re-applies the active filter to) `order` by the given
    /// column. T-3.2.2's AC: locale-aware collation with a natural-numeric
    /// mode and a directories-first grouping (see `sort.rs`), driven by
    /// precomputed per-column keys so the comparator never re-derives a
    /// collation key or re-reads a raw name mid-sort.
    pub fn sort_by(&mut self, column: SortColumn, ascending: bool) {
        self.sort_options.column = column;
        self.sort_options.ascending = ascending;
        self.resort();
    }

    /// Toggles the directories-first grouping policy (design.md §9.2:
    /// "directories-first policy" -- T-3.2.2's AC calls this out as
    /// "configurable" explicitly) and re-sorts to apply it.
    pub fn set_dirs_first(&mut self, dirs_first: bool) {
        self.sort_options.dirs_first = dirs_first;
        self.resort();
    }

    /// Replaces the whole sort configuration (column, direction,
    /// directories-first, natural, case sensitivity) and re-sorts once.
    /// FR-NAV-06: how a table applies `settings.toml`'s sort settings
    /// together with the tab's own column and direction.
    pub fn set_sort_options(&mut self, options: SortOptions) {
        self.sort_options = options;
        self.resort();
    }

    /// Recomputes `sort_keys`/`full_order`/`order` from scratch for the
    /// current `sort_options`. `O(n)` key generation (parallelized across
    /// the name column, see `Sorter::build_keys`) plus an `O(n log n)`
    /// stable sort over the precomputed keys, then one `O(n)` filter scan
    /// (`apply_filter`) to derive `order` -- the expensive parts (key
    /// generation, sorting) never re-run just because the filter changes;
    /// see [`Self::set_filter`].
    fn resort(&mut self) {
        // Natural ordering and case sensitivity live in the collator, so a
        // change to either needs a new one (built once per change, not per
        // sort).
        if !self.sorter.matches(self.sort_options) {
            self.sorter = Sorter::for_options(self.sort_options);
        }
        let mut keys = self
            .sorter
            .build_keys(&self.entries, self.sort_options.column);
        // Sorting by Size orders a directory by its computed size, once
        // Space has computed one (FR-SEL-02), as TC does.
        if self.sort_options.column == SortColumn::Size {
            for (&ix, &size) in &self.dir_sizes {
                keys.override_size(ix, size);
            }
        }
        let mut full_order: Vec<u32> = (0..self.entries.len() as u32)
            .filter(|&ix| !self.entries.is_tombstoned(EntryId::new(ix)))
            .collect();
        sort::sort_order(&mut full_order, &keys, &self.entries, self.sort_options);

        self.full_order = full_order;
        self.sort_keys = Some(keys);
        self.apply_filter();
        self.prune_selection_to_live();
        self.generation += 1;
    }

    /// T-6.1.13: appends `batch` to the listing and merges it into the
    /// current order -- the new entries' keys built and sorted on their
    /// own, then one `O(n)` merge pass over `full_order` (and `order`,
    /// through the active filter) -- instead of re-sorting the whole
    /// listing per batch, which is what keeps a 200k-entry branch view
    /// cheap to stream in. The entries already listed keep their relative
    /// order, ids, selection and cursor. Returns the id of the first new
    /// entry (every id from it on is new). A model never sorted yet is
    /// sorted in full instead.
    pub fn extend_sorted<'a>(
        &mut self,
        batch: impl IntoIterator<Item = (&'a str, &'a Metadata)>,
    ) -> u32 {
        let start = self.entries.len() as u32;
        for (name, metadata) in batch {
            self.entries.push(name, metadata);
        }
        let end = self.entries.len() as u32;
        if start == end {
            return start;
        }
        let Some(mut keys) = self.sort_keys.take() else {
            self.resort();
            return start;
        };
        let options = self.sort_options;
        self.sorter
            .extend_keys(&mut keys, &self.entries, options.column);
        let mut fresh: Vec<u32> = (start..end).collect();
        sort::sort_order(&mut fresh, &keys, &self.entries, options);
        let cmp = |a: u32, b: u32| sort::compare(a, b, &keys, &self.entries, options);
        self.full_order = merge_sorted(&self.full_order, &fresh, cmp);
        match &self.filter {
            None => {
                self.order = self.full_order.clone();
                self.found = self.order.len();
            }
            Some(spec) => {
                let (visible, found) = shown_by(spec, &self.entries, &fresh);
                self.order = merge_sorted(&self.order, &visible, cmp);
                self.found += found;
            }
        }
        self.sort_keys = Some(keys);
        self.generation += 1;
        start
    }

    /// Drops any selected id that has since been tombstoned (e.g. a watch-
    /// driven delete, once T-3.2.7 wires diffs through here), keeping
    /// `selected_bytes` from silently drifting away from the truth. `O(k)`
    /// in selection size (`RoaringBitmap` iteration), not `O(n)` in entry
    /// count -- a resort already touches every live entry once for the
    /// sort itself, but selection is typically far smaller than the full
    /// listing, so scanning *it* instead is the cheaper direction.
    fn prune_selection_to_live(&mut self) {
        let stale: Vec<u32> = self
            .selection
            .iter()
            .filter(|&ix| self.entries.is_tombstoned(EntryId::new(ix)))
            .collect();
        for ix in stale {
            self.deselect(EntryId::new(ix));
        }
    }

    /// Replaces the active filter and re-derives `order` from the
    /// already-sorted `full_order` with a single `O(n)` scan through
    /// [`FilterSpec::matches`]. Does **not** touch `sort_keys`/`full_order`
    /// or call `Sorter::build_keys`/`sort::sort_order` -- T-3.2.3's AC:
    /// changing the filter must not force a re-sort.
    pub fn set_filter(&mut self, filter: Option<FilterSpec>) {
        self.filter = filter;
        self.apply_filter();
        self.generation += 1;
    }

    /// Scans `full_order` through the active filter (or passes everything
    /// through, if `self.filter` is `None`). Pulled out as its own method
    /// so both `resort` (sort changed, filter reapplied) and `set_filter`
    /// (filter changed, sort reused) share one implementation of "what does
    /// visible mean right now" rather than two copies that could drift.
    fn apply_filter(&mut self) {
        (self.order, self.found) = match &self.filter {
            None => (self.full_order.clone(), self.full_order.len()),
            Some(spec) => shown_by(spec, &self.entries, &self.full_order),
        };
    }

    /// How many of the entries shown the filter found: a folder is shown
    /// whatever its name, and counts only if that matches. Counted in the
    /// pass that filters.
    pub fn found_by_filter(&self) -> usize {
        self.found
    }

    /// Applies a diff batch produced elsewhere (e.g. by the T-3.2.7
    /// diffing algorithm reacting to a watch event) to this model:
    /// mutates `entries`/`order`, advances `generation` to
    /// `batch.generation_to`, and leaves `selection`/`cursor` referring to
    /// the same `EntryId`s they did before (ids are stable within a
    /// generation by construction; only a `Reset` batch may invalidate
    /// them).
    ///
    /// Unimplemented: applying `Insert`/`Reorder` correctly requires the
    /// same sort-key machinery as `sort_by` (an inserted entry's `order`
    /// position depends on the active sort), which is Phase 3 scope.
    pub fn apply_diff(&mut self, _batch: &DirDiffBatch) {
        todo!("apply a computed diff batch to entries/order/generation")
    }

    /// Computes the minimal `DirDiffBatch` needed to bring an observer
    /// from this model's current generation to its state after `mutate`
    /// runs. This is the diffing algorithm itself (T-3.2.7's actual AC:
    /// "a 1-entry change produces a 1-entry diff, not a reset; property
    /// test over random mutation sequences") -- out of scope for T-2.5.1,
    /// which owes the `DirEntryDiff`/`DirDiffBatch` shapes this will
    /// eventually return.
    pub fn mutate_and_diff(&mut self, _mutate: impl FnOnce(&mut EntryStore)) -> DirDiffBatch {
        todo!("minimal-diff computation over an arbitrary mutation")
    }
}

impl Default for DirectoryModel {
    fn default() -> Self {
        Self::new()
    }
}

/// Those of `entries`' `order` that `spec` shows, and how many of them it is
/// about.
fn shown_by(spec: &FilterSpec, entries: &EntryStore, order: &[u32]) -> (Vec<u32>, usize) {
    let mut found = 0;
    let shows = |ix: &u32| {
        let id = EntryId::new(*ix);
        let name = entries.name(id);
        let (hidden, kind) = (entries.flags(id).hidden(), entries.kind(id));
        let shown = spec.matches(name, hidden, kind);
        if shown && (!kind.is_dir() || spec.is_about(name)) {
            found += 1;
        }
        shown
    };
    let shown = order.iter().copied().filter(shows).collect();
    (shown, found)
}

/// Merges two runs sorted by `cmp` into one; on ties `old`'s entries come
/// first. Each of `fresh`'s entries finds its place in what is left of
/// `old` by galloping (exponential, then binary search) from where the
/// previous one went, so the cost is at most `O(k log n)` comparisons
/// for `k` fresh entries -- far fewer when they cluster, as a walk's
/// batch does (one folder's files sort next to each other) -- plus one
/// `O(n)` copy. A comparison (collation keys in separate allocations) is
/// far dearer than copying an index.
fn merge_sorted(
    old: &[u32],
    fresh: &[u32],
    mut cmp: impl FnMut(u32, u32) -> std::cmp::Ordering,
) -> Vec<u32> {
    use std::cmp::Ordering;
    let mut out = Vec::with_capacity(old.len() + fresh.len());
    let mut i = 0;
    for &f in fresh {
        let rest = &old[i..];
        // `f` goes before the first old entry it is less than.
        let mut before = |o: u32| cmp(f, o) == Ordering::Less;
        let mut hi = 1;
        while hi <= rest.len() && !before(rest[hi - 1]) {
            hi *= 2;
        }
        let lo = hi / 2;
        let hi = hi.min(rest.len());
        let step = lo + rest[lo..hi].partition_point(|&o| !before(o));
        out.extend_from_slice(&rest[..step]);
        out.push(f);
        i += step;
    }
    out.extend_from_slice(&old[i..]);
    out
}

#[cfg(test)]
mod tests {
    use duet_types::{EntryKind, Metadata};

    use super::*;

    /// Deterministic pseudo-random entries for the merge tests.
    fn streamed(n: usize, seed: u64) -> Vec<(String, Metadata)> {
        let mut x = seed;
        (0..n)
            .map(|i| {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let kind = if x.is_multiple_of(7) {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                };
                let mut meta = Metadata::minimal(kind);
                meta.size = (x >> 20) % 50;
                meta.mode = Some(0o600 | ((((x >> 44) % 4) as u32) * 0o011));
                meta.modified = Some(duet_types::Timestamp {
                    secs: ((x >> 30) % 9) as i64,
                    nanos: 0,
                });
                let ext = ["rs", "txt", "", "md"][(x >> 40) as usize % 4];
                let name = if ext.is_empty() {
                    format!("d{}/f{}", (x >> 8) % 13, i)
                } else {
                    format!("d{}/F{}.{ext}", (x >> 8) % 13, (x >> 12) % 997)
                };
                // Names stay unique: the index makes them so.
                (format!("{name}_{i}"), meta)
            })
            .collect()
    }

    fn sorted_in_one_go(entries: &[(String, Metadata)], options: SortOptions) -> Vec<String> {
        let mut model = DirectoryModel::new();
        for (name, meta) in entries {
            model.entries_mut().push(name, meta);
        }
        model.set_sort_options(options);
        model.ordered_names().map(|(_, n)| n.to_string()).collect()
    }

    #[test]
    fn extend_sorted_matches_a_full_sort_for_every_column() {
        let entries = streamed(700, 42);
        for column in [
            SortColumn::Name,
            SortColumn::Extension,
            SortColumn::Size,
            SortColumn::Modified,
            SortColumn::Kind,
            SortColumn::Attributes,
            SortColumn::Unsorted,
        ] {
            for ascending in [true, false] {
                for (natural, case_sensitive, dirs_first) in [
                    (true, false, true),
                    (false, true, false),
                    (true, true, false),
                    (false, false, true),
                ] {
                    let options = SortOptions {
                        column,
                        ascending,
                        natural,
                        case_sensitive,
                        dirs_first,
                    };
                    let mut model = DirectoryModel::new();
                    model.set_sort_options(options);
                    for chunk in entries.chunks(97) {
                        model.extend_sorted(chunk.iter().map(|(n, m)| (n.as_str(), m)));
                    }
                    let streamed: Vec<String> =
                        model.ordered_names().map(|(_, n)| n.to_string()).collect();
                    assert_eq!(streamed, sorted_in_one_go(&entries, options), "{options:?}");
                }
            }
        }
    }

    /// A sort change part-way through (the user pressing Ctrl+F6 while a
    /// branch view streams in): later batches merge into the new order.
    #[test]
    fn extend_sorted_after_a_sort_change_merges_into_the_new_order() {
        let entries = streamed(500, 3);
        let mut model = DirectoryModel::new();
        model.set_sort_options(SortOptions::default());
        model.extend_sorted(entries[..200].iter().map(|(n, m)| (n.as_str(), m)));
        let by_size = SortOptions {
            column: SortColumn::Size,
            ascending: false,
            ..SortOptions::default()
        };
        model.set_sort_options(by_size);
        for chunk in entries[200..].chunks(64) {
            model.extend_sorted(chunk.iter().map(|(n, m)| (n.as_str(), m)));
        }
        let streamed: Vec<String> = model.ordered_names().map(|(_, n)| n.to_string()).collect();
        assert_eq!(streamed, sorted_in_one_go(&entries, by_size));
    }

    #[test]
    fn extend_sorted_keeps_selection_cursor_and_filter() {
        let entries = streamed(300, 7);
        let mut model = DirectoryModel::new();
        model.set_sort_options(SortOptions::default());
        model.extend_sorted(entries[..100].iter().map(|(n, m)| (n.as_str(), m)));
        let picked = EntryId::new(5);
        model.select(picked);
        model.set_cursor(Some(EntryId::new(9)));
        model.set_filter(Some(FilterSpec {
            show_hidden: true,
            quick_filter: Some("rs".into()),
            mask: None,
        }));
        let first_new = model.extend_sorted(entries[100..].iter().map(|(n, m)| (n.as_str(), m)));
        assert_eq!(first_new, 100);
        assert!(model.is_selected(picked));
        assert_eq!(model.selection().len(), 1);
        assert_eq!(model.cursor(), Some(EntryId::new(9)));
        assert_eq!(model.full_order().len(), 300);
        // The filter applies to the new entries too, in sorted order
        // (directories pass a quick filter).
        let names: Vec<&str> = model.ordered_names().map(|(_, n)| n).collect();
        let is_dir = |name: &str| {
            entries
                .iter()
                .any(|(n, m)| n == name && m.kind == EntryKind::Directory)
        };
        let expected: Vec<String> = sorted_in_one_go(&entries, SortOptions::default())
            .into_iter()
            .filter(|n| n.contains("rs") || is_dir(n))
            .collect();
        assert!(expected.len() < 300);
        assert_eq!(names, expected);
    }

    /// T-6.1.13's measured numbers: streaming 200k entries in batches of
    /// 2048 by merging versus re-sorting the whole listing per batch.
    /// Printed (`--nocapture`); asserted only under `--release`, where
    /// the merge path must stay far cheaper than one full re-sort per
    /// batch.
    #[test]
    fn streaming_200k_entries_by_merge_is_cheap_per_batch() {
        const N: usize = 200_000;
        const BATCH: usize = 2048;
        let entries: Vec<(String, Metadata)> = (0..N)
            .map(|i| {
                (
                    format!(
                        "dir{:03}/sub{:02}/file_{i:07}.txt",
                        (i * 7919) % 997,
                        i % 37
                    ),
                    Metadata::minimal(EntryKind::File),
                )
            })
            .collect();
        let mut model = DirectoryModel::new();
        model.set_sort_options(SortOptions::default());
        let mut worst = std::time::Duration::ZERO;
        let started = std::time::Instant::now();
        for chunk in entries.chunks(BATCH) {
            let t = std::time::Instant::now();
            model.extend_sorted(chunk.iter().map(|(n, m)| (n.as_str(), m)));
            worst = worst.max(t.elapsed());
        }
        let total = started.elapsed();
        assert_eq!(model.order().len(), N);

        let t = std::time::Instant::now();
        model.set_sort_options(SortOptions::default());
        let full = t.elapsed();
        println!(
            "extend_sorted 200k in {BATCH}-entry batches: total {total:?}, worst batch {worst:?}; \
             one full re-sort of 200k: {full:?}"
        );
        if !cfg!(debug_assertions) {
            assert!(
                worst < full,
                "a merged batch ({worst:?}) must cost less than a full re-sort ({full:?})"
            );
        }
    }

    #[test]
    fn new_model_is_empty_with_no_cursor() {
        let model = DirectoryModel::new();
        assert_eq!(model.generation(), 0);
        assert!(model.order().is_empty());
        assert!(model.cursor().is_none());
        assert_eq!(model.selection().len(), 0);
    }

    #[test]
    fn set_cursor_moves_and_clears_without_bumping_generation() {
        let mut model = DirectoryModel::new();
        model
            .entries_mut()
            .push("a", &Metadata::minimal(EntryKind::File));
        let gen_before = model.generation();

        model.set_cursor(Some(EntryId::new(0)));
        assert_eq!(model.cursor(), Some(EntryId::new(0)));
        assert_eq!(model.generation(), gen_before);

        model.set_cursor(None);
        assert!(model.cursor().is_none());
        assert_eq!(model.generation(), gen_before);
    }

    #[test]
    fn ordered_names_follows_order_not_push_sequence() {
        let mut model = DirectoryModel::new();
        model
            .entries_mut()
            .push("b_second", &Metadata::minimal(EntryKind::File));
        model
            .entries_mut()
            .push("a_first", &Metadata::minimal(EntryKind::File));
        model.sort_by(SortColumn::Name, true);

        let names: Vec<_> = model.ordered_names().map(|(_, n)| n.to_string()).collect();
        assert_eq!(names, vec!["a_first", "b_second"]);
    }

    #[test]
    fn selection_keyed_by_entry_id_survives_reorder() {
        let mut model = DirectoryModel::new();
        let a = model
            .entries_mut()
            .push("z", &Metadata::minimal(EntryKind::File));
        let b = model
            .entries_mut()
            .push("a", &Metadata::minimal(EntryKind::File));
        model.select(b);

        // Name-ascending puts b ("a") before a ("z").
        model.sort_by(SortColumn::Name, true);
        assert_eq!(model.order(), &[b.index(), a.index()]);
        assert!(model.selection().contains(b.index()));
        assert!(!model.selection().contains(a.index()));

        // Re-sorting descending flips display order; selection (by
        // EntryId, not position) is untouched.
        model.sort_by(SortColumn::Name, false);
        assert_eq!(model.order(), &[a.index(), b.index()]);
        assert!(model.selection().contains(b.index()));
        assert!(!model.selection().contains(a.index()));
    }

    #[test]
    fn sort_by_bumps_generation() {
        let mut model = DirectoryModel::new();
        model
            .entries_mut()
            .push("a", &Metadata::minimal(EntryKind::File));
        let gen0 = model.generation();
        model.sort_by(SortColumn::Name, true);
        assert_eq!(model.generation(), gen0 + 1);
    }

    #[test]
    fn tombstoned_entries_are_excluded_from_order() {
        let mut model = DirectoryModel::new();
        let a = model
            .entries_mut()
            .push("a", &Metadata::minimal(EntryKind::File));
        let b = model
            .entries_mut()
            .push("b", &Metadata::minimal(EntryKind::File));
        model.entries_mut().remove(a);
        model.sort_by(SortColumn::Name, true);
        assert_eq!(model.order(), &[b.index()]);
    }

    #[test]
    fn filter_narrows_order_without_touching_full_order() {
        let mut model = DirectoryModel::new();
        model
            .entries_mut()
            .push("main.rs", &Metadata::minimal(EntryKind::File));
        model
            .entries_mut()
            .push("readme.md", &Metadata::minimal(EntryKind::File));
        model
            .entries_mut()
            .push(".gitignore", &Metadata::minimal(EntryKind::File));
        model.sort_by(SortColumn::Name, true);

        let full_before = model.full_order().to_vec();
        // `filter: None` means "everything visible" (see its field doc
        // comment), so the dotfile is included here too.
        assert_eq!(full_before.len(), 3);

        model.set_filter(Some(crate::filter::FilterSpec {
            show_hidden: false,
            quick_filter: None,
            mask: Some(crate::filter::Mask::new("*.rs")),
        }));

        // full_order is untouched by a filter change -- same 3 entries,
        // same sort order -- only `order` narrows.
        assert_eq!(model.full_order(), full_before.as_slice());
        let visible: Vec<_> = model.ordered_names().map(|(_, n)| n.to_string()).collect();
        assert_eq!(visible, vec!["main.rs"]);

        // Clearing the filter restores full visibility without a resort.
        model.set_filter(None);
        let visible: Vec<_> = model.ordered_names().map(|(_, n)| n.to_string()).collect();
        assert_eq!(visible, vec![".gitignore", "main.rs", "readme.md"]);
    }

    #[test]
    fn changing_sort_reapplies_the_active_filter() {
        let mut model = DirectoryModel::new();
        model
            .entries_mut()
            .push("b.rs", &Metadata::minimal(EntryKind::File));
        model
            .entries_mut()
            .push("a.txt", &Metadata::minimal(EntryKind::File));
        model
            .entries_mut()
            .push("a.rs", &Metadata::minimal(EntryKind::File));
        model.sort_by(SortColumn::Name, true);
        model.set_filter(Some(crate::filter::FilterSpec {
            show_hidden: true,
            quick_filter: None,
            mask: Some(crate::filter::Mask::new("*.rs")),
        }));
        let visible: Vec<_> = model.ordered_names().map(|(_, n)| n.to_string()).collect();
        assert_eq!(visible, vec!["a.rs", "b.rs"]);

        // Re-sorting descending: filter (still "*.rs") stays applied.
        model.sort_by(SortColumn::Name, false);
        let visible: Vec<_> = model.ordered_names().map(|(_, n)| n.to_string()).collect();
        assert_eq!(visible, vec!["b.rs", "a.rs"]);
        assert!(model.filter().is_some());
    }

    #[test]
    fn filter_over_1m_entries_completes_within_budget() {
        use std::time::Instant;

        const N: usize = 1_000_000;
        let mut model = DirectoryModel::new();
        for i in 0..N {
            let kind = if i % 5 == 0 {
                EntryKind::Directory
            } else {
                EntryKind::File
            };
            let ext = if i % 3 == 0 { "rs" } else { "txt" };
            model
                .entries_mut()
                .push(&format!("entry_{i:07}.{ext}"), &Metadata::minimal(kind));
        }
        model.sort_by(SortColumn::Name, true);

        let start = Instant::now();
        model.set_filter(Some(crate::filter::FilterSpec {
            show_hidden: true,
            quick_filter: None,
            mask: Some(crate::filter::Mask::new("*.rs")),
        }));
        let elapsed = start.elapsed();

        assert!(!model.order().is_empty());
        // T-3.2.3's AC: "filter over 1M entries <= 80ms". Only enforced
        // under --release for the same reason sort.rs's 1M-entry test is:
        // an unoptimized debug build isn't what the AC's number is about.
        if !cfg!(debug_assertions) {
            assert!(
                elapsed.as_millis() <= 80,
                "filtering 1M entries took {elapsed:?}, over the 80ms T-3.2.3 budget"
            );
        }
    }

    #[test]
    fn selected_out_of_view_follows_the_filter_and_the_selection() {
        let mut model = DirectoryModel::new();
        let meta = Metadata::minimal(EntryKind::File);
        let ids: Vec<EntryId> = ["a.txt", "b.txt", "c.log"]
            .iter()
            .map(|name| model.entries_mut().push(name, &meta))
            .collect();
        model.sort_by(SortColumn::Name, true);
        let only = |text: &str| {
            Some(FilterSpec {
                show_hidden: true,
                quick_filter: Some(text.into()),
                mask: None,
            })
        };
        model.set_filter(only("log"));
        assert_eq!(model.selected_out_of_view(), 0);
        model.select(ids[0]);
        assert_eq!(model.selected_out_of_view(), 1);
        model.select_many([ids[1], ids[2]]);
        assert_eq!(model.selected_out_of_view(), 2);
        model.set_filter(only("a"));
        assert_eq!(model.selected_out_of_view(), 2);
        model.deselect(ids[1]);
        assert_eq!(model.selected_out_of_view(), 1);
        model.set_filter(None);
        assert_eq!(model.selected_out_of_view(), 0);
        model.set_filter(only("a"));
        model.clear_selection();
        assert_eq!(model.selected_out_of_view(), 0);
    }

    #[test]
    fn selection_stats_track_count_and_bytes_incrementally() {
        let mut model = DirectoryModel::new();
        let mut meta = Metadata::minimal(EntryKind::File);
        meta.size = 100;
        let a = model.entries_mut().push("a", &meta);
        meta.size = 250;
        let b = model.entries_mut().push("b", &meta);

        assert_eq!(model.selection_stats(), SelectionStats::default());

        model.select(a);
        assert_eq!(
            model.selection_stats(),
            SelectionStats {
                count: 1,
                dirs: 0,
                total_bytes: 100
            }
        );
        model.select(b);
        assert_eq!(
            model.selection_stats(),
            SelectionStats {
                count: 2,
                dirs: 0,
                total_bytes: 350
            }
        );
        // Selecting an already-selected id is a no-op, not double-counted.
        model.select(a);
        assert_eq!(model.selection_stats().total_bytes, 350);

        model.deselect(a);
        assert_eq!(
            model.selection_stats(),
            SelectionStats {
                count: 1,
                dirs: 0,
                total_bytes: 250
            }
        );

        model.toggle_selection(a);
        model.toggle_selection(b);
        assert_eq!(
            model.selection_stats(),
            SelectionStats {
                count: 1,
                dirs: 0,
                total_bytes: 100
            }
        );

        model.clear_selection();
        assert_eq!(model.selection_stats(), SelectionStats::default());
    }

    #[test]
    fn a_computed_directory_size_counts_toward_the_selected_bytes() {
        let mut model = DirectoryModel::new();
        let mut meta = Metadata::minimal(EntryKind::File);
        meta.size = 100;
        let file = model.entries_mut().push("f", &meta);
        let mut dir_meta = Metadata::minimal(EntryKind::Directory);
        dir_meta.size = 4096;
        let dir = model.entries_mut().push("d", &dir_meta);

        // Before Space: the directory's inode size is not counted.
        model.select(dir);
        model.select(file);
        assert_eq!(model.selection_stats().total_bytes, 100);
        assert_eq!(model.dir_size(dir), None);

        // Computed while selected: the total follows at once.
        model.set_dir_size(dir, 5000);
        assert_eq!(model.dir_size(dir), Some(5000));
        assert_eq!(model.selection_stats().total_bytes, 5100);
        // Recomputed: the old size is replaced, not added to.
        model.set_dir_size(dir, 6000);
        assert_eq!(model.selection_stats().total_bytes, 6100);

        model.deselect(dir);
        assert_eq!(model.selection_stats().total_bytes, 100);
        model.toggle_selection(dir);
        assert_eq!(
            model.selection_stats(),
            SelectionStats {
                count: 2,
                dirs: 1,
                total_bytes: 6100
            }
        );

        // Files have no computed size; the call is ignored.
        model.set_dir_size(file, 1);
        assert_eq!(model.dir_size(file), None);
        assert_eq!(model.selection_stats().total_bytes, 6100);
    }

    #[test]
    fn sorting_by_size_uses_computed_directory_sizes() {
        let mut model = DirectoryModel::new();
        let mut dir_meta = Metadata::minimal(EntryKind::Directory);
        dir_meta.size = 4096;
        let small = model.entries_mut().push("small", &dir_meta);
        let big = model.entries_mut().push("big", &dir_meta);
        model.entries_mut().push("unsized", &dir_meta);
        model.set_dir_size(small, 10);
        model.set_dir_size(big, 1_000_000);
        model.sort_by(SortColumn::Size, false);
        let order: Vec<&str> = model.ordered_names().map(|(_, n)| n).collect();
        assert_eq!(order, ["big", "unsized", "small"]);
    }

    #[test]
    fn selecting_500k_then_resorting_preserves_the_exact_set_by_id() {
        use std::collections::HashSet;

        const N: usize = 500_000;
        let mut model = DirectoryModel::new();
        let mut ids = Vec::with_capacity(N);
        for i in 0..N {
            let mut meta = Metadata::minimal(EntryKind::File);
            meta.size = i as u64;
            ids.push(
                model
                    .entries_mut()
                    .push(&format!("entry_{i:07}.txt"), &meta),
            );
        }
        model.sort_by(SortColumn::Name, true);

        // Select every other entry -- 250k of the 500k, by EntryId, before
        // any sort has happened relative to this selection pass.
        model.select_many(ids.iter().copied().step_by(2).collect::<Vec<_>>());
        let expected: HashSet<u32> = ids.iter().step_by(2).map(|id| id.index()).collect();
        assert_eq!(model.selection_stats().count as usize, expected.len());

        let bytes_before = model.selection_stats().total_bytes;

        // Re-sort by a different column, then a different direction --
        // this permutes `order`/`full_order` completely.
        model.sort_by(SortColumn::Size, true);
        let selected_after_size_sort: HashSet<u32> = model.selection().iter().collect();
        assert_eq!(selected_after_size_sort, expected);
        assert_eq!(model.selection_stats().total_bytes, bytes_before);

        model.sort_by(SortColumn::Name, false);
        let selected_after_name_desc: HashSet<u32> = model.selection().iter().collect();
        assert_eq!(selected_after_name_desc, expected);
        assert_eq!(model.selection_stats().total_bytes, bytes_before);
    }

    #[test]
    fn selection_stats_update_within_budget_after_a_selection_change() {
        use std::time::Instant;

        const N: usize = 500_000;
        let mut model = DirectoryModel::new();
        let mut ids = Vec::with_capacity(N);
        for i in 0..N {
            let mut meta = Metadata::minimal(EntryKind::File);
            meta.size = 1;
            ids.push(
                model
                    .entries_mut()
                    .push(&format!("entry_{i:07}.txt"), &meta),
            );
        }
        model.sort_by(SortColumn::Name, true);

        let start = Instant::now();
        model.select_many(ids);
        let select_elapsed = start.elapsed();

        let start = Instant::now();
        let stats = model.selection_stats();
        let read_elapsed = start.elapsed();

        assert_eq!(stats.count as usize, N);
        assert_eq!(stats.total_bytes as usize, N);
        // T-3.2.4's AC: "selection statistics... update in <= 5ms after a
        // selection change". `selection_stats()` itself is an O(1) struct
        // copy (see its doc comment) so it's trivially inside budget; what
        // this actually exercises is that reading stats right after a
        // large selection change doesn't require any deferred/batched
        // recomputation to catch up first.
        if !cfg!(debug_assertions) {
            assert!(
                read_elapsed.as_millis() <= 5,
                "selection_stats() took {read_elapsed:?} after selecting {N} entries \
                 ({select_elapsed:?} to select) -- expected an O(1) read"
            );
        }
    }

    #[test]
    fn tombstoning_a_selected_entry_prunes_it_from_selection_on_resort() {
        let mut model = DirectoryModel::new();
        let mut meta = Metadata::minimal(EntryKind::File);
        meta.size = 42;
        let a = model.entries_mut().push("a", &meta);
        let b = model.entries_mut().push("b", &meta);
        model.select(a);
        model.select(b);
        assert_eq!(model.selection_stats().total_bytes, 84);

        model.entries_mut().remove(a);
        model.sort_by(SortColumn::Name, true);

        assert!(!model.is_selected(a));
        assert!(model.is_selected(b));
        assert_eq!(model.selection_stats().total_bytes, 42);
    }

    #[test]
    fn a_selected_directory_counts_as_a_directory_and_adds_no_bytes() {
        let mut model = DirectoryModel::new();
        let mut file = Metadata::minimal(EntryKind::File);
        file.size = 100;
        let mut dir = Metadata::minimal(EntryKind::Directory);
        dir.size = 4096;
        let f = model.entries_mut().push("f", &file);
        let d = model.entries_mut().push("d", &dir);

        model.select(f);
        model.select(d);
        let stats = model.selection_stats();
        assert_eq!((stats.count, stats.dirs, stats.files()), (2, 1, 1));
        assert_eq!(
            stats.total_bytes, 100,
            "the directory's inode size is left out"
        );

        model.deselect(d);
        assert_eq!(model.selection_stats().dirs, 0);
        assert_eq!(model.selection_stats().total_bytes, 100);
        model.select(d);
        model.clear_selection();
        assert_eq!(model.selection_stats(), SelectionStats::default());
    }

    #[test]
    fn set_selected_where_touches_only_visible_matches_and_keeps_stats_exact() {
        let mut model = DirectoryModel::new();
        let mut meta = Metadata::minimal(EntryKind::File);
        meta.size = 10;
        for name in ["a.rs", "b.rs", "c.txt"] {
            model.entries_mut().push(name, &meta);
        }
        let mut dir = Metadata::minimal(EntryKind::Directory);
        dir.size = 4096;
        model.entries_mut().push("d.rs", &dir);
        model.sort_by(SortColumn::Name, true);

        let rs = |e: &EntryStore, id: EntryId| e.name(id).ends_with(".rs");
        assert_eq!(model.set_selected_where(true, rs), 3);
        assert_eq!(model.set_selected_where(true, rs), 0, "already selected");
        let stats = model.selection_stats();
        assert_eq!((stats.count, stats.dirs, stats.total_bytes), (3, 1, 20));

        let not_dir = |e: &EntryStore, id: EntryId| {
            e.kind(id) != EntryKind::Directory && e.name(id).ends_with(".rs")
        };
        assert_eq!(model.set_selected_where(false, not_dir), 2);
        let stats = model.selection_stats();
        assert_eq!((stats.count, stats.dirs, stats.total_bytes), (1, 1, 0));
    }

    #[test]
    fn a_visible_names_snapshot_matches_like_set_selected_where() {
        let mut model = DirectoryModel::new();
        let mut meta = Metadata::minimal(EntryKind::File);
        meta.size = 10;
        for name in ["b.rs", "a.rs", "c.txt"] {
            model.entries_mut().push(name, &meta);
        }
        let mut dir = Metadata::minimal(EntryKind::Directory);
        dir.size = 4096;
        model.entries_mut().push("d.rs", &dir);
        model.sort_by(SortColumn::Name, true);

        let snapshot = model.visible_names();
        assert_eq!(snapshot.len(), 4);
        assert_eq!(snapshot.generation(), model.generation());
        let ids = snapshot.matching_ids(|name, is_dir| !is_dir && name.ends_with(b".rs"));
        assert_eq!(
            ids,
            [0, 1],
            "ascending ids of b.rs and a.rs, not the directory"
        );
        assert_eq!(model.set_selected_ids(true, &ids), 2);
        assert_eq!(model.selection_stats().total_bytes, 20);
        assert_eq!(
            model.set_selected_ids(false, &[1, 99]),
            1,
            "an unknown id is skipped"
        );
    }

    #[test]
    fn set_sort_options_rebuilds_the_collator_and_sort_by_keeps_the_flags() {
        let mut model = DirectoryModel::new();
        for name in ["file10", "file2"] {
            model
                .entries_mut()
                .push(name, &Metadata::minimal(EntryKind::File));
        }
        let names = |model: &DirectoryModel| -> Vec<String> {
            model.ordered_names().map(|(_, n)| n.to_string()).collect()
        };
        model.sort_by(SortColumn::Name, true);
        assert_eq!(names(&model), ["file2", "file10"]);

        model.set_sort_options(SortOptions {
            natural: false,
            ..model.sort_options()
        });
        assert_eq!(names(&model), ["file10", "file2"]);

        // A later column/direction change keeps `natural: false`.
        model.sort_by(SortColumn::Name, false);
        assert!(!model.sort_options().natural);
        assert_eq!(names(&model), ["file2", "file10"]);
    }

    /// A folder is shown whatever its name, and found only by it.
    #[test]
    fn the_filter_counts_what_it_found() {
        let push = |model: &mut DirectoryModel, name: &str, kind| {
            model.entries_mut().push(name, &Metadata::minimal(kind));
        };
        let quick = |text: &str| FilterSpec {
            show_hidden: true,
            quick_filter: Some(text.into()),
            mask: None,
        };
        let mut model = DirectoryModel::new();
        push(&mut model, "logs", EntryKind::Directory);
        push(&mut model, "photos", EntryKind::Directory);
        push(&mut model, "a.LOG", EntryKind::File);
        push(&mut model, "b.txt", EntryKind::File);
        model.sort_by(SortColumn::Name, true);
        assert_eq!(model.found_by_filter(), 4);
        model.set_filter(Some(quick("log")));
        assert_eq!((model.order().len(), model.found_by_filter()), (3, 2));
        let more = [
            ("music", Metadata::minimal(EntryKind::Directory)),
            ("c.log", Metadata::minimal(EntryKind::File)),
            ("d.txt", Metadata::minimal(EntryKind::File)),
        ];
        model.extend_sorted(more.iter().map(|(name, meta)| (*name, meta)));
        assert_eq!((model.order().len(), model.found_by_filter()), (5, 3));
        model.sort_by(SortColumn::Size, false);
        assert_eq!(model.found_by_filter(), 3);
        model.set_filter(Some(quick("")));
        assert_eq!(model.found_by_filter(), 7);
        model.set_filter(None);
        assert_eq!(model.found_by_filter(), 7);
    }
}
