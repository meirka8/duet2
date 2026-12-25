// SPDX-License-Identifier: MIT
//! What a file command acts on, and how that was chosen (FR-SEL-04).
//!
//! The marks, or else the file under the cursor: Total Commander's rule for
//! every command on files. But the cursor may be where nobody put it. When
//! the file it was on is gone it moves to a neighbour, and when the marked
//! files are gone the command is about the cursor's file all of a sudden.
//! Unless the user's own jobs took those files ([`OwnRemovals`]), deleting
//! asks first, whatever `confirm_delete` says.
//!
//! Every command gets its files from [`FileTableDelegate::file_targets`],
//! together with the answer to "did the user choose them?". What it needs to
//! know for that survives a new reading of the folder here, in
//! [`FileTableDelegate::keep_place`] and [`FileTableDelegate::put_back`],
//! for a folder, for search results and for a branch view alike.

use std::collections::HashSet;

use duet_types::{EntryId, EntryKind};

use super::FileTableDelegate;
use crate::location::name_for_title;
use crate::own_removals::OwnRemovals;

/// An entry a command acts on: what opening it needs, too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetFile {
    pub(crate) name: String,
    pub(crate) kind: EntryKind,
    pub(crate) mode: Option<u32>,
}

/// How the files a command acts on were chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Chosen {
    /// They are marked.
    Marks,
    /// It is under the cursor, where the user put it or expects it.
    Cursor,
    /// It is under the cursor, but the user did not choose it.
    ByItself {
        /// The file the cursor was on, if the cursor moved.
        moved_from: Option<String>,
        /// The marks that were there, if there were any.
        lost: Option<LostMarks>,
    },
}

/// What a command acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileTargets {
    pub(crate) files: Vec<TargetFile>,
    pub(crate) chosen: Chosen,
}

impl FileTargets {
    pub(crate) fn names(&self) -> Vec<String> {
        self.files.iter().map(|file| file.name.clone()).collect()
    }

    /// Why the command is about this file though the user did not choose
    /// it, for its dialog; nothing if they did. A sentence each.
    pub(crate) fn why(&self) -> Vec<String> {
        let Chosen::ByItself { moved_from, lost } = &self.chosen else {
            return Vec::new();
        };
        let folder = self
            .files
            .first()
            .is_some_and(|file| file.kind == EntryKind::Directory);
        let mut why = Vec::new();
        if let Some(name) = moved_from {
            let name = name_for_title(name).0;
            why.push(if folder {
                format!("\u{201c}{name}\u{201d} is gone, so the cursor moved to this folder.")
            } else {
                format!("\u{201c}{name}\u{201d} is gone, so the cursor moved to this file.")
            });
        }
        why.extend(lost.as_ref().map(|lost| {
            match lost {
                LostMarks::Gone(name) => format!(
                    "\u{201c}{}\u{201d} was marked but is gone, so this is about the item under \
                 the cursor.",
                    name_for_title(name).0
                ),
                LostMarks::AllGone => "The marked items are gone, so this is about the item under \
                                   the cursor."
                    .to_string(),
                LostMarks::Cleared => {
                    "The marks were cleared when a job finished, so this is about \
                                   the item under the cursor."
                        .to_string()
                }
            }
        }));
        why
    }
}

/// Marks that are no more, without the user having unmarked the files or
/// their jobs having taken them away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LostMarks {
    /// The only marked file disappeared.
    Gone(String),
    /// All of several did.
    AllGone,
    /// Files are there still, but a finished job ended the marks
    /// (`selection.restore_selection_after_operation = false`).
    Cleared,
}

/// The cursor is not where the user put it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Moved {
    from: String,
    /// The cursor goes back if that file does. Not to one of the name of a
    /// file the user deleted themselves.
    returns: bool,
}

/// What the user did not choose about the cursor and the marks. Whatever
/// they do to either ends it ([`FileTableDelegate::touch_cursor`],
/// [`FileTableDelegate::touch_selection`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Unchosen {
    moved: Option<Moved>,
    lost: Option<LostMarks>,
}

/// How many neighbours of the cursor's entry a reread remembers.
const NEIGHBOURS: usize = 16;

/// Where the cursor was before a reread, and what was marked: see
/// [`FileTableDelegate::put_back`].
#[derive(Debug, Clone, Default)]
pub(super) struct Place {
    /// The cursor's entry; `None` on `..`, or without a cursor.
    pub(super) name: Option<String>,
    /// Its display row.
    row: Option<usize>,
    /// Its new name if the user renamed it, and whether there was an entry
    /// of that name already.
    renamed: Option<(String, bool)>,
    /// The entries after and before it, nearest first, that no job of the
    /// user's took away, as far as that was known.
    after: Vec<String>,
    before: Vec<String>,
    /// What was marked, and whether any of it was in view.
    marks: HashSet<String>,
    marks_in_view: bool,
    unchosen: Unchosen,
}

impl Place {
    /// `delegate`'s word on what was not the user's choice: a branch view is
    /// listed for a while, and they may act meanwhile.
    pub(super) fn now(&mut self, delegate: &FileTableDelegate) {
        self.unchosen = delegate.unchosen.clone();
    }

    /// The cursor is not to be put back.
    pub(super) fn forget_cursor(&mut self) {
        *self = Self {
            marks: std::mem::take(&mut self.marks),
            marks_in_view: self.marks_in_view,
            ..Self::default()
        };
    }

    /// The user has marked or unmarked something since.
    pub(super) fn forget_marks(&mut self) {
        self.marks.clear();
    }

    /// There is nothing to put back.
    pub(super) fn is_nowhere(&self) -> bool {
        self.name.is_none() && self.marks.is_empty()
    }

    /// `earlier` is the place of a reread that this one replaces, as far as
    /// it had not been put back. Whether there was anything.
    pub(super) fn take_over(&mut self, earlier: Self) -> bool {
        let pending = !earlier.is_nowhere();
        if !earlier.marks.is_empty() {
            self.marks.extend(earlier.marks);
            self.marks_in_view |= earlier.marks_in_view;
        }
        if earlier.name.is_some() {
            self.name = earlier.name;
            self.row = earlier.row;
            self.renamed = earlier.renamed;
            self.after = earlier.after;
            self.before = earlier.before;
        }
        pending
    }

    /// What was not the user's choice, for while the reread is under way.
    pub(super) fn unchosen(&self) -> Unchosen {
        self.unchosen.clone()
    }
}

impl FileTableDelegate {
    /// What a command acts on: every marked entry in view, in the order
    /// shown, or else the cursor's; folders included, `..` never. `Insert`
    /// marks and moves the cursor on, so the cursor is normally *not* on a
    /// marked row when the user has finished marking.
    pub(crate) fn file_targets(&self) -> FileTargets {
        let entries = self.model.entries();
        let file = |ix: u32| {
            let id = EntryId::new(ix);
            TargetFile {
                name: entries.name(id).to_string(),
                kind: entries.kind(id),
                mode: entries.mode(id),
            }
        };
        let order = self.model.order();
        let files: Vec<TargetFile> = order
            .iter()
            .filter(|&&ix| self.model.is_selected(EntryId::new(ix)))
            .map(|&ix| file(ix))
            .collect();
        if !files.is_empty() {
            return FileTargets {
                files,
                chosen: Chosen::Marks,
            };
        }
        let under_cursor = self
            .cursor_row
            .filter(|_| !self.cursor_on_parent)
            .and_then(|row| order.get(row));
        let chosen = match &self.unchosen {
            Unchosen {
                moved: None,
                lost: None,
            } => Chosen::Cursor,
            Unchosen { moved, lost } => Chosen::ByItself {
                moved_from: moved.as_ref().map(|moved| moved.from.clone()),
                lost: lost.clone(),
            },
        };
        FileTargets {
            files: under_cursor.map(|&ix| file(ix)).into_iter().collect(),
            chosen,
        }
    }

    /// The user put the cursor somewhere: the file under it is their choice.
    pub(super) fn touch_cursor(&mut self) {
        self.user_moved_cursor = true;
        self.unchosen = Unchosen::default();
    }

    /// The user marked or unmarked something: the cursor stays where it is
    /// from now on.
    pub(super) fn touch_selection(&mut self) {
        self.user_changed_selection = true;
        self.unchosen = Unchosen::default();
    }

    /// The user had the file under the cursor shown, or confirmed what is to
    /// be done to it by its name: it is their choice.
    pub(crate) fn accept_cursor(&mut self) {
        self.unchosen = Unchosen::default();
    }

    /// The cursor was to be on `name`, and is not.
    pub(super) fn cursor_moved_from(&mut self, name: String) {
        self.unchosen.moved.get_or_insert(Moved {
            from: name,
            returns: true,
        });
    }

    pub(super) fn set_unchosen(&mut self, unchosen: Unchosen) {
        self.unchosen = unchosen;
    }

    /// Whether any entry in view is marked.
    pub(super) fn has_visible_marks(&self) -> bool {
        !self.model.selection().is_empty()
            && self
                .model
                .order()
                .iter()
                .any(|&ix| self.model.is_selected(EntryId::new(ix)))
    }

    /// Whether [`Self::put_back`] will want to know what the user's jobs
    /// removed: the cursor's entry or all that was marked is not among
    /// `named`, the entries there are now, or the marks end with it.
    pub(super) fn asks_what_jobs_removed<'a>(
        &self,
        named: impl Iterator<Item = &'a str>,
        keep_marks: bool,
    ) -> bool {
        let cursor = self.cursor_entry_name();
        let mut cursor_there = cursor.is_none();
        let marks = self.selected_names();
        let mut left = 0;
        for name in named {
            cursor_there = cursor_there || cursor.as_deref() == Some(name);
            left += usize::from(marks.contains(name));
        }
        !cursor_there || (!marks.is_empty() && (left == 0 || !keep_marks))
    }

    /// The cursor and the marks as they are, for [`Self::put_back`] once
    /// another listing of the folder has replaced this one. `own`: what the
    /// user's jobs removed since this one was read, as far as known by now.
    pub(super) fn keep_place(&self, own: &OwnRemovals) -> Place {
        let entries = self.model.entries();
        let order = self.model.order();
        let name = self.cursor_entry_name();
        let near = |rows: &mut dyn Iterator<Item = &u32>| -> Vec<String> {
            rows.map(|&ix| entries.name(EntryId::new(ix)))
                .filter(|name| !own.has(name))
                .take(NEIGHBOURS)
                .map(str::to_string)
                .collect()
        };
        let row = self.cursor_row.filter(|_| name.is_some());
        let (after, before) = row.map_or((Vec::new(), Vec::new()), |row| {
            (
                near(&mut order[row + 1..].iter()),
                near(&mut order[..row].iter().rev()),
            )
        });
        let renamed = name
            .as_deref()
            .and_then(|name| own.new_name(name))
            .map(|new| (new.to_string(), self.model_row_of(new).is_some()));
        Place {
            name,
            row: self.display_row(),
            renamed,
            after,
            before,
            marks: self.selected_names(),
            marks_in_view: self.has_visible_marks(),
            unchosen: self.unchosen.clone(),
        }
    }

    /// FR-SEL-04, after a reread: the cursor on the entry it was on (by its
    /// new name if the user renamed it) or, if that is gone, on the nearest
    /// neighbour that is there. The marks were restored before.
    ///
    /// If the user's own job took the entry away, that is where they expect
    /// the cursor: on the next entry the job leaves. If anything else did,
    /// or that next entry is gone as well, the cursor has moved by itself.
    /// It goes back to the lost entry if that returns before the user moves
    /// the cursor or marks something.
    pub(super) fn put_back(&mut self, place: Place, own: &OwnRemovals) {
        let lost = self.marks_after(&place, own);
        let was = place.unchosen.moved;
        let moved = 'cursor: {
            if let Some(moved) = was.as_ref().filter(|moved| moved.returns)
                && self.put_cursor_on(&moved.from)
            {
                break 'cursor None;
            }
            let Some(name) = place.name else {
                if let Some(row) = place.row {
                    self.put_cursor_at(row);
                }
                break 'cursor was;
            };
            if self.put_cursor_on(&name) {
                break 'cursor was;
            }
            let from = |from: String, returns| Some(Moved { from, returns });
            if let Some((new, known)) = place.renamed {
                if self.put_cursor_on(&new) {
                    // One that was there before the rename may be another
                    // file still.
                    break 'cursor known.then_some(Moved {
                        from: name,
                        returns: false,
                    });
                }
                self.put_cursor_near(&place.after, &place.before, place.row);
                break 'cursor from(new, true);
            }
            let at = self.put_cursor_near(&place.after, &place.before, place.row);
            if !own.has(&name) {
                break 'cursor was.or(from(name, true));
            }
            // With as many neighbours as are remembered all taken away, the
            // next one is not known.
            let whole = place.after.len() < NEIGHBOURS;
            let mut before = place.before.iter().filter(|_| whole);
            let expected = place
                .after
                .iter()
                .find(|name| !own.has(name))
                .or_else(|| before.find(|name| !own.has(name)));
            match expected {
                Some(expected) if at.as_ref() == Some(expected) => was,
                Some(expected) => was.or(from(expected.clone(), true)),
                None => was.or(from(name, false)),
            }
        };
        self.unchosen = Unchosen { moved, lost };
    }

    /// Only the marks half of [`Self::put_back`].
    pub(super) fn settle_marks(&mut self, mut place: Place, own: &OwnRemovals) {
        place.now(self);
        self.unchosen.lost = self.marks_after(&place, own);
    }

    fn marks_after(&self, place: &Place, own: &OwnRemovals) -> Option<LostMarks> {
        let still_marked = if place.marks_in_view {
            self.has_visible_marks()
        } else {
            !self.model.selection().is_empty()
        };
        if place.marks.is_empty() {
            place.unchosen.lost.clone()
        } else if still_marked {
            None
        } else {
            self.lost_marks(place.marks.clone(), own)
        }
    }

    /// The file the cursor moved away from by itself is `listed` again: the
    /// cursor goes back to it.
    pub(super) fn put_cursor_back_if(&mut self, listed: impl Fn(&str) -> bool) -> bool {
        let Some(moved) = self.unchosen.moved.clone() else {
            return false;
        };
        let back = moved.returns && listed(&moved.from) && self.put_cursor_on(&moved.from);
        if back {
            self.unchosen.moved = None;
        }
        back
    }

    /// What became of `marks`, which a reread ended: those the user's jobs
    /// did not take away.
    fn lost_marks(&self, mut marks: HashSet<String>, own: &OwnRemovals) -> Option<LostMarks> {
        let entries = self.model.entries();
        marks.retain(|name| !own.has(name));
        let mut cleared = false;
        for &ix in self.model.full_order() {
            let id = EntryId::new(ix);
            if marks.remove(entries.name(id)) {
                // Still marked: the quick filter hides it.
                cleared |= !self.model.is_selected(id);
            }
        }
        if cleared {
            return Some(LostMarks::Cleared);
        }
        match marks.len() {
            0 => None,
            1 => marks.into_iter().next().map(LostMarks::Gone),
            _ => Some(LostMarks::AllGone),
        }
    }

    /// Puts the cursor on the entry `name`, if there is one, without that
    /// being the user's doing.
    pub(super) fn put_cursor_on(&mut self, name: &str) -> bool {
        let Some(row) = self.model_row_of(name) else {
            return false;
        };
        self.put_cursor_at(row + self.parent_offset());
        true
    }

    /// The same for a display row, or the last one.
    fn put_cursor_at(&mut self, row: usize) {
        self.range_anchor = None;
        if let Some(last) = self.display_rows_count().checked_sub(1) {
            self.set_display_cursor(Some(row.min(last)));
        }
    }

    /// On the nearest neighbour that is there, whose name it returns, or
    /// else on `row`.
    fn put_cursor_near(
        &mut self,
        after: &[String],
        before: &[String],
        row: Option<usize>,
    ) -> Option<String> {
        let at = after
            .iter()
            .chain(before)
            .find(|name| self.put_cursor_on(name));
        if at.is_none()
            && let Some(row) = row
        {
            self.put_cursor_at(row);
        }
        at.cloned()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use duet_index::DirectoryModel;
    use duet_types::Metadata;
    use duet_vfs::DirEntry;

    use super::*;

    fn entries<'a>(names: impl IntoIterator<Item = &'a String>) -> Vec<DirEntry> {
        names
            .into_iter()
            .map(|name| DirEntry {
                name: name.clone(),
                metadata: Metadata::minimal(EntryKind::File),
            })
            .collect()
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// `names` listed in a folder that is not the root.
    fn delegate(names: &[&str]) -> FileTableDelegate {
        let mut delegate = FileTableDelegate::new(DirectoryModel::new());
        delegate.set_has_parent_row(true);
        reread(&mut delegate, &set(names), true, &[]);
        delegate.set_loading(false);
        delegate
    }

    /// The folder is read again: `names` are there now, the user's jobs
    /// took `own` away.
    fn reread(
        delegate: &mut FileTableDelegate,
        names: &BTreeSet<String>,
        keep_marks: bool,
        own: &[String],
    ) {
        let sort = delegate.model().sort_options();
        let own = OwnRemovals::of(own.iter().map(String::as_str));
        delegate.apply_live_listing(entries(names), None, keep_marks, sort, true, &own);
    }

    fn mark(delegate: &mut FileTableDelegate, names: &[&str]) {
        for name in names {
            assert!(delegate.select_row_by_name(name));
            delegate.toggle_cursor_selection();
        }
    }

    /// Ctrl+P and `query`.
    fn filter_by(delegate: &mut FileTableDelegate, query: &str) {
        delegate.quick_search = Some(super::super::QuickSearchState {
            mode: super::super::QuickSearchMode::Filter,
            query: query.to_string(),
            generation: 0,
            jump_match: None,
            filter_match_count: None,
        });
        delegate.apply_quick_search_filter(query);
    }

    fn chosen(delegate: &FileTableDelegate) -> (Vec<String>, Chosen) {
        let targets = delegate.file_targets();
        (targets.names(), targets.chosen)
    }

    #[test]
    fn the_marks_or_else_the_cursors_file() {
        let mut files = delegate(&["a", "b", "c"]);
        assert!(files.select_row_by_name("b"));
        assert_eq!(chosen(&files), (vec!["b".into()], Chosen::Cursor));
        mark(&mut files, &["c", "a"]);
        assert!(files.select_row_by_name("b"));
        let both = vec!["a".to_string(), "c".to_string()];
        assert_eq!(chosen(&files), (both, Chosen::Marks));
        files.deselect_all();
        files.move_cursor_to(0);
        assert!(chosen(&files).0.is_empty(), "nothing on \"..\"");
        assert!(chosen(&delegate(&[])).0.is_empty());
    }

    /// The question says why it is asked.
    #[test]
    fn each_reason_has_its_sentence() {
        let why = |before: &[&str], marks: &[&str], cursor: &str, after: &[&str], keep| {
            let mut files = delegate(before);
            mark(&mut files, marks);
            assert!(files.select_row_by_name(cursor));
            reread(&mut files, &set(after), keep, &[]);
            files.file_targets().why()
        };
        let all = ["a", "b", "c"];
        assert_eq!(
            why(&all, &[], "b", &["a", "c"], true),
            ["\u{201c}b\u{201d} is gone, so the cursor moved to this file."]
        );
        assert_eq!(
            why(&all, &["a"], "c", &["b", "c"], true),
            [
                "\u{201c}a\u{201d} was marked but is gone, so this is about the item under the cursor."
            ]
        );
        assert_eq!(
            why(&all, &["a", "b"], "c", &["c"], true),
            ["The marked items are gone, so this is about the item under the cursor."]
        );
        assert_eq!(
            why(&all, &["a"], "c", &all, false),
            [
                "The marks were cleared when a job finished, so this is about the item under \
                 the cursor."
            ]
        );
        assert_eq!(why(&all, &["a"], "b", &["c"], true).len(), 2);
        assert!(
            why(&all, &["a", "b"], "c", &["b", "c"], true).is_empty(),
            "b is marked"
        );
        assert!(why(&all, &[], "b", &["b"], true).is_empty());
    }

    /// Opening the quick filter and closing it again points at nothing.
    #[test]
    fn a_filter_that_leaves_the_cursor_alone_chooses_nothing() {
        let mut files = delegate(&["a", "b", "c"]);
        assert!(files.select_row_by_name("b"));
        reread(&mut files, &set(&["a", "c"]), true, &[]);
        for query in ["", "c"] {
            files.apply_quick_search_filter(query);
            assert_eq!(files.cursor_entry_name().as_deref(), Some("c"));
            assert!(
                matches!(chosen(&files).1, Chosen::ByItself { .. }),
                "{query}"
            );
        }
        files.apply_quick_search_filter("a");
        assert_eq!(chosen(&files), (vec!["a".into()], Chosen::Cursor));
    }

    /// More files deleted at once than neighbours are remembered.
    #[test]
    fn many_files_deleted_at_once() {
        let names: Vec<String> = (0..60).map(|i| format!("f{i:02}")).collect();
        let all: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut files = delegate(&all);
        mark(&mut files, &all[10..50]);
        assert!(files.select_row_by_name("f20"));
        let left: BTreeSet<String> = names[..10].iter().chain(&names[50..]).cloned().collect();
        reread(&mut files, &left, true, &names[10..50]);
        assert_eq!(chosen(&files), (vec!["f50".into()], Chosen::Cursor));
    }

    /// What the user believes, told apart from what the panel does.
    #[derive(Clone)]
    struct User {
        /// The file they put the cursor on, or, after deleting it, the next
        /// one that was shown.
        at: Option<String>,
        marked: BTreeSet<String>,
        /// Something they did not do has happened.
        surprised: bool,
    }

    struct Run {
        files: FileTableDelegate,
        disk: BTreeSet<String>,
        user: User,
        /// Deleted by the user since the last reading.
        own: Vec<String>,
        what: String,
    }

    impl Run {
        fn new(marks: &[&str], cursor: &str, filter: Option<&str>, what: String) -> Self {
            let mut files = delegate(&NAMES);
            mark(&mut files, marks);
            assert!(files.select_row_by_name(cursor));
            if let Some(query) = filter {
                filter_by(&mut files, query);
            }
            let in_view = |name: &&&str| filter.is_none_or(|filter| name.contains(filter));
            Self {
                user: User {
                    at: files.cursor_entry_name(),
                    marked: marks
                        .iter()
                        .filter(in_view)
                        .map(|name| name.to_string())
                        .collect(),
                    surprised: false,
                },
                files,
                disk: set(&NAMES),
                own: Vec::new(),
                what,
            }
        }

        fn elsewhere(&mut self, (gone, new): &Elsewhere) {
            for name in gone {
                self.user.surprised |= self.disk.remove(*name);
            }
            // Deleted and made anew between two readings, it was there all
            // along to the panel.
            if let Some(name) = new
                && !self.own.iter().any(|gone| gone == name)
            {
                self.user.surprised |= self.disk.insert(name.to_string());
            }
        }

        /// F8 with `confirm_delete = "never"`, then Enter if there is a
        /// question.
        fn f8(&mut self) {
            let targets = self.files.file_targets();
            let names = targets.names();
            let what = &self.what;
            match &targets.chosen {
                Chosen::Marks => {
                    let unknown = names.iter().find(|name| !self.user.marked.contains(*name));
                    assert_eq!(unknown, None, "{what}: deleted unasked, not marked");
                    // That was for all of them; the next one is not.
                    self.user.marked.clear();
                }
                Chosen::Cursor if !names.is_empty() => {
                    assert!(
                        self.user.marked.is_empty(),
                        "{what}: {names:?} deleted unasked, though {:?} were marked",
                        self.user.marked
                    );
                    assert_eq!(
                        names.first(),
                        self.user.at.as_ref(),
                        "{what}: deleted unasked, not pointed at"
                    );
                }
                Chosen::Cursor => {}
                Chosen::ByItself { .. } => {
                    assert!(
                        self.user.surprised || names.is_empty(),
                        "{what}: asked about {names:?} for no reason"
                    );
                    assert!(!targets.why().is_empty());
                    self.user.at = names.first().cloned();
                    self.user.marked.clear();
                    self.files.accept_cursor();
                }
            }
            // The next one the user sees, and expects the cursor on.
            let shown: Vec<String> = (0..self.files.display_rows_count())
                .filter_map(|row| self.files.display_row_name(row))
                .collect();
            if let Some(at) = &self.user.at
                && names.contains(at)
                && let Some(row) = shown.iter().position(|name| name == at)
            {
                let stays = |name: &&String| !names.contains(name) && !self.own.contains(name);
                let after = shown[row..].iter().find(stays);
                self.user.at = after
                    .or_else(|| shown[..row].iter().rev().find(stays))
                    .cloned();
            }
            for name in names {
                self.disk.remove(&name);
                self.user.marked.remove(&name);
                self.own.push(name);
            }
        }

        fn reread(&mut self, keep_marks: bool) {
            reread(&mut self.files, &self.disk, keep_marks, &self.own);
            self.own.clear();
        }
    }

    const NAMES: [&str; 6] = ["a1", "b1", "c1", "d2", "e2", "f2"];

    /// What another program does between two readings: files that go, and
    /// one that comes.
    type Elsewhere = (Vec<&'static str>, Option<&'static str>);

    /// With `confirm_delete = "never"`, whatever the marks, the cursor and
    /// the quick filter: F8 or not, then `first`, then `second`, with F8
    /// after each. Nothing goes without a question that the user neither
    /// marked nor pointed at, and nothing is asked when nothing but their
    /// own deletes has happened.
    fn check_all(marks: &[&str], cursors: &[&str], first: &[Elsewhere], second: &[Elsewhere]) {
        for cursor in cursors {
            for filter in [None, Some("2")] {
                for (f8_first, keep) in [(false, true), (false, false), (true, true), (true, false)]
                {
                    for one in first {
                        for two in second {
                            let what = format!(
                                "marks {marks:?}, cursor {cursor}, filter {filter:?}, F8 first \
                                 {f8_first}, marks kept {keep}, (gone, new) {one:?}, then {two:?}"
                            );
                            let mut run = Run::new(marks, cursor, filter, what);
                            if f8_first {
                                run.f8();
                            }
                            run.elsewhere(one);
                            run.user.surprised |= !keep;
                            run.reread(keep);
                            run.f8();
                            run.elsewhere(two);
                            run.reread(true);
                            run.f8();
                            run.reread(true);
                            run.f8();
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn nothing_the_user_did_not_choose_is_deleted_unasked() {
        let mut first: Vec<Elsewhere> = NAMES.map(|name| (vec![name], None)).to_vec();
        first.extend([
            (vec![], None),
            (vec![], Some("a2")),
            (vec!["a1", "b1"], None),
            (vec!["c1", "d2"], None),
            (NAMES.to_vec(), Some("new")),
        ]);
        let second = [
            (vec![], None),
            (vec!["d2"], None),
            (vec!["c1", "e2"], None),
            (vec![], Some("c1")),
        ];
        let marks: [&[&str]; 4] = [&[], &["b1"], &["a1", "b1", "c1"], &["b1", "e2"]];
        std::thread::scope(|threads| {
            for marks in marks {
                let (first, second) = (&first, &second);
                threads.spawn(move || check_all(marks, &["a1", "c1", "d2", "f2"], first, second));
            }
        });
    }

    /// The same, thoroughly: minutes. Run it when the rules here change.
    #[test]
    #[ignore = "takes minutes"]
    fn nothing_the_user_did_not_choose_is_deleted_unasked_in_full() {
        let mut elsewhere: Vec<Elsewhere> = vec![(vec![], None)];
        for (i, one) in NAMES.into_iter().enumerate() {
            elsewhere.push((vec![one], None));
            elsewhere.push((vec![], Some(one)));
            elsewhere.push((vec![one], Some("a2")));
            for &other in &NAMES[i + 1..] {
                elsewhere.push((vec![one, other], None));
            }
        }
        elsewhere.push((vec![], Some("a2")));
        elsewhere.push((NAMES.to_vec(), Some("new")));
        let marks: [&[&str]; 6] = [
            &[],
            &["b1"],
            &["a1", "b1", "c1"],
            &["b1", "e2"],
            &["d2", "e2"],
            &NAMES,
        ];
        std::thread::scope(|threads| {
            for marks in marks {
                let elsewhere = &elsewhere;
                threads.spawn(move || check_all(marks, &NAMES, elsewhere, elsewhere));
            }
        });
    }
}
