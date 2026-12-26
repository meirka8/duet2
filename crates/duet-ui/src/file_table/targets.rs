// SPDX-License-Identifier: MIT
//! What a file command acts on, and how that was chosen (FR-SEL-04).
//!
//! The marks, or else the file under the cursor: Total Commander's rule for
//! every command on files. But the cursor may be where nobody put it. When
//! the file it was on is gone it moves to a neighbour, and when the marked
//! files are gone the command is about the cursor's file all of a sudden.
//! Unless the user's own jobs took those files ([`OwnRemovals`]), deleting
//! asks first, whatever `confirm_delete` says. The same when another file
//! has taken the place, and the name, of the one that was chosen.
//!
//! Every command gets its files from [`FileTableDelegate::file_targets`],
//! together with the answer to "did the user choose them?". What it needs to
//! know for that survives a new reading of the folder here, in
//! [`FileTableDelegate::keep_place`] and [`FileTableDelegate::put_back`],
//! for a folder, for search results and for a branch view alike.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};

use duet_index::DirectoryModel;
use duet_types::{EntryId, EntryKind, FileKey};

use super::FileTableDelegate;
use crate::entry_key::{entry_key, key_of, listed_name, top_of};
use crate::location::name_for_title;
use crate::own_removals::OwnRemovals;

/// An entry a command acts on: what opening it needs, too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetFile {
    pub(crate) name: String,
    pub(crate) kind: EntryKind,
    pub(crate) mode: Option<u32>,
    /// Which file the listing showed ([`duet_types::FileIdentity::key`]).
    pub(crate) id: Id,
    /// `name` is not its name ([`duet_types::Metadata::name_is_lossy`]).
    pub(crate) lossy: bool,
}

impl TargetFile {
    /// What it is found again by ([`crate::entry_key`]).
    pub(crate) fn key(&self) -> Cow<'_, str> {
        entry_key(&self.name, self.lossy)
    }
}

/// Which file an entry is, where the listing says.
type Id = Option<FileKey>;

/// The key ([`crate::entry_key`]) of an entry near the cursor's, and which
/// file it was.
type Near = (String, Id);

/// Whether these are two files. Not if one is unknown.
fn differ(one: Id, other: Id) -> bool {
    one.zip(other)
        .is_some_and(|(one, other)| !one.is_same_file(other))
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
        /// What put it there, if not the user.
        moved: Option<Moved>,
        /// The marks that were there, if there were any.
        lost: Option<LostMarks>,
    },
}

/// What a command acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileTargets {
    pub(crate) files: Vec<TargetFile>,
    pub(crate) chosen: Chosen,
    /// Those that are marked, but were other files then.
    replaced: Vec<String>,
    /// How many are marked besides, but the quick filter hides them. No
    /// command touches those, or takes the cursor's file for them.
    hidden: usize,
    /// The same for marks that a branch view being read again has not come
    /// to yet.
    to_come: usize,
}

/// Said when a command finds only marks that the quick filter hides.
pub(crate) const MARKS_ARE_HIDDEN: &str =
    "The marked files are hidden by the filter. Press Esc to see them.";

/// Said when a command finds only marks that are still being read.
pub(crate) const MARKS_ARE_TO_COME: &str = "The marked files are still being read; nothing was \
                                            done. Wait until they are listed, or press Esc to \
                                            stop reading.";

impl FileTargets {
    /// `count` marks are not listed yet.
    pub(super) fn with_marks_to_come(mut self, count: usize) -> Self {
        self.to_come = count;
        if count > 0 && self.chosen != Chosen::Marks {
            self.files.clear();
            self.chosen = Chosen::Marks;
        }
        self
    }

    /// Why there is nothing to act on though something is marked.
    pub(crate) fn why_nothing(&self) -> Option<&'static str> {
        if !self.files.is_empty() {
            None
        } else if self.hidden > 0 {
            Some(MARKS_ARE_HIDDEN)
        } else {
            (self.to_come > 0).then_some(MARKS_ARE_TO_COME)
        }
    }

    /// The marked files that a command leaves out, for one that has no
    /// dialog to say it in and leaves all files as they are.
    pub(crate) fn left_out(&self) -> Vec<String> {
        let mut said = Vec::new();
        match self.hidden {
            0 => {}
            1 => said.push("1 marked file is hidden by the filter and was left out.".to_string()),
            n => said.push(format!(
                "{n} marked files are hidden by the filter and were left out."
            )),
        }
        match self.to_come {
            0 => {}
            1 => said.push("1 marked file is still being read and was left out.".to_string()),
            n => said.push(format!(
                "{n} marked files are still being read and were left out."
            )),
        }
        said
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.files.iter().map(|file| file.name.clone()).collect()
    }

    /// What they are found again by ([`crate::entry_key`]).
    pub(crate) fn keys(&self) -> HashSet<String> {
        self.files.iter().map(|f| f.key().into_owned()).collect()
    }

    /// Whether these are the files the user chose, and all of them. If not,
    /// [`Self::why`].
    pub(crate) fn are_the_users_choice(&self) -> bool {
        self.replaced.is_empty()
            && self.hidden == 0
            && self.to_come == 0
            && !matches!(self.chosen, Chosen::ByItself { .. })
    }

    /// Why the command is about this file though the user did not choose
    /// it, and what they chose but it is not about, for its dialog; nothing
    /// if they did. A sentence each.
    pub(crate) fn why(&self) -> Vec<String> {
        let mut why = self.why_these();
        match self.hidden {
            0 => {}
            1 => why.push("1 marked file is hidden by the filter and stays as it is.".to_string()),
            n => why.push(format!(
                "{n} marked files are hidden by the filter and stay as they are."
            )),
        }
        match self.to_come {
            0 => {}
            1 => why.push("1 marked file is still being read and stays as it is.".to_string()),
            n => why.push(format!(
                "{n} marked files are still being read and stay as they are."
            )),
        }
        why
    }

    /// The first half of [`Self::why`].
    pub(crate) fn why_these(&self) -> Vec<String> {
        let mut why = Vec::new();
        match self.replaced.as_slice() {
            [] => {}
            [only] => why.push(format!(
                "\u{201c}{}\u{201d} was replaced since it was marked.",
                name_for_title(listed_name(only)).0
            )),
            many => why.push(format!(
                "{} of the marked items were replaced since they were marked.",
                many.len()
            )),
        }
        let Chosen::ByItself { moved, lost } = &self.chosen else {
            return why;
        };
        let folder = self
            .files
            .first()
            .is_some_and(|file| file.kind == EntryKind::Directory);
        if let Some(Moved { from, how, .. }) = moved {
            let name = name_for_title(listed_name(from)).0;
            why.push(match (how, folder) {
                (How::Above, _) => {
                    let top = top_of(from);
                    let name = name_for_title(listed_name(&top)).0;
                    if folder {
                        format!(
                            "The cursor was on an item inside \u{201c}{name}\u{201d}; this is \
                             the whole folder."
                        )
                    } else {
                        format!(
                            "The cursor was on an item inside \u{201c}{name}\u{201d}; this is \
                             the whole file."
                        )
                    }
                }
                (How::Replaced, _) => {
                    format!("\u{201c}{name}\u{201d} was replaced since the cursor was put on it.")
                }
                (How::RenamedOver, false) => {
                    format!("\u{201c}{name}\u{201d} was renamed over this file.")
                }
                (How::RenamedOver, true) => {
                    format!("\u{201c}{name}\u{201d} was renamed over this folder.")
                }
                (_, false) => {
                    format!("\u{201c}{name}\u{201d} is gone, so the cursor moved to this file.")
                }
                (_, true) => {
                    format!("\u{201c}{name}\u{201d} is gone, so the cursor moved to this folder.")
                }
            });
        }
        why.extend(lost.as_ref().map(|lost| {
            match lost {
                LostMarks::Gone(name) => format!(
                    "\u{201c}{}\u{201d} was marked but is gone, so this is about the item under \
                 the cursor.",
                    name_for_title(listed_name(name)).0
                ),
                LostMarks::AllGone => "The marked items are gone, so this is about the item under \
                                   the cursor."
                    .to_string(),
                LostMarks::Cleared => {
                    "The marks were cleared when a job finished, so this is about \
                                   the item under the cursor."
                        .to_string()
                }
                LostMarks::Left => "The marks were dropped when the panel showed something else, \
                                    so this is about the item under the cursor."
                    .to_string(),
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
    /// The panel left the folder, or the tab was closed, and came back.
    Left,
}

/// The cursor is not where the user put it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Moved {
    /// The file it was on.
    from: String,
    how: How,
    /// Which file that was.
    id: Id,
}

/// How the cursor came to be on another file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    /// The one it was on is gone; the cursor goes back if that file does.
    Gone,
    /// The user deleted it themselves, or it went before a restart: not
    /// back to another of its name.
    Deleted,
    /// The user gave it a name that another file had already.
    RenamedOver,
    /// It did not move: another file took that one's place and name.
    Replaced,
    /// It was on something inside this folder or archive: in a list of what
    /// is below the folder, or in the archive.
    Above,
}

impl How {
    /// It says something about the file the cursor is on, and nothing once
    /// it is on another.
    fn is_about_this_file(self) -> bool {
        matches!(self, Self::RenamedOver | Self::Replaced | Self::Above)
    }
}

/// What the user did not choose about the cursor and the marks. Whatever
/// they do to either ends it ([`FileTableDelegate::touch_cursor`],
/// [`FileTableDelegate::touch_selection`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Unchosen {
    moved: Option<Moved>,
    lost: Option<LostMarks>,
    /// The entries that are marked, but were other files then.
    replaced: BTreeSet<String>,
    /// Which file the cursor is on, for a tab to be opened again
    /// ([`FileTableDelegate::unchosen`]).
    at: Id,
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
    after: Vec<Near>,
    before: Vec<Near>,
    /// What was marked, and whether any of it was in view.
    marks: HashSet<String>,
    marks_in_view: bool,
    /// Which files the cursor's entry and the marked ones were.
    id: Id,
    mark_ids: HashMap<String, FileKey>,
    unchosen: Unchosen,
}

/// The entries around the cursor's when the user had it deleted or moved
/// away, nearest first, without those that went with it. The panel may read
/// the folder before that is done, and another program take one of them
/// away in between: the user expected the cursor on that one all the same.
#[derive(Debug, Clone)]
pub(super) struct Expected {
    targets: HashSet<String>,
    after: Vec<Near>,
    before: Vec<Near>,
}

/// Where the cursor was before a quick filter moved it, and what the user had
/// not chosen about that.
#[derive(Debug, Clone)]
pub(super) struct Before {
    /// `None` on `..`, or without a cursor.
    name: Option<String>,
    pub(super) on_parent: bool,
    unchosen: Unchosen,
}

impl Unchosen {
    /// For a listing that is left with marks in it.
    pub(super) fn without_the_marks(self) -> Self {
        Self {
            lost: Some(LostMarks::Left),
            ..self
        }
    }

    /// The cursor, which was on the item `below`, goes to the folder or the
    /// archive at the top of that path instead: far more than the user had
    /// it on.
    pub(crate) fn above(self, below: String) -> Self {
        Self {
            moved: Some(Moved {
                from: below,
                how: How::Above,
                id: None,
            }),
            at: None,
            ..self
        }
    }

    /// The cursor is on an entry by itself, for what it was on is inside.
    pub(super) fn is_above(&self) -> bool {
        let moved = self.moved.as_ref();
        moved.is_some_and(|moved| moved.how == How::Above)
    }

    /// Only what became of the marks: the cursor is on no file.
    pub(super) fn of_the_marks(self) -> Self {
        Self {
            lost: self.lost,
            ..Self::default()
        }
    }

    /// What `session.json` keeps of it.
    pub(crate) fn moved_from(&self) -> Option<String> {
        self.moved.as_ref().map(|moved| moved.from.clone())
    }

    /// And back. That file is not waited for.
    pub(crate) fn from_session(moved_from: Option<String>) -> Self {
        Self {
            moved: moved_from.map(|from| Moved {
                from,
                how: How::Deleted,
                id: None,
            }),
            ..Self::default()
        }
    }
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
            mark_ids: std::mem::take(&mut self.mark_ids),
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
        self.mark_ids.extend(earlier.mark_ids);
        if earlier.name.is_some() {
            self.name = earlier.name;
            self.id = earlier.id;
            self.row = earlier.row;
            self.renamed = earlier.renamed;
            self.after = earlier.after;
            self.before = earlier.before;
        }
        pending
    }

    /// Which file the cursor was on.
    pub(super) fn id(&self) -> Id {
        self.id
    }

    /// What was not the user's choice, for while the reread is under way.
    pub(super) fn unchosen(&self) -> Unchosen {
        self.unchosen.clone()
    }
}

impl FileTableDelegate {
    /// What a command acts on: every marked entry in view, in the order
    /// shown, or, if nothing is marked at all, the cursor's; folders
    /// included, `..` never. `Insert` marks and moves the cursor on, so the
    /// cursor is normally *not* on a marked row when the user has finished
    /// marking. With marks that the quick filter hides there is nothing to
    /// act on: the cursor's file is never taken for them.
    pub(crate) fn file_targets(&self) -> FileTargets {
        let file = |ix: u32| self.target(EntryId::new(ix));
        let order = self.model.order();
        let files: Vec<TargetFile> = order
            .iter()
            .filter(|&&ix| self.model.is_selected(EntryId::new(ix)))
            .map(|&ix| file(ix))
            .collect();
        if !self.model.selection().is_empty() {
            let replaced = &self.unchosen.replaced;
            return FileTargets {
                hidden: self.model.selected_out_of_view() as usize,
                to_come: 0,
                replaced: files
                    .iter()
                    .filter(|file| replaced.contains(file.key().as_ref()))
                    .map(|file| file.key().into_owned())
                    .collect(),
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
                ..
            } => Chosen::Cursor,
            Unchosen { moved, lost, .. } => Chosen::ByItself {
                moved: moved.clone(),
                lost: lost.clone(),
            },
        };
        FileTargets {
            files: under_cursor.map(|&ix| file(ix)).into_iter().collect(),
            chosen,
            replaced: Vec::new(),
            hidden: 0,
            to_come: 0,
        }
    }

    fn target(&self, id: EntryId) -> TargetFile {
        let entries = self.model.entries();
        TargetFile {
            name: entries.name(id).to_string(),
            kind: entries.kind(id),
            mode: entries.mode(id),
            id: entries.identity(id),
            lossy: entries.flags(id).name_lossy(),
        }
    }

    /// The entry under the cursor, whatever is marked.
    pub(crate) fn cursor_target(&self) -> Option<TargetFile> {
        let row = self.cursor_row.filter(|_| !self.cursor_on_parent)?;
        let &ix = self.model.order().get(row)?;
        Some(self.target(EntryId::new(ix)))
    }

    /// Why the cursor is on a file the user did not put it on, for a command
    /// that is about that one whatever is marked.
    pub(crate) fn cursor_why(&self) -> Vec<String> {
        let moved = self.unchosen.moved.clone();
        FileTargets {
            files: self.cursor_target().into_iter().collect(),
            chosen: Chosen::ByItself { moved, lost: None },
            replaced: Vec::new(),
            hidden: 0,
            to_come: 0,
        }
        .why()
    }

    /// The user put the cursor somewhere: the file under it is their choice.
    pub(super) fn touch_cursor(&mut self) {
        self.user_moved_cursor = true;
        self.expected = None;
        self.accept_cursor();
        if let Some(session) = &mut self.quick_search {
            session.before = None;
        }
    }

    /// The cursor, for [`Self::go_back_to`].
    pub(super) fn where_it_is(&self) -> Before {
        Before {
            name: self.cursor_key(),
            on_parent: self.cursor_on_parent,
            unchosen: self.unchosen(),
        }
    }

    /// Whether a filter for `query` shows what the cursor was on.
    pub(super) fn can_go_back_to(&self, before: &Before, query: &str) -> bool {
        match &before.name {
            Some(name) => self.model_row_of(name).is_some(),
            None => before.on_parent && query.is_empty(),
        }
    }

    /// The filter that had moved the cursor is gone, or shows that entry
    /// again. If it is not there any more, the cursor stays on what the user
    /// typed for, or goes to the top without that being their choice.
    pub(super) fn go_back_to(&mut self, before: Before) {
        let Before {
            name,
            on_parent,
            unchosen,
        } = before;
        let id = unchosen.at;
        let back = match &name {
            Some(name) => self.put_cursor_on(name),
            None => {
                if on_parent {
                    self.put_cursor_at(0);
                }
                on_parent
            }
        };
        if back {
            self.unchosen.moved = unchosen.moved;
            self.unchosen.lost = unchosen.lost;
            self.check_cursor(id);
        } else if self.display_row().is_none() {
            self.put_cursor_at(0);
            self.unchosen.lost = unchosen.lost;
            self.unchosen.moved = unchosen.moved.or(name.map(|from| Moved {
                from,
                how: How::Gone,
                id,
            }));
        }
    }

    /// The user marked or unmarked something: the cursor stays where it is
    /// from now on.
    pub(super) fn touch_selection(&mut self) {
        self.user_changed_selection = true;
        self.accept_cursor();
        if !self.unchosen.replaced.is_empty() {
            let marks = self.selected_names();
            self.unchosen.replaced.retain(|name| marks.contains(name));
        }
    }

    /// A command that marks or unmarks whatever fits, which may be nothing:
    /// then it says nothing about the file under the cursor. `unmark`: a
    /// reread under way is not to bring marks back either way.
    pub(super) fn change_selection<R>(
        &mut self,
        unmark: bool,
        change: impl FnOnce(&mut DirectoryModel) -> R,
    ) -> R {
        let before = self.model.selection_revision();
        let result = change(&mut self.model);
        if self.model.selection_revision() != before {
            self.touch_selection();
        }
        self.user_changed_selection |= unmark;
        result
    }

    /// The user had the file under the cursor shown, or confirmed what is to
    /// be done to it by its name: it is their choice.
    pub(crate) fn accept_cursor(&mut self) {
        self.unchosen.moved = None;
        self.unchosen.lost = None;
    }

    /// The cursor was to be on `name`, and is not.
    pub(super) fn cursor_moved_from(&mut self, name: String) {
        let id = self.unchosen.at;
        self.unchosen.moved.get_or_insert(Moved {
            from: name,
            how: How::Gone,
            id,
        });
    }

    /// The cursor is on the entry it was on. If that was the file `id`, is
    /// it the same one still?
    pub(super) fn check_cursor(&mut self, id: Id) {
        if differ(id, self.cursor_id())
            && let Some(name) = self.cursor_key()
        {
            self.unchosen.moved.get_or_insert(Moved {
                from: name,
                how: How::Replaced,
                id,
            });
        }
    }

    /// A tab that is opened again got its first listing; the cursor was on
    /// `name`.
    pub(crate) fn restore_unchosen(&mut self, name: Option<String>, unchosen: Unchosen) {
        self.unchosen = unchosen;
        self.unchosen.replaced.clear();
        let now = self.cursor_key();
        if let Some(name) = name.filter(|name| now.as_ref() != Some(name)) {
            // That was about the file the cursor is not on.
            let moved = &mut self.unchosen.moved;
            moved.take_if(|moved| moved.how.is_about_this_file());
            self.cursor_moved_from(name);
        } else {
            self.check_cursor(self.unchosen.at);
        }
        // Not known from a session file: on the very file it moved from.
        if let Some(moved) = &mut self.unchosen.moved
            && moved.how == How::Deleted
            && let Some(now) = &now
        {
            if *now == moved.from {
                moved.how = How::Replaced;
            } else if *now == top_of(&moved.from) {
                moved.how = How::Above;
            }
        }
    }

    fn cursor_id(&self) -> Id {
        let row = self.cursor_row.filter(|_| !self.cursor_on_parent)?;
        let &ix = self.model.order().get(row)?;
        self.model.entries().identity(EntryId::new(ix))
    }

    pub(super) fn unchosen(&self) -> Unchosen {
        Unchosen {
            at: self.cursor_id(),
            ..self.unchosen.clone()
        }
    }

    pub(super) fn set_unchosen(&mut self, unchosen: Unchosen) {
        self.unchosen = unchosen;
    }

    /// The user is about to have what [`Self::file_targets`] says deleted or
    /// moved away: see [`Expected`].
    pub(crate) fn expect_next(&mut self) {
        let targets: HashSet<String> = self.file_targets().keys();
        let on_one = self
            .cursor_key()
            .is_some_and(|name| targets.contains(&name));
        self.expected = on_one.then(|| {
            let (after, before) = self.neighbours(|name| targets.contains(name));
            Expected {
                targets,
                after,
                before,
            }
        });
    }

    /// Nothing is deleted or moved away after all.
    pub(crate) fn expect_nothing(&mut self) {
        self.expected = None;
    }

    #[cfg(test)]
    pub(crate) fn expects_next(&self) -> bool {
        self.expected.is_some()
    }

    /// The entries after and before the cursor's, nearest first, `without`
    /// some.
    fn neighbours(&self, without: impl Fn(&str) -> bool) -> (Vec<Near>, Vec<Near>) {
        let entries = self.model.entries();
        let order = self.model.order();
        let near = |rows: &mut dyn Iterator<Item = &u32>| -> Vec<Near> {
            rows.map(|&ix| EntryId::new(ix))
                .filter(|&id| !without(&key_of(entries, id)))
                .take(NEIGHBOURS)
                .map(|id| (key_of(entries, id).into_owned(), entries.identity(id)))
                .collect()
        };
        let row = self.cursor_row.filter(|_| !self.cursor_on_parent);
        row.filter(|row| *row < order.len())
            .map_or((Vec::new(), Vec::new()), |row| {
                (
                    near(&mut order[row + 1..].iter()),
                    near(&mut order[..row].iter().rev()),
                )
            })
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
    /// `named`, the entries there are now, or is another file there, or the
    /// marks end with it.
    pub(super) fn asks_what_jobs_removed<'a>(
        &self,
        named: impl Iterator<Item = (&'a str, &'a duet_types::Metadata)>,
        keep_marks: bool,
    ) -> bool {
        let cursor = self.cursor_key();
        let mut cursor_there = cursor.is_none();
        let entries = self.model.entries();
        let marks: HashMap<Cow<'_, str>, Id> = (self.model.selection().iter())
            .map(EntryId::new)
            .map(|id| (key_of(entries, id), entries.identity(id)))
            .collect();
        let lost = self.unchosen.moved.as_ref();
        let mut left = 0;
        for (name, now) in named {
            let key = entry_key(name, now.name_is_lossy);
            let name = key.as_ref();
            let now = || now.identity().map(|file| file.key());
            if cursor.as_deref() == Some(name) {
                cursor_there = true;
                if differ(self.cursor_id(), now()) {
                    return true;
                }
            }
            // The cursor goes back to it.
            if lost.is_some_and(|lost| lost.from == name && differ(lost.id, now())) {
                return true;
            }
            if let Some(&mark) = marks.get(name) {
                left += 1;
                if differ(mark, now()) {
                    return true;
                }
            }
        }
        !cursor_there || (!marks.is_empty() && (left == 0 || !keep_marks))
    }

    /// The cursor and the marks as they are, for [`Self::put_back`] once
    /// another listing of the folder has replaced this one. `own`: what the
    /// user's jobs removed since this one was read, as far as known by now.
    pub(super) fn keep_place(&self, own: &OwnRemovals) -> Place {
        let name = self.cursor_key();
        let (after, before) = self.neighbours(|name| own.has(name));
        let entries = self.model.entries();
        let mark_ids = self.model.selection().iter().filter_map(|ix| {
            let id = EntryId::new(ix);
            Some((key_of(entries, id).into_owned(), entries.identity(id)?))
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
            id: self.cursor_id(),
            mark_ids: mark_ids.collect(),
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
        // What this listing came with, if it is a restored tab's first.
        let restored = std::mem::take(&mut self.unchosen);
        let lost = self.marks_after(&place, own).or(restored.lost);
        let replaced = self.replaced_marks(&place, own);
        let was = place.unchosen.moved;
        let moved = 'cursor: {
            if let Some(moved) = was.as_ref().filter(|moved| moved.how == How::Gone)
                && self.put_cursor_on(&moved.from)
            {
                break 'cursor self.replaced(&moved.from, moved.id, own);
            }
            let Some(name) = place.name else {
                if let Some(row) = place.row {
                    self.put_cursor_at(row);
                }
                break 'cursor was.or(restored.moved);
            };
            if self.put_cursor_on(&name) {
                break 'cursor was.or(self.replaced(&name, place.id, own));
            }
            // That was about the file the cursor leaves.
            let was = was.filter(|moved| !moved.how.is_about_this_file());
            let from = |from: String, how, id| Some(Moved { from, how, id });
            if let Some((new, known)) = place.renamed {
                if self.put_cursor_on(&new) {
                    // One that was there before the rename may be another
                    // file still.
                    break 'cursor known.then_some(Moved {
                        from: name,
                        how: How::RenamedOver,
                        id: place.id,
                    });
                }
                self.put_cursor_near(&place.after, &place.before, place.row);
                break 'cursor from(new, How::Gone, place.id);
            }
            if !own.has(&name) {
                self.put_cursor_near(&place.after, &place.before, place.row);
                break 'cursor was.or(from(name, How::Gone, place.id));
            }
            let expected = self.expected.take_if(|e| e.targets.contains(&name));
            let (after, before) =
                expected.map_or((place.after, place.before), |e| (e.after, e.before));
            let at = self.put_cursor_near(&after, &before, place.row);
            // With as many neighbours as are remembered all taken away, the
            // next one is not known.
            let whole = after.len() < NEIGHBOURS;
            let mut before = before.iter().filter(|_| whole);
            let expected = after
                .iter()
                .find(|(name, _)| !own.has(name))
                .or_else(|| before.find(|(name, _)| !own.has(name)));
            match expected {
                Some((expected, id)) if at.as_ref() == Some(expected) => {
                    was.or(self.replaced(expected, *id, own))
                }
                Some((expected, id)) => was.or(from(expected.clone(), How::Gone, *id)),
                None => was.or(from(name, How::Deleted, None)),
            }
        };
        self.unchosen = Unchosen {
            moved,
            lost,
            replaced,
            at: None,
        };
    }

    /// Only the marks half of [`Self::put_back`].
    pub(super) fn settle_marks(&mut self, mut place: Place, own: &OwnRemovals) {
        place.now(self);
        self.unchosen.lost = self.marks_after(&place, own);
        self.unchosen.replaced = self.replaced_marks(&place, own);
    }

    /// Whether the cursor is on another `name` than the file `id`, and not
    /// because the user put it there.
    fn replaced(&self, name: &str, id: Id, own: &OwnRemovals) -> Option<Moved> {
        (differ(id, self.cursor_id()) && !own.wrote(name, self.cursor_id())).then(|| Moved {
            from: name.to_string(),
            how: How::Replaced,
            id,
        })
    }

    /// Whether another file has the place of one that was chosen.
    pub(super) fn shows_replaced_files(&self) -> bool {
        let moved = self.unchosen.moved.as_ref();
        moved.is_some_and(|moved| moved.how == How::Replaced) || !self.unchosen.replaced.is_empty()
    }

    /// Those that the user put there are their choice.
    pub(super) fn accept_own_files(&mut self, own: &OwnRemovals) {
        let cursor = self.cursor_id();
        let moved = &mut self.unchosen.moved;
        moved.take_if(|moved| moved.how == How::Replaced && own.wrote(&moved.from, cursor));
        if self.unchosen.replaced.is_empty() {
            return;
        }
        let entries = self.model.entries();
        for id in self.model.selection().iter().map(EntryId::new) {
            let name = key_of(entries, id);
            if own.wrote(&name, entries.identity(id)) {
                self.unchosen.replaced.remove(name.as_ref());
            }
        }
    }

    /// The entries that are marked, but are not the files that were.
    fn replaced_marks(&self, place: &Place, own: &OwnRemovals) -> BTreeSet<String> {
        if place.mark_ids.is_empty() && place.unchosen.replaced.is_empty() {
            return BTreeSet::new();
        }
        let entries = self.model.entries();
        let marked = self.model.selection().iter().map(EntryId::new);
        marked
            .filter(|&id| {
                let name = key_of(entries, id);
                let name = name.as_ref();
                place.unchosen.replaced.contains(name)
                    || differ(place.mark_ids.get(name).copied(), entries.identity(id))
                        && !own.wrote(name, entries.identity(id))
            })
            .map(|id| key_of(entries, id).into_owned())
            .collect()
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
    pub(super) fn put_cursor_back_if(
        &mut self,
        listed: impl Fn(&str) -> bool,
        own: &OwnRemovals,
    ) -> bool {
        let Some(moved) = self.unchosen.moved.clone() else {
            return false;
        };
        let back = moved.how == How::Gone && listed(&moved.from) && self.put_cursor_on(&moved.from);
        if back {
            self.unchosen.moved = self.replaced(&moved.from, moved.id, own);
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
            if marks.remove(key_of(entries, id).as_ref()) {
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
        after: &[Near],
        before: &[Near],
        row: Option<usize>,
    ) -> Option<String> {
        let at = after
            .iter()
            .chain(before)
            .map(|(name, _)| name)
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
    use std::collections::BTreeMap;

    use duet_types::Metadata;
    use duet_vfs::DirEntry;

    use super::*;

    /// What is in the folder: names, and which file each is.
    type Disk = BTreeMap<String, u64>;

    fn entries(disk: &Disk) -> Vec<DirEntry> {
        disk.iter()
            .map(|(name, &file)| {
                let mut metadata = Metadata::minimal(EntryKind::File);
                (metadata.dev, metadata.ino) = (Some(1), Some(file));
                DirEntry::new(name.clone(), metadata)
            })
            .collect()
    }

    fn set(names: &[&str]) -> Disk {
        names.iter().map(|name| (name.to_string(), 1)).collect()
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
    fn reread(delegate: &mut FileTableDelegate, names: &Disk, keep_marks: bool, own: &[String]) {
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
            before: None,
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

    /// Whatever the filter hides is still marked: the cursor's file is not
    /// taken for it.
    #[test]
    fn marks_behind_the_filter_are_not_the_cursors_file() {
        let mut files = delegate(&["a1", "b1", "c2", "d2"]);
        mark(&mut files, &["a1"]);
        filter_by(&mut files, "2");
        assert!(files.select_row_by_name("c2"));
        let none = files.file_targets();
        assert_eq!((none.names(), &none.chosen), (Vec::new(), &Chosen::Marks));
        assert_eq!(none.why_nothing(), Some(MARKS_ARE_HIDDEN));
        assert!(!none.are_the_users_choice());

        mark(&mut files, &["d2"]);
        let one = files.file_targets();
        assert_eq!(one.names(), ["d2"]);
        assert_eq!(one.why_nothing(), None);
        assert!(!one.are_the_users_choice(), "asked");
        assert_eq!(
            one.why(),
            ["1 marked file is hidden by the filter and stays as it is."]
        );
        files.leave_quick_search();
        mark(&mut files, &["b1"]);
        filter_by(&mut files, "2");
        assert_eq!(
            files.file_targets().why(),
            ["2 marked files are hidden by the filter and stay as they are."]
        );
        files.leave_quick_search();
        let all = files.file_targets();
        assert!(all.are_the_users_choice() && all.why().is_empty());
        assert_eq!(all.names(), ["a1", "b1", "d2"]);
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

    /// Shift+F6 onto the name of another file: said as it is, but only for
    /// as long as the cursor is on that file.
    #[test]
    fn renaming_over_a_file_has_its_sentence() {
        let renamed = |to: &str, left: &[&str]| {
            let mut files = delegate(&["a", "b", "c"]);
            assert!(files.select_row_by_name("a"));
            let sort = files.model().sort_options();
            let own = OwnRemovals::of_rename("a", to);
            files.apply_live_listing(entries(&set(left)), None, true, sort, true, &own);
            assert_eq!(files.cursor_entry_name().as_deref(), Some(to));
            files
        };
        assert_eq!(chosen(&renamed("a2", &["a2", "b", "c"])).1, Chosen::Cursor);

        let over = ["\u{201c}a\u{201d} was renamed over this file."];
        let mut files = renamed("b", &["b", "c"]);
        assert_eq!(files.file_targets().why(), over);
        reread(&mut files, &set(&["b", "c", "d"]), true, &[]);
        assert_eq!(files.file_targets().why(), over, "the same file");
        // Another "a" is not the one the cursor was on.
        reread(&mut files, &set(&["a", "b", "c"]), true, &[]);
        assert_eq!(files.cursor_entry_name().as_deref(), Some("b"));
        reread(&mut files, &set(&["a", "c"]), true, &[]);
        assert_eq!(
            files.file_targets().why(),
            ["\u{201c}b\u{201d} is gone, so the cursor moved to this file."]
        );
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
        let left = names[..10].iter().chain(&names[50..]);
        let left: Disk = left.map(|name| (name.clone(), 1)).collect();
        reread(&mut files, &left, true, &names[10..50]);
        assert_eq!(chosen(&files), (vec!["f50".into()], Chosen::Cursor));
    }

    /// What the user believes, told apart from what the panel does.
    #[derive(Clone)]
    struct User {
        /// The file they put the cursor on, or, after deleting it, the next
        /// one that was shown.
        at: Option<(String, u64)>,
        marked: Disk,
        /// Something they did not do has happened.
        surprised: bool,
    }

    struct Run {
        files: FileTableDelegate,
        disk: Disk,
        /// How many files were made.
        made: u64,
        user: User,
        /// What the panel read last.
        shown: Disk,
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
                    at: files.cursor_entry_name().map(|name| (name, 1)),
                    marked: marks
                        .iter()
                        .filter(in_view)
                        .map(|name| (name.to_string(), 1))
                        .collect(),
                    surprised: false,
                },
                files,
                disk: set(&NAMES),
                made: 1,
                shown: set(&NAMES),
                own: Vec::new(),
                what,
            }
        }

        fn elsewhere(&mut self, (gone, new): &Elsewhere) {
            for name in gone {
                self.user.surprised |= self.disk.remove(*name).is_some();
            }
            if let Some(name) = new {
                self.made += 1;
                self.disk.insert(name.to_string(), self.made);
                self.user.surprised = true;
            }
        }

        /// F8 with `confirm_delete = "never"`, then Enter if there is a
        /// question.
        fn f8(&mut self) {
            let targets = self.files.file_targets();
            let names = targets.names();
            let what = &self.what;
            // Which files they are: what the job deletes is compared with
            // what the listing said.
            let files: Vec<(String, u64)> = names
                .iter()
                .map(|name| {
                    let row = self.files.model_row_of(name).unwrap();
                    let id = EntryId::new(self.files.model().order()[row]);
                    let shown = self.files.model().entries().identity(id);
                    let made = (1..=self.made).find(|&made| {
                        let one = entries(&Disk::from([(name.clone(), made)]));
                        one[0].metadata.identity().map(|file| file.key()) == shown
                    });
                    (name.clone(), made.unwrap())
                })
                .collect();
            let asked = !targets.are_the_users_choice();
            // Marked, but behind the filter: they stay as they are.
            let hidden = match &targets.chosen {
                Chosen::Marks => {
                    let mut marks = self.files.selected_names();
                    marks.retain(|name| !names.contains(name));
                    marks
                }
                _ => HashSet::new(),
            };
            assert_eq!(targets.hidden, hidden.len(), "{what}");
            if targets.why_nothing().is_some() {
                return;
            }
            match &targets.chosen {
                _ if asked => {
                    assert!(
                        self.user.surprised || names.is_empty() || !hidden.is_empty(),
                        "{what}: asked about {names:?} for no reason"
                    );
                    assert!(!targets.why().is_empty());
                    if targets.chosen != Chosen::Marks {
                        self.user.at = files.first().cloned();
                        self.files.accept_cursor();
                    }
                    self.user.marked.retain(|name, _| hidden.contains(name));
                }
                Chosen::Marks => {
                    let unknown = files
                        .iter()
                        .find(|(name, file)| self.user.marked.get(name) != Some(file));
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
                        files.first(),
                        self.user.at.as_ref(),
                        "{what}: deleted unasked, not pointed at"
                    );
                }
                Chosen::Cursor => {}
                Chosen::ByItself { .. } => unreachable!("asked"),
            }
            // The next one the user sees, and expects the cursor on.
            self.files.expect_next();
            let shown: Vec<String> = (0..self.files.display_rows_count())
                .filter_map(|row| self.files.display_row_name(row))
                .collect();
            if let Some((at, _)) = &self.user.at
                && names.contains(at)
                && let Some(row) = shown.iter().position(|name| name == at)
            {
                let stays = |name: &&String| !names.contains(name) && !self.own.contains(name);
                let after = shown[row..].iter().find(stays);
                let next = after.or_else(|| shown[..row].iter().rev().find(stays));
                // Which file the panel shows there: it was read before.
                self.user.at = next.map(|name| (name.clone(), self.shown[name]));
            }
            for (name, file) in files {
                // Another one by now: the job is not queued.
                if self.disk.get(&name).is_some_and(|now| *now != file) {
                    self.user.surprised = true;
                    continue;
                }
                self.disk.remove(&name);
                self.user.marked.remove(&name);
                self.own.push(name);
            }
        }

        /// Commands that mark or unmark whatever fits, and nothing does.
        fn mark_nothing(&mut self) {
            let mask = duet_search::NameMask::parse("*.tmp", false).unwrap();
            assert_eq!(self.files.select_by_mask(&mask, true), 0);
            assert_eq!(self.files.unselect_by_mask(&mask, true), 0);
            self.files.select_same_extension();
            self.files.unselect_same_extension();
            if self.files.model().selection().is_empty() {
                self.files.deselect_all();
            }
        }

        /// The tab is closed and opened again, or duplicated: marks do not
        /// come along. `restart`: with only what the session file keeps.
        fn reopen(&mut self, restart: bool) {
            let unchosen = if restart {
                Unchosen::from_session(self.files.unchosen.moved_from())
            } else {
                self.files.unchosen()
            };
            let mut files = FileTableDelegate::new(DirectoryModel::new());
            files.set_has_parent_row(true);
            files.next_cursor =
                super::super::NextCursor::restored(self.files.cursor_entry_name(), unchosen);
            if restart {
                let mut model = DirectoryModel::new();
                for entry in entries(&self.disk) {
                    model.entries_mut().push(&entry.name, &entry.metadata);
                }
                let sort = model.sort_options();
                model.set_sort_options(sort);
                files.set_model(model);
            } else {
                // A live refresh can come before the first listing.
                files.set_loading(true);
                reread(&mut files, &self.disk, true, &[]);
            }
            files.set_loading(false);
            self.files = files;
            self.shown = self.disk.clone();
            self.user.marked.clear();
            // The session file does not say which file it was.
            if restart
                && let Some((name, file)) = &mut self.user.at
                && let Some(now) = self.disk.get(name)
            {
                *file = *now;
            }
            // Asking once more than needed is fine here.
            self.user.surprised = true;
            self.own.clear();
        }

        fn first_reading(&mut self, how: Between, keep_marks: bool) {
            if how != Between::Reopened {
                self.user.surprised |= !keep_marks;
                self.reread(keep_marks);
            }
            match how {
                Between::Reread => {}
                Between::MarkedNothing => self.mark_nothing(),
                Between::Reopened | Between::ThenReopened => self.reopen(false),
                Between::ThenRestarted => self.reopen(true),
            }
        }

        fn reread(&mut self, keep_marks: bool) {
            reread(&mut self.files, &self.disk, keep_marks, &self.own);
            self.shown = self.disk.clone();
            self.own.clear();
        }
    }

    /// A file that takes the place of the one the user chose, under its name,
    /// is not that one.
    #[test]
    fn a_replaced_file_is_not_the_one_that_was_chosen() {
        let with = |file: u64| {
            let mut disk = set(&["a", "b", "c"]);
            disk.insert("b".into(), file);
            disk
        };
        let mut files = delegate(&["a", "b", "c"]);
        assert!(files.select_row_by_name("b"));
        reread(&mut files, &with(1), true, &[]);
        assert!(files.file_targets().are_the_users_choice());
        reread(&mut files, &with(2), true, &[]);
        let why = ["\u{201c}b\u{201d} was replaced since the cursor was put on it."];
        assert_eq!(files.file_targets().why(), why);
        reread(&mut files, &with(2), true, &[]);
        assert_eq!(files.file_targets().why(), why, "still the other one");
        assert!(files.select_row_by_name("a"));
        assert!(files.select_row_by_name("b"));
        assert!(files.file_targets().are_the_users_choice(), "pointed at");

        // Gone for a while, and then another one.
        reread(&mut files, &set(&["a", "c"]), true, &[]);
        reread(&mut files, &with(3), true, &[]);
        assert_eq!(files.cursor_entry_name().as_deref(), Some("b"));
        assert_eq!(files.file_targets().why(), why);

        // Marked files.
        mark(&mut files, &["b", "c"]);
        assert!(files.select_row_by_name("a"));
        reread(&mut files, &with(4), true, &[]);
        let marked = files.file_targets();
        assert_eq!(marked.names(), ["b", "c"]);
        assert!(!marked.are_the_users_choice());
        assert_eq!(
            marked.why(),
            ["\u{201c}b\u{201d} was replaced since it was marked."]
        );
        // The cursor says nothing about marks; marking it again does.
        assert!(files.select_row_by_name("c"));
        assert!(!files.file_targets().are_the_users_choice());
        mark(&mut files, &["b"]);
        assert!(files.file_targets().are_the_users_choice(), "c is left");
        mark(&mut files, &["b"]);
        assert!(files.file_targets().are_the_users_choice());
        reread(&mut files, &set(&["a", "b", "c"]), true, &[]);
        let both = files.file_targets();
        assert_eq!(
            both.why(),
            ["\u{201c}b\u{201d} was replaced since it was marked."]
        );
    }

    /// The panel may be read again before the job has taken the file away,
    /// and the next one can be gone by then.
    #[test]
    fn the_next_file_is_the_one_seen_at_the_key_press() {
        let mut files = delegate(&["a", "b", "c", "d"]);
        assert!(files.select_row_by_name("b"));
        files.expect_next();
        let own = ["b".to_string()];
        reread(&mut files, &set(&["a", "b", "d"]), true, &own);
        assert_eq!(files.cursor_entry_name().as_deref(), Some("b"));
        reread(&mut files, &set(&["a", "d"]), true, &own);
        assert_eq!(files.cursor_entry_name().as_deref(), Some("d"));
        assert_eq!(
            files.file_targets().why(),
            ["\u{201c}c\u{201d} is gone, so the cursor moved to this file."]
        );
        // Without a file in between it is expected there.
        let mut files = delegate(&["a", "b", "d"]);
        assert!(files.select_row_by_name("b"));
        files.expect_next();
        reread(&mut files, &set(&["a", "b", "d"]), true, &own);
        reread(&mut files, &set(&["a", "d"]), true, &own);
        assert_eq!(chosen(&files), (vec!["d".into()], Chosen::Cursor));
    }

    /// An F8 that came to nothing says nothing about later.
    #[test]
    fn a_cancelled_delete_leaves_no_expectation() {
        for cancel in [true, false] {
            let mut files = delegate(&["a", "b", "c", "d"]);
            assert!(files.select_row_by_name("b"));
            files.expect_next();
            if cancel {
                files.expect_nothing();
            } else {
                assert!(files.select_row_by_name("c"));
                assert!(files.select_row_by_name("b"));
            }
            assert!(files.expected.is_none());
        }
    }

    /// The user copies a file over the one under the cursor, or over a
    /// marked one: it is theirs. Another program's is not.
    #[test]
    fn a_file_the_user_wrote_over_is_their_choice() {
        for mark_it in [false, true] {
            for own in [true, false] {
                let mut files = delegate(&["a", "b"]);
                assert!(files.select_row_by_name("a"));
                if mark_it {
                    mark(&mut files, &["a"]);
                }
                let now = Disk::from([("a".to_string(), 2), ("b".to_string(), 1)]);
                let listed = entries(&now);
                let named = listed.iter().map(|e| (e.name.as_str(), &e.metadata));
                assert!(files.asks_what_jobs_removed(named, true));
                let file = |ix: usize| listed[ix].metadata.identity().map(|file| file.key());
                // Not own: the user did put a file there, but this is another.
                let removals = OwnRemovals::of_written("a", file(usize::from(!own)));
                let sort = files.model().sort_options();
                files.apply_live_listing(listed, None, true, sort, true, &removals);
                assert_eq!(files.file_targets().names(), ["a"]);
                assert_eq!(files.file_targets().are_the_users_choice(), own);
            }
        }
    }

    /// What happens between the first change on disk and the F8 after it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Between {
        /// The panel reads the folder again.
        Reread,
        /// And a command marks nothing.
        MarkedNothing,
        /// The tab was closed before the change, and is opened again.
        Reopened,
        /// The tab is duplicated, or closed and opened again, after it.
        ThenReopened,
        /// Duet is started again after it.
        ThenRestarted,
    }

    const HOW: [Between; 5] = [
        Between::Reread,
        Between::MarkedNothing,
        Between::Reopened,
        Between::ThenReopened,
        Between::ThenRestarted,
    ];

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
                    for (one, how) in first.iter().flat_map(|one| HOW.map(|how| (one, how))) {
                        for two in second {
                            let what = format!(
                                "marks {marks:?}, cursor {cursor}, filter {filter:?}, F8 first \
                                 {f8_first}, marks kept {keep}, (gone, new) {one:?}, {how:?}, then \
                                 {two:?}"
                            );
                            let mut run = Run::new(marks, cursor, filter, what);
                            if f8_first {
                                run.f8();
                            }
                            run.elsewhere(one);
                            run.first_reading(how, keep);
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
            // Replaced.
            (vec!["c1"], Some("c1")),
            (vec!["b1"], Some("b1")),
        ]);
        let second = [
            (vec![], None),
            (vec!["d2"], None),
            (vec!["c1", "e2"], None),
            (vec![], Some("c1")),
            (vec!["d2"], Some("d2")),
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
            elsewhere.push((vec![one], Some(one)));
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
